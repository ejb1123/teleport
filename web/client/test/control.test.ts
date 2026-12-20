import { afterEach, describe, expect, it, vi } from "vitest";
import { allowed, asciiKey, keyCode, normalize, ticketAllowsInput, Wheel } from "../src/controls";
import { unpackPcm } from "../src/audio";

describe("explicit desktop control", () => {
  const ticket = (perms: string[]) => "tkt1." + btoa(JSON.stringify({ v: 1, perms })).replace(/=+$/, "") + ".signature";
  it("never upgrades view-only or unrelated permission tickets", () => {
    expect(ticketAllowsInput(ticket([]))).toBe(false);
    expect(ticketAllowsInput(ticket(["clipboard", "gamepad"]))).toBe(false);
    expect(ticketAllowsInput(ticket(["keyboard_mouse"]))).toBe(true);
    expect(ticketAllowsInput("tkt1.invalid.ticket")).toBe(false);
  });
  it("rejects missing permissions and another control holder", () => {
    const access = { role: "guest", permissions: { keyboard_mouse: true } };
    expect(allowed()).toBe(false);
    expect(allowed({ ...access, control: "you" })).toBe(true);
    expect(allowed({ ...access, control: "nobody" })).toBe(true);
    for (const control of ["host", "owner", "guest", "unknown"]) expect(allowed({ ...access, control })).toBe(false);
    expect(allowed({ ...access, control: "you", permissions: { keyboard_mouse: false } })).toBe(false);
  });
  it("maps physical and Android text keys to evdev", () => {
    expect(keyCode("KeyA")).toBe(30);
    expect(keyCode("ControlRight")).toBe(97);
    expect(keyCode("ArrowRight")).toBe(106);
    expect(keyCode("Unidentified")).toBeUndefined();
    expect(asciiKey("z")).toEqual([44, false]);
    expect(asciiKey("A")).toEqual([30, true]);
    expect(asciiKey("?")).toEqual([53, true]);
    expect(asciiKey("@")).toEqual([3, true]);
    expect(asciiKey("é")).toBeUndefined();
  });
  it("maps CSS pixels into the desktop and clamps captured drags", () => {
    const rect = { left: 100, top: 10, width: 400, height: 300 } as DOMRect;
    expect(normalize(rect, 200, 160)).toEqual({ x: 0.25, y: 0.5 });
    expect(normalize(rect, 20, 350)).toEqual({ x: 0, y: 1 });
  });
});

describe("browser scroll units", () => {
  afterEach(() => vi.useRealTimers());
  it("honors both axes and finishes a smooth gesture exactly once", () => {
    vi.useFakeTimers();
    const send = vi.fn();
    const wheel = new Wheel(send, true);
    wheel.scroll(3, 7, 0);
    expect(send).toHaveBeenCalledWith({ type: "scroll_smooth", dx: 3, dy: -7, finish: false });
    vi.advanceTimersByTime(100);
    wheel.finish();
    expect(send).toHaveBeenCalledTimes(2);
    expect(send).toHaveBeenLastCalledWith({ type: "scroll_smooth", dx: 0, dy: 0, finish: true });
  });
  it("preserves fractions and splits large wheel events into legal steps", () => {
    const send = vi.fn();
    const wheel = new Wheel(send, false);
    wheel.scroll(0, 25, 0);
    expect(send).not.toHaveBeenCalled();
    wheel.scroll(0, 25, 0);
    expect(send).toHaveBeenCalledWith({ type: "scroll", x: 0, y: -1 });
    wheel.scroll(4000, -4000, 0);
    expect(send).toHaveBeenCalledTimes(5);
    expect(send).toHaveBeenLastCalledWith({ type: "scroll", x: 20, y: 20 });
  });
});

it("deinterleaves stereo PCM and refuses a short packet", () => {
  const bytes = new Uint8Array(1920);
  bytes.set([0, 128, 255, 127, 0, 32, 0, 192]);
  const left = new Float32Array(480), right = new Float32Array(480);
  expect(unpackPcm(bytes, left, right)).toBe(true);
  expect([...left.slice(0, 2)]).toEqual([-1, 0.25]);
  expect([...right.slice(0, 2)]).toEqual([32767 / 32768, -0.5]);
  expect(unpackPcm(bytes.subarray(1), left, right)).toBe(false);
});
