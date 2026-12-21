import type { InputEvent } from "./input.js";

function bounded(value: number, min: number, max: number): number {
  return Number.isFinite(value) ? Math.min(max, Math.max(min, value)) : 0;
}

/** Translate one browser pen sample into an ordered, complete tablet state.
 * The caller supplies the position in the video, excluding letterboxing. */
export function penEvent(event: PointerEvent, x: number, y: number): InputEvent | undefined {
  if (event.pointerType !== "pen") return;
  const proximity = event.type === "pointermove" || event.type === "pointerdown" || event.type === "pointerenter";
  // buttons is a state mask. The pen tip uses bit 0, the barrel button
  // bit 1 and an eraser in contact bit 5. Never copy stale buttons on cancel.
  const buttons = proximity ? event.buttons : 0;
  const contact = Boolean(buttons & (1 | 32));
  return {
    type: "pen",
    x: bounded(x, 0, 1),
    y: bounded(y, 0, 1),
    pressure: contact ? bounded(event.pressure, 0, 1) : 0,
    tilt_x: Math.round(bounded(event.tiltX, -90, 90)),
    tilt_y: Math.round(bounded(event.tiltY, -90, 90)),
    proximity,
    contact,
    barrel: Boolean(buttons & 2),
    eraser: Boolean(buttons & 32),
  };
}
