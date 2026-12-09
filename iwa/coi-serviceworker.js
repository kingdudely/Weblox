/* coi-serviceworker fallback: https://github.com/gzuidhof/coi-serviceworker */
/* Service-worker realm */
if (typeof window === "undefined") {
  self.addEventListener("install", () => self.skipWaiting());
  self.addEventListener("activate", event => event.waitUntil(self.clients.claim()));
  self.addEventListener("fetch", event => {
    event.respondWith(fetch(event.request).then(response => {
      if (response.status === 0) return response;
      const headers = new Headers(response.headers);
      headers.set("Cross-Origin-Opener-Policy", "same-origin");
      headers.set("Cross-Origin-Embedder-Policy", "require-corp");
      headers.set("Cross-Origin-Resource-Policy", "cross-origin");
      return new Response(response.body, { status: response.status, statusText: response.statusText, headers });
    }).catch(error => Promise.reject(error)));
  });
} else {
  (async () => {
    if (window.crossOriginIsolated) return;
    if (!window.isSecureContext || !("serviceWorker" in navigator)) return;
    const registered = await navigator.serviceWorker.register("/coi-serviceworker.js");
    if (registered.active || navigator.serviceWorker.controller) {
      sessionStorage.setItem("coiReloadedBySelf", "true");
      window.location.reload();
    }
  })().catch(error => console.error("[coi] fallback failed", error));
}
