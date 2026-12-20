import { describe, expect, it } from "vitest";
import { penEvent } from "../src/pen";

describe("pen input", () => {
  const sample = (changes: Partial<PointerEvent> = {}) =>
    ({ type: "pointermove", pointerType: "pen", buttons: 3, pressure: 0.7, tiltX: -20, tiltY: 45, ...changes }) as PointerEvent;

  it("sends normalized tip pressure, tilt and barrel state", () => {
    expect(penEvent(sample(), 0.1, 0.9)).toEqual({
      type: "pen", x: 0.1, y: 0.9, pressure: 0.7, tilt_x: -20, tilt_y: 45,
      proximity: true, contact: true, barrel: true, eraser: false,
    });
    expect(penEvent(sample({ buttons: 0 }), 0, 0)).toMatchObject({ proximity: true, pressure: 0, contact: false });
    expect(penEvent(sample({ buttons: 32 }), 0, 0)).toMatchObject({ eraser: true, contact: true, barrel: false });
  });

  it("releases even when cancellation carries the previous pointer state", () => {
    for (const type of ["pointerup", "pointerleave", "pointercancel", "lostpointercapture"]) {
      expect(penEvent(sample({ type, buttons: 35 }), 2, -1)).toMatchObject({
        x: 1, y: 0, proximity: false, pressure: 0, contact: false, barrel: false, eraser: false,
      });
    }
  });

  it("keeps invalid browser samples off the wire and ignores non-pens", () => {
    expect(penEvent(sample({ tiltX: Infinity, tiltY: -120, pressure: 3 }), 0, 1))
      .toMatchObject({ pressure: 1, tilt_x: 0, tilt_y: -90 });
    for (const pointerType of ["mouse", "touch"]) {
      expect(penEvent(sample({ pointerType }), 0, 0)).toBeUndefined();
    }
  });
});
