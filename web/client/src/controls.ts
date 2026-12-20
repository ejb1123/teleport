// Browser input uses the same ordered, sealed input track as the native client.
// The ticket can only narrow access. The authenticated host authorizes each event.
import type { InputEvent } from "./input.js";
import { penEvent } from "./pen.js";

export interface Access {
  role?: string;
  permissions?: { keyboard_mouse?: boolean };
  control?: string;
}

export function ticketAllowsInput(ticket: string): boolean {
  try {
    const [prefix, payload, signature, extra] = ticket.split(".");
    if (prefix !== "tkt1" || !signature || extra !== undefined) return false;
    const claims = JSON.parse(atob(payload.replace(/-/g, "+").replace(/_/g, "/")));
    return claims.v === 1 && Array.isArray(claims.perms) && claims.perms.includes("keyboard_mouse");
  } catch {
    return false;
  }
}

export function allowed(access?: Access): boolean {
  return access?.role === "guest" && access.permissions?.keyboard_mouse === true &&
    (access.control === "nobody" || access.control === "you");
}

// Physical key positions match protocol::evdev. Leave browser-reserved and
// unsupported keys alone. Host key repeat follows its own keyboard settings.
const codes = new Map<string, number>();
function row(first: number, names: string) {
  names.split(" ").forEach((name, index) => codes.set(name, first + index));
}
row(1, "Escape Digit1 Digit2 Digit3 Digit4 Digit5 Digit6 Digit7 Digit8 Digit9 Digit0 Minus Equal Backspace Tab");
row(16, "KeyQ KeyW KeyE KeyR KeyT KeyY KeyU KeyI KeyO KeyP BracketLeft BracketRight Enter ControlLeft");
row(30, "KeyA KeyS KeyD KeyF KeyG KeyH KeyJ KeyK KeyL Semicolon Quote Backquote ShiftLeft Backslash");
row(44, "KeyZ KeyX KeyC KeyV KeyB KeyN KeyM Comma Period Slash ShiftRight NumpadMultiply AltLeft Space CapsLock");
row(59, "F1 F2 F3 F4 F5 F6 F7 F8 F9 F10 NumLock ScrollLock Numpad7 Numpad8 Numpad9 NumpadSubtract");
row(75, "Numpad4 Numpad5 Numpad6 NumpadAdd Numpad1 Numpad2 Numpad3 Numpad0 NumpadDecimal");
row(86, "IntlBackslash F11 F12");
row(96, "NumpadEnter ControlRight NumpadDivide PrintScreen AltRight");
row(102, "Home ArrowUp PageUp ArrowLeft ArrowRight End ArrowDown PageDown Insert Delete");
row(117, "NumpadEqual");
row(119, "Pause");
row(125, "MetaLeft MetaRight ContextMenu");

export function keyCode(code: string): number | undefined {
  return codes.get(code);
}

type Point = { x: number; y: number };
const clamp = (n: number, max: number) => Math.min(max, Math.max(0, n));
export function normalize(rect: DOMRectReadOnly, clientX: number, clientY: number): Point | undefined {
  if (!rect.width || !rect.height) return;
  return { x: clamp((clientX - rect.left) / rect.width, 1), y: clamp((clientY - rect.top) / rect.height, 1) };
}

// Browser wheel positive Y points down. Pixel, line and page units are
// normalized before the host's smooth/discrete conversion.
export class Wheel {
  #x = 0;
  #y = 0;
  #stop?: ReturnType<typeof setTimeout>;

  constructor(private readonly send: (event: InputEvent) => void, private readonly smooth: boolean) {}

  scroll(dx: number, dy: number, mode: number): void {
    if (!Number.isFinite(dx) || !Number.isFinite(dy)) return;
    const scale = mode === 1 ? 16 : mode === 2 ? 800 : 1;
    const x = clamp(dx * scale + 4000, 8000) - 4000;
    const y = clamp(-dy * scale + 4000, 8000) - 4000;
    if (this.smooth) {
      this.send({ type: "scroll_smooth", dx: x, dy: y, finish: false });
      clearTimeout(this.#stop);
      this.#stop = setTimeout(() => this.finish(), 100);
      return;
    }
    this.#x += x / 50;
    this.#y += y / 50;
    while (Math.abs(this.#x) >= 1 || Math.abs(this.#y) >= 1) {
      const stepX = Math.max(-20, Math.min(20, Math.trunc(this.#x)));
      const stepY = Math.max(-20, Math.min(20, Math.trunc(this.#y)));
      this.send({ type: "scroll", x: stepX, y: stepY });
      this.#x -= stepX;
      this.#y -= stepY;
    }
  }

  finish(): void {
    this.#x = this.#y = 0;
    if (this.#stop !== undefined) {
      clearTimeout(this.#stop);
      this.#stop = undefined;
      this.send({ type: "scroll_smooth", dx: 0, dy: 0, finish: true });
    }
  }
}

type Capabilities = { smooth_scroll?: boolean; extra_mouse_buttons?: boolean; pen?: boolean };
type Contact = { start: Point; point: Point; clientX: number; clientY: number; started: number };

// Attach only after explicit activation. Keys are scoped to the focused canvas.
// A single touch taps or drags. Two fingers scroll without a stray first click.
export function bindControls(canvas: HTMLCanvasElement, capabilities: Capabilities,
    send: (event: InputEvent) => void, disable: () => void): { close(): void; showKeyboard(): void } {
  const controller = new AbortController();
  const { signal } = controller;
  const wheel = new Wheel(send, capabilities.smooth_scroll === true);
  const keys = new Set<number>();
  const touches = new Map<number, Contact>();
  const tab = canvas.getAttribute("tabindex");
  const touchAction = canvas.style.touchAction;
  canvas.tabIndex = 0;
  canvas.style.touchAction = "none";
  canvas.focus({ preventScroll: true });
  let softKeyboard: HTMLTextAreaElement | undefined;
  let dragging = false;
  let scrolling = false;
  let buttons = 0;
  let pen = false;
  const motion = (point: Point) => send({ type: "motion", ...point });
  const button = (button: number, down: boolean) => send({ type: "button", button, down });
  const release = () => {
    const held = keys.size > 0 || dragging || buttons !== 0 || pen;
    keys.clear();
    touches.clear();
    buttons = 0;
    pen = dragging = scrolling = false;
    wheel.finish();
    if (held) send({ type: "release_all" });
  };
  const keyboard = (event: KeyboardEvent) => {
    if (!event.isTrusted || event.isComposing || document.activeElement !== canvas) return;
    if (event.code === "Escape" && event.shiftKey) {
      event.preventDefault();
      disable();
      return;
    }
    const code = keyCode(event.code);
    if (!code) return;
    event.preventDefault();
    const down = event.type === "keydown";
    if (down === keys.has(code) || event.repeat) return;
    wheel.finish();
    if (down) keys.add(code);
    else keys.delete(code);
    send({ type: "key", code, down });
  };
  const touch = (event: PointerEvent, point: Point) => {
    const { pointerId: id, clientX, clientY, timeStamp } = event;
    if (event.type === "pointerdown") {
      touches.set(id, { start: point, point, clientX, clientY, started: timeStamp });
      if (touches.size === 2) {
        if (dragging) button(1, false);
        dragging = false;
        scrolling = true;
        motion([...touches.values()][0].point);
      }
      return;
    }
    const contact = touches.get(id);
    if (!contact) return;
    if (event.type === "pointermove") {
      if (scrolling) {
        if (touches.size === 2) wheel.scroll((contact.clientX - clientX) / 2, (contact.clientY - clientY) / 2, 0);
      } else {
        if (!dragging && Math.hypot(clientX - contact.clientX, clientY - contact.clientY) < 6) return;
        if (!dragging) {
          motion(contact.start);
          button(1, true);
          dragging = true;
        }
        motion(point);
      }
      Object.assign(contact, { point, clientX, clientY });
      return;
    }
    touches.delete(id);
    if (scrolling) {
      if (!touches.size) {
        scrolling = false;
        wheel.finish();
      }
    } else {
      motion(point);
      const which = !dragging && timeStamp - contact.started >= 500 ? 3 : 1;
      if (!dragging) button(which, true);
      button(which, false);
      dragging = false;
    }
  };
  const pointer = (event: PointerEvent) => {
    if (!event.isTrusted) return;
    const down = event.type === "pointerdown";
    const lost = event.type === "lostpointercapture";
    const leave = event.type === "pointerleave";
    if (leave && canvas.hasPointerCapture(event.pointerId)) return;
    if (down) {
      canvas.focus({ preventScroll: true });
      canvas.setPointerCapture(event.pointerId);
    }
    if (document.activeElement !== canvas) return;
    const point = normalize(canvas.getBoundingClientRect(), event.clientX, event.clientY);
    if (!point) return release();
    if (event.pointerType === "pen" && capabilities.pen === true) {
      if (lost && !pen) return;
      const input = penEvent(event, point.x, point.y);
      if (input) {
        pen = !(leave || lost || event.type === "pointercancel" || event.type === "pointerup");
        send(input);
      }
      return;
    }
    if (lost || event.type === "pointercancel") {
      if (touches.has(event.pointerId) || buttons) release();
      return;
    }
    if (leave) return;
    event.preventDefault();
    if (event.pointerType === "touch") return touch(event, point);
    motion(point);
    const mapping = capabilities.extra_mouse_buttons ? [1, 3, 2, 8, 9] : [1, 3, 2];
    const next = event.buttons & ((1 << mapping.length) - 1);
    for (const [bit, code] of mapping.entries()) {
      if ((buttons ^ next) & (1 << bit)) button(code, !!(next & (1 << bit)));
    }
    buttons = next;
  };
  for (const type of ["pointerdown", "pointermove", "pointerup", "pointercancel", "lostpointercapture", "pointerleave"] as const) {
    canvas.addEventListener(type, pointer, { signal });
  }
  canvas.addEventListener("contextmenu", event => event.preventDefault(), { signal });
  canvas.addEventListener("wheel", event => {
    if (!event.isTrusted || document.activeElement !== canvas) return;
    const point = normalize(canvas.getBoundingClientRect(), event.clientX, event.clientY);
    if (!point) return;
    event.preventDefault();
    motion(point);
    wheel.scroll(event.deltaX, event.deltaY, event.deltaMode);
  }, { passive: false, signal });
  canvas.addEventListener("keydown", keyboard, { signal });
  canvas.addEventListener("keyup", keyboard, { signal });
  canvas.addEventListener("blur", release, { signal });
  window.addEventListener("blur", release, { signal });
  window.addEventListener("pagehide", disable, { signal });
  document.addEventListener("visibilitychange", () => { if (document.hidden) disable(); }, { signal });
  return { showKeyboard() {
    softKeyboard?.remove();
    softKeyboard = showSoftKeyboard(canvas, send);
  }, close() {
    softKeyboard?.remove();
    controller.abort();
    release();
    canvas.style.touchAction = touchAction;
    if (tab === null) canvas.removeAttribute("tabindex");
    else canvas.setAttribute("tabindex", tab);
  } };
}

// Android IMEs often report keyCode=229 and no physical code. Translate
// committed ASCII to key taps for a US host layout, without using clipboard.
export function asciiKey(char: string): [number, boolean] | undefined {
  const normal = "1234567890-=[];'`\\,./";
  const shifted = '!@#$%^&*()_+{}:"~|<>?';
  const positions = [2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 26, 27, 39, 40, 41, 43, 51, 52, 53];
  if (char === " ") return [57, false];
  if (char === "\n") return [28, false];
  if (/^[a-zA-Z]$/.test(char)) return [codes.get("Key" + char.toUpperCase())!, char === char.toUpperCase()];
  const i = normal.indexOf(char);
  if (i !== -1) return [positions[i], false];
  const j = shifted.indexOf(char);
  if (j !== -1) return [positions[j], true];
}

function showSoftKeyboard(canvas: HTMLCanvasElement, send: (event: InputEvent) => void): HTMLTextAreaElement {
  const field = document.createElement("textarea");
  field.setAttribute("aria-label", "Type on remote desktop");
  field.placeholder = "Type on remote desktop (US keyboard)";
  field.autocomplete = "off";
  field.autocapitalize = "off";
  field.spellcheck = false;
  field.rows = 1;
  field.style.cssText = "position:fixed;left:5%;bottom:1em;width:90%;font-size:16px;z-index:2147483647";
  const key = (code: number, down: boolean) => send({ type: "key", code, down });
  const tap = (code: number, shift = false) => {
    if (shift) key(42, true);
    key(code, true);
    key(code, false);
    if (shift) key(42, false);
  };
  const commit = () => {
    const text = field.value.slice(0, 64);
    field.value = "";
    for (const char of text) {
      const stroke = asciiKey(char);
      if (stroke) tap(...stroke);
    }
  };
  field.addEventListener("beforeinput", event => {
    if (!event.isTrusted || event.isComposing) return;
    if (event.inputType === "deleteContentBackward" || event.inputType === "deleteContentForward") {
      event.preventDefault();
      tap(event.inputType === "deleteContentBackward" ? 14 : 111);
    } else if (!["insertText", "insertLineBreak", "insertCompositionText"].includes(event.inputType)) {
      event.preventDefault();
    }
  });
  field.addEventListener("input", event => {
    if (event.isTrusted && !(event as globalThis.InputEvent).isComposing) commit();
  });
  field.addEventListener("compositionend", event => { if (event.isTrusted) commit(); });
  field.addEventListener("paste", event => event.preventDefault());
  field.addEventListener("drop", event => event.preventDefault());
  field.addEventListener("keydown", event => {
    if (event.key === "Escape") canvas.focus({ preventScroll: true });
  });
  field.addEventListener("blur", () => field.remove(), { once: true });
  document.body.append(field);
  field.focus();
  return field;
}
