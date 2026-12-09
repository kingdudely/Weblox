// ring.js — Wisp-backed UDP transport for RakNet datagrams.
(() => {
  if (globalThis.__rkRing) return;

  const ABI = globalThis.__rkAbi;
  if (!ABI) throw new Error("ring ABI missing: /abi.js did not load");
  const at = off => ABI.base + off;
  const TX_HEAD = at(ABI.txHead), TX_TAIL = at(ABI.txTail);
  const RX_HEAD = at(ABI.rxHead), RX_TAIL = at(ABI.rxTail);
  const WAKE = at(ABI.wake);
  const SLOT = ABI.slot, NSLOT = ABI.slots;
  const TX0 = at(ABI.tx0), RX0 = at(ABI.rx0);
  const MAX_DATAGRAM = ABI.maxDatagram;

  let mem = null, i32 = null, u8 = null, u32 = null;
  let wispConnection = null, udpStream = null;
  let rupp = null, running = false;
  const stats = { tx: 0, rx: 0, dropRx: 0, txBytes: 0, rxBytes: 0, errors: 0, started: 0 };
  const log = (...args) => console.log("[rkring]", ...args);

  const RealMemory = WebAssembly.Memory;
  function Memory(desc) {
    const memory = new RealMemory(desc);
    if (desc && desc.shared) attach(memory);
    return memory;
  }
  Memory.prototype = RealMemory.prototype;
  Object.setPrototypeOf(Memory, RealMemory);
  WebAssembly.Memory = Memory;

  function attach(memory) {
    if (mem) return;
    mem = memory;
    i32 = new Int32Array(memory.buffer);
    u8 = new Uint8Array(memory.buffer);
    u32 = new Uint32Array(memory.buffer);
    log("shared memory captured, " + memory.buffer.byteLength + " B");
    pumpLoop();
  }

  async function getWispClient() {
    const mod = await import("https://esm.sh/@mercuryworkshop/wisp-js@0.4.0/client");
    return mod.client || mod;
  }

  async function connectWisp() {
    if (wispConnection && wispConnection.connected) return wispConnection;
    const wisp = await getWispClient();
    const url = globalThis.__WISP_URL || localStorage.getItem("weblox.wisp") || "wss://wisp.mercurywork.shop/";
    wispConnection = new wisp.ClientConnection(url);
    await new Promise((resolve, reject) => {
      wispConnection.onopen = resolve;
      wispConnection.onerror = () => reject(new Error("Wisp connection failed: " + url));
      wispConnection.onclose = () => { if (running) running = false; };
    });
    log("Wisp connected -> " + url);
    return wispConnection;
  }

  async function start({ host, port, script }) {
    if (running) return snapshot();
    if (!host || !port) throw new Error("ring.start needs host and port");
    rupp = new Rupp().setJoinScript(script);
    const connection = await connectWisp();
    udpStream = connection.create_stream(host, Number(port), "UDP");
    udpStream.onmessage = data => {
      const bytes = new Uint8Array(data);
      rupp.learn(bytes);
      enqueue(bytes);
    };
    udpStream.onclose = reason => {
      running = false;
      log("UDP stream closed: " + reason);
    };
    running = true;
    stats.started++;
    return snapshot();
  }

  async function openTCP(host, port) {
    const connection = await connectWisp();
    return connection.create_stream(host, Number(port), "TCP");
  }

  async function openUDP(host, port) {
    const connection = await connectWisp();
    return connection.create_stream(host, Number(port), "UDP");
  }

  function snapshot() {
    return { running, tx: stats.tx, rx: stats.rx, txBytes: stats.txBytes, rxBytes: stats.rxBytes };
  }

  let pumpDelay = 2, pumping = false;
  function pumpLoop() {
    if (!pumping) {
      pumping = true;
      (running ? pumpOut() : Promise.resolve(0)).catch(error => {
        stats.errors++; log("tx: " + error); return 0;
      }).then(sent => {
        pumping = false;
        pumpDelay = sent ? 2 : Math.min(10, pumpDelay + 1);
        setTimeout(pumpLoop, pumpDelay);
      });
      return;
    }
    setTimeout(pumpLoop, pumpDelay);
  }

  function pumpOut() {
    let tail = Atomics.load(i32, TX_TAIL >> 2);
    const head = Atomics.load(i32, TX_HEAD >> 2);
    let sent = 0;
    while (tail !== head) {
      const base = TX0 + (tail & (NSLOT - 1)) * SLOT;
      const len = u32[base >> 2];
      if (!len || len > MAX_DATAGRAM) break;
      const datagram = u8.slice(base + 4, base + 4 + len);
      rupp.stamp(datagram);
      udpStream.send(datagram);
      stats.tx++; stats.txBytes += len; sent++; tail++;
      Atomics.store(i32, TX_TAIL >> 2, tail);
    }
    return Promise.resolve(sent);
  }

  function enqueue(data) {
    if (!data.length) return;
    const len = Math.min(data.length, MAX_DATAGRAM);
    const head = Atomics.load(i32, RX_HEAD >> 2);
    const tail = Atomics.load(i32, RX_TAIL >> 2);
    if (head - tail >= NSLOT) { stats.dropRx++; return; }
    const base = RX0 + (head & (NSLOT - 1)) * SLOT;
    u8.set(data.subarray(0, len), base + 4);
    u32[base >> 2] = len;
    Atomics.store(i32, RX_HEAD >> 2, head + 1);
    Atomics.notify(i32, WAKE >> 2, 1);
    stats.rx++; stats.rxBytes += len;
  }

  globalThis.__rkRing = Object.assign(() => snapshot(), {
    start, openTCP, openUDP, stats,
    get rupp() { return rupp; },
    get running() { return running; },
    get wispConnection() { return wispConnection; }
  });
  log("Wisp ring seam installed");
})();
