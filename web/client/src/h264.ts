// H.264 helpers for WebCodecs: Teleport sends each access unit as Annex B
// (start codes, parameter sets inline before every keyframe), which
// Chromium's VideoDecoder takes without a description.

/** NAL units of an Annex B access unit (without their start codes). */
export function nalUnits(data: Uint8Array): Uint8Array[] {
  const units: Uint8Array[] = [];
  let start = -1;
  let i = 0;
  while (i + 2 < data.length) {
    const three = data[i] === 0 && data[i + 1] === 0 && data[i + 2] === 1;
    const four =
      i + 3 < data.length && data[i] === 0 && data[i + 1] === 0 && data[i + 2] === 0 && data[i + 3] === 1;
    if (three || four) {
      if (start >= 0) units.push(data.subarray(start, i));
      i += four ? 4 : 3;
      start = i;
    } else {
      i += 1;
    }
  }
  if (start >= 0 && start < data.length) units.push(data.subarray(start));
  return units.filter((unit) => unit.length > 0);
}

/** NAL unit type (5 IDR, 7 SPS, 8 PPS). */
export function nalType(unit: Uint8Array): number {
  return unit[0] & 0x1f;
}

/** Whether the access unit holds an IDR slice. */
export function isKeyframe(data: Uint8Array): boolean {
  return nalUnits(data).some((unit) => nalType(unit) === 5);
}

/**
 * The WebCodecs codec string (`avc1.PPCCLL`) from the access unit's SPS,
 * or undefined when it carries none.
 */
export function codecString(data: Uint8Array): string | undefined {
  const sps = nalUnits(data).find((unit) => nalType(unit) === 7);
  if (!sps || sps.length < 4) return undefined;
  const hex = (byte: number) => byte.toString(16).padStart(2, "0");
  return `avc1.${hex(sps[1])}${hex(sps[2])}${hex(sps[3])}`;
}

// Six pending decodes are already 100 ms of video at 60 FPS. MoQ's latency
// bound no longer applies once the access units have reached WebCodecs.
const MAX_PENDING_DECODES = 6;
const KEYFRAME_INTERVAL_MS = 250;

/** Feed access units serially. A WebCodecs error permanently closes its
 * decoder, so only a new decoder and a fresh IDR can resume playback. */
export class H264Decoder {
  #decoder: VideoDecoder;
  #closed = false;
  readonly #init: VideoDecoderInit;
  readonly #request: () => void;
  #lastRequest = -Infinity;
  #retry?: ReturnType<typeof setTimeout>;

  constructor(output: VideoFrameOutputCallback, requestKeyframe: () => void) {
    this.#request = requestKeyframe;
    this.#init = {
      output,
      error: () => this.requestKeyframe(),
    };
    this.#decoder = new VideoDecoder(this.#init);
  }

  requestKeyframe(): void {
    if (this.#closed || this.#retry !== undefined) return;
    const now = performance.now();
    const wait = this.#lastRequest + KEYFRAME_INTERVAL_MS - now;
    if (wait > 0) {
      // Keep one trailing request even if the host's desktop goes idle.
      this.#retry = setTimeout(() => {
        this.#retry = undefined;
        this.requestKeyframe();
      }, Math.ceil(wait));
      return;
    }
    this.#lastRequest = now;
    this.#request();
  }

  #cancelRetry(): void {
    clearTimeout(this.#retry);
    this.#retry = undefined;
  }

  async decode(data: Uint8Array, timestamp: number): Promise<void> {
    if (this.#closed) return;
    const key = isKeyframe(data);
    if (this.#decoder.state === "configured" && this.#decoder.decodeQueueSize >= MAX_PENDING_DECODES) {
      // Flushing would finish the stale work. Reset discards it, including
      // its references. Only an IDR can restart the prediction chain.
      this.#decoder.reset();
    }
    if (this.#decoder.state !== "configured") {
      const codec = key && codecString(data);
      if (!codec) {
        this.requestKeyframe();
        return;
      }
      this.#cancelRetry();
      const config = { codec, optimizeForLatency: true };
      const support = await VideoDecoder.isConfigSupported(config).catch(() => ({ supported: false }));
      if (this.#closed) return;
      if (!support.supported) throw new Error(`this browser cannot decode the host's video (${codec})`);
      if (this.#decoder.state === "closed") this.#decoder = new VideoDecoder(this.#init);
      this.#decoder.configure(config);
    }
    this.#decoder.decode(new EncodedVideoChunk({ type: key ? "key" : "delta", timestamp, data }));
  }

  close(): void {
    this.#closed = true;
    this.#cancelRetry();
    if (this.#decoder.state !== "closed") this.#decoder.close();
  }
}
