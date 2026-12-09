// app.js — standard browser boot with launch fallback modal.
(() => {
  const say = message => console.log("[app] " + message);
  let ended = false;

  function showEnd(title, detail) {
    if (ended) return;
    ended = true;
    const screen = document.createElement("div");
    screen.style.cssText = "position:fixed;inset:0;z-index:2147483647;display:flex;flex-direction:column;gap:18px;align-items:center;justify-content:center;background:#000;color:#fff;font:16px/1.4 system-ui,sans-serif;text-align:center;padding:24px";
    const heading = document.createElement("div"); heading.textContent = title || "Disconnected";
    heading.style.cssText = "font-size:22px;font-weight:600";
    const note = document.createElement("div"); note.textContent = detail || "Press Play or enter a launch ticket to start another game.";
    note.style.cssText = "color:#aaa;max-width:38ch";
    const button = document.createElement("button"); button.textContent = "Close window";
    button.onclick = () => window.close();
    screen.append(heading, note, button); document.body.appendChild(screen);
  }
  window.__onSessionEnd = showEnd;

  function rawParam(name) {
    const match = new RegExp("(?:^|[?&])" + name + "=([^&]*)").exec(location.search);
    if (!match) return "";
    try { return decodeURIComponent(match[1]); } catch (_) { return match[1]; }
  }

  function parseLaunchText(text) {
    if (!text) return {};
    if (/^roblox-player:/i.test(text) || /^roblox:/i.test(text)) {
      const place = text.match(/(?:[?&]|%26)placeId(?:=|%3D)(\d+)/i);
      const job = text.match(/(?:[?&]|%26)gameId(?:=|%3D|%26jobId(?:=|%3D))([0-9a-f-]{8,})/i);
      const ticketMatch = text.match(/\+gameinfo:([^+]*)(?:\+|$)/i);
      return { placeId: place && place[1], jobId: job && job[1], ticket: ticketMatch ? decodeURIComponent(ticketMatch[1]) : "" };
    }
    try {
      const url = new URL(text);
      return { placeId: url.searchParams.get("placeId") || url.searchParams.get("placeid"), jobId: url.searchParams.get("jobId") || url.searchParams.get("gameId"), ticket: url.searchParams.get("gameinfo") || url.searchParams.get("ticket") || "" };
    } catch (_) {
      return {};
    }
  }

  function launchTargetFromLocation() {
    const payload = rawParam("player") || rawParam("deeplink") || rawParam("launch");
    if (payload) return parseLaunchText(payload);
    return {
      placeId: rawParam("placeId") || rawParam("place") || "",
      jobId: rawParam("jobId") || rawParam("gameId") || "",
      ticket: rawParam("gameinfo") || rawParam("ticket") || "",
      wisp: rawParam("wisp") || ""
    };
  }

  function openLaunchForm(initial) {
    return new Promise(resolve => {
      const dialog = document.getElementById("launch-dialog");
      const form = document.getElementById("launch-form");
      form.elements.raw.value = initial.raw || "";
      form.elements.placeId.value = initial.placeId || "";
      form.elements.jobId.value = initial.jobId || "";
      form.elements.gameinfo.value = initial.ticket || "";
      form.elements.wisp.value = initial.wisp || localStorage.getItem("weblox.wisp") || "wss://wisp.mercurywork.shop/";
      form.onsubmit = event => {
        event.preventDefault();
        const submitter = event.submitter;
        if (submitter && submitter.value === "cancel") { dialog.close(); resolve(null); return; }
        const parsed = form.elements.raw.value ? parseLaunchText(form.elements.raw.value) : {};
        const result = {
          placeId: parsed.placeId || form.elements.placeId.value,
          jobId: parsed.jobId || form.elements.jobId.value,
          ticket: parsed.ticket || form.elements.gameinfo.value,
          wisp: form.elements.wisp.value.trim()
        };
        dialog.close(); resolve(result);
      };
      dialog.showModal();
    });
  }

  async function main() {
    let target = launchTargetFromLocation();
    target.wisp = target.wisp || rawParam("wisp") || localStorage.getItem("weblox.wisp") || "";

    if (!target.placeId || !target.ticket) {
      target = await openLaunchForm(target);
      if (!target) return;
    }
    if (!target.placeId) throw new Error("Place ID is required");

    if (target.wisp) {
      globalThis.__WISP_URL = target.wisp;
      localStorage.setItem("weblox.wisp", target.wisp);
    }

    try { history.replaceState(null, "", location.pathname); } catch (_) {}

    const auth = new RobloxAuth();
    globalThis.__rbxAuth = auth;
    await auth.start();

    let who = null;
    if (target.ticket) {
      who = await auth.redeemTicket(target.ticket);
      say("logged in as " + who.name);
    }

    say("joining " + target.placeId + (target.jobId ? " on " + target.jobId : ""));
    const join = await auth.join(target.placeId, target.jobId);
    globalThis.__join = join;
    if (globalThis.__rbxNetSetJoin) globalThis.__rbxNetSetJoin(join.reply);

    if (!join.peer) throw new Error("Join script has no Udmux endpoint");
    await globalThis.__rkRing.start({ host: join.peer.Address, port: join.peer.Port, script: join.script });
    say("Wisp transport -> " + join.peer.Address + ":" + join.peer.Port);

    history.replaceState(null, "", "/?placeId=" + encodeURIComponent(target.placeId));
    const script = document.createElement("script");
    script.src = "/engine/WasmPlayer.js";
    script.onerror = () => showEnd("Engine failed to load", "Check the engine mirror and browser console.");
    document.body.appendChild(script);

    let live = false;
    setInterval(() => {
      if (!globalThis.__rkRing) return;
      if (globalThis.__rkRing.running) live = true;
      else if (live) { live = false; showEnd("Disconnected"); }
    }, 1000);
  }

  main().catch(error => showEnd("Unable to start Weblox", error && error.message ? error.message : String(error)));
})();
