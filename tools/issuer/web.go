package main

import (
	"crypto/rand"
	"encoding/base64"
	"encoding/json"
	"html/template"
	"net/http"
	"net/url"
	"time"

	"github.com/coreos/go-oidc/v3/oidc"
	"golang.org/x/oauth2"
)

var form = template.Must(template.New("start").Parse(`<!doctype html>
<html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Teleport · Guest access</title>
<style>body{max-width:35rem;margin:8vh auto;padding:1rem;color:#102d31;background:#f7f7f2;font:1rem/1.5 system-ui}
h1{border-top:4px solid #006c63;padding-top:1rem;font:2.4rem Georgia,serif}label{display:block;margin:1.5rem 0}
select,input,button{display:block;box-sizing:border-box;width:100%;font:inherit;padding:.6rem;margin-top:.25rem}
button{background:#00625a;color:white;border:0;cursor:pointer}code{overflow-wrap:anywhere}</style>
<main><h1>Request guest access</h1>
{{if .WebRelay}}
<h2>Web app</h2>
<form method="post" action="/login">
<input type="hidden" name="web" value="1">
<label>Desktop<select name="host">{{range $name,$pin := .Hosts}}<option>{{$name}}</option>{{end}}</select></label>
<button>Get a session code with SSO</button></form>
<h2>Native client</h2>{{end}}
<p>Run <code>teleport ticket client-keygen client.key</code> on your own computer.
Paste only the public key printed by that command. Keep the key file private.</p>
<form method="post" action="/login">
<label>Desktop<select name="host">{{range $name,$pin := .Hosts}}<option>{{$name}}</option>{{end}}</select></label>
<label>Client public key<input name="key" required autocomplete="off" maxlength="43" minlength="43" spellcheck="false"></label>
<button>Continue with SSO</button></form>
<p>After sign-in, your browser downloads a ticket. Use it within 60 seconds.</p></main></html>`))

const cookieName = "__Host-teleport-oidc"

type attempt struct {
	Host, Key, State, Nonce, Verifier, Session string
	Expires                                    time.Time
}

func (s *service) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	h := w.Header()
	h.Set("Cache-Control", "no-store")
	h.Set("Referrer-Policy", "no-referrer")
	h.Set("X-Content-Type-Options", "nosniff")
	h.Set("Content-Security-Policy", "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'")
	origin, _ := url.Parse(s.cfg.Origin)
	if r.TLS == nil || r.Host != origin.Host {
		http.Error(w, "Invalid origin", 400)
		return
	}
	switch {
	case r.Method == "GET" && (r.URL.Path == "/" || r.URL.Path == "/issuer"):
		h.Set("Content-Type", "text/html; charset=utf-8")
		h.Set("Referrer-Policy", "same-origin")
		form.Execute(w, s.cfg)
	case r.Method == "POST" && r.URL.Path == "/redeem" && s.cfg.WebRelay != "":
		s.redeem(w, r)
	case r.Method == "POST" && r.URL.Path == "/login":
		s.begin(w, r)
	case r.Method == "GET" && r.URL.Path == "/callback":
		s.finish(w, r)
	default:
		http.NotFound(w, r)
	}
}

func deny(w http.ResponseWriter) {
	http.Error(w, "Request denied. Start again or contact your administrator.", 403)
}

func (s *service) begin(w http.ResponseWriter, r *http.Request) {
	r.Body = http.MaxBytesReader(w, r.Body, 2048)
	if r.Header.Get("Origin") != s.cfg.Origin || r.ParseForm() != nil || len(r.PostForm["host"]) != 1 {
		deny(w)
		return
	}
	host, key := r.PostForm.Get("host"), r.PostForm.Get("key")
	web := r.PostForm.Get("web") == "1"
	if s.cfg.Hosts[host] == "" || (web && (s.cfg.WebRelay == "" || r.PostForm.Has("key"))) || (!web && (len(r.PostForm["key"]) != 1 || !validKey(key))) {
		deny(w)
		return
	}
	cookie := rand.Text()
	a := attempt{Host: host, Key: key, State: rand.Text(), Nonce: rand.Text(), Session: rand.Text(), Verifier: oauth2.GenerateVerifier(), Expires: time.Now().Add(5 * time.Minute)}
	s.mu.Lock()
	for k, v := range s.pending {
		if !time.Now().Before(v.Expires) {
			delete(s.pending, k)
		}
	}
	if len(s.pending) >= 1024 {
		s.mu.Unlock()
		http.Error(w, "Try again later", 503)
		return
	}
	s.pending[cookie] = a
	s.mu.Unlock()
	http.SetCookie(w, &http.Cookie{Name: cookieName, Value: cookie, Path: "/", MaxAge: 300, Secure: true, HttpOnly: true, SameSite: http.SameSiteLaxMode})
	http.Redirect(w, r, s.oauth.AuthCodeURL(a.State, oidc.Nonce(a.Nonce), oauth2.S256ChallengeOption(a.Verifier)), http.StatusSeeOther)
}

func (s *service) finish(w http.ResponseWriter, r *http.Request) {
	cookie, err := r.Cookie(cookieName)
	if err != nil {
		deny(w)
		return
	}
	query := r.URL.Query()
	s.mu.Lock()
	a, ok := s.pending[cookie.Value]
	if ok && len(query["state"]) == 1 && query.Get("state") == a.State {
		delete(s.pending, cookie.Value)
	} else {
		ok = false
	}
	s.mu.Unlock()
	if !ok {
		deny(w)
		return
	}
	http.SetCookie(w, &http.Cookie{Name: cookieName, Value: "", Path: "/", MaxAge: -1, Secure: true, HttpOnly: true, SameSite: http.SameSiteLaxMode})
	d := decision{Outcome: "authentication_denied", Session: a.Session, Host: a.Host}
	reject := func() { s.record(d); deny(w) }
	if !time.Now().Before(a.Expires) || query.Has("error") || len(query["code"]) != 1 || query.Get("code") == "" {
		reject()
		return
	}
	ctx := oidc.ClientContext(r.Context(), s.client)
	tok, err := s.oauth.Exchange(ctx, query.Get("code"), oauth2.VerifierOption(a.Verifier))
	if err != nil {
		reject()
		return
	}
	raw, _ := tok.Extra("id_token").(string)
	id, err := s.verifier.Verify(ctx, raw)
	if err != nil || id.Issuer != s.cfg.Issuer || len(id.Audience) != 1 || id.Audience[0] != s.cfg.ClientID || id.Nonce != a.Nonce || id.Subject == "" ||
		time.Since(id.IssuedAt) > 5*time.Minute || time.Until(id.IssuedAt) > 30*time.Second {
		reject()
		return
	}
	var claims map[string]json.RawMessage
	var azp string
	if id.Claims(&claims) != nil {
		reject()
		return
	}
	if value, found := claims["azp"]; found && (json.Unmarshal(value, &azp) != nil || azp != s.cfg.ClientID) {
		reject()
		return
	}
	d.Subject = subject(id.Issuer, id.Subject)
	d.Outcome = "policy_denied"
	var groups []string
	if json.Unmarshal(claims["groups"], &groups) != nil {
		reject()
		return
	}
	rule, allowed := s.cfg.selectRule(a.Host, groups)
	if !allowed {
		reject()
		return
	}
	d.Policy, d.Permissions, d.MaxSeconds = rule.ID, rule.Permissions, rule.MaxSeconds
	if a.Key == "" {
		s.displayCode(w, d)
		return
	}
	out, ok := s.issue(r, a, d)
	if !ok {
		deny(w)
		return
	}
	w.Header().Set("Content-Type", "application/octet-stream")
	w.Header().Set("Content-Disposition", `attachment; filename="session.ticket"`)
	w.Write(out)
}

func validKey(key string) bool {
	raw, err := base64.RawURLEncoding.Strict().DecodeString(key)
	return err == nil && len(raw) == 32 && len(key) == 43
}

func (s *service) issue(r *http.Request, a attempt, d decision) ([]byte, bool) {
	out, err := s.sign(r.Context(), a, d)
	if err != nil {
		d.Outcome = "signing_failed"
		s.record(d)
		return nil, false
	}
	d.Outcome = "issued"
	return out, s.record(d)
}
