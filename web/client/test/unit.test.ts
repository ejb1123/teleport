import { afterEach, describe, expect, it, vi } from "vitest";
import { base64url, hexBytes } from "../src/b64";
import { codecString, H264Decoder, isKeyframe, nalUnits } from "../src/h264";
import { type GroupWriter, InputWriter } from "../src/input";

describe("h264", () => {
  // SPS (profile 0x42, constraints 0xc0, level 0x1e), PPS, IDR slice.
  const key = new Uint8Array([0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1e, 0xaa, 0, 0, 1, 0x68, 0xce, 0, 0, 1, 0x65, 0x88, 0x84]);
  const delta = new Uint8Array([0, 0, 0, 1, 0x41, 0x9a, 0x02]);

  it("splits Annex B with three- and four-byte start codes", () => {
    expect(nalUnits(key).map((unit) => unit[0] & 0x1f)).toEqual([7, 8, 5]);
    expect(nalUnits(new Uint8Array([1, 2, 3]))).toEqual([]);
  });
  it("tells keyframes from deltas", () => {
    expect(isKeyframe(key)).toBe(true);
    expect(isKeyframe(delta)).toBe(false);
  });
  it("derives the WebCodecs codec string from the SPS, only when there is one", () => {
    expect(codecString(key)).toBe("avc1.42c01e");
    expect(codecString(delta)).toBeUndefined();
  });

  describe("decoder recovery", () => {
    afterEach(() => {
      vi.unstubAllGlobals();
      vi.useRealTimers();
    });

    function setup() {
      const instances: FakeDecoder[] = [];
      class FakeDecoder {
        static async isConfigSupported() { return { supported: true }; }
        state = "unconfigured";
        decodeQueueSize = 0;
        decode = vi.fn((_chunk: EncodedVideoChunk) => { this.decodeQueueSize++; });
        reset = vi.fn(() => {
          this.state = "unconfigured";
          this.decodeQueueSize = 0;
        });
        constructor(readonly init: VideoDecoderInit) { instances.push(this); }
        configure() {
          if (this.state === "closed") throw new Error("cannot configure a closed decoder");
          this.state = "configured";
        }
        close() { this.state = "closed"; }
        fail() {
          this.close();
          this.init.error(new DOMException("decode failed", "EncodingError"));
        }
      }
      vi.stubGlobal("VideoDecoder", FakeDecoder);
      vi.stubGlobal("EncodedVideoChunk", class {
        readonly timestamp: number;
        constructor(init: EncodedVideoChunkInit) { this.timestamp = init.timestamp; }
      });
      const request = vi.fn();
      return { decoder: new H264Decoder(vi.fn(), request), instances, request };
    }

    it("replaces a failed decoder only when a fresh IDR and SPS arrive", async () => {
      const { decoder, instances, request } = setup();
      await decoder.decode(key, 1);
      instances[0].fail();
      expect(request).toHaveBeenCalledOnce();
      await decoder.decode(delta, 2);
      await decoder.decode(new Uint8Array([0, 0, 1, 0x65, 0x88]), 3);
      expect(instances).toHaveLength(1);
      expect(instances[0].decode).toHaveBeenCalledOnce();
      await decoder.decode(key, 4);
      await decoder.decode(delta, 5);
      expect(instances).toHaveLength(2);
      expect(instances[1].decode.mock.calls.map(([chunk]) => chunk.timestamp)).toEqual([4, 5]);
      decoder.close();
      expect(instances[1].state).toBe("closed");
    });

    it("does not reopen a session closed during the asynchronous support check", async () => {
      const { decoder, instances } = setup();
      const pending = decoder.decode(key, 1);
      decoder.close();
      await pending;
      expect(instances).toHaveLength(1);
      expect(instances[0].decode).not.toHaveBeenCalled();
    });

    it("discards a saturated queue and skips dependent frames until a fresh IDR", async () => {
      vi.useFakeTimers();
      const { decoder, instances, request } = setup();
      const codec = instances[0];
      await decoder.decode(key, 1);
      for (let i = 2; i <= 6; i++) await decoder.decode(delta, i);
      expect(codec.decodeQueueSize).toBe(6);
      for (let i = 7; i <= 100; i++) await decoder.decode(delta, i);
      expect(codec.reset).toHaveBeenCalledOnce();
      expect(codec.decodeQueueSize).toBe(0);
      expect(request).toHaveBeenCalledOnce();
      await decoder.decode(key, 101);
      await decoder.decode(delta, 102);
      expect(codec.decodeQueueSize).toBe(2);
      expect(codec.decode).toHaveBeenCalledTimes(8);
      vi.advanceTimersByTime(1000);
      expect(request).toHaveBeenCalledOnce();
    });

    it("uses an incoming IDR immediately when the queue is full", async () => {
      const { decoder, instances, request } = setup();
      await decoder.decode(key, 1);
      instances[0].decodeQueueSize = 6;
      await decoder.decode(key, 2);
      expect(instances[0].reset).toHaveBeenCalledOnce();
      expect(instances[0].decodeQueueSize).toBe(1);
      expect(request).not.toHaveBeenCalled();
    });

    it("coalesces requests across startup and errors and cancels retries on close", async () => {
      vi.useFakeTimers();
      const { decoder, instances, request } = setup();
      decoder.requestKeyframe();
      await decoder.decode(key, 1);
      instances[0].fail();
      for (let i = 2; i <= 40; i++) await decoder.decode(delta, i);
      vi.advanceTimersByTime(249);
      expect(request).toHaveBeenCalledOnce();
      vi.advanceTimersByTime(1);
      expect(request).toHaveBeenCalledTimes(2);
      await decoder.decode(delta, 41);
      decoder.close();
      vi.advanceTimersByTime(1000);
      expect(request).toHaveBeenCalledTimes(2);
    });
  });
});

describe("base64url and hex", () => {
  it("encodes without padding, URL-safe", () => {
    expect(base64url(new Uint8Array([0xfb, 0xff, 0xfe]))).toBe("-__-");
    expect(base64url(new Uint8Array([0x66]))).toBe("Zg");
  });
  it("decodes hex and refuses odd or non-hex input", () => {
    expect(Array.from(hexBytes("00ff10"))).toEqual([0, 255, 16]);
    expect(() => hexBytes("abc")).toThrow();
    expect(() => hexBytes("zz")).toThrow();
  });
});

describe("InputWriter", () => {
  function fake() {
    const groups: { sequence: number; frames: string[]; closed: boolean }[] = [];
    const sealed: number[] = [];
    const writer = new InputWriter(
      (): GroupWriter => {
        const group = { sequence: groups.length, frames: [] as string[], closed: false };
        groups.push(group);
        return {
          sequence: group.sequence,
          write: (payload) => group.frames.push(new TextDecoder().decode(payload)),
          close: () => {
            group.closed = true;
          },
        };
      },
      (group, plain) => {
        sealed.push(group);
        return plain;
      },
    );
    return { writer, groups, sealed };
  }

  it("sends select_codec alone in group 0, then numbers events on", () => {
    const { writer, groups } = fake();
    writer.sendAlone({ type: "select_codec", codec: "h264" });
    writer.send({ type: "ping" });
    expect(groups.length).toBe(2);
    expect(groups[0].closed).toBe(true);
    expect(JSON.parse(groups[0].frames[0])).toEqual({ sequence: 0, event: { type: "select_codec", codec: "h264" } });
    expect(JSON.parse(groups[1].frames[0]).sequence).toBe(1);
  });

  it("starts a new group every 256 events and seals each frame for its group", () => {
    const { writer, groups, sealed } = fake();
    for (let i = 0; i < 600; i++) writer.send({ type: "ping" });
    expect(groups.map((g) => g.frames.length)).toEqual([256, 256, 88]);
    expect(groups[0].closed && groups[1].closed && !groups[2].closed).toBe(true);
    expect(sealed.slice(254, 258)).toEqual([0, 0, 1, 1]);
    expect(writer.sequence).toBe(600);
  });
});
