package main

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/go-jose/go-jose/v4"
	"golang.org/x/oauth2"
)

const origin = "https://sessions.example.test"
const desktop = "lab"

var pin = strings.Repeat("a", 64)

func must(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

type fixture struct {
	s                *service
	key              string
	mu               sync.Mutex
	nonce, challenge string
}

func setup(t *testing.T, real bool) *fixture {
	t.Helper()
	f := new(fixture)
	dir := t.TempDir()
	secret := rand.Text()
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	must(t, err)
	signer, err := jose.NewSigner(jose.SigningKey{Algorithm: jose.ES256, Key: key}, nil)
	must(t, err)
	var issuer string
	idp := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		write := func(v any) { json.NewEncoder(w).Encode(v) }
		switch r.URL.Path {
		case "/.well-known/openid-configuration":
			write(map[string]any{"issuer": issuer, "authorization_endpoint": issuer + "/authorize", "token_endpoint": issuer + "/token", "jwks_uri": issuer + "/keys", "id_token_signing_alg_values_supported": []string{"ES256"}})
		case "/keys":
			write(jose.JSONWebKeySet{Keys: []jose.JSONWebKey{{Key: &key.PublicKey, Use: "sig", Algorithm: "ES256"}}})
		case "/token":
			f.mu.Lock()
			defer f.mu.Unlock()
			user, password, ok := r.BasicAuth()
			if !ok || user != "test" || password != secret || oauth2.S256ChallengeFromVerifier(r.FormValue("code_verifier")) != f.challenge || r.FormValue("redirect_uri") != origin+"/callback" {
				http.Error(w, "invalid exchange", 400)
				return
			}
			claims := map[string]any{"iss": issuer, "sub": "private-user", "aud": "test", "nonce": f.nonce, "iat": time.Now().Unix(), "exp": time.Now().Add(time.Minute).Unix(), "groups": []string{"private-group"}}
			switch r.FormValue("code") {
			case "nonce":
				claims["nonce"] = "other"
			case "issuer":
				claims["iss"] = origin
			case "audience":
				claims["aud"] = "other"
			case "azp":
				claims["azp"] = "other"
			case "expired":
				claims["exp"] = time.Now().Add(-time.Hour).Unix()
			case "unmapped":
				claims["groups"] = []string{"other"}
			case "malformed":
				claims["groups"] = "private-group"
			case "missing":
				delete(claims, "groups")
			case "ambiguous":
				claims["groups"] = []string{"private-group", "other-group"}
			}
			payload, _ := json.Marshal(claims)
			sig, err := signer.Sign(payload)
			if err != nil {
				t.Error(err)
				return
			}
			value, err := sig.CompactSerialize()
			if err != nil {
				t.Error(err)
				return
			}
			if r.FormValue("code") == "invalid-signature" {
				value += "x"
			}
			write(map[string]any{"access_token": "unused-token", "token_type": "Bearer", "id_token": value})
		default:
			http.NotFound(w, r)
		}
	}))
	t.Cleanup(idp.Close)
	issuer = idp.URL
	c := config{
		Origin: origin, Issuer: issuer, ClientID: "test", Listen: "localhost:8443",
		Certificate: dir + "/cert", TLSKey: dir + "/tls", ClientSecretFile: dir + "/secret",
		IssuerKey: dir + "/issuer", Audit: dir + "/audit", Teleport: dir + "/teleport",
		WebRelay: "https://relay.example.test", Hosts: map[string]string{desktop: pin},
		Rules: []rule{
			{"support", "private-group", desktop, []string{"keyboard_mouse"}, 300},
			{"view", "other-group", desktop, []string{}, 60},
		},
	}
	must(t, os.WriteFile(c.ClientSecretFile, []byte(secret), 0600))
	must(t, os.WriteFile(c.TLSKey, []byte(rand.Text()), 0600))
	if real {
		c.Teleport, err = filepath.Abs(os.Getenv("TELEPORT_TEST_BIN"))
		must(t, err)
		must(t, exec.Command(c.Teleport, "ticket", "issuer-keygen", c.IssuerKey).Run())
		public, err := exec.Command(c.Teleport, "ticket", "client-keygen", dir+"/client").Output()
		must(t, err)
		f.key = strings.TrimSpace(string(public))
	} else {
		must(t, os.WriteFile(c.IssuerKey, []byte(rand.Text()), 0600))
		must(t, os.WriteFile(c.Teleport, []byte("#!/bin/sh\necho tkt1.fixture.signature\n"), 0700))
		f.key = base64.RawURLEncoding.EncodeToString(make([]byte, 32))
	}
	f.s, err = newService(c, idp.Client())
	must(t, err)
	t.Cleanup(func() { f.s.audit.Close() })
	return f
}

func (f *fixture) start(t *testing.T, web bool) *http.Request {
	t.Helper()
	values := url.Values{"host": {desktop}}
	if web {
		values.Set("web", "1")
	} else {
		values.Set("key", f.key)
	}
	r := httptest.NewRequest("POST", origin+"/login", strings.NewReader(values.Encode()))
	r.Header.Set("Origin", origin)
	r.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	w := httptest.NewRecorder()
	f.s.ServeHTTP(w, r)
	if w.Code != 303 {
		t.Fatal(w.Code)
	}
	u, err := url.Parse(w.Header().Get("Location"))
	must(t, err)
	q := u.Query()
	if q.Get("code_challenge_method") != "S256" || q.Get("state") == "" || q.Get("nonce") == "" {
		t.Fatal("missing OIDC parameters")
	}
	f.mu.Lock()
	f.nonce = q.Get("nonce")
	f.challenge = q.Get("code_challenge")
	f.mu.Unlock()
	cb := httptest.NewRequest("GET", origin+"/callback?state="+q.Get("state"), nil)
	cookie := w.Result().Cookies()[0]
	if !cookie.Secure || !cookie.HttpOnly || cookie.SameSite != http.SameSiteLaxMode {
		t.Fatal("unsafe cookie")
	}
	cb.AddCookie(cookie)
	return cb
}

func (f *fixture) finish(cb *http.Request, code string) *httptest.ResponseRecorder {
	w := httptest.NewRecorder()
	r := cb.Clone(cb.Context())
	r.URL.RawQuery += "&code=" + code
	f.s.ServeHTTP(w, r)
	return w
}

func (f *fixture) redeem(code, source string) *httptest.ResponseRecorder {
	r := httptest.NewRequest("POST", origin+"/redeem", strings.NewReader(fmt.Sprintf(`{"code":%q,"client_key":%q}`, code, f.key)))
	r.Header.Set("Content-Type", "application/json")
	r.Header.Set("Origin", source)
	w := httptest.NewRecorder()
	f.s.ServeHTTP(w, r)
	return w
}

func TestOIDC(t *testing.T) {
	f := setup(t, false)
	for _, test := range []string{"nonce", "issuer", "audience", "azp", "expired", "invalid-signature", "unmapped", "malformed", "missing", "ambiguous"} {
		if got := f.finish(f.start(t, false), test); got.Code != 403 {
			t.Fatalf("%s accepted", test)
		}
	}
	cb := f.start(t, false)
	bad := cb.Clone(cb.Context())
	bad.URL.RawQuery = "state=other"
	if f.finish(bad, "ok").Code != 403 {
		t.Fatal("wrong state accepted")
	}
	anon := cb.Clone(cb.Context())
	anon.Header.Del("Cookie")
	if f.finish(anon, "ok").Code != 403 {
		t.Fatal("missing cookie accepted")
	}
	if w := f.finish(cb, "ok"); w.Code != 200 || !strings.HasPrefix(w.Body.String(), "tkt1.") {
		t.Fatalf("valid login failed %d", w.Code)
	}
	if f.finish(cb, "ok").Code != 403 {
		t.Fatal("callback replay")
	}
	data, err := os.ReadFile(f.s.cfg.Audit)
	must(t, err)
	for _, value := range []string{"private-user", "private-group", "unused-token", f.key, "tkt1."} {
		if strings.Contains(string(data), value) {
			t.Fatal("audit leak")
		}
	}
	for _, outcome := range []string{"authentication_denied", "policy_denied", "issued"} {
		if !strings.Contains(string(data), outcome) {
			t.Fatal("missing audit outcome", outcome)
		}
	}
	f.s.audit.Close()
	if f.finish(f.start(t, false), "ok").Code != 403 {
		t.Fatal("released without audit")
	}
}

func (f *fixture) webCode(t *testing.T) string {
	w := f.finish(f.start(t, true), "ok")
	parts := regexp.MustCompile("<code>([A-Z2-7]+)</code>").FindStringSubmatch(w.Body.String())
	if w.Code != 200 || len(parts) != 2 {
		t.Fatalf("no web code %d", w.Code)
	}
	return parts[1]
}

func TestWeb(t *testing.T) {
	f := setup(t, false)
	code := f.webCode(t)
	if f.redeem(code, "https://other.example").Code != 403 {
		t.Fatal("cross-origin")
	}
	var wg sync.WaitGroup
	status := make(chan int, 2)
	for range 2 {
		wg.Go(func() { status <- f.redeem(code, origin).Code })
	}
	wg.Wait()
	if a, b := <-status, <-status; !(a == 200 && b == 403 || a == 403 && b == 200) {
		t.Fatal("expected one success", a, b)
	}
	code = f.webCode(t)
	g := f.s.grants[code]
	g.Expires = time.Now().Add(-time.Second)
	f.s.grants[code] = g
	if f.redeem(code, origin).Code != 403 {
		t.Fatal("expired handoff accepted")
	}
}

func TestTeleportCLI(t *testing.T) {
	if os.Getenv("TELEPORT_TEST_BIN") == "" {
		t.Skip("set TELEPORT_TEST_BIN to run the actual Teleport signer")
	}
	f := setup(t, true)
	code := f.webCode(t)
	w := f.redeem(code, origin)
	if w.Code != 200 {
		t.Fatal("redemption failed", w.Code)
	}
	var response struct {
		Ticket string
		Host   string `json:"host_fingerprint"`
		Relay  map[string]string
	}
	must(t, json.Unmarshal(w.Body.Bytes(), &response))
	if response.Host != pin || response.Relay["url"] != f.s.cfg.WebRelay || response.Relay["key"] != "" {
		t.Fatal("wrong web grant")
	}
	payload, err := base64.RawURLEncoding.DecodeString(strings.Split(response.Ticket, ".")[1])
	must(t, err)
	var claims struct {
		Aud, Cnf, Sid string
		Perms         []string
		Max           int `json:"max_session_s"`
		Exp, Nbf      int64
	}
	must(t, json.Unmarshal(payload, &claims))
	if claims.Aud != pin || claims.Cnf != f.key || len(claims.Perms) != 1 || claims.Perms[0] != "keyboard_mouse" || claims.Max != 300 || claims.Exp-claims.Nbf != 60 {
		t.Fatal("wrong signed policy")
	}
	data, err := os.ReadFile(f.s.cfg.Audit)
	must(t, err)
	if !strings.Contains(string(data), claims.Sid) || strings.Contains(string(data), code) {
		t.Fatal("audit correlation")
	}
}

func TestPolicyAndTransport(t *testing.T) {
	f := setup(t, false)
	c := f.s.cfg
	if _, ok := c.selectRule("unlisted", []string{"private-group"}); ok {
		t.Fatal("unlisted host")
	}
	if _, ok := c.selectRule(desktop, []string{"PRIVATE-GROUP"}); ok {
		t.Fatal("case insensitive group")
	}
	if r, ok := c.selectRule(desktop, []string{"other-group"}); !ok || len(r.Permissions) != 0 {
		t.Fatal("view policy")
	}
	for _, relay := range []string{"http://relay.test", "https://user@relay.test", "https://relay.test/?key=value", "https://relay.test/#fragment"} {
		c.WebRelay = relay
		if c.validate() == nil {
			t.Fatal("invalid web relay accepted")
		}
	}
	c = f.s.cfg
	c.Rules[0].Permissions = []string{"admin"}
	if c.validate() == nil {
		t.Fatal("unknown permission accepted")
	}
	path := t.TempDir() + "/log"
	must(t, os.WriteFile(path, nil, 0600))
	must(t, os.Chmod(path, 0644))
	if file, err := openAudit(path); err == nil {
		file.Close()
		t.Fatal("accepted public audit file")
	}
	if private(path) {
		t.Fatal("accepted public secret file")
	}
}

func TestIssuerPage(t *testing.T) {
	f := setup(t, false)
	for _, enabled := range []bool{true, false} {
		if !enabled {
			f.s.cfg.WebRelay = ""
		}
		w := httptest.NewRecorder()
		f.s.ServeHTTP(w, httptest.NewRequest("GET", origin+"/issuer", nil))
		if w.Code != 200 || w.Header().Get("Cache-Control") != "no-store" || !strings.Contains(w.Body.String(), "<option>lab</option>") || strings.Contains(w.Body.String(), "private-group") || strings.Contains(w.Body.String(), "name=\"web\"") != enabled {
			t.Fatal("issuer page does not reflect configured flow")
		}
	}
}
