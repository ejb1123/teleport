// Desktop playback only. Stereo tracks carry one 10 ms packet per group.
// Neither opening a session nor starting playback accesses the local microphone.
import type * as Moq from "@moq/net";

export type SoundFormat = "opus" | "pcm";
const RATE = 48_000;
const SAMPLES = 480;
const MAX_LEAD = 0.08;

export function unpackPcm(data: Uint8Array, left: Float32Array, right: Float32Array): boolean {
  if (data.length !== SAMPLES * 4) return false;
  const view = new DataView(data.buffer, data.byteOffset, data.byteLength);
  for (let i = 0; i < SAMPLES; i++) {
    left[i] = view.getInt16(i * 4, true) / 32768;
    right[i] = view.getInt16(i * 4 + 2, true) / 32768;
  }
  return true;
}

export class DesktopAudio {
  #context: AudioContext;
  #decoder?: AudioDecoder;
  #stream?: Moq.Track.Subscriber;
  #next = 0;
  #closed = false;
  frames = 0;

  constructor() {
    this.#context = new AudioContext({ latencyHint: "interactive", sampleRate: RATE });
  }

  async start(format: SoundFormat, desktop: Moq.Broadcast.Consumer,
      open: (group: number, bytes: Uint8Array) => Uint8Array, failed: (error: unknown) => void): Promise<void> {
    await this.#context.resume();
    if (this.#closed) return;
    if (format === "opus") {
      if (typeof AudioDecoder === "undefined") throw new Error("WebCodecs Opus playback is unavailable");
      this.#decoder = new AudioDecoder({
        output: data => {
          try {
            if (this.#closed || data.numberOfChannels !== 2 || data.numberOfFrames !== SAMPLES) return;
            const buffer = this.#context.createBuffer(2, SAMPLES, RATE);
            for (let planeIndex = 0; planeIndex < 2; planeIndex++) {
              data.copyTo(buffer.getChannelData(planeIndex), { planeIndex, format: "f32-planar" });
            }
            this.#play(buffer);
          } catch (error) {
            failed(error);
          } finally {
            data.close();
          }
        },
        error: failed,
      });
      this.#decoder.configure({ codec: "opus", sampleRate: RATE, numberOfChannels: 2 });
    }
    this.#stream = desktop.subscribe(format, { priority: 2, latencyMax: 60 });
    void this.#receive(this.#stream, open).catch(error => { if (!this.#closed) failed(error); });
  }

  async #receive(stream: Moq.Track.Subscriber, open: (group: number, bytes: Uint8Array) => Uint8Array): Promise<void> {
    let last = -1;
    while (!this.#closed) {
      const frame = await stream.readFrameSequence();
      if (this.#closed) return;
      if (!frame) throw new Error("host audio ended");
      if (frame.group <= last) continue;
      let plain;
      try {
        plain = open(frame.group, frame.payload);
      } catch {
        continue; // Late, duplicate or unauthenticated packets never reach a decoder.
      }
      last = frame.group;
      if (this.#decoder) {
        if (this.#decoder.decodeQueueSize >= 6 || !plain.length || plain.length > 4096) continue;
        this.#decoder.decode(new EncodedAudioChunk({ type: "key", timestamp: frame.group * 10_000, data: plain }));
      } else {
        const buffer = this.#context.createBuffer(2, SAMPLES, RATE);
        if (unpackPcm(plain, buffer.getChannelData(0), buffer.getChannelData(1))) this.#play(buffer);
      }
    }
  }

  #play(buffer: AudioBuffer): void {
    const now = this.#context.currentTime;
    if (this.#context.state !== "running" || this.#next > now + MAX_LEAD) return;
    if (this.#next <= now) this.#next = now + 0.025;
    const source = this.#context.createBufferSource();
    source.buffer = buffer;
    source.connect(this.#context.destination);
    source.start(this.#next);
    this.#next += buffer.duration;
    this.frames++;
  }

  close(): void {
    if (this.#closed) return;
    this.#closed = true;
    this.#stream?.close();
    if (this.#decoder && this.#decoder.state !== "closed") this.#decoder.close();
    void this.#context.close().catch(() => {});
  }
}
