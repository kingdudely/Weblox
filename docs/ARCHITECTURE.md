# Architecture

Two blocks, one process.

```
┌──────────────────────────── host (this repo) ────────────────────────────┐
│  main.c            event loop, startup, shutdown                         │
│  window_sdl  gl   SDL3 window/input, GL ES dispatch                      │
│  http  fetch  fs  libcurl HTTP, asset fetch, VFS                         │
│  fibers atomics   minicoro fibers, SDL3 atomics/futexes                  │
│  thread mailbox   workers, cross-thread mailboxes, deferred queue        │
│  embind asm_const Emscripten ABI shims                                   │
│  stubs.c          GENERATED: fallback for imports not implemented in src/ │
└───────────────────────────────┬──────────────────────────────────────────┘
                                │  w2c_env_* / wasm_rt_*   (C ABI)
┌───────────────────────────────▼──────────────────────────────────────────┐
│  engine: wasm2c output for WebClient.wasm (prebuilt lib or local source)  │
└──────────────────────────────────────────────────────────────────────────┘
```

## The guest boundary

The wasm ABI speaks `u32` addresses into linear memory; the host never treats
them as pointers. `src/guest.h` is the only way in:

```c
guest_ptr(u32 address, size_t need)  // bounds-checked, NULL if out of range
guest_str(u32 address)               // NUL-terminated view or ""
guest_put_u32 / guest_put_u64
```

`src/host.h` exposes the four globals that make this work: `g_mem` (shared
memory), `g_env`, `g_wasi`, and `weblox_instance`. There are **no import
indices anywhere** in the host — imports are bound by name, from `WC.h`.

## The import surface

The pinned `1ef` `WC.h` declares **336** `w2c_env_*` names and resolves all
**342** wasm imports (**0 missing**). The retired `f807` header declared 273
unique `w2c_env_*` names, 63 short — the 61-import WebGPU surface plus two
web-client hooks. That omission was a generated-C provenance issue, not a
different client build; see `docs/ENGINE-SOURCE.md`. **Build scope:** those
counts are `1ef`'s, not a rule for the next client: a bump changes the header,
and `tools/wasm_imports.py` is how the next one is re-checked. The host
satisfies the declared imports in three tiers:

1. **Implemented for real** — all 336 `1ef` env names. The list is
   `tools/implemented.txt` plus groups appended by CMake when a feature is
   compiled in (OPFS, HTTP, fibers).
2. **Generated fallback** — `tools/gen_stubs.py` emits a trapping stub for any
   import not in that list. The pinned `1ef` header currently generates **0**;
   a future header that adds a name still gets a loud, named stub.
3. **Tail-call variants** — `wasm_tailcall_*` declarations are matched against
   the direct ones; a mismatch is a configure error.

Feature groups are additive, so a build without SDL3 or libcurl still links.
The imports resolve, but the disabled backend returns the failure value the
loader would have produced (for example `emscripten_websocket_new` returns
`-1`); it does not become a silent no-op.

## Fibers, threads, atomics

The engine is built with pthreads, so it expects a JSPI-style runtime the
browser normally provides. Here it is emulated:

- `fibers.c` — stackful coroutines via minicoro. Each fiber saves and restores
  WABT's trap, unwind and exception state, so a trap inside a fiber does not
  corrupt the caller. It also emulates JSPI's stack isolation: every fiber owns
  a fixed `[base, end)` window and its stack pointer; on suspend the live
  `[sp, base)` bytes are copied to host memory and on resume they are restored.
  Without this the host's HTTP pump, running engine code on the host stack
  between turns, overwrote a parked root's task boxes and the next
  `call_indirect` read a string as a funcref index. Worker roots are not
  stack-copied: the engine writes into a parked worker frame (12 bytes at
  offset 36), so restoring it made the Rust start routine hit `unreachable`
  (see `docs/RENDERING.md`).
- `atomics.c` / `futex.c` — wait/notify on SDL3 atomics. The old `f807`
  generated C ships no-op stubs; `tools/make_overlay.py` redirects them through
  a clang VFS overlay. The new `1ef` header declares the functions and
  `atomics.c` implements them directly, so the new bundle needs no redirect.
- `thread.c` — `pthread_create` for the engine's worker threads, each with its
  own instance, memory view and mailbox.
- `deferred.c` keeps at most one parked ROOT_TURN. The browser schedules the
  next message-channel turn only after the previous `main_loop_iteration`
  promise resolves; launching a second root while one is parked re-enters the
  RSL task queue and panics with `4472ae0-Event,10` (reproduced on Linux at
  23 s). Callback roots may still run while a turn is parked.
- `mailbox.c` / `deferred.c` — the postMessage pump and the deferred-callback
  queue that the engine's event loop drains. `emscripten_async_call` is
  **per-thread**: a worker's callbacks are filed in a thread-local ring and run
  on that worker (a browser's `setTimeout` runs in the calling realm), while
  main keeps its own ring. Workers service their ring and mailbox from their
  wait loop and harness loop.
- `webtransport.c` — the QUIC pump runs on main, but every host-to-engine
  transport callback belongs to the thread that called
  `rbx_wasm_rna_connect_js` (the WasmRna worker). Signals and received bytes are
  queued to that owner, which writes the guest receive ring and calls the
  embind bindings; the ring's head/tail are never touched from two threads.

`WASM_RT_MAX_CALL_STACK_DEPTH` defaults to 4096. The engine's own recursion is
deep; lowering this traps in ordinary gameplay.

## Memory

The module **imports** its memory. Decoded from section 2 of the pin on
2026-12-09: `env.memory`, flags `0x03` (shared, with a maximum), **memory32**,
minimum 4,096 pages (256 MiB), maximum 65,536 pages (4 GiB). The host's
instantiate reports `SMOKE_OK mem=4294967296`, i.e. the 4 GiB maximum is what
it reserves; the wasm's own minimum is 256 MiB. (This paragraph previously said
"a hard 2 GiB reservation", which matches neither the declaration nor the
print.) Consequences:

- one engine instance per process — a second `instantiate` fails to allocate
- `wasm_rt_allocate_memory_shared` must be called with the module's declared
  min/max pages; the host reads them from `WC.h` rather than guessing
- every host-visible address is an offset in that memory, never a pointer

## Transport and rendering (decided)

**Transport: WebTransport.** RakNet is compiled into the engine and reachable
with `FFlagUseRbxTransportClient3=False`, but that path costs strictly more
work: it needs the **same** native-`User-Agent` override **plus** a patched wasm
module. The module's scripts are signed, so every patch is a re-port on each
client update.

WebTransport is host-side work only:

1. preserve the server's `gameFqdn` from the join reply; derive one only when
   the reply has none (`src/http.c:patch_join`)
2. send the browser User-Agent plus `rbx-user-agent: Roblox/Web`, the identity
   the join server uses to allocate that fqdn
3. provide the `rbx_wasm_rna_*` WebTransport imports (`emscripten_websocket_*`
   now has its own libcurl client in `src/websocket.c`)

No C WebTransport library drops into ngtcp2/nghttp3: `libwtf` (MsQuic) and
`picoquic` replace the QUIC/H3 stack. The comparison and the decision are in
[`WEBTRANSPORT-STACK.md`](WEBTRANSPORT-STACK.md).

No module patching, so a new client version is a rebuild, not a re-port. That is why QUIC is a hard dependency here, not an optional backend: `ngtcp2` +
`nghttp3` are the only non-experimental HTTP/3 stack in curl, and curl is
already linked for assets. Google's QUICHE is C++ and little-endian only, and
curl's `quiche` backend is Cloudflare's Rust library, which curl marks
experimental; neither fits this C11 host.

**Rendering: GL ES and WebGPU, both in the pinned engine.** The wasm imports 59
GPU hooks and `WebClient.js` provides them. The `1ef` `WC.h` declares all of
them, and the shipped static archives are the `1ef` build (each archive's
`include/WC.h` hashes to `WC_H_SHA256`), so `webgpu.c` is reachable. The
retired `f807` bundle was the artifact that omitted the GPU surface; do not
describe it as a property of the current engine. See `docs/ENGINE-SOURCE.md`.

## Optional backends

These are detected at configure time. When absent, the imports still resolve
but return the backend's failure value, and `SMOKE_OK` still prints — that is a
development convenience so a missing library does not block unrelated work. It is **not** a supported configuration:
without SDL3 there is no window, without curl there are no assets, without
ngtcp2/nghttp3 there is no transport, and without Dawn there is no WebGPU path.

| Backend | Library | Provides |
| --- | --- | --- |
| window/input/GL | SDL3 | `window_sdl.c`, `gl.c` |
| HTTP/assets | libcurl + yyjson | `http.c`, `fetch.c`, `fs.c` |
| GPU | Dawn (`webgpu_dawn`) | `webgpu.c` |
| WebTransport | ngtcp2 + nghttp3 | `webtransport.c` |

`cmake/Dependencies.cmake` builds pinned curl and SDL3 from source tarballs when
system packages are missing, so a runner needs no distro packages.

## What the host does not do

- It does not patch the engine's game logic, and it does not rewrite generated
  C per platform. Every source-level fix is a shared patch step.
- It does not implement Luau. Script execution is an add-in built against the
  engine's own Luau API; the public host has no Lua dependency.
- It does not embed a browser. There is no JS engine anywhere in this process.
