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
guest dword to `2`).  The JSPI fibre runtime is ported now (see
[the port](#the-port-landed-2026-12-07)), but `_pthread_create_js` is still a
generated stub that returns 0, and `thread.c`/`mailbox.c` are not ported, so
the worker the loop waits for is never created.  Measured 2026-12-07: the ctor
run prints `SMOKE_OK` and no `[fib]` line, then `timeout 45` kills it (exit
124).  Calling the constructors before the worker path exists is still not a
useful gate.

The earlier port order — `atomics.c` (464) -> `deferred.c` (546) ->
`mailbox.c` (159) -> `fibers.c` (752) -> `thread.c` (300) — changed: the fibre
runtime landed first because its Rust form does not call the other three
modules.  Its C form called `weblox_atomic_init()`, `weblox_deferred_init()`
and `weblox_mailbox_init()` from `init_thread`; the Rust port leaves a comment
there and those calls appear when the modules land.  What remains is
`atomics.c`'s parking path (it still has only the non-blocking contract:
mismatch or timeout, `notify` returns 0), then `deferred.c`, `mailbox.c` and
`thread.c` (which owns `_pthread_create_js`).

## Stack switching: which crate replaces minicoro

`fibers.c` is not a coroutine library, it is the wasm-specific half of one:
runtime capture/restore, guest shadow stacks, the continuation-key registry,
park/resume and the host-stack guards.  It delegates only the machine-stack
switch to C — `minicoro.h` 0.2.0, pinned by `MINICORO_SHA256`, four calls
(`mco_create`, `mco_resume`, `mco_yield`, `mco_destroy`).

That part has a pure-Rust replacement.  Surveyed 2026-12-07:

| Crate | Version | License | Machine targets | Verdict |
| --- | --- | --- | --- | --- |
| [`corosensei`](https://docs.rs/corosensei) | 0.3.4, 2026-05-24 | MIT OR Apache-2.0 | x86_64: Linux/BSD, macOS, Windows; aarch64: Linux/BSD, macOS; ARM/RISC-V/LoongArch64/PowerPC64: Linux/BSD | **chosen** |
| [`wasmtime-fiber`](https://docs.rs/wasmtime-fiber) | 34.0.2 (crates.io at survey time) | Apache-2.0 WITH LLVM-exception | x86_64 and aarch64 on Linux/macOS/Windows (Windows through OS fibers) | fallback |
| [`context`](https://crates.io/crates/context) | 3.0.0, over 3 years old | MIT OR Apache-2.0 | Boost.Context C++/asm; x86_64 Linux/Windows/macOS, aarch64 Linux only | rejected |
| [`may`](https://crates.io/crates/may) | 0.3.53, 2026-12-02 | MIT OR Apache-2.0 | own scheduler, timers, networking | rejected: wrong layer |
| [`minicoro-sys`](https://crates.io/crates/minicoro-sys), [`tinycoro`](https://crates.io/crates/tinycoro) | 0.8.1 (2023), 0.1.2 (2025) | Apache-2.0 | bindings to the same C header | rejected: keeps the C |

Why `corosensei`:

- Its dependencies are `cfg-if` and `scopeguard`, with `libc`/`windows-sys`
  pulled in by `default-stack`; `autocfg` is the only build dependency, and
  the crate is 5K SLoC.  `wasmtime-fiber` needs `anyhow`, `rustix`, `libc`,
  `windows-sys`, two wasmtime-internal crates pinned `=34.0.2`
  (`wasmtime-asm-macros`, `wasmtime-versioned-export-macros`) and a `cc`
  build script.
- It covers every target this host ships today, including macOS aarch64.
  Windows aarch64 is its one gap; no Windows arm64 engine archive is pinned,
  so that blocks nothing.  `wasmtime-fiber` is the fallback if a Windows arm64
  engine ever lands, because it uses Windows fibers there.
- `DefaultStack::new(size)` reserves virtual memory with a guard page and
  commits on demand, which is what the 128 MiB guest and 64 MiB root stacks
  already assume.  `Coroutine` is `!Send`, matching the per-thread TLS
  registry.

The call surface maps one-to-one:

| `fibers.c` | `corosensei` |
| --- | --- |
| `mco_desc` + `mco_create` | `Coroutine::with_stack(DefaultStack::new(bytes)?, f)` |
| `mco_resume(co)` | `Coroutine::resume(key)` |
| `mco_yield(co)` | `Yielder::suspend(code)` |
| `mco_status` | `Coroutine::done()` |
| `mco_destroy` | `force_reset()` then drop |
| `mco_running` | the per-thread `g_ft.current` |

Two rules for adopting it:

1. **Turn `unwind` off.** It is a *default* feature.  The host abandons a fibre
   whose wasm trapped: `wasm_rt_trap` longjmps to the saved buffer, so the
   fibre's native stack is still live when it is reaped.  `force_unwind` would
   unwind that stack through C frames; `force_reset` is documented as the
   longjmp equivalent and leaks the Rust objects on it, exactly as destroying a
   suspended minicoro coroutine leaks its stack.  Only a fibre that returned
   normally takes the `CoroutineResult::Return` path.  Use
   `default-features = false, features = ["default-stack"]`.
2. **The library swaps stacks and nothing else.**  `weblox_runtime_capture` /
   `restore` (the trap buffer by value, unwind target, exception tag/size/data,
   depth counters), the guest shadow-stack copy-out on suspend, the
   continuation-key registry, the park/resume queue and the
   `on_host_stack`/`on_root` guards stay hand-written.  Those are the ~700
   lines of `fibers.c` that are not `mco_*`.

### The port (landed 2026-12-07)

`rust/crates/weblox-engine/src/fibers.rs` (1,214 lines) replaces all of
`src/fibers.c`.  The continuation registry, trap capture/restore, guest
shadow-stack copy-out, park/resume and the five JSPI imports are Rust;
`corosensei` supplies the switch.  A `Coroutine<(), (), (), DefaultStack>` is
resumed with `co.resume(())`, a fibre yields with `Yielder::suspend(())` and
the host reads the chosen destination from the per-thread `next` slot, exactly
as the `mco_yield` loop did.  Reaping calls `force_reset()` and then drops the
coroutine: `unwind` is off, so a suspended fibre is abandoned, not unwound
through the C frames it is sitting on.

One piece could not move to Rust.  `g_wasm_rt_jmp_buf` is
`WASM_RT_THREAD_LOCAL`; bindgen can only emit an ordinary `extern static`, and
stable Rust rejects `#[thread_local]` (`E0658`, rust-lang/rust#29594).  A Rust
read of the symbol links to a `GOTPCREL` load of the TLS *offset*, not this
thread's address (disassembled: `mov 0x0(%rip),%rax`, relocation
`R_X86_64_GOTPCREL g_wasm_rt_jmp_buf-0x4`).  `rust/crates/weblox-engine/rt-shim.c`
(53 lines, compiled by `cc`) is the seam: it copies the buffer in and out as
opaque bytes and exports `weblox_rt_try(body, arg)`, the
`wasm_rt_impl_try()` expansion in a C frame that stays alive across the wasm
call.  A Rust helper cannot own the `setjmp`: it would return before the wasm
call, and the trap longjmp would land in a dead frame.  Rust stores the buffer
as `[u8; 512]` plus the runtime-reported size (208 on Linux x64), so no
`jmp_buf` layout crosses the language boundary.

Measured 2026-12-07, Linux x64, debug build:

- `cargo build -p weblox` compiles corosensei 0.3.4, `cc` 1.13.0 and the shim
  with no warnings.
- `./target/debug/weblox --self-test` still prints `SMOKE_OK mem=4294967296`
  and exits 0.
- A temporary probe (removed after the run) ran a root body that called
  `weblox_fiber_park()`: `[fib] init ... trap_buf=208`, park key
  `4026531841`, `resume_parked(handle, 7)` made `park()` return 7, the root
  finished and `root_free` reaped it.  That exercises creation, the
  corosensei switch, trap-buffer save/restore, park, resume and teardown.
- `--self-test --ctors` exits 0 with `CTORS_OK`, and `--self-test --turn`
  exits 0 with `TURN_OK`, after the scheduler bring-up below.  The fibre port
  alone did not unblock the constructors; three imports did.

The remaining modules
(`imports`, `vfs`/`fs`/`opfs`, `http`, `fetch`, `websocket`, `webtransport`,
`window`, `gl`, `webgpu`, `web_audio`, `text_input`, `embind`, `prepare`) are
about 15k C lines.

A generated stub only logs `unimplemented import` and returns zero.  If the
engine gets past the constructors with a stub that matters, the stub's name is
in the log; that is the next module to port.  The log is at WARN, so set
`RUST_LOG=warn`: the default filter hides every stub name.

### Scheduler bring-up (landed 2026-12-07)

`--self-test --ctors` now exits 0 (`CTORS_OK`); `--self-test --turn` exits 0
(`TURN_OK`).  The constructors were waiting on three imports, not on a worker:
`_emscripten_init_main_thread_js`, `_emscripten_thread_mailbox_await` and
`emscripten_resize_heap`.

- `thread.rs` sets the mailbox id, writes the pthread ready flag at TCB+112,
  fills the indirect-function-table holes, and runs `_emscripten_thread_init`
  / `_emscripten_tls_init` in a guarded call on the live instance.
- `mailbox.rs` is the 64-box registry with signal/await/postmessage routing;
  `target == main` posts to the deferred queue, `target == self` to the local
  turn, anything else signals that mailbox and wakes a blocking waiter.
- `deferred.rs` is the 4096-slot queue, root-fibre registry, funcref-hole fill
  and the 1 ms turn floor.  Turns stay off until `prepare` enables them, as in
  C, so `--ctors` does not run a loop iteration.
- `atomics.rs` blocks on a condition variable, services the deferred queue
  every 4 ms while waiting, and exports `wasm_rt_atomic_wait32/64/notify` plus
  `wake_addr` for the mailbox.  The JSPI parked-waiter path is not ported.

16 of 342 `w2c_env_*` imports are implemented; 326 stubs remain, including
`_pthread_create_js`, so the worker path is still C-shaped.  Two link facts
cost time and are now recorded: `retain_scheduler_imports()` keeps the
`#[no_mangle]` functions in the link, and `RUST_LOG=warn` is required to see
which stub fired.

## Migration phases

1. **Scaffold + cross-compile** (landed).  One Linux runner builds Linux x64,
   Linux arm64, Windows MSVC and both macOS arches.  See
   [`CROSS-COMPILE.md`](CROSS-COMPILE.md).
2. **ABI layer** (landed).  Generated the Rust `w2c_env_*` definitions from
   the pinned `WC.h` and linked the wasm2c archive.  `--self-test` runs the
   real module; constructors and one turn pass (see above).
3. **GPU.** Port the emdawnwebgpu descriptor decoding and the `webgpu.c`
   facade to `wgpu`.  `wasmerio/webgpu`'s generated lowering is the reference.
4. **Networking.** `quinn` + `rustls` for WebTransport, `tungstenite` for
   WebSocket, `reqwest`/`rustls` for fetch and assets.
5. **Window/audio.** `winit` + `raw-window-handle`, `cpal`, `gilrs`.
6. **Engine.** Switch the wasm2c archive for wasm2rs-generated Rust.  The
   direction is decided; the gate is G1–G4 in
   [`WASM2RS-SWITCH.md`](WASM2RS-SWITCH.md): G1 transpile is measured, G2
   compiles the 2.1 GB crate in `wasm2rs-spike.yml`, G3 runs constructors and
   one turn, G4 compares turn time.  Until G2 and G3 pass, **do not port new
   wasm2c imports**; only the scheduler logic in that document's carry-over
   table is worth changing.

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
| Fibers | `corosensei` 0.3.4, `default-features = false` | minicoro 0.2.0, the `mco_*` switch in `fibers.c` |
| Async runtime | `tokio` | async I/O behind `http.c` / `fetch.c` |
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
  removes them.  The pinned fork transpiles the module in 18.2 s to 2.1 GB of
  Rust (G1, measured); compiling that crate is unmeasured and is G2.  The
  generated profile is `codegen-units = 1` + thin LTO, so the spike overrides
  both.  On a 16 GiB runner `cargo check` exhausts memory 49 s in (13,911 MB
  to 138 MB available, then SIGTERM), so the spike adds 32 GB of swap.  The
  `Imports` trait declares 622 methods but needs 331; the other 291
  are provided helpers.  Of the 342 env imports, 17 (including all the thread,
  mailbox and heap imports) are native, so `thread.rs`, `mailbox.rs`,
  `host_info.rs` and the atomics hooks do not carry over.  Default bounds
  checks remain before a parity number exists.  See
  [`WASM2RS-SWITCH.md`](WASM2RS-SWITCH.md).
- **macOS SDK licensing.**  See [`CROSS-COMPILE.md`](CROSS-COMPILE.md).  The
  SDK is downloaded in CI, never committed.  Zig can link a plain Rust binary
  against its bundled `libSystem` stubs, but frameworks (`Metal`, `AppKit`,
  `CoreAudio`) still need an SDK.
