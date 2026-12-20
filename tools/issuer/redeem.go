package main

import (
	"crypto/rand"
	"encoding/json"
	"html/template"
	"io"
	"mime"
	"net/http"
	"strings"
	"time"
)

// The browser creates its device key only after the user enters the code.
// Keep the approved policy server-side and bind the ticket at redemption.
type grant struct {
	Decision decision
	Expires  time.Time
}

var codePage = template.Must(template.New("code").Parse(`<!doctype html>
<html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Teleport · Session code</title><style>body{max-width:34rem;margin:8vh auto;padding:1rem;color:#102d31;background:#f7f7f2;font:1rem/1.5 system-ui}
code{display:block;font-size:clamp(1rem,4vw,1.8rem);user-select:all;color:#00625a;overflow-wrap:anywhere}</style>
<main><h1>Session code for {{.Host}}</h1><code>{{.Code}}</code>
<p>Enter this code in the Teleport web app within 60 seconds. It works once. Keep it private.</p><p><a href="/">Return to the web app</a></p></main></html>`))

func (s *service) displayCode(w http.ResponseWriter, d decision) {
	code := rand.Text()
	s.mu.Lock()
	for key, g := range s.grants {
		if !time.Now().Before(g.Expires) {
			delete(s.grants, key)
		}
	}
	if len(s.grants) >= 1024 {
		s.mu.Unlock()
		d.Outcome = "capacity_denied"
		s.record(d)
		deny(w)
		return
	}
	d.Outcome = "code_created"
	s.grants[code] = grant{d, time.Now().Add(time.Minute)}
	s.mu.Unlock()
	if !s.record(d) {
		s.mu.Lock()
		delete(s.grants, code)
		s.mu.Unlock()
		deny(w)
		return
	}
	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	codePage.Execute(w, struct{ Host, Code string }{d.Host, code})
}

func (s *service) redeem(w http.ResponseWriter, r *http.Request) {
	w.Header().Set("Content-Type", "application/json")
	fail := func() { w.WriteHeader(http.StatusForbidden); io.WriteString(w, `{"error":"Session code refused"}`) }
	media, _, err := mime.ParseMediaType(r.Header.Get("Content-Type"))
	if err != nil || media != "application/json" || r.Header.Get("Origin") != s.cfg.Origin || r.URL.RawQuery != "" {
		fail()
		return
	}
	var input struct {
		Key  string `json:"client_key"`
		Code string `json:"code"`
	}
	decoder := json.NewDecoder(http.MaxBytesReader(w, r.Body, 1024))
	decoder.DisallowUnknownFields()
	if decoder.Decode(&input) != nil || decoder.Decode(new(any)) != io.EOF || input.Code == "" || !validKey(input.Key) {
		fail()
		return
	}
	s.mu.Lock()
	g, ok := s.grants[input.Code]
	delete(s.grants, input.Code)
	s.mu.Unlock()
	if !ok {
		fail()
		return
	}
	d := g.Decision
	if !time.Now().Before(g.Expires) {
		d.Outcome = "code_expired"
		s.record(d)
		fail()
		return
	}
	ticket, ok := s.issue(r, attempt{Host: d.Host, Key: input.Key}, d)
	if !ok {
		fail()
		return
	}
	json.NewEncoder(w).Encode(map[string]any{"ticket": strings.TrimSpace(string(ticket)), "name": d.Host, "host_fingerprint": s.cfg.Hosts[d.Host], "relay": map[string]string{"url": s.cfg.WebRelay}})
}
