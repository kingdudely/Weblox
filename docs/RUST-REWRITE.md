# Pure-Rust rewrite

Status: scaffold + first port landed on `host-rs-experimental`.  Branch only;
`main` stays on the C host.  The old `host-rs/` crate (C modules through
`cc`) is **reference only** and is not the future.

## Goal

Replace the C host with a pure-Rust host, built and cross-compiled from one
`ubuntu-24.04` runner.  Pure Rust is the recommendation, not a hard gate: C is
allowed where it is clearly the better tool for one job, and any such use is
recorded here.  "No keeping" still means a module is ported by moving its
behaviour into `rust/`, not by wrapping the C file.  The wasm2c engine archive
is the one C component the process links today, temporary until
[wasm2rs](https://github.com/hirosassa/wasm2rs) can replace it.

## Workspace

```
rust/
  Cargo.toml                  workspace
  rust-toolchain.toml         stable + rustfmt + clippy
  crates/
    weblox/                   binary: CLI, logging, startup, generated imports
    weblox-host/              guest memory, import layer, host modules
    weblox-engine/            wasm2c ABI (bindgen), runtime globals, instantiate
    weblox-gpu/               wgpu backend + emdawnwebgpu descriptor decoding
```

The binary is intentionally not yet wired to `weblox-gpu`: the GPU crate
exists so the cross-compile matrix builds the real `wgpu` dependency stack
instead of an empty placeholder.  The binary currently builds without it.

## Ported so far

| Old C | Rust | Notes |
| --- | --- | --- |
| `src/guest.h` | `rust/crates/weblox-host/src/guest.rs` | bounds-checked `Memory`, `ptr`, `bytes`, `str` |
| `src/mem.c` | `rust/crates/weblox-host/src/mem.rs` | base/size accessors |
| `WC.h` ABI | `rust/crates/weblox-engine` (bindgen) | `g_mem`, `g_env`, `g_wasi`, `weblox_instance`, `wasm2c_WebClient_instantiate` |
| `src/wasi.c` | `rust/crates/weblox-engine/src/wasi.rs` | all six preview1 imports: `clock_time_get`, `environ_sizes_get`, `environ_get`, `fd_pread`, `proc_exit`, `random_get` (see below) |
| `src/atomics.c` | `rust/crates/weblox-engine/src/atomics.rs` | `wasm_rt_atomic_wait32/64`, `notify` (non-blocking fallback) |
| `src/time_js.c` | `rust/crates/weblox/src/time_js.rs` | `gmtime`, `localtime`, `mktime`, `tzset`; epoch test |
| `src/guest.h` import helpers | generated `rust/crates/weblox/src/imports.rs` | 338 `w2c_env_*` stubs; a fired stub names itself |
| `src/webtransport.c` datagram framing | `rust/crates/weblox-host/src/webtransport.rs` | prefix framing round-trip test |

`weblox --self-test` now instantiates the real wasm2c archive from pure Rust:

```
UNIT_OK mem=4096
CPP_BEGIN
RT_INIT
MEM=4294967296
SMOKE_OK mem=4294967296
SELFTEST datagram_prefix=ok
```

That is the same 4 GiB shared-memory module the C host smoke test uses.  The
engine is linked whole-archive, so every `wasm_rt_*` entry point survives.

## WASI previews, and which library could implement them

WASI has three ratified milestone releases, plus an earlier snapshot that
tooling still names Preview 0:

| Release | Names in use | Shape | Status |
| --- | --- | --- | --- |
| pre-0.1 | Preview 0, `wasi_unstable` | flat core-module imports | never ratified; Wasmtime still ships a `p0` module |
| 0.1 | Preview 1, `wasip1`, `wasi_snapshot_preview1` | flat core-module imports, **45** WITX functions | legacy, frozen |
| 0.2 | Preview 2, `wasip2` | components, WIT worlds | stable since January 2024, superseded |
| 0.3 | Preview 3, `wasip3` | components, WIT + native async | current; 0.3.0 ratified 2026-06-11 |

WASI 0.1 (Preview 1, `wasi_snapshot_preview1`) is the original stable WASI
release: one flat import module of **45** POSIX/CloudABI-inspired functions,
defined in WITX, taking raw 32-bit pointers into the caller's linear memory and
returning a single `errno`.  0.2 rebased the standard onto the Component Model
and WIT (`wasi:cli/command` and `wasi:http/proxy` worlds, a `wasi:io` package of
pollables and streams).  0.3 removes `wasi:io` and makes `async func`,
`stream<T>` and `future<T>` canonical-ABI primitives; wasi.dev calls it the
current release and Wasmtime 46+ runs it by default, while the `p3` module of
`wasmtime-wasi` still documents its own support as "experimental, unstable and
incomplete".

The engine as shipped is a core module built against the 0.1 line.  0.2 and 0.3
are component ABIs; using them would mean rebasing the engine on components, or
fusing a component down to one core module whose `wasi:*` imports are flat (the
route `fusedwasi` supports), not adding imports to this build.

The 0.749 WebClient imports **six** of the 45: `clock_time_get`,
`environ_sizes_get`, `environ_get`, `fd_pread`, `proc_exit`, `random_get`.
All six are hand-written in `weblox-engine/src/wasi.rs`.  The engine's file and
network I/O uses the Emscripten `env` imports (`js_fetch_file`,
`emscripten_start_fetch`), not WASI file descriptors.

Rust implementations found in the survey:

| Crate | What it is | Usable behind wasm2c? |
| --- | --- | --- |
| [`wasi-common`](https://docs.rs/wasi-common) | Wasmtime's legacy Preview 1 host implementation, documented as usable by other runtimes with the `wasmtime` feature off. Implements `WasiSnapshotPreview1` for `WasiCtx`; calls take `&mut wiggle::GuestMemory`, which can be built as `Unshared(&mut [u8])` or `Shared(&[UnsafeCell<u8>])` from our `g_mem`. | **Yes**, with work |
| [`wasmtime-wasi`](https://docs.rs/wasmtime-wasi) (`p1`) | Wasmtime's current implementation. `p1::add_to_linker_sync` wants a `wasmtime::Linker`/`Store`; the implementation is tokio-based. | No |
| [`wasmi_wasi`](https://docs.rs/wasmi_wasi) | Preview 1 for the `wasmi` interpreter; re-exports `wasi-common` and adds it to a wasmi `Linker`. Its `WasmiGuestMemory` is the reference implementation of wiggle's `GuestMemory` over a plain `&mut [u8]`. | No |
| [`wasmer-wasi`](https://crates.io/crates/wasmer-wasi) | Preview 1 for Wasmer; adds to Wasmer's `ImportObject`. | No |
| [`wasip1`](https://docs.rs/wasip1) | Raw guest-side bindings (`extern` declarations for a module that *is* WASI). Upstream development has ceased. | n/a — wrong side |
| [`wiggle`](https://docs.rs/wiggle) | Generates typed host traits and guest-memory access from WITX. | Possible, but wasm2c already emitted typed signatures in `WC.h` |

What adopting `wasi-common` would cost, measured from its manifest: nine
non-optional direct dependencies (`wiggle`, `cap-std`, `cap-rand`,
`wasmtime-environ`, `tracing`, `log`, `bitflags`, `async-trait`, `thiserror`)
before its default `sync`/`trace_log` features add five more (`cap-fs-ext`,
`cap-time-ext`, `fs-set-times`, `system-interface`, `io-lifetimes`).  The crate
implements no `WasiDir` and only two pipe-backed `WasiFile` types, so a real
filesystem backend is another dependency (`wasi-cap-std-sync`) or hand-written.
Its hostcalls are `async fn`, so a synchronous caller needs an executor just to
call `clock_time_get`.

Two ABI details make the trait a poor fit even so.  Our memory is a 4 GiB
*shared* wasm memory that engine worker threads write, so
`GuestMemory::Unshared(&mut [u8])` would assert exclusive access the host does
not have; only the `Shared(&[UnsafeCell<u8>])` variant is defensible, and the
hostcall would still have to promise not to touch a region a worker is writing.
And `WasiCtx` models a POSIX process — fd table, preopens, scheduler,
`poll_oneoff` — none of which the six imports use (`fd_pread` returns zero
bytes here).

Decision: keep the six hand-written.  The only runtime-agnostic implementation
is `wasi-common`, and it replaces about 100 dependency-free lines with a
filesystem/scheduler model of a process this host is not.  Revisit if the engine
ever imports the path/fd/poll surface.

### Why not implement previews 0, 2 and 3

A host can only implement the import names its guest actually declares.  The
WebClient is a core module compiled by wasm2c; its import table names six
`wasi_snapshot_preview1` functions and nothing else (`docs/IMPORTS.md`).  Extra
host functions are unreachable, and the guest cannot switch preview at run time:
the ABI is fixed when the engine is built.

Previews 2 and 3 are component ABIs.  A core module can import their lowered,
flat form only if it was fused from a component (the route `fusedwasi`
supports), or it can be a component run by a component runtime with a
canonical-ABI implementation.  This host is neither; it links wasm2c output.
Preview 3 adds async canonical-ABI primitives that the wasm2c ABI has no
lowering for, and even `fusedwasi` does not support it.  "Implementing all
previews" would mean replacing the execution model, not adding imports.

Preview 0 (`wasi_unstable`) is the flat predecessor of 0.1 and is not in the
engine's import table either.  The useful robustness is the existing import
audit: a new engine pin that adds a name makes bindgen and
`tools/gen_rust_stubs.py` produce a stub, and a fired stub names itself in the
log.  Port the function when the engine asks for it; 39 unused functions are
not compatibility.

`tools/check_wasi_imports.py` enforces the same boundary in CI: it reads
`WC.h` from each pinned archive and fails unless the WASI set is exactly these
six functions and each one has a Rust definition in
`weblox-engine/src/wasi.rs`.

### `fusedwasi`

[`fusedwasi`](https://pypi.org/project/fusedwasi/) (PyPI 0.1.0b3, 2026-11-05,
MIT, classified alpha) is a header-only C host for WASI, with a Python twin,
aimed at this shape of host: the headers are included into the glue of a module
compiled by wasm2c.  It implements `wasi_snapshot_preview1` and `wasi_unstable`,
plus the 200 stable WASI 0.2 imports of the command world and `wasi:http`; 0.1
is implemented over 0.2, sharing one state and guest memory 0.  It has no
engine, no WIT parser, and no 0.3/async support.

It is not adopted: the six imports are about 100 dependency-free lines, and
`fusedwasi` is C and Python, not Rust.  Pure Rust is the preference here rather
than a requirement, so if the engine ever imports the wider preview1 surface
(paths, fds, poll), `fusedwasi`'s C headers are the fallback that was actually
written for wasm2c, and its 0.1 implementation is a reference for the semantics
of the other 39 functions.

Sources: [wasi.dev/releases](https://wasi.dev/releases) (0.1/0.2/0.3 status and
release dates), [wasi.dev/releases/wasi-p1](https://wasi.dev/releases/wasi-p1)
(45 functions, WITX, core modules), the
[Component Model FAQ](https://component-model.bytecodealliance.org/reference/faq.html)
(Preview 1/2/3 naming), the
[WASI v0.3.0 release](https://github.com/WebAssembly/WASI/releases/tag/v0.3.0)
(2026-06-11), the `wasmtime-wasi` docs (`p0`/`p1`/`p2`/`p3` modules), the
`wasi-common` crate docs (non-wasmtime use, `WasiFile`/`WasiDir`), the `wiggle`
docs (`GuestMemory` variants), the `wasmi_wasi` / `wasmtime-wasi` docs
(runtime-bound linkers), and the
[`fusedwasi` PyPI page](https://pypi.org/project/fusedwasi/).

## Current blocker

The next gate is `__wasm_call_ctors`.  `weblox --self-test --ctors` reaches the
constructors and then spins in `w2c_WebClient_f966`, a guest-state wait loop
(confirmed with gdb: `f966` calls `f987` calls back into `f966`, comparing a
guest dword to `2`).  `src/thread.c`, `src/fibers.c` and the mailbox are still
unported stubs, so the lock/worker the loop waits for never arrives.  Porting
those modules is the next phase; calling the constructors before that is not a
useful gate.

The port order is fixed by dependencies, measured in C lines: `atomics.c`
(464) -> `deferred.c` (546) -> `mailbox.c` (159) -> `fibers.c` (752) ->
`thread.c` (300).  `fibers.c` cannot move first: it owns the runtime trap
buffer/unwind capture that `atomics.c` parks and resumes, and `thread.c` needs
the fibre registry to run a worker's start routine.  `fibers.c` also needs two
things the current bindgen surface does not expose: `wasm_rt_jmp_buf` by value
(for capture/restore) and a Rust stack-switch backend to replace minicoro.
That is a multi-change project, not a single port.  The remaining modules
(`imports`, `vfs`/`fs`/`opfs`, `http`, `fetch`, `websocket`, `webtransport`,
`window`, `gl`, `webgpu`, `web_audio`, `text_input`, `embind`, `prepare`) are
about 15k C lines.

A generated stub only logs `unimplemented import` and returns zero.  If the
engine gets past the constructors with a stub that matters, the stub's name is
in the log; that is the next module to port.

## Migration phases

1. **Scaffold + cross-compile** (landed).  One Linux runner builds Linux x64,
   Linux arm64, Windows MSVC and both macOS arches.  See
   [`CROSS-COMPILE.md`](CROSS-COMPILE.md).
2. **ABI layer** (landed).  Generated the Rust `w2c_env_*` definitions from
   the pinned `WC.h` and linked the wasm2c archive.  `--self-test` runs the
   real module; constructors need the thread/fiber port (see above).
3. **GPU.** Port the emdawnwebgpu descriptor decoding and the `webgpu.c`
   facade to `wgpu`.  `wasmerio/webgpu`'s generated lowering is the reference.
4. **Networking.** `quinn` + `rustls` for WebTransport, `tungstenite` for
   WebSocket, `reqwest`/`rustls` for fetch and assets.
5. **Window/audio.** `winit` + `raw-window-handle`, `cpal`, `gilrs`.
6. **Engine.** Switch the wasm2c archive for wasm2rs-generated Rust once the
   upstream PR lands and the CI benchmark shows parity.

## Crate choices

| Area | Crate | Replaces |
| --- | --- | --- |
| WebGPU | `wgpu` 30.0.2 + `naga` | Dawn, `webgpu.c` |
| Window/input | `winit`, `raw-window-handle` | SDL3 window, `window_sdl.c` |
| Gamepad | `gilrs` | SDL3 gamepad |
| Audio | `cpal` + `ringbuf` | SDL3 audio, `web_audio.c` |
| QUIC/WebTransport | `quinn` + `rustls` | ngtcp2 + nghttp3 + OpenSSL |
| WebSocket | `tungstenite` | `websocket.c` |
| HTTP/fetch | `reqwest` (rustls) | libcurl, `http.c`, `fetch.c` |
| Async runtime | `tokio` | parts of `fibers.c`, `thread.c` |
| JSON | `serde` + `serde_json` | yyjson |
| CLI | `clap` | `main.c` argument parsing |
| Logging | `tracing` + `tracing-subscriber` | `fprintf` |
| Errors | `thiserror` / `anyhow` | C return codes |
| Object table | `slotmap` | `webgpu.c` object table |
| Binary decode | `zerocopy` / `bytemuck` | manual `memcpy` |
| Compression | `zstd`, `brotli`, `flate2` | C zstd/brotli |

## Why the C host is not being extended

- The C host needs Dawn, libcurl + OpenSSL, ngtcp2 + nghttp3 and SDL3 per
  target.  Cross-compiling that set from Linux is the hard part; the Rust
  stack either replaces them (`wgpu`, `quinn`, `reqwest`, `rustls`) or is pure
  Rust (`wgpu`'s Vulkan/Metal/DX12 backends).
- The wasm ABI is C, so a Rust host still writes `extern "C"` definitions.
  That is the irreducible glue; it is generated from `WC.h`, not hand-written.

## Risks and unknowns

- **wgpu is not 100% of WebGPU.**  SPIR-V shader sources are refused
  (the engine ships WGSL, so this is fine), external textures and a few
  texture formats/limits are missing.  The engine's BC/ETC2/ASTC and
  timestamp-query needs must be measured on Vulkan before the swap is called
  done.
- **`wasmerio/webgpu` is experimental.**  It is the closest implementation of
  the descriptor decoding, but it is WASIX-specific and brand new.  Vendor the
  codegen, not the crate, unless its import layer is proven reusable.
- **wasm2rs is young.**  No published benchmark against wasm2c; default
  bounds checks cost up to ~48% on memory-heavy loops; `--unsafe-memory`
  removes them.  Benchmark on the engine before switching.
- **macOS SDK licensing.**  See [`CROSS-COMPILE.md`](CROSS-COMPILE.md).  The
  SDK is downloaded in CI, never committed.  Zig can link a plain Rust binary
  against its bundled `libSystem` stubs, but frameworks (`Metal`, `AppKit`,
  `CoreAudio`) still need an SDK.
