# Prior art: is there a native C-ABI wasm compiler?

> **Build scope.** Measurements below name their build. `1ef` is the current
> pin; `f807` is the retired bundle. A client update can change the import set,
> generated sizes and compile times, so re-check before reusing a number.

The question was whether something already exists that turns the Roblox
WebClient wasm into native code with a **direct C ABI**, no VMContext and no
embedded runtime, and supports the features this module uses (exception
handling, threads, SIMD, bulk memory; the memory is **memory32**, decoded from
section 2 on 2026-12-09 — an earlier version of this line said memory64, which
was wrong).

**Short answer: no standalone tool does.**  The production path that does exist
is **patched wasm2c plus a hand-written host**.  GLUE 5 — GTA V's WebAssembly
build running natively on iPhone, iPad, Mac, Android and PC — ships exactly
that architecture.  The "8 billion people" intuition was right that people
built it; they built it as a patched translator and a host, not as a general
drop-in compiler.

## What was checked

| Candidate | ABI / execution | Verdict |
| --- | --- | --- |
| **wasm2c** (WABT) | emits C; functions are direct C functions with an instance pointer | Closest. 1.0.42 handles EH, threads, SIMD and bulk memory, but aborts on `memory.atomic.wait32/wait64/notify` and its SIMD helpers reject shared memories. Three patches fix this. |
| **w2c2** | emits C, C89-ish | Threads and atomics, but no exception handling or tail calls. The module uses EH. |
| **Wastrel** | emits C, whole-program | Wasm 3.0 including GC, EH and tail calls, but **SIMD is the main missing piece**. The module uses SIMD. |
| **Wasmtime / Wasmer / WAMR / WasmEdge** | AOT or JIT inside a runtime | VMContext/runtime remains. WAMR's `wamrc` can emit a native object (`--format=object`), but it is WAMR AOT ABI, not C ABI, and its documented SIMD support is x86-64-only. Their usual AOT paths map code at run time, which is a problem on iOS; static modes are less established. |
| **Cranelift object (`wasm2obj`)** | native object, Wasmtime ABI | Compiles the module, but the host must supply Wasmtime's `VMContext`, 341 import pointers, builtins, guarded memory, traps, GC and export trampolines. No clean C API. |
| **WeldRuntime** | Rust + **Wasmtime 51** | `engine.precompile_module()` writes a `.cwasm`; it runs with `wasmtime::Instance`, `SharedMemory` and Wasmtime threads. VMContext remains. One commit, no README, no license, 0 stars. A host reference, not a compiler. |
| **inNative** | claimed C-compatible AOT | GitHub repository 404; website only. Unverified and not a maintained option. |
| **wasm2native** | wasm2c + WASI + libuv | WASI-only. The Roblox module imports WebGPU/GL/emscripten, not a WASI app. |
| **wasm2go / WACS / wasm2cil / wasm2cl** | Go / .NET / OpenCL | Wrong output language; not a C host. |
| **WAQ** | wasm → QBE | Basic scalar types only; no EH/threads/SIMD. |
| **GLUE 5** | patched wasm2c + clang + a hand-written host | **Production proof of the architecture.** GTA V's wasm uses 64-bit memory, threads and SIMD; 64 C files; iOS/Android/macOS/Windows/Linux. |

### wamrc, checked 2026-11-30

`wamrc` is WAMR's AOT compiler and the one candidate that can emit a static
native object: `--format=object` produces an object file (`--format=aot` is the
default). It is still not a C-ABI compiler — the object uses WAMR's AOT ABI and
needs the WAMR runtime, with imports registered as native functions — so it
would replace the host's engine boundary, not just the clang step.

Its own `--help` says 128-bit SIMD is **only supported for the x86-64 target**
and is disabled elsewhere. This module uses SIMD, so an ARM64 (macOS) AOT build
is not available from wamrc today; that fails the three-platform gate before
performance matters.

Codegen time on the 102,268,042-byte module is **not measured**. wamrc drives
LLVM over the wasm instead of clang over ~2.3 GB of generated C, so it should be
much faster than the 53-minute compile, but that is a hypothesis until a timed
run exists. AOT modules are also version-locked to the runtime
(`AOT_CURRENT_VERSION`); wamrc and the runtime must be pinned together.

Source: WAMR "Build And Run WASM Application" and `wamrc --help`, checked
2026-11-30.

## GLUE 5 is the important one

- Upstream: `https://github.com/mempage4k/glue5` — blocked by a Take-Two DMCA
  notice on 2026-11-18 (HTTP 451 when checked on 2026-11-29).
- Public fork read for this survey: `https://github.com/yoyo520956/glue5-se3`.
- Its `docs/design.md` says: "`game.wasm` uses 64-bit memory, threads and SIMD.
  wasm2c translates it to C, then the platform's compiler builds native code
  ahead of time. Firefox's RLBox sandboxes use the same approach."
- It considered Wasmtime, Wasmer and WAMR. Their AOT paths map executable code
  at run time, which conflicts with iOS; interpreters are too slow; and the
  runtimes bounds-check every 64-bit memory access. GLUE 5 trusts the game and
  disables those checks through wasm2c's `WASM_RT_NONCONFORMING_*` modes.
- It leaves the same host pieces to C/Rust that Weblox does: one C function per
  import, trap boundaries, Emscripten setjmp/longjmp wrappers, and one instance
  per thread.
- It pins WABT `b835f1ce49e5803c597a0548099456d6be1d3d11` (2026-10-05) and
  carries ten WABT patches: atomic wait/notify, SIMD on shared memories,
  trusted/nonconforming modes, fixed memory base, a trap hook, Windows longjmp,
  Windows float classification, caller-instance indirect calls, AArch64 float
  helpers, and bulk-memory range checks.
- Its `patches/README.md` offers each patch under the license of the project it
  changes, so the WABT patches are Apache-2.0, not GLUE 5's GPL-3.0.

This is why the local patch is not a one-off hack: a shipped GTA V port uses the
same translator, the same C-output shape, and a larger patch set. The local set
is smaller because Roblox does not need the trusted-mode, fixed-base, trap-hook
or caller-instance patches.

## What Weblox uses

WABT **1.0.42** plus three patches, applied to the same version as the vendored
runtime in `deps/wabt/`:

1. `0001-wasm2c-atomic-wait-notify.patch` — emit and declare the three atomic
   host calls. From GLUE 5 (Apache-2.0).
2. `0002-wasm2c-shared-simd.patch` — add the `*_shared` SIMD helpers and route
   SIMD loads/stores through `GetMemoryAPIString`. From GLUE 5 (Apache-2.0).
3. `0003-wasm2c-shared-default32.patch` — do not append `_default32` for shared
   memories; the template defines only `_shared`, and the fast path is typed for
   unshared `wasm_rt_memory_t`. Weblox's one-line fix; GLUE 5 does not need it
   because GTA V uses 64-bit memory.

The generated header declares `wasm_rt_atomic_wait32/wait64/notify`; the host
implements them normally in `src/atomics.c`. There is no macro redirect for the
new bundle. `tools/make_overlay.py` remains only for the old `f807` bundle's
no-op stubs and for `--trap-trace`.

## If the tradeoff changes

- If a runtime becomes acceptable, the **Wasmtime C API** is the cleanest
  supported route; it handles the latest wasm without local generator patches.
  The cost is a runtime, its ABI and its startup/link size.
- If a compiler is still wanted, the honest scope is a **fork of wasm2c** (or
  upstream patches), not a new compiler. GLUE 5's patch set is the best known
  starting point.
- Submitting the three patches upstream would remove the local patch
  maintenance. Until then, the WABT version and patch hashes are pinned in
  `tools/patches/README.md`.

## Measured locally

WABT 1.0.42 + all three patches, on `version-1ef59424f70d4932`:

- generation: 93 s, exit 0
- 32 `WC_*.c`, ~2.3 GB; `WC.h` 288,369 B; `WC-impl.h` 8,596,155 B
- 342 imports, 336 declared, **0 missing**
- `_shared_default32` calls: 0
- `WC_16.c` (52 MB): `clang -std=gnu11 -fsyntax-only` passes in 18 s, 0 errors

The old pinned O3 archives are still built from the `f807` bundle. Nothing in
this document claims the new bundle has been published or that the O3 archives
have been rebuilt.
