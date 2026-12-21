"""@teleport/web end to end, in headless Chromium: a real `teleport relay`,
a real `teleport host --source test` that trusts a ticket issuer, and a
loopback "issuer site" that serves the page and mints a ticket for the key
the browser posts, like a TRaX account or admin site would.

Checks, each against a control:
  1. a session from a fresh redeem URL decodes frames onto the canvas, and
     the canvas is not one flat colour;
  2. the same URL again is refused (the site spends it on first use);
  3. a simulated decoder backlog resets the real decoder and resumes video
     from a new keyframe;
  4. a viewer cannot opt into keyboard and mouse without the permission;
  5. an authorized guest can play audio and control by mouse, keyboard and touch;
  6. a ticket from an issuer the host does not trust ends in an error state
     and never decodes a frame.
Run: bash web/client/test/run.sh
"""
import contextlib, functools, http.server, json, os, subprocess, sys, tempfile, threading
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../spike"))
from harness import TELEPORT, relay, host, browser_page

APP_CODE = "ABCDEFGHJKMNPQRSTUV2345672"
ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))

def keygen(kind, path):
    return subprocess.run([TELEPORT, "ticket", kind, path], check=True, capture_output=True, text=True).stdout.strip()

def sign(issuer_seed, fingerprint, client_key, control=False):
    return subprocess.run([TELEPORT, "ticket", "sign", "--issuer-key-file", issuer_seed,
                           "--host-fingerprint", fingerprint, "--client-key", client_key,
                           "--name", "Support (Browser test)", "--session-id", "web-e2e",
                           *(["--perm", "keyboard_mouse"] if control else [])],
                          check=True, capture_output=True, text=True).stdout.strip()

@contextlib.contextmanager
def issuer_site(grant_for):
    """Serves web/client (page + bundle) and POST /redeem/<code>: first use
    gets grant_for(code, client_key), later uses 410."""
    spent = set()
    class Handler(http.server.SimpleHTTPRequestHandler):
        def __init__(self, *a, **k): super().__init__(*a, directory=ROOT, **k)
        def log_message(self, *a): pass
        def end_headers(self):
            self.send_header("Cache-Control", "no-store"); super().end_headers()
        def do_POST(self):
            code = self.path.rsplit("/", 1)[-1]
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if self.path == "/dist/redeem":
                assert self.headers["Origin"] == f"http://localhost:{self.server.server_address[1]}"
                assert self.headers["Content-Type"] == "application/json"
                assert not self.headers.get("Cookie")
                code = body["code"]
                assert code == APP_CODE
            if code in spent:
                status, answer = 410, {"error": "this session link is no longer valid"}
            else:
                spent.add(code)
                status, answer = 200, grant_for(code, body["client_key"])
            data = json.dumps(answer).encode()
            self.send_response(status); self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data))); self.end_headers(); self.wfile.write(data)
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try: yield f"http://localhost:{server.server_address[1]}"
    finally: server.shutdown()

keys = tempfile.mkdtemp(prefix="web-e2e-keys-")
issuer = keygen("issuer-keygen", os.path.join(keys, "issuer"))
keygen("issuer-keygen", os.path.join(keys, "stranger"))
results = {}
with relay() as (port, rfp, rkey), \
     host(port, rfp, rkey, ["--ticket-issuer-key", issuer, "--ticket-approval", "issuer",
                            "--audio-source", "test"]) as (ns, hfp, events, tmp):
    def grant_for(code, client_key):
        seed = os.path.join(keys, "stranger" if code.startswith("foreign") else "issuer")
        return {"ticket": sign(seed, hfp, client_key, code in ("interactive", APP_CODE)), "name": "Test host", "host_fingerprint": hfp,
                "relay": {"url": f"moqt://127.0.0.1:{port}", "key": rkey,
                          "web_url": f"https://127.0.0.1:{port}/", "cert_hashes": [rfp]}}
    with issuer_site(grant_for) as base, browser_page(base, "test/view.html") as (page, logs):
        run = "([u, n, ms]) => run(u, n, ms)"
        results["good"] = page.evaluate(run, [f"{base}/redeem/one", 10, 30000])
        results["reuse"] = page.evaluate(run, [f"{base}/redeem/one", 1, 10000])
        # Report a full queue once in the middle of a group. Keep the real
        # WebCodecs implementation for reset, configure and decoding.
        results["backlog"] = page.evaluate("""async (url) => {
            const proto = VideoDecoder.prototype;
            const queue = Object.getOwnPropertyDescriptor(proto, "decodeQueueSize");
            const reset = proto.reset;
            let checks = 0, resets = 0;
            Object.defineProperty(proto, "decodeQueueSize", {
              configurable: true,
              get() { return ++checks === 3 ? 6 : queue.get.call(this); }
            });
            proto.reset = function() { resets++; return reset.call(this); };
            try {
              const result = await run(url, 10, 30000);
              return { ...result, resets };
            } finally {
              proto.reset = reset;
              Object.defineProperty(proto, "decodeQueueSize", queue);
            }
        }""", f"{base}/redeem/overload")
        page.evaluate("url => connect(url)", f"{base}/redeem/view-only")
        page.wait_for_function("session.frames >= 2")
        page.click("#control")
        results["view_only"] = page.evaluate("!session.canControl && !session.inputEnabled && !session.audioEnabled")
        page.evaluate("session.close()")
        page.evaluate("url => connect(url)", f"{base}/redeem/interactive")
        page.wait_for_function("session.frames >= 2 || errors.length > 0")
        results["opt_in"] = page.evaluate("session.canControl && !session.inputEnabled && !session.audioEnabled")
        page.click("#audio")
        page.wait_for_function("session.audioFrames >= 5 || errors.length > 0")
        page.click("#control")
        page.click("#screen")
        page.keyboard.press("a")
        page.mouse.wheel(0, 100)
        page.click("#keyboard")
        page.locator("textarea").press("b")
        page.click("#screen")
        # Chromium dispatches trusted PointerEvents through its touch emulation.
        # Move both fingers horizontally so this is distinct from mouse scroll.
        if os.environ.get("BROWSER", "chromium") == "chromium":
            devtools = page.context.new_cdp_session(page)
            devtools.send("Emulation.setTouchEmulationEnabled", {"enabled": True, "maxTouchPoints": 2})
            def touch(action, xs):
                devtools.send("Input.dispatchTouchEvent", {"type": action, "touchPoints": [
                    {"id": i + 1, "x": x, "y": 130} for i, x in enumerate(xs)
                ]})
            touch("touchStart", [180])
            touch("touchEnd", [])
            touch("touchStart", [180, 220])
            touch("touchMove", [140, 180])
            touch("touchEnd", [])
            devtools.detach()
        page.keyboard.press("Shift+Escape")
        results["interactive"] = page.evaluate("({frames: session.audioFrames, disabled: !session.inputEnabled, errors})")
        page.evaluate("session.close()")
        results["foreign"] = page.evaluate(run, [f"{base}/redeem/foreign-two", 1, 25000])
        for line in logs[-8:]: print("console:", line[:200])
    log = open(os.path.join(tmp, "host.log")).read()
for name, value in results.items(): print(name, json.dumps(value)[:400])
good, reuse, foreign = results["good"], results["reuse"], results["foreign"]
checks = {
    "frames decoded": good["frames"] >= 10,
    "picture is not flat": good["distinct"] > 1,
    "went live": any(s == "live" for s, _ in good["states"]),
    "reuse refused": reuse["frames"] == 0 and any(s in ("error", "thrown") and "no longer valid" in d for s, d in reuse["states"]),
    "backlog reset and playback resumed": results["backlog"]["resets"] >= 1 and results["backlog"]["frames"] >= 10,
    "view-only ticket cannot enable keyboard or mouse": results["view_only"],
    "authorized control and playback start disabled": results["opt_in"],
    "desktop audio played": results["interactive"]["frames"] >= 5 and not results["interactive"]["errors"],
    "control taken, scrolled and released": results["interactive"]["disabled"] and "test host smooth scroll" in log,
    "foreign issuer refused": foreign["frames"] == 0 and any(s in ("error", "thrown") for s, _ in foreign["states"]),
    "host saw the foreign ticket refused": "relayed ticket refused" in log,
}
if os.environ.get("BROWSER", "chromium") == "chromium":
    checks["two-finger horizontal scroll reached the host"] = any(
        "test host smooth scroll" in line and "20.0" in line for line in log.splitlines()
    )

def installed_client():
    with issuer_site(grant_for) as base, browser_page(base, "dist/") as (page, logs):
        page.evaluate("navigator.serviceWorker.ready.then(() => true)")
        urls = []
        page.on("request", lambda request: urls.append(request.url))
        for width, height in [(900, 1200), (800, 360), (360, 740)]:
            page.set_viewport_size({"width": width, "height": height})
            assert page.evaluate("document.body.scrollWidth <= innerWidth")
            assert page.locator("#connect").is_visible()
        page.fill("#code", APP_CODE)
        page.click("#connect")
        page.wait_for_selector("#control:enabled, #home:not([hidden])")
        assert page.locator("#viewer").is_visible(), page.locator("#status").text_content()
        assert page.input_value("#code") == ""
        assert page.locator("#control").get_attribute("aria-pressed") == "false"
        assert page.locator("#sound").get_attribute("aria-pressed") == "false"
        page.click("#control")
        page.click("#keyboard")
        page.locator("textarea").press("a")
        page.click("#screen")
        page.click("#sound")
        page.wait_for_selector('#sound[aria-pressed="true"]')
        page.set_viewport_size({"width": 800, "height": 360})
        page.wait_for_selector("#heading", state="hidden")
        assert page.evaluate("""() => {
            const canvas = document.querySelector("canvas");
            const rect = canvas.getBoundingClientRect();
            return rect.width > 300 && rect.right <= innerWidth && rect.bottom <= innerHeight &&
                Math.abs(rect.width / rect.height - canvas.width / canvas.height) < 0.01;
        }""")
        page.click("#leave")
        page.fill("#code", APP_CODE)
        page.click("#connect")
        page.locator("#status").filter(has_text="fresh code").wait_for()
        assert page.input_value("#code") == ""
        assert urls.count(base + "/dist/redeem") == 2
        assert all(APP_CODE not in value and "tkt1." not in value for value in [page.url, *urls, *logs])
        assert page.evaluate("localStorage.length === 0 && sessionStorage.length === 0")
        assert page.evaluate("caches.keys().then(keys => keys.length === 0)")
        # Reject a credentialed relay before making any WebTransport request.
        page.route("**/dist/redeem", lambda route: route.fulfill(json={
            "ticket": "tkt1.invalid", "host_fingerprint": hfp,
            "relay": {"url": "https://localhost/?key=invalid"},
        }), times=1)
        assert page.evaluate("""async () => {
            const sdk = await import("./teleport-web.js");
            try {
                await sdk.openSession(document.querySelector("canvas"), {
                    redeemUrl: "./redeem", redeemCode: "invalid",
                });
                return false;
            } catch (error) { return error.message.includes("without URL credentials"); }
        }""")
        page.evaluate("""() => {
            window.fetch = (url, {signal}) => new Promise((resolve, reject) => {
                signal.addEventListener("abort", () => {
                    window.cancelled = true;
                    reject(signal.reason);
                });
            });
        }""")
        page.fill("#code", APP_CODE)
        page.click("#connect")
        page.click("#leave")
        assert page.evaluate("window.cancelled") and page.locator("#home").is_visible()

if os.environ.get("BROWSER", "chromium") == "chromium":
    with relay(key=None) as (port, rfp, rkey), \
         host(port, rfp, rkey, ["--ticket-issuer-key", issuer, "--ticket-approval", "issuer",
                                "--audio-source", "test"]) as (ns, hfp, events, tmp):
        installed_client()
        checks["installed phone and tablet client, one-time code, opt-in controls, audio and cancel"] = True

for name, ok in checks.items(): print("PASS" if ok else "FAIL", name)
print("WEB E2E", "PASS" if all(checks.values()) else "FAIL")
sys.exit(0 if all(checks.values()) else 1)
