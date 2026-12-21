import { openSession } from "./teleport-web.js";

const el = id => document.getElementById(id);
const pressed = (id, value) => el(id).setAttribute("aria-pressed", String(value));
const supported = isSecureContext && "WebTransport" in window && "VideoDecoder" in window;
if (!supported) el("status").textContent = "Open this page over HTTPS in Chrome with WebTransport and WebCodecs enabled.";
el("connect").disabled = !supported;
if ("serviceWorker" in navigator) navigator.serviceWorker.register("./sw.js").catch(() => {});

let promptInstall;
el("install").hidden = matchMedia("(display-mode: standalone)").matches;
window.addEventListener("beforeinstallprompt", event => {
  event.preventDefault();
  promptInstall = event;
});
window.addEventListener("appinstalled", () => { el("install").hidden = true; });
function help(install) {
  el("title").textContent = install ? "Install Teleport" : "Using Teleport";
  el("installHelp").hidden = !install;
  el("usage").hidden = install;
  el("helpBox").showModal();
}
el("install").onclick = async () => {
  const prompt = promptInstall;
  promptInstall = undefined;
  if (!prompt) return help(true);
  try { await prompt.prompt(); } catch { help(true); }
};
el("guide").onclick = () => help(false);
el("dismiss").onclick = () => el("helpBox").close();

let active;
function fit() {
  const canvas = el("screen");
  const stage = el("stage");
  const scale = Math.min(stage.clientWidth / canvas.width, stage.clientHeight / canvas.height);
  canvas.style.width = canvas.width * scale + "px";
  canvas.style.height = canvas.height * scale + "px";
}
new ResizeObserver(fit).observe(el("stage"));

function update() {
  const session = active?.session;
  el("host").textContent = session?.name || "Remote desktop";
  el("access").textContent = session?.inputEnabled ? "In control" : "View only";
  el("control").disabled = !session?.canControl;
  el("keyboard").disabled = !session?.inputEnabled;
  el("sound").disabled = !session?.frames || !session.audioAvailable || active.audioPending;
  pressed("control", !!session?.inputEnabled);
  pressed("sound", !!session?.audioEnabled);
  el("leave").querySelector("span").textContent = session?.frames ? "Leave" : "Cancel";
}
function leave(message) {
  if (!active) return;
  const previous = active;
  active = undefined;
  clearTimeout(previous.timer);
  previous.controller.abort();
  if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
  el("viewer").hidden = true;
  el("home").hidden = false;
  el("status").textContent = message;
  el("screen").replaceWith(el("screen").cloneNode(false));
  update();
  el("connect").focus({ preventScroll: true });
}
el("join").onsubmit = event => {
  event.preventDefault();
  if (!supported || active) return;
  const code = el("code").value.trim();
  el("code").value = "";
  if (!code) return el("code").focus();
  const current = { controller: new AbortController(), audioPending: false };
  active = current;
  current.timer = setTimeout(() => leave("Connection timed out. Check the host and request another code."), 45000);
  el("home").hidden = true;
  el("viewer").hidden = false;
  el("notice").textContent = "";
  el("waiting").hidden = false;
  el("leave").focus();
  update();
  const failed = "Couldn’t connect. Check the host and try a fresh code.";
  openSession(el("screen"), {
    redeemUrl: "./redeem", redeemCode: code, signal: current.controller.signal,
    onFrame(width, height) {
      if (current !== active || (current.width === width && current.height === height)) return;
      current.width = width;
      current.height = height;
      fit();
    },
    onState(state) {
      if (current !== active) return;
      if (state === "live") {
        clearTimeout(current.timer);
        el("waiting").hidden = true;
        update();
      }
      if (state === "ended") leave("The session ended.");
      if (state === "error") leave(failed);
    },
    onInputChange() { if (current === active) update(); },
    onAudioError() {
      if (current !== active) return;
      el("notice").textContent = "Audio stopped. Tap Audio to retry.";
      update();
    },
  }).then(session => {
    if (active !== current) return session.close();
    current.session = session;
    update();
  }).catch(() => { if (active === current) leave(failed); });
};
el("control").onclick = () => {
  const session = active?.session;
  if (session) session.setInputEnabled(!session.inputEnabled);
};
el("keyboard").onclick = () => active?.session?.showKeyboard();
el("sound").onclick = async () => {
  const current = active;
  if (!current?.session) return;
  current.audioPending = true;
  el("notice").textContent = "";
  update();
  try { await current.session.setAudioEnabled(!current.session.audioEnabled); }
  catch { if (current === active) el("notice").textContent = "Couldn’t play audio on this device."; }
  finally { current.audioPending = false; update(); }
};
el("full").hidden = !document.fullscreenEnabled;
el("full").onclick = async () => {
  try {
    if (document.fullscreenElement) await document.exitFullscreen();
    else await document.documentElement.requestFullscreen();
  } catch { el("notice").textContent = "Full screen is unavailable."; }
};
document.addEventListener("fullscreenchange", () => {
  pressed("full", !!document.fullscreenElement);
  el("full").querySelector("span").textContent = document.fullscreenElement ? "Exit full" : "Full screen";
});
el("leave").onclick = () => leave("Disconnected.");
window.addEventListener("pagehide", () => { el("code").value = ""; leave(""); });
