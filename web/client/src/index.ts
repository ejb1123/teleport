/**
 * `@teleport/web`: open a Teleport session in the browser (view only by default).
 *
 *   const session = await openSession(canvas, { redeemUrl, onState });
 *   session.close();
 *
 * The page's issuer hands it a single-use redeem URL. This module makes a
 * fresh client key (in WebAssembly memory, never stored), posts only its
 * public half to that URL, and gets a session ticket bound to it with the
 * host fingerprint and the relay. It then connects to the relay over
 * WebTransport, opens an end-to-end encrypted session with the ticket in the
 * handshake (docs/tickets.md#tickets-in-the-handshake), and decodes the
 * host's H.264 stream with WebCodecs onto the canvas. The relay sees no
 * content and never the ticket.
 */
import * as Moq from "@moq/net";
import init, { ClientKey, TicketSession, namespace, random_hex } from "../wasm/teleport_e2e_wasm.js";
import { base64url, hexBytes } from "./b64.js";
import { H264Decoder } from "./h264.js";
import { type GroupWriter, InputWriter } from "./input.js";
import { type Access, allowed, bindControls, ticketAllowsInput } from "./controls.js";
import { DesktopAudio, type SoundFormat } from "./audio.js";

export type State = "connecting" | "live" | "ended" | "error";

export interface Options {
  /** Single-use redeem URL from the issuer's site. */
  redeemUrl: string;
  /** Installed client mode uses a same-origin POST with the code in the body. */
  redeemCode?: string;
  /** Cancel a pending connection or disconnect an active session. */
  signal?: AbortSignal;
  /** State changes; `detail` says why on `ended` and `error`. */
  onState?: (state: State, detail?: string) => void;
  /** Override the relay's WebTransport URL from the grant (tests). */
  relayUrl?: string;
  /** Called with each decoded frame's size (tests, stats). */
  onFrame?: (width: number, height: number) => void;
  /** Update local controls when the host changes permissions or a viewer yields control. */
  onInputChange?: (available: boolean, enabled: boolean) => void;
  /** A playback error leaves the video session open. */
  onAudioError?: (error: unknown) => void;
}

export interface Session {
  /** End the session: closes the relay connection and the decoder. */
  close(): void;
  /** Decoded frames so far. */
  readonly frames: number;
  /** The host's display name from the grant. */
  readonly name: string;
  readonly canControl: boolean;
  readonly inputEnabled: boolean;
  /** Enable from a button click after the first frame, or disable at any time. */
  setInputEnabled(enabled: boolean): void;
  /** Open a local soft-keyboard field from a user gesture. */
  showKeyboard(): void;
  readonly audioAvailable: boolean;
  readonly audioEnabled: boolean;
  readonly audioFrames: number;
  /** Enable from a button click or mute at any time. */
  setAudioEnabled(enabled: boolean): Promise<void>;
}

interface Grant {
  ticket: string;
  name?: string;
  host_fingerprint: string;
  relay: { url: string; fingerprint?: string; key?: string; web_url?: string; cert_hashes?: string[] };
}

const HANDSHAKE_TIMEOUT_MS = 15_000;
const HEARTBEAT_MS = 500;

function requireGesture() {
  if (!navigator.userActivation?.isActive || document.hidden) {
    throw new Error("Enable this feature with a click or tap in the active tab");
  }
}

// A shared native stream can include the optional 28-byte timing header.
function videoPayload(data: Uint8Array): Uint8Array {
  return data.length >= 28 && data[0] === 84 && data[1] === 80 && data[2] === 84 && data[3] === 49
    ? data.subarray(28) : data;
}

// MoQ prioritizes ordered groups but QUIC streams may still arrive out of
// order. Process every authenticated control update, including revocations.
async function followAccess(track: Moq.Track.Subscriber, open: (group: number, bytes: Uint8Array) => Uint8Array,
    change: (access?: Access) => void): Promise<void> {
  const pending = new Map<number, Moq.Group.Consumer>();
  for (let next = 0; ; next++) {
    while (!pending.has(next)) {
      const group = pending.size ? await timeout(track.recvGroup(), 3000, "waiting for a missing update") : await track.recvGroup();
      if (!group || group.sequence < next || group.sequence > next + 16 || pending.has(group.sequence)) {
        throw new Error("host permission updates interrupted");
      }
      pending.set(group.sequence, group);
    }
    const frame = await timeout(pending.get(next)!.readFrame(), 3000, "reading a host update");
    pending.delete(next);
    if (!frame) throw new Error("missing host update");
    const update = JSON.parse(new TextDecoder().decode(open(next, frame.payload)));
    if (update.type === "access") change(update.access);
    if (update.type === "desktop") change(update.desktop?.access);
  }
}

let wasmReady: Promise<unknown> | undefined;

function timeout<T>(promise: Promise<T>, ms: number, what: string): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`${what} timed out`)), ms);
    promise.then(
      (value) => {
        clearTimeout(timer);
        resolve(value);
      },
      (error) => {
        clearTimeout(timer);
        reject(error);
      },
    );
  });
}

async function fetchGrant(options: Options, key: ClientKey): Promise<Grant> {
  const { redeemUrl, redeemCode: code, signal } = options;
  if (code !== undefined) {
    const endpoint = new URL(redeemUrl, location.href);
    if (!code || endpoint.origin !== location.origin || endpoint.search || endpoint.hash || endpoint.username || endpoint.password) {
      throw new Error("Invalid session code endpoint");
    }
  }
  const response = await fetch(redeemUrl, {
    method: "POST",
    signal,
    referrerPolicy: code !== undefined ? "same-origin" : "no-referrer",
    headers: { "Content-Type": "application/json" },
    credentials: "omit",
    cache: "no-store",
    redirect: "error",
    body: JSON.stringify({ client_key: base64url(key.publicKey()), code }),
  });
  const body = await response.json().catch(() => ({}));
  if (!response.ok) {
    if (code !== undefined) throw new Error("Session code refused");
    throw new Error(body?.error || `the session link was refused (HTTP ${response.status})`);
  }
  if (typeof body?.ticket !== "string" || !body.ticket.startsWith("tkt1.")) throw new Error("no session ticket in the answer");
  if (!/^[0-9a-f]{64}$/.test(body?.host_fingerprint ?? "")) throw new Error("invalid host in the answer");
  if (typeof body?.relay?.url !== "string") throw new Error("no relay in the answer");
  if (code !== undefined) {
    // WebTransport offers no custom headers. Never put an issuer's shared
    // relay credential into a connection URL in the installed client.
    const relay = new URL(body.relay.web_url || body.relay.url);
    if (body.relay.key || options.relayUrl || relay.username || relay.password || relay.search || relay.hash) {
      throw new Error("Installed client requires a relay without URL credentials");
    }
  }
  return body as Grant;
}

/** The relay's WebTransport URL: `web_url`, else the moqt URL as https. */
export function webTransportUrl(relay: Grant["relay"], hostFingerprintNamespace: string): URL {
  const base = new URL(relay.web_url || relay.url.replace(/^moqt:/, "https:"));
  if (base.protocol !== "https:") throw new Error("the relay needs an https WebTransport URL");
  if (base.pathname.replace(/\/+$/, "") === "") base.pathname = `/${hostFingerprintNamespace}`;
  if (relay.key) base.searchParams.set("key", relay.key);
  return base;
}

/** One message (frames of one group) on a `message` track, as the native handshake publishes. */
function publishMessage(conn: Moq.Connection.Established, path: string, frames: Uint8Array[]): Moq.Broadcast.Producer {
  const broadcast = new Moq.Broadcast.Producer();
  const track = broadcast.createTrack("message", { ordered: true } as Partial<Moq.Track.Info>);
  const group = track.appendGroup();
  for (const payload of frames) group.writeFrame({ payload, timestamp: Moq.Time.Timestamp.now() });
  group.close();
  conn.publish(Moq.Path.from(path), broadcast);
  return broadcast;
}

/** Wait until `path` is announced, then consume it. */
async function announced(conn: Moq.Connection.Established, path: string): Promise<Moq.Broadcast.Consumer> {
  const watch = conn.announced(Moq.Path.from(path));
  try {
    for (;;) {
      const event = await watch.next();
      if (!event) throw new Error("the relay closed the connection");
      if (event.active) return conn.consume(Moq.Path.from(path));
    }
  } finally {
    watch.close();
  }
}

async function readMessage(broadcast: Moq.Broadcast.Consumer): Promise<Uint8Array> {
  const sub = broadcast.subscribe("message", { startGroup: 0, ordered: true });
  const group = await sub.recvGroup();
  if (!group) throw new Error("empty handshake message");
  const frame = await group.readFrame();
  if (!frame) throw new Error("empty handshake message");
  return frame.payload;
}

export async function openSession(canvas: HTMLCanvasElement, options: Options): Promise<Session> {
  options = { ...options };
  const report = (state: State, detail?: string) => {
    try {
      options.onState?.(state, detail);
    } catch {
      /* the page's handler must not break the session */
    }
  };
  report("connecting");
  let conn: Moq.Connection.Established | undefined;
  let heartbeat: ReturnType<typeof setInterval> | undefined;
  let closed = false;
  let frames = 0;
  let bindings: ReturnType<typeof bindControls> | undefined;
  let sound: DesktopAudio | undefined;
  const keep: { close(): void }[] = [];
  const cancel = () => close("ended", "cancelled");
  const close = (state: State = "ended", detail?: string) => {
    if (closed) return;
    closed = true;
    options.signal?.removeEventListener("abort", cancel);
    if (heartbeat) clearInterval(heartbeat);
    bindings?.close();
    bindings = undefined;
    sound?.close();
    sound = undefined;
    for (const item of keep) {
      try {
        item.close();
      } catch {
        /* already closed */
      }
    }
    try {
      conn?.close();
    } catch {
      /* already closed */
    }
    report(state, detail);
  };
  try {
    options.signal?.throwIfAborted();
    options.signal?.addEventListener("abort", cancel, { once: true });
    wasmReady ??= init();
    await wasmReady;
    options.signal?.throwIfAborted();
    const key = new ClientKey();
    const grantRequest = fetchGrant(options, key);
    delete options.redeemCode;
    const grant = await grantRequest;
    options.signal?.throwIfAborted();
    const ns = namespace(grant.host_fingerprint);
    const url = options.relayUrl ? new URL(options.relayUrl) : webTransportUrl(grant.relay, ns);
    if (options.relayUrl && url.pathname.replace(/\/+$/, "") === "") url.pathname = `/${ns}`;
    if (options.relayUrl && grant.relay.key) url.searchParams.set("key", grant.relay.key);
    const hashes = (grant.relay.cert_hashes ?? []).map((hash) => ({ algorithm: "sha-256", value: hexBytes(hash) }));
    conn = await timeout<Moq.Connection.Established>(
      Moq.Connection.connect(url, {
        webtransport: hashes.length ? { serverCertificateHashes: hashes } : {},
        websocket: { enabled: false },
      } as Moq.Connection.ConnectProps).then(connection => {
        if (closed) {
          connection.close();
          throw new Error("Connection cancelled");
        }
        return connection;
      }),
      HANDSHAKE_TIMEOUT_MS,
      "connecting to the relay",
    );
    const sid = random_hex(16);
    const session = new TicketSession(grant.ticket, "codec=h264", key);
    keep.push(publishMessage(conn, `${sid}/hello`, [session.hello()]));
    const reply = await timeout(
      announced(conn, `${sid}/reply`).then(readMessage),
      HANDSHAKE_TIMEOUT_MS,
      "waiting for the host (the session link may be used up or not for this host)",
    );
    options.signal?.throwIfAborted();
    const confirmation = Array.from(session.finish(reply, grant.host_fingerprint)) as Uint8Array[];
    keep.push(publishMessage(conn, `${sid}/confirm`, confirmation));

    // Our controls: the host subscribes to `input` (and may ask for others,
    // which this browser client does not publish).
    const controls = new Moq.Broadcast.Producer();
    const inputTrack = controls.createTrack("input", { ordered: true } as Partial<Moq.Track.Info>);
    conn.publish(Moq.Path.from(`${sid}/controls`), controls);
    keep.push(controls);
    void (async () => {
      for (;;) {
        const request = await controls.requested();
        if (!request) return;
        request.reject(new Error("not published by the browser client"));
      }
    })();
    const input = new InputWriter(
      (): GroupWriter => {
        const group = inputTrack.appendGroup();
        return {
          sequence: group.sequence,
          write: (payload) => group.writeFrame({ payload, timestamp: Moq.Time.Timestamp.now() }),
          close: () => group.close(),
        };
      },
      (group, plain) => session.seal("input", BigInt(group), plain),
    );
    keep.push(input);

    // The host's desktop: metadata first, then video.
    const desktop = await timeout(announced(conn, `${sid}/desktop`), HANDSHAKE_TIMEOUT_MS, "waiting for the host's desktop");
    options.signal?.throwIfAborted();
    keep.push(desktop);
    const metadata = desktop.subscribe("desktop", { startGroup: 0, ordered: true });
    const first = await timeout(metadata.recvGroup(), HANDSHAKE_TIMEOUT_MS, "reading the desktop");
    const firstFrame = first && (await first.readFrame());
    options.signal?.throwIfAborted();
    if (!first || !firstFrame) throw new Error("the host sent no desktop description");
    const info = JSON.parse(new TextDecoder().decode(session.open("desktop", BigInt(first.sequence), firstFrame.payload)));
    if (info.version !== 2) throw new Error("incompatible Teleport host version");
    if (info.codec_selection && !info.shared_stream) input.sendAlone({ type: "select_codec", codec: "h264" });
    else if (info.codec !== "h264") throw new Error("the host streams a codec this client does not decode");
    const eligible = info.guests === true && ticketAllowsInput(grant.ticket);
    let permitted = eligible && allowed(info.access);
    const canControl = () => !closed && frames > 0 && permitted;
    const notify = () => {
      try { options.onInputChange?.(canControl(), !!bindings); } catch { /* Page callback. */ }
    };
    const disable = () => {
      const current = bindings;
      bindings = undefined;
      current?.close();
      notify();
    };
    if (eligible) {
      const updates = desktop.subscribe("updates", { startGroup: 0, ordered: true, priority: 3 });
      keep.push(updates);
      void followAccess(updates, (n, data) => session.open("updates", BigInt(n), data), access => {
        if (closed) return;
        permitted = allowed(access);
        if (!permitted) disable();
        else notify();
      }).catch(error => close("error", String(error)));
      input.send({ type: "client_features", guests: true, frame_timing: info.frame_timing === true });
    }
    const format: SoundFormat = info.shared_stream && info.audio_settings?.format === "pcm" ? "pcm" : "opus";
    const audioAvailable = info.audio === true;
    input.send({ type: "ping" });
    heartbeat = setInterval(() => {
      try {
        input.send({ type: "ping" });
      } catch (error) {
        close("error", String(error));
      }
    }, HEARTBEAT_MS);
    const requestKeyframe = () => {
      if (closed || !info.keyframe_requests) return;
      try {
        input.send({ type: "request_keyframe" });
      } catch (error) {
        close("error", String(error));
      }
    };

    const context = canvas.getContext("2d");
    if (!context) throw new Error("no 2D canvas context");
    const decoder = new H264Decoder((frame) => {
      try {
        if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {
          canvas.width = frame.displayWidth;
          canvas.height = frame.displayHeight;
        }
        context.drawImage(frame, 0, 0);
        frames += 1;
        options.onFrame?.(frame.displayWidth, frame.displayHeight);
        if (frames === 1) {
          notify();
          report("live");
        }
      } finally {
        frame.close();
      }
    }, requestKeyframe);
    keep.push(decoder);
    const video = desktop.subscribe("h264", { priority: 1, latencyMax: 100 });
    decoder.requestKeyframe();
    void (async () => {
      try {
        for (;;) {
          const group = await video.recvGroup();
          if (!group) {
            close("ended", "the host ended the session");
            return;
          }
          for (;;) {
            const frame = await group.readFrame();
            if (!frame) break;
            let plain: Uint8Array;
            try {
              plain = session.open("h264", BigInt(group.sequence), frame.payload);
            } catch {
              continue; // not ours: never decoded
            }
            await decoder.decode(videoPayload(plain), frame.timestamp.value * 1000);
          }
        }
      } catch (error) {
        if (!closed) close("error", String((error as Error)?.message ?? error));
      }
    })();
    conn.closed.then(
      () => {
        if (!closed) close("ended", "the relay closed the connection");
      },
      (error: unknown) => {
        if (!closed) close("error", String((error as Error)?.message ?? error));
      },
    );
    return {
      close: () => close("ended", "closed"),
      get frames() {
        return frames;
      },
      name: grant.name ?? "",
      get canControl() { return canControl(); },
      get inputEnabled() { return !!bindings; },
      setInputEnabled(enabled) {
        if (!enabled) return disable();
        if (!canControl()) throw new Error("This session does not have keyboard and mouse control");
        requireGesture();
        if (bindings) return;
        bindings = bindControls(canvas, info, event => {
          try { input.send(event); } catch (error) { close("error", String(error)); }
        }, disable);
        notify();
      },
      showKeyboard() {
        if (!canControl() || !bindings) throw new Error("Enable keyboard and mouse control first");
        requireGesture();
        bindings.showKeyboard();
      },
      get audioAvailable() { return !closed && audioAvailable; },
      get audioEnabled() { return !!sound; },
      get audioFrames() { return sound?.frames ?? 0; },
      async setAudioEnabled(enabled) {
        if (!enabled) {
          sound?.close();
          sound = undefined;
          return;
        }
        if (closed || !audioAvailable) throw new Error("The host is not sharing audio");
        requireGesture();
        if (sound) return;
        const player = sound = new DesktopAudio();
        const failed = (error: unknown) => {
          if (sound !== player) return;
          sound = undefined;
          player.close();
          try { options.onAudioError?.(error); } catch { /* Page callback. */ }
        };
        try {
          await player.start(format, desktop, (n, data) => session.open(format, BigInt(n), data), failed);
        } catch (error) {
          failed(error);
          throw error;
        }
      },
    };
  } catch (error) {
    close("error", String((error as Error)?.message ?? error));
    throw error;
  }
}
