// The optional issuer is a separate HTTPS service. Only teleport reads its signing key.
package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"crypto/tls"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/coreos/go-oidc/v3/oidc"
	"golang.org/x/oauth2"
)

type rule struct {
	ID          string
	Group       string
	Host        string
	Permissions []string
	MaxSeconds  int
}

type config struct {
	WebRelay                                                string
	Origin, Issuer, ClientID, ClientSecretFile              string
	Listen, Certificate, TLSKey, Teleport, IssuerKey, Audit string
	Scopes                                                  []string
	Hosts                                                   map[string]string
	Rules                                                   []rule
}

var label = regexp.MustCompile("^[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}$")
var fingerprint = regexp.MustCompile("^[0-9a-f]{64}$")
var invalid = errors.New("invalid issuer configuration")

func secureURL(raw string) bool {
	u, err := url.Parse(raw)
	return err == nil && u.Scheme == "https" && u.Hostname() != "" && u.User == nil && u.Fragment == "" && !u.ForceQuery && u.RawQuery == ""
}

func (c config) validate() error {
	origin, err := url.Parse(c.Origin)
	if err != nil || !secureURL(c.Origin) || origin.Path != "" || !secureURL(c.Issuer) || c.ClientID == "" || c.Listen == "" || len(c.Rules) == 0 {
		return invalid
	}
	for _, path := range []string{c.ClientSecretFile, c.Certificate, c.TLSKey, c.Teleport, c.IssuerKey, c.Audit} {
		if !filepath.IsAbs(path) {
			return invalid
		}
	}
	if c.WebRelay != "" && !secureURL(c.WebRelay) {
		return invalid
	}
	for host, pin := range c.Hosts {
		if !label.MatchString(host) || !fingerprint.MatchString(pin) {
			return invalid
		}
	}
	ids := map[string]bool{}
	for _, r := range c.Rules {
		if !label.MatchString(r.ID) || ids[r.ID] || strings.TrimSpace(r.Group) == "" || c.Hosts[r.Host] == "" || r.MaxSeconds < 1 || r.MaxSeconds > 86400 || r.Permissions == nil {
			return invalid
		}
		ids[r.ID] = true
		for i, p := range r.Permissions {
			if !slices.Contains([]string{"keyboard_mouse", "gamepad", "clipboard", "microphone"}, p) || slices.Contains(r.Permissions[:i], p) {
				return invalid
			}
		}
	}
	return nil
}

// Multiple applicable policies are ambiguous. Never merge their permissions.
func (c config) selectRule(host string, groups []string) (rule, bool) {
	var result rule
	for _, r := range c.Rules {
		if r.Host == host && slices.Contains(groups, r.Group) {
			if result.ID != "" {
				return rule{}, false
			}
			result = r
		}
	}
	return result, result.ID != ""
}

func private(path string) bool {
	info, err := os.Lstat(path)
	return err == nil && info.Mode().IsRegular() && info.Mode().Perm()&0077 == 0
}

func openAudit(path string) (*os.File, error) {
	f, err := os.OpenFile(path, os.O_CREATE|os.O_APPEND|os.O_WRONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0600)
	if err != nil {
		return nil, err
	}
	info, err := f.Stat()
	if err != nil || !info.Mode().IsRegular() || info.Mode().Perm()&0077 != 0 {
		f.Close()
		return nil, invalid
	}
	return f, nil
}

type decision struct {
	At                                      time.Time
	Outcome, Session, Host, Subject, Policy string
	Permissions                             []string
	MaxSeconds                              int
}

type service struct {
	grants   map[string]grant
	cfg      config
	oauth    oauth2.Config
	verifier *oidc.IDTokenVerifier
	client   *http.Client
	audit    *os.File
	mu       sync.Mutex
	pending  map[string]attempt
}

func (s *service) record(d decision) bool {
	d.At = time.Now().UTC()
	if json.NewEncoder(s.audit).Encode(d) != nil || s.audit.Sync() != nil {
		log.Print("audit write failed, refusing request")
		return false
	}
	return true
}

func (s *service) sign(ctx context.Context, a attempt, d decision) ([]byte, error) {
	args := []string{"ticket", "sign", "--issuer-key-file", s.cfg.IssuerKey, "--issuer", "oidc",
		"--name", "SSO-" + d.Subject, "--session-id", d.Session, "--host-fingerprint", s.cfg.Hosts[a.Host],
		"--client-key=" + a.Key, "--valid", "60", "--max-session", strconv.Itoa(d.MaxSeconds)}
	for _, p := range d.Permissions {
		args = append(args, "--perm", p)
	}
	ctx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, s.cfg.Teleport, args...)
	cmd.Stderr = io.Discard
	out, err := cmd.Output()
	if err != nil || !bytes.HasPrefix(out, []byte("tkt1.")) || len(out) > 16384 {
		return nil, errors.New("signing failed")
	}
	return out, nil
}

func newService(c config, client *http.Client) (*service, error) {
	if c.validate() != nil || !private(c.ClientSecretFile) || !private(c.IssuerKey) || !private(c.TLSKey) {
		return nil, invalid
	}
	secret, err := os.ReadFile(c.ClientSecretFile)
	if err != nil || strings.TrimSpace(string(secret)) == "" {
		return nil, invalid
	}
	ctx := oidc.ClientContext(context.Background(), client)
	provider, err := oidc.NewProvider(ctx, c.Issuer)
	if err != nil {
		return nil, errors.New("OIDC discovery failed")
	}
	var metadata map[string]json.RawMessage
	var keys string
	ep := provider.Endpoint()
	if provider.Claims(&metadata) != nil || json.Unmarshal(metadata["jwks_uri"], &keys) != nil ||
		!secureURL(keys) || !secureURL(ep.TokenURL) || !secureURL(ep.AuthURL) {
		return nil, invalid
	}
	ep.AuthStyle = oauth2.AuthStyleInHeader
	oauth := oauth2.Config{ClientID: c.ClientID, ClientSecret: strings.TrimSpace(string(secret)), Endpoint: ep,
		RedirectURL: c.Origin + "/callback", Scopes: append([]string{oidc.ScopeOpenID}, c.Scopes...)}
	verifier := provider.VerifierContext(ctx, &oidc.Config{ClientID: c.ClientID, SupportedSigningAlgs: []string{oidc.RS256, oidc.ES256}})
	audit, err := openAudit(c.Audit)
	if err != nil {
		return nil, errors.New("private audit file unavailable")
	}
	return &service{cfg: c, oauth: oauth, verifier: verifier, client: client, audit: audit, pending: make(map[string]attempt), grants: make(map[string]grant)}, nil
}

func subject(issuer, sub string) string {
	return fmt.Sprintf("%x", sha256.Sum256([]byte(issuer+"\x00"+sub)))[:32]
}

func main() {
	if len(os.Args) != 2 {
		log.Fatal("usage: teleport-issuer config.json")
	}
	data, err := os.ReadFile(os.Args[1])
	if err != nil {
		log.Fatal("configuration unavailable")
	}
	var c config
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.DisallowUnknownFields()
	if decoder.Decode(&c) != nil || decoder.Decode(new(any)) != io.EOF {
		log.Fatal(invalid)
	}
	client := &http.Client{Timeout: 10 * time.Second, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}
	s, err := newService(c, client)
	if err != nil {
		log.Fatal(err)
	}
	server := http.Server{Addr: c.Listen, Handler: s, TLSConfig: &tls.Config{MinVersion: tls.VersionTLS12},
		ReadTimeout: 10 * time.Second, WriteTimeout: 35 * time.Second, IdleTimeout: 30 * time.Second, MaxHeaderBytes: 16384}
	log.Fatal(server.ListenAndServeTLS(c.Certificate, c.TLSKey))
}
