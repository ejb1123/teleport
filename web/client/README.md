# @teleport/web: Teleport in the browser

## Install on Android

Open your organization's Teleport site in Chrome and tap **Install app**.
You can also choose **Add to Home screen** from the browser menu. Teleport
runs as a standalone web app on phones and tablets. Sessions need a network,
WebTransport and H.264 WebCodecs. No APK or Android SDK is required.

1. Choose **Get a code**, select the desktop under **Web app**, and sign in.
   Copy the one-time code and return to Teleport. Paste it and tap **Connect**.
2. Rotate for a larger picture or choose **Full screen**. Tap **Audio** for
   desktop sound. If the host grants control, tap **Control** and use the
   gestures below. **Keyboard** opens the typing field.
3. Tap **Leave** to disconnect. Get a fresh code to reconnect.

### Serve the app

Run `nix build .#web-client` and serve the contents of `result/` at the
root of a dedicated HTTPS origin. Serve WASM as `application/wasm` and the
manifest as `application/manifest+json`. Set `Content-Security-Policy:
frame-ancestors 'none'` in the HTTP response to prevent framing. The service
worker provides a network error message and never stores responses.

Configure the [optional issuer](../../tools/issuer/) with the same origin,
a WebTransport relay and a host that trusts its signing key. Route
`/issuer`, `/login`, `/callback` and `/redeem` to that HTTPS service,
preserving Host and Origin. Keep request bodies, response bodies and
authentication parameters out of proxy logs. Disable caching on these routes.

For a custom issuer, the client sends a same-origin JSON POST to `/redeem`
with `{code, client_key}` and no cookies. Check Origin, expire and consume
the code once, and bind the signed ticket to the supplied public key. Return
`{ticket, name, host_fingerprint, relay: {url}}` with `Cache-Control: no-store`.
Use an HTTPS relay URL with a browser-trusted certificate or supply
`relay.cert_hashes` for a WebTransport-compatible pinned certificate.
The app refuses grants containing a shared relay key or a relay URL with
credentials, a query or a fragment. Use a network-restricted relay or a relay
with access controls that require no URL secrets. Avoid exposing an
unrestricted public relay.

The Android layouts and redemption flow are tested in headless Chromium
against a real host and relay. Physical Android devices have not been tested.

## Embed the SDK

Sessions start muted and view only. The embedding page supplies a canvas
and visible buttons for the actions below. A browser supporting WebTransport
and H.264 WebCodecs is required. Use a secure origin.

```js
import { openSession } from "./teleport-web.js";
const session = await openSession(canvas, {
  redeemUrl,                       // single use, from your issuer's site
  onState(state, detail) {},       // connecting | live | ended | error
  onInputChange(available, enabled) {
    control.disabled = !available;
    control.textContent = enabled ? "Stop controlling" : "Enable control";
    keyboard.disabled = !enabled;
  },
  onAudioError(error) { console.warn(error); },
});
control.disabled = !session.canControl;
keyboard.disabled = !session.inputEnabled;
sound.disabled = !session.audioAvailable;
control.onclick = () => session.setInputEnabled(!session.inputEnabled);
keyboard.onclick = () => session.showKeyboard();
sound.onclick = async () => {
  await session.setAudioEnabled(!session.audioEnabled);
  sound.textContent = session.audioEnabled ? "Mute" : "Play audio";
};
disconnect.onclick = () => session.close();
```

**Build:** `nix build .#web-client` produces `teleport-web.js` and
`teleport_e2e_wasm_bg.wasm`. Serve both from one directory; the module
loads the WASM file from next to itself. The build runs the type check and
the unit tests.

**What it does.**
1. Makes a client key in WebAssembly memory. It is never stored or exported.
2. POSTs only the public half to `redeemUrl` (protocol in
   `docs/tickets.md` "Links from a web page"). The answer may add
   `relay.web_url` (the relay's WebTransport URL; by default the `moqt` URL
   as `https`) and `relay.cert_hashes`, which is for local development only
   (`serverCertificateHashes`).
3. Connects to the relay over WebTransport with `@moq/net`, which speaks
   moq-lite-05 as the native client does.
4. Opens the session with the ticket in the end-to-end handshake
   (`docs/tickets.md` "Tickets in the handshake"). `src/e2e.rs` itself,
   compiled to WASM by `web/e2e-wasm`, seals and opens every object, so the
   relay sees no content and never the ticket.
5. Decodes the host's H.264 with WebCodecs onto the canvas. With six decodes
   pending, it discards stale work and resumes at a fresh keyframe. Startup,
   overload and decoder errors share a limit of one keyframe request every
   250 ms on hosts supporting requests.
6. Sends a heartbeat every 500 ms on the sealed input track.

## Desktop and touch controls

The issuer must grant `keyboard_mouse` on the signed session ticket
(`teleport ticket sign --perm keyboard_mouse`). The host must also grant
this guest control or report that nobody holds it. The client checks the
authenticated access updates throughout playback. A revoked grant or
control handoff disables input. The host checks each action independently.
Only a user gesture can enable controls after the first frame arrives.

Give the canvas its own aspect ratio (`width: 100%; height: auto`), without
internal borders or padding. Keyboard input follows the focused canvas.
Click to focus it again. Losing focus releases held keys and buttons.
Shift+Escape or switching to a hidden tab turns off control.

- Mouse, pen and physical keyboard input use the host's layout. Compatible
  hosts receive stylus pressure and tilt. Other hosts see a pointer.
- On Android and other touch browsers, tap to click, drag to move with the
  left button held, hold for half a second and lift for a right click, or
  swipe with two fingers to scroll.
- The Keyboard button opens a visible typing field for mobile keyboards.
  Committed ASCII text maps to US keyboard positions. Other characters and
  clipboard paste are unsupported. Tap the canvas to dismiss the field.

## Audio

The host must share desktop sound with `--audio-source`. A tap on Play audio
starts stereo Web Audio playback. The browser subscribes to Opus, or PCM for
a shared session already using it. The Opus path requires WebCodecs audio
support. Mute closes the subscription and audio context. Audio errors leave
video running. The browser never requests the local microphone.

**Browsers.**

| | Proven here | Not proven |
|---|---|---|
| Chromium | Headless Chromium end to end: `test/run.sh` | |
| Firefox | Playwright's Firefox connects, runs the handshake and receives video | It cannot decode, because that build has no H.264 decoder; the session ends with "this browser cannot decode the host's video". Real Firefox 130+ has not been run here. |
| Safari | | Not run (needs 26.4+). |

**Limits:** H.264 video, stereo desktop sound and keyboard/pointer input.
No gamepad, clipboard, file transfer or microphone forwarding.

**Tests.**
- `npm test` runs the unit tests (vitest). `npm run typecheck` runs tsc.
- `bash web/client/test/run.sh` runs a real relay, a real host, a loopback
  issuer page and headless Chromium. It checks:
  - frames are decoded and the picture is not flat;
  - playback resumes after a simulated WebCodecs backlog;
  - view-only grants cannot enable remote input;
  - an authorized viewer can enable control, scroll and play host audio;
  - the installed client joins at phone and tablet sizes and clears its code;
  - a reused link is refused;
  - a ticket from an untrusted issuer is refused.
