// auth.js — standard-browser Epoxy/Wisp HTTP and gamejoin implementation.
(() => {
  const GAMEJOIN = "https://gamejoin.roblox.com/v1/join-game";
  const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

  class RobloxAuth {
    async start() {
      if (!globalThis.__epoxyEnsure) throw new Error("Epoxy transport is unavailable");
      await globalThis.__epoxyEnsure();
      return true;
    }

    async request(url, init = {}) {
      const res = await globalThis.__epoxyFetch(url, init);
      const bytes = new Uint8Array(await res.arrayBuffer());
      let binary = "";
      for (let i = 0; i < bytes.length; i += 0x8000)
        binary += String.fromCharCode.apply(null, bytes.subarray(i, i + 0x8000));
      return {
        status: res.status,
        url: res.url || url,
        headers: Object.fromEntries(res.headers.entries()),
        body: btoa(binary)
      };
    }

    async whoami() {
      const res = await globalThis.__epoxyFetch("https://users.roblox.com/v1/users/authenticated", { credentials: "omit" });
      if (!res.ok) return null;
      const u = await res.json();
      return { id: u.id, name: u.name, displayName: u.displayName };
    }

    async redeemTicket(ticket) {
      if (!ticket) throw new Error("No gameinfo authentication ticket supplied");
      const form = "authenticationTicket=" + encodeURIComponent(ticket);
      let res = await globalThis.__epoxyFetch("https://auth.roblox.com/v1/authentication-ticket/redeem", {
        method: "POST",
        headers: { "Content-Type": "application/x-www-form-urlencoded", "RBXAuthenticationNegotiation": "1" },
        body: form,
        credentials: "omit"
      });
      if (!res.ok) {
        res = await globalThis.__epoxyFetch("https://auth.roblox.com/v1/authentication-ticket/redeem", {
          method: "POST",
          headers: { "Content-Type": "application/json", "RBXAuthenticationNegotiation": "1" },
          body: JSON.stringify({ authenticationTicket: ticket }),
          credentials: "omit"
        });
      }
      if (!res.ok) throw new Error("authentication-ticket redeem HTTP " + res.status);
      const who = await this.whoami();
      if (!who) throw new Error("Redeemed ticket, but the Epoxy session could not confirm the Roblox user");
      return who;
    }

    async join(placeId, jobId) {
      const place = Number(placeId);
      if (!Number.isInteger(place) || place <= 0) throw new Error("Invalid placeId");

      const post = jobId => globalThis.__epoxyFetch(GAMEJOIN, {
        method: "POST",
        headers: { "Content-Type": "application/json", "rbx-user-agent": "Roblox/WinInet" },
        body: JSON.stringify(Object.assign({
          placeId: place,
          isTeleport: false,
          gameJoinAttemptId: crypto.randomUUID(),
          browserTrackerId: "",
          playSessionId: crypto.randomUUID(),
          joinAttemptOrigin: "PlayButton"
        }, jobId ? { jobId } : {})),
        credentials: "omit"
      });

      let reply = await (await post(jobId)).json();
      for (let tries = 0; reply.status === 0 && tries < 25; tries++) {
        await sleep(400);
        reply = await (await post(jobId)).json();
      }
      if (reply.status !== 2) throw new Error("join status " + reply.status + " " + (reply.message || ""));

      let script = reply.joinScript;
      let carrier = reply;
      if (reply.joinScriptUrl && (!script || typeof script !== "object")) {
        const again = await (await post(reply.jobId || jobId)).json();
        if (again.joinScript && typeof again.joinScript === "object") {
          script = again.joinScript;
          carrier = again;
        }
      }
      if (!script || typeof script !== "object") throw new Error("Join script missing");
      const peer = (script.UdmuxEndpoints || [])[0] || (script.ServerConnections || [])[0] || null;
      return { reply: carrier, jobId: reply.jobId || jobId || null, script, peer };
    }
  }

  window.RobloxAuth = RobloxAuth;
})();
