// Sessions always need a network. Never intercept redemption or cache responses.
self.addEventListener("fetch", event => {
  const request = event.request;
  if (request.method !== "GET" || request.mode !== "navigate") return;
  const scope = self.registration.scope;
  if (request.url !== scope && request.url !== scope + "index.html") return;
  event.respondWith(fetch(request).catch(() => new Response(
    "Teleport needs a network connection. Reconnect and reload to join a desktop.",
    { status: 503, headers: { "Content-Type": "text/plain", "Cache-Control": "no-store" } },
  )));
});
