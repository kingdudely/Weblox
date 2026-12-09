// wisp-http.js — shared Epoxy/Wisp transport setup for browsers.
(() => {
  if (globalThis.__epoxyReady) return;

  const query = new URL(location.href).searchParams;
  const wispUrl = () => globalThis.__WISP_URL || query.get("wisp") || localStorage.getItem("weblox.wisp") || "wss://wisp.mercurywork.shop/";

  let epoxyClient = null;
  let epoxyPromise = null;

  async function ensureEpoxy() {
    if (epoxyClient) return epoxyClient;
    if (epoxyPromise) return epoxyPromise;
    epoxyPromise = (async () => {
      const mod = await import("https://esm.sh/@mercuryworkshop/epoxy-tls@2.1.20-1/epoxy-bundled");
      await mod.default();
      const options = new mod.EpoxyClientOptions();
      options.user_agent = navigator.userAgent;
      options.wisp_v2 = true;
      options.udp_extension_required = true;
      epoxyClient = new mod.EpoxyClient(wispUrl(), options);
      await epoxyClient.replace_stream_provider();
      globalThis.__epoxyClient = epoxyClient;
      return epoxyClient;
    })();
    return epoxyPromise;
  }

  async function epoxyFetch(input, init) {
    const client = await ensureEpoxy();
    return client.fetch(typeof input === "string" ? input : input.url, init);
  }

  globalThis.__epoxyReady = true;
  globalThis.__epoxyEnsure = ensureEpoxy;
  globalThis.__epoxyFetch = epoxyFetch;
  globalThis.__WISP_URL = wispUrl();
})();
