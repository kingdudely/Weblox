# A pure-Rust engine: what already exists

Status 2026-12-08. This file answers one question: **is there an existing tool
that already does G2 for us** — that is, gets the pinned `WebClient.wasm` into a
native program without a C compiler — and what would a pure-Rust engine cost.
Every number here was measured in this repository unless it names another
source or is marked **unknown**, with the way to measure it named.

Two different asks get confused under "pure Rust", so they are separated below:

1. **wasm → Rust source** (wasm2rs and friends). The engine becomes readable
   Rust that `cargo` builds. This is the G2 path, and it is blocked.
2. **wasm → native code, built by a Rust toolchain** (Wasmtime AOT). The
   engine becomes a binary artifact produced by Cranelift and loaded by a Rust
   runtime. No C compiler, no C archive, no C shim — but not Rust *source*.

**Nothing found in either category gets wasm2rs past G2. The second category
works today for five of the six shipping targets — measured here, on this
machine — and fails on `aarch64-pc-windows-msvc` for the same
single-huge-function reason that blocks G2.**

Since 2026-12-08 the direct route also has a compile number, and it changes the
shape of the problem: **9 m 50 s at full O3, 10.0x faster than wasm2c + clang
at `-O3`** (§2, measured on a 4-vCPU runner). Since 2026-12-09 it also has an
artifact measurement, which is the less convenient half: the native mode emits
a 339 MB shared image that leaves 11 Wasmer runtime calls undefined and keeps
all 348 imports in a vmctx table. What is left is a host ABI shim, turn cost
and licence — see [Decision](#decision).

## 1. Nothing already transpiles this module to compilable Rust

Checked 2026-12-07 against the project sources and docs. "Handles this module"
means the 104,059,139 B `WebClient.wasm` with `atomics, simd, exceptions`, one
imported 4 GiB shared memory, 2 tags and 331 required host imports (`wasm2rs
--dump`).

| Tool | Emits | State for this module |
| --- | --- | --- |
| `hirosassa/wasm2rs` 0.7.0 | Rust source | transpiles in 18.2 s; **G2 fails** (16 GiB + 32 GB swap, 54 min, runner lost) |
| `kingdudely/wasm2rs` fork `f1ce5ff5` (the pin) | Rust source | same; adds the 12 integer SIMD min/max ops so G1 passes at all |
| `davnavr/wasm2rs` (2024, `rearchitect`) | Rust source | not tried here. Its author reported the same wall on a 122 MB module: type-check stall in `rustc_trait_selection`, then OOM (forum post, 2024-06-11) |
| `oxidezap/unwasm` | Rust source (decompiler) | not tried. Differential-tested against V8, but its own example output is 50,682 lines / 478 functions — three orders of magnitude below this module |
| `herkos-core` 0.2.0 | Rust source (`no_std`) | not tried. Its README says "not all Wasm features or corner cases are covered. Do not use in production", and it exists for MMU-free isolation, not for a 104 MB app |
| `wabt` wasm2c | C | what ships today |

### Why the existing splitter still cannot split `func348`

This is the part worth re-reading, because it is the thing that looks like it
should already work. From the upstream CLI reference (read 2026-12-07):

- `--split-dispatch=N` splits **"a flattened dispatch function with more than N
  arms"**. `func348` is never flattened — `can_flatten` rejects it on `try` — so
  the flag has nothing to act on. Measured: byte-identical 717,119-line output.
- The unreleased change makes `split_dispatch` default to 512 **under
  `--component` only**, for the same reason (a 40 K-line dispatch). It does not
  add a general function splitter.
- `funcs_per_file` / `max_bytes_per_file` are enforced **at function
  boundaries**, so they group functions and cannot divide one.
- `--entry-exports` prunes to functions reachable from named exports, but
  `func348` is reachable from `__wasm_call_ctors`, which the host must call.

So the upstream design assumption is that a function is the smallest unit, and
this module has one function that is 2.7% of all generated lines. Nothing in
the 0.7.0 line changes that.

One correction to an easy misreading: upstream **already fixed** the quadratic
`unused_parens` lint that made large modules slow (0.5.0: 124 MB component
587 s → 55 s of metadata work). Our 54-minute death happens *after* that fix, so
waiting for that bug is not a route.

### The import ABI is plain C, measured

Read from the pinned module's type (1) and import (2) sections on 2026-12-09,
by a reader that decodes those two sections and nothing else:

| Property | Value |
| --- | --- |
| imported functions | **348** — 342 `env`, 6 `wasi_snapshot_preview1` |
| results | 205 with none, 143 with exactly one, **zero with more than one** |
| `funcref` / `externref` in an import signature | **zero** |
| parameters per import | 0 to 14 |

The "331 required host imports" quoted elsewhere in this file is wasm2rs's
*required* subset (`wasm2rs --dump`); the section itself declares 348, and 342
is also the number of `w2c_env_*` definitions the generated `WC.h` carries.

That removes work from a native host rather than adding it:

- **No multi-value boundary.** Nothing crosses into C with more than one
  result, so no `sret`/struct-return lowering and no tuple types in the
generated `imports.rs`. Multi-value *inside* the module is the translator's
problem and never reaches the ABI: LLVM returns the aggregate, and only the C
boundary sees one value. If a later pin adds one, a `#[repr(C)]` struct return
already matches the platform C ABI — no new mechanism.
- **No indirect imports.** No import takes or returns a function reference, so
  the host never manufactures a table entry; every import is integers and
  floats.
- **No adapter layer in wasm2c.** Its names are the contract: `env.foo`
  becomes `w2c_env_foo`, defined in Rust as `extern "C"`, resolved by the
  linker; the six WASI ones are `w2c_wasi__snapshot__preview1_*`. `llvm-nm
  --undefined-only` on that object lists them, so the host surface is
  machine-checkable in CI. **That is a property of wasm2c, not of the module:**
  a third-party AOT compiler can bind imports its own way, and Wasmer does —
  measured below, it leaves none of these names undefined.

## 2. What does work: Wasmtime AOT, measured

`wasmtime` 51.0.0 (the Python wheel; the Rust API is the same engine) on
**this machine**: Linux x64, 8 vCPU, **7.6 GiB RAM** — less than the 16 GiB
runner that G2 killed.

```python
import wasmtime
data = open("WebClient.wasm","rb").read()
engine = wasmtime.Engine()          # default Config
module = wasmtime.Module(engine, data)
blob = module.serialize()
```

| Step | Result |
| --- | --- |
| Validate + compile, default `Config` | **valid, 130.4 s** |
| Serialise | 1.0 s → **405,249,680 B** |
| Peak RSS of the process (held the 104 MB input and the 405 MB output) | **4,327 MiB** |
| Legacy exception opt-in | not needed (no such attribute in the Python bindings; the module compiled without it) |

The rows above are all the **host** target. The wheel's Python bindings crash on
a non-host target (§4), so cross-compilation was measured with the Rust CLI:
`cargo install wasmtime-cli --version 51.0.0 --features all-arch`, 13 m 34 s to
build. Each row is one `wasmtime compile --target <triple>` of the same module
on the same Linux x64 host.

| Target | Result | Wall | Artifact |
| --- | --- | --- | --- |
| `x86_64-unknown-linux-gnu` (host) | ok | 130.4 s | 405,249,680 B |
| `aarch64-unknown-linux-gnu` | ok | 123.1 s | 381,353,448 B |
| `x86_64-apple-darwin` | ok | 124.1 s | 409,004,744 B |
| `aarch64-apple-darwin` | ok | 114.2 s | 382,041,576 B |
| `x86_64-pc-windows-msvc` | ok | 111.8 s | 441,943,152 B |
| `aarch64-pc-windows-msvc` | **panic** | 112.1 s | none |

The whole matrix therefore costs about **12 minutes of one Linux runner** and
no macOS runner at all, against 4 h 23 m 45 s for the macOS O3 engine archive
alone today.

Windows arm64 is the single failure, and it is the G2 problem again in a
different place:

```
thread 'main' panicked at wasmtime-internal-cranelift-51.0.0/src/obj.rs:331:17:
function too large
```

`obj.rs` is Cranelift's object-file writer; the message is Cranelift's own. The
exact limit it enforces is **unknown** — read that line in
`wasmtime-internal-cranelift-51.0.0/src/obj.rs` to find out — and the run takes
112 s, so it is not memory. Four other targets accept the same function, so the
limit is target-specific. The panic does not name the function; the module's
only function of that size is the 717k-line `func348`. More RAM does not fix it.

For comparison, on the same module: wasm2c compiles to **2,409,937,745 B** of C
(17 m 05 s at O0, 1 h 38 m 13 s at O3, 4 h 23 m 45 s on macOS), and wasm2rs
emits **2.1 GB / 26,632,023 lines** of Rust that never finish type-checking.

### Why it does not hit G2 at all

G2 is a *source* problem, not a *module* problem. rustc has to type-check one
717,119-line function as a single item, so peak memory is set by the whole
module's source. Cranelift compiles function by function and never materialises
26M lines of text, so peak memory is set by the largest function. That is the
entire difference, and it is why the same module fits in 4.3 GiB here.

### Which exception proposal

`wasm2rs --dump` reports `features: atomics, simd, exceptions` and `tags: 2`.
Wasmtime's documented default enables `EXCEPTIONS` and leaves
`LEGACY_EXCEPTIONS` **off** (`WasmFeatures`, wasmtime 51). The module compiled
under those defaults, so **the pinned module does not depend on the deprecated
legacy proposal** — which matters, because `Config::wasm_legacy_exceptions` is
`#[doc(hidden)]`, `#[deprecated]` and documented as "may be removed at any time
and without warning". A control module written with legacy `try`/`catch` was
rejected by the same default configuration; one written with `try_table` was
accepted.

### Why it is 130 s, and why there is no O3 to turn on

`wasmtime compile -O help` on 51.0.0 (run 2026-12-08) prints:

```
-O opt-level=0|1|2|s -- Optimization level of generated code (0-2, s; default: 2)
```

Cranelift's settings are `none`, `speed` and `speed_and_size`; `2` is `speed`,
the default. **The 130.4 s row above was already measured at the top of the
ladder — there is no `3` to ask for.** Cranelift is an optimizing compiler
built for compile speed: it compiles function by function and in parallel
across functions (`-C parallel-compilation`, default on), uses a bounded
egraph mid-end and a register allocator written for speed. Upstream's own
comparison measures its generated code ~2% behind V8's TurboFan and ~14%
behind LLVM (WAVM), at roughly an order of magnitude less compile time
(`cranelift/README.md`, read 2026-12-08). The 130 s is that trade, not a
disabled optimizer.

Winch is the same dial turned the other way — one pass over the bytecode,
machine code emitted per opcode, no optimization — and it cannot take this
module in 51.0.0. Measured 2026-12-08:

| Invocation | Result |
| --- | --- |
| `-C compiler=winch`, CLI defaults | parse error: `exception refs not supported without the exception handling feature` (offset 0x5b), 0.2 s |
| add `-W exceptions=y` | parse error: `threads must be enabled for shared memories` (offset 0x239e), 0.2 s |
| add `-W threads=y -W simd=y` | reaches `wasm[0]::function[348]` in **7.4 s**, then `Unsupported feature: support for GC types disabled at configuration time` |
| add `-W gc=y -W function-references=y` | config error: `the wasm_function_references feature is not supported on this compiler configuration` |

So the single-pass compiler stops on the same `function[348]` that blocks G2:
the function needs GC types, and this compiler configuration has no
function-references support. Winch is not a fast fallback for this module.

**What a wasm→LLVM front end could save.** The generated C is 2,409,937,745 B;
on the 4-vCPU Linux runner clang takes 17 m 05 s at `-O0` and 1 h 38 m 13 s at
`-O3`. The C frontend is a subset of the `-O0` build, so removing it entirely
could save at most 17 m 05 s of the `-O3` wall — **17.4%** — and a wasm→LLVM
translator is not free either. The remaining 1 h 21 m is everything LLVM does
at O3, which the LLVM route still runs. The measured O0/O3 split, not the
source size, is what bounds this idea; the arithmetic and what it leaves
unmeasured are in
[the next section](#skipping-the-c-frontend-is-a-17-idea-and-the-floor-is-1025-s).

**LLVM has no wasm frontend.** WebAssembly is one of LLVM's *targets*
(`llvm/lib/Target/WebAssembly`, `llc -march=wasm32`): LLVM emits wasm from IR
and cannot read a `.wasm`. Getting from wasm to LLVM IR needs a translator.
(An MLIR dialect that would import wasm into LLVM IR was still an RFC in 2025,
not upstream.) "wasm→LLVM front end" in this file always means that
translator, never LLVM itself.

A standalone `wasm2llvm` is not maintained: the repository under that name
found on 2026-12-08 (`wildfluss/wasm2llvm`) was created in 2019, has 10 commits
and 5 stars. The shipping version of the idea is **Wasmer's LLVM backend**
(`wasmer-compiler-llvm` 7.6.0), which translates wasm to LLVM IR and runs
LLVM's optimizer; Wasmer's own docs list LLVM as "slow compilation, excellent
runtime performance". Its compile time on this module is **measured: 589.8 s at Aggressive**
(9 m 50 s, 4 threads, 3,118 MiB), in
[the section below](#the-direct-routes-lever-is-parallel-function-compilation).
The CLI flag is `wasmer run --llvm` (`-l`), with `--compiler-threads` and
`--compiler-debug-dir`; there is no `wasmer compile` subcommand in the 7.x CLI
docs, so an earlier note here that said `wasmer compile --llvm` was wrong.

**Licence, checked 2026-12-08.** The wasmer repository root `LICENSE` is MIT,
but the crate's own README says **BUSL-1.1** and links
`lib/compiler-llvm/LICENSE`; crates.io reports 7.6.0 as `non-standard` and
versions up to 5.0.3 as `MIT`. So the shipping LLVM backend is
source-available, not OSI open source, and production use needs a licence
decision. (This file has now said MIT and BUSL-1.1 in turn; the crate README
and its linked licence file are the authority, and they say BUSL-1.1.)

**The split, checked in the `v7.6.0` tree on 2026-12-09.** BUSL covers the
compiler only. `wasmer-compiler-llvm/Cargo.toml` names `license-file = LICENSE`,
whose terms are **Change Date: four years from publication, Change License:
MPL 2.0**. `wasmer-vm` — which defines ten of the eleven runtime calls the
native artifact leaves undefined, in `lib/vm/src/libcalls.rs` and
`libcalls/eh/gcc.rs` — declares `MIT OR Apache-2.0 WITH LLVM-exception`; the
eleventh, `__gxx_personality_v0`, is libstdc++/libc++abi, not Wasmer's. So the
runtime half may be vendored today and the compiler is time-boxed rather than
permanently closed. Licence questions are **parked by decision, 2026-12-09**:
implement first, decide distribution later.

`wasm2asm` is not a
shortcut either: assembly text still needs an assembler, and that is what
Cranelift and Winch already are; current Binaryen builds `wasm2js`, not a
native-assembly backend.

**WAVM is the BSD-3 route, and its runtime switch does not do what its name
suggests.** Checked 2026-12-09 against `github.com/WAVM/WAVM` (BSD-3-Clause,
2,402 commits, 2.8k stars; last release `nightly/2026-04-05`, "Upgrade to LLVM
21 and overhaul build/test infrastructure"; `Doc/Building.md` says LLVM 20
minimum, with WAVM-LLVM — LLVM 21.x plus WAVM patches — recommended):

- `wavm compile` "compiles it to one of several formats: unoptimized or
  optimized LLVM IR, **a native object file**, or a WebAssembly file with
  object code embedded in a custom section (`wavm.precompiled_object`)".
  Emitting the object is a supported output, not a by-product.
- Bounds checks are done with virtual memory and signal handlers, so a memory
  access costs what an unchecked native access costs — the guard-page design
  described above, already implemented.
- **`-DWAVM_ENABLE_RUNTIME=OFF` is documented as "Disable runtime
  (parse/validate only)"**, and `CMakeLists.txt` forces it off on 32-bit. It is
  *not* a way to build an AOT compiler with the runtime stripped: it removes
  the compiler with it. Getting a runtime-free object means compiling with the
  runtime on and linking only the object, which is what the prior art does.
- That prior art is the shape this project wants: `xxuejie/wavm-aot-generator`
  and `mohanson/wasc` both take a `wavm compile` object and link it against a
  generated C runtime; wasc's own documentation says the runtime part "in most
  cases, it only needs to be used less than 50 lines of C code".
- **Not measured here:** whether the 2026-04 WAVM compiles this module, and how
  long it takes. The measurement that exists is Wasmer's (589.8 s, §above).

**A fork does not remove the trade.** Emitting a plain object file instead of a
`.cwasm` would have to supply what the runtime supplies — the 4 GiB shared
memory, the 331 import trampolines, traps and bounds checks — and would still
emit Cranelift code, not LLVM code. That is a large project to arrive at
wasm2c's shape with worse code generation. If "native code, no runtime" is the
goal, that tool already ships here: wasm2c + clang `-O3`, at 1 h 38 m. If "no C
compiler in the build" is the goal, Wasmtime AOT delivers it at 130 s. The
130 s is a CI cost paid once per client build; it is not runtime overhead, and
the runtime question is the unmeasured turn cost, not an interpreter.

### The direct route's lever is parallel function compilation

The 17.4% above bounds the *frontend*. It does not bound `wasm2llvm2native`
against `wasm2c2llvm2native`, because the two routes differ in something larger
than parsing: **which work is allowed to use the other cores.**

- `wasm2c` emits C, and clang compiles **one translation unit on one thread**.
  `WC_0.c` is 3,563,508 lines holding ~154k functions and 94,443 `wrap_*`
  thunks, and it alone takes **4,084 s** of the 5,893 s linux-x64 leg — **69% of
  the wall in a unit that no vCPU count can divide.** This is why the runner
  table shows the leg one-unit-bound, and why demoting that TU at O0 takes the
  leg to 43 m 59 s.
- `wasmer-compiler-llvm` maps `par_bridge()` over `function_body_inputs` and
  carries a `num_threads` setting, exposed as `--compiler-threads`. Its LLVM
  config has four levels — `None`, `Less`, `Default`, `Aggressive` — so
  `Aggressive` is the O3 equivalent. Functions compile independently, so four
  cores divide work the C route serialises.

Wasmer's own 1.0 announcement measured that lever on `clang.wasm`: the LLVM
backend went **1,140 s → 117 s (9x)** once "all our compilers compile functions
in parallel" (`blog.wasmer.io`, 2021-01-05). That is their module and machine,
not this one, but the mechanism is still in the source and it now has a number
here.

**Measured 2026-12-08** on `ubuntu-24.04` (4 vCPU / 16 GiB), run `48121335562`
in `github.com/kingdudely/workflow-tests`, compiling the pinned module with
`LLVMOptLevel::Aggressive` and nothing instantiated:

| | wall | threads | peak RSS |
| --- | --- | --- | --- |
| `wasmer-compiler-llvm` 7.6, Aggressive | **589.8 s (9 m 50 s)** | 4 (389% CPU) | 3,118 MiB |

User time 2,297.5 s in 589.8 s of wall is **3.9x** parallel speedup. Against
the same runner class: **10.0x faster than the 5,893 s all-O3 C build**, 4.5x
faster than the 2,639 s `WC_0.c`-at-O0 build, and 4.5x slower than Cranelift's
130.4 s. The prebuilt CLI (`wasmer run --llvm --compiler-threads 4`, run
`48114180959`) took 16 m 48 s and failed at instantiation on the first import —
after codegen, so it also proves the module compiles.

The GC-types risk did not materialise: the LLVM backend enables exceptions,
relaxed SIMD, wide arithmetic and tail calls, and the 1.2 M-line
`__wasm_call_ctors` compiles. Default output is a `.wasmu` loaded by
`libwasmer`; the native-artifact mode, measured 2026-12-09, replaces that with
a 339 MB shared object that still leaves 11 Wasmer runtime calls undefined —
[see below](#wasmer-emits-a-runtime-coupled-shared-image-not-a-linkable-object-2026-12-09-measured).
Either way this route keeps a runtime unlike wasm2c's static archive, and the
licence is BUSL-1.1.

### Skipping the C frontend is a 17% idea and the floor is 1,025 s

The tempting reading of the 1 h 38 m build is "the C frontend is the slow part,
so translate wasm straight to native". The measured rows say the frontend is
the small term. All four are linux-x64 on the 4-vCPU runner, same module:

| Step | Wall | Share of the `-O3` leg |
| --- | --- | --- |
| whole build at `-O3` (shipped) | 5,893 s (1 h 38 m 13 s) | 100% |
| whole build at `-O0` — frontend and codegen, no O3 pass | 1,025 s (17 m 05 s) | 17.4% |
| `WC_0.c` at `-O3`, the critical unit | 4,084 s | 69.3% of the leg's wall |
| `__wasm_call_ctors` removed from the optimiser | −923 s, 22.6% of `WC_0.c` | 15.7% |

Two consequences follow.

**A direct translator that keeps O3 lands near 1 h 21 m.** Subtract the whole
`-O0` build from the `-O3` build and **4,868 s** remain — everything LLVM does
at O3, which a wasm→LLVM translator still runs. That is the ceiling on
skipping the frontend, and Wasmer's LLVM backend is exactly this shape.

**The frontend is not what separates 1 h 38 m from 130 s.** The *unoptimised*
C build — the cheapest thing the wasm2c shape can do, with no O3 pass running
at all — is 1,025 s, **7.9x** Wasmtime's 130.4 s. The 5.7x between O3 and O0
is the optimiser, and only not running it reaches 130 s. That is Cranelift's
trade, so "skip the frontend" cannot deliver fast compile *and* O3 code: those
are the two ends of one dial.

The 17.4% bounds the *frontend*, not necessarily the total saving. wasm2c's
output carries 94,443 `wrap_*` C-ABI thunks and lowers the wasm stack into C
locals; a direct translator needs neither, so its LLVM IR could be smaller and
the O3 passes cheaper. Link-time inlining across the boundary is not exclusive
to it either: `w2c_env_*` is a direct call, so clang `-flto` can already inline
a host function into wasm2c's code today. What wasm2c cannot drop is the
94,443 `wrap_*` thunks and the C-locals stack lowering *inside* the engine;
that is an engine property, not a boundary property. That second-order effect is **unmeasured** and is the
only way a direct translator beats this arithmetic. Measure it with
`wasmer compile --llvm` on the pinned module, recording wall time and the
`engine_us_median` it produces.

**Beating wasm2c at runtime is a separate axis, and on this harness it is
small.** The engine phase is 70–72 us of a 55 ms turn — 0.1%. A whole
`WC_0.c` at `-O0`, a far larger code-quality drop than any backend's ~14%,
cost **4 us per turn** (71 → 75 us, +5.6%). A better code generator can
move single-digit microseconds here, under a 50,225 us vsync swap; the compile
axis moves hours. That asymmetry is why the engine decision is compile-side,
and why a faster-than-wasm2c backend would need a rendered scene to show a
win.

### How far behind LLVM is Cranelift, really?

Cranelift's speed is bought by having a much smaller optimizer. LWN's 2024
comparison counts **ten sets of related ISLE optimizations** in Cranelift
against **96 optimization passes** listed by LLVM (and 372 by GCC); the 2020
paper it cites measured Cranelift an order of magnitude faster to compile but
"approximately twice as slow on some benchmarks" (LWN, 2024-03-15). The gap is
workload-shaped, not a constant: the Cranelift README's own comparison puts it
~14% behind LLVM (WAVM) and ~2% behind V8's TurboFan, while Wasmtime issue
#11330 (2025-07-27) reports a loop case that goes from 0.0079 s under Cranelift
to 0.251 s after a source change that left the LLVM backend at 0.0185 s —
**31.6x versus 1.3x**. A branch-heavy dispatch loop is exactly the shape where
this can bite, and it is why "fork Cranelift until it is O3" means porting
optimizer passes, not flipping a level. The turn cost on this module remains
**unknown**; the 70-72 us number is wasm2c only.

The ABI is the smaller term. Wasmtime's own call-overhead benchmark (PR #3883)
measured **~25 ns host->wasm and ~3 ns wasm->host**; the 2023 trampoline rework
reports "as little as 10 nanoseconds". At 331 imports those add up only if the
engine makes thousands of calls per turn, which is **unknown**.

### "wasm2native" is wasm2c with different packaging

There is no compiler that removes the backend. `web-devkits/wasm2native`
(Apache-2.0 with the LLVM exception, created 2024-07-12, 27 commits) compiles
a module to a native object and links `libvmlib.a` or `libnosandbox.a`; its
no-sandbox mode is a variant of **WABT's wasm2c**, so the C and clang steps are
still there. `vshymanskyy/wasm2native` is wasm2c + WASI + libuv and is
WASI-only. Wasmer's `create-exe`/`create-obj` link a headless `libwasmer`, so
the output is standalone but still carries a runtime library. This repository's
own prior-art survey reaches the same answer for the supported path: patched
wasm2c, as GLUE 5 ships
([`ENGINE-PRIOR-ART.md`](ENGINE-PRIOR-ART.md)). Its Cranelift-object row is the
fork cost stated plainly: the host still supplies Wasmtime's `VMContext`, the
import pointers, builtins, guarded memory, traps, GC and export trampolines.

"Without any overhead" is not a state that exists: bounds checks, trap checks,
indirect-call checks and the linear memory are wasm semantics. wasm2c emits
them inline; a runtime emits them out of line. GLUE 5 removes them in its
trusted mode; Weblox keeps them.

### Wasmer emits a runtime-coupled shared image, not a linkable object (2026-12-09, measured)

The plan of record assumed one relocatable `.o` with the 348 imports as
undefined C symbols. Wasmer's LLVM backend does not produce that. Measured on
the pinned module, run `48302358201` in `workflow-tests`
(`.github/workflows/wasm2llvm-gate.yml`), `experimental_artifact(true)`,
`LLVMOptLevel::Aggressive`, 4 threads, nothing instantiated:

| | value |
| --- | --- |
| wall | **672.5 s (11 m 13 s)** |
| peak RSS | **6,346 MiB** |
| artifact | **339,004,872 B**, `ELF 64-bit LSB shared object` (`DYN`), static-pie, with debug info |
| defined dynamic symbols | 157,548 |
| undefined dynamic symbols | **11** |
| wasm import names among them | **none** |
| `DT_NEEDED` | none |

The 11: `wasmer_vm_raise_trap`, `wasmer_vm_memory32_copy`,
`wasmer_vm_memory32_init`, `wasmer_vm_imported_memory32_fill`,
`wasmer_vm_data_drop`, `wasmer_vm_alloc_exception`,
`wasmer_vm_exception_into_exnref`, `wasmer_vm_read_exnref`,
`wasmer_vm_throw`, `wasmer_eh_personality2`, `__gxx_personality_v0`.

The reason is in the backend, not the flags: every function takes a `vmctx`
pointer as its first argument, and an imported call is lowered as
`vmctx[offsets.vmctx_vmfunction_import(function_index)]` → load
`VMFunctionImport { body, vmctx }` → indirect call
(`lib/compiler-llvm/src/translator/intrinsics.rs:1943`). The import name never
becomes a symbol. Confirmed twice: a 10-line probe module importing `env.log`
has no `log` symbol in its image, and the real module leaves none of its 348
names undefined.

Consequences, stated plainly:

- **The link-time import check is gone.** A host cannot let the linker tell it
  which of the 348 imports it forgot; it must fill a `VMContext` table of
  `VMFunctionImport { body: extern "C" fn(env, ...), vmctx: env }` at Wasmer's
  offsets and get every slot right. A null slot is a crash, not a link error.
- **The host must implement 11 runtime calls, six of them exception-related**
  (`alloc_exception`, `read_exnref`, `exception_into_exnref`, `throw`, plus
  the two personality routines). The module carries two exception tags,
  so this is not an unused corner. wasm2c covers the same feature with
  `setjmp`/`longjmp` in `rt-shim.c` (53 lines); matching Wasmer's ABI means
  reproducing its `VMExceptionRef` objects and unwinding protocol.
- **The artifact is a shared image, not a `.o`.** `experimental_artifact`
  links with the Wild linker as `-shared -Bsymbolic -z now -z relro`
  (`lib/compiler/src/elf.rs`); `Module::serialize()` returns those ELF bytes.
  A single relocatable object would require `ld -r` over the per-function
  objects (the image exports 157,548 symbols; the per-function object count
  was not recorded), which was not measured.
- **The native path costs 14.0% more time and 2.03x more memory** than the
  589.8 s / 3,118 MiB compile-only run: PIC and the small code model are forced
  whenever the artifact is native (`LLVM::experimental_artifact` sets
  `is_pic = true`), and the linked image is held in memory before it is
  written.

The last point matters for the decision: 9 m 50 s is the number for
*compiling*, not for an artifact a host can link. The runtime-free shape still
does not exist for this module.

It is closer than the artifact suggests, though. The import indirection is one
function, `imported_func()` in `lib/compiler-llvm/src/translator/intrinsics.rs`
(from line 1909): a GEP into `vmctx`, two loads of `VMFunctionImport { body,
vmctx }`, then an indirect call. Replacing it with a declared `extern "C"`
symbol — plus the matching signature in `abi.rs` — makes the 348 imports
link-time symbols again, and the other 11 symbols already live in `wasmer-vm`
under a permissive licence. The plan, its gates and its open unknowns are in
[`WASM2LLVM.md`](WASM2LLVM.md).

## Decision

**wasm2c still ships, but it is no longer the fastest route to LLVM-quality
code for this module.** Only one route has a *runtime* number; on compile time
the direct route now wins by an order of magnitude:

| Route | Compile, linux-x64 | Runtime on this module | Blocking gate | Status |
| --- | --- | --- | --- | --- |
| wasm2c + clang `-O3` (ships) | 1 h 38 m 13 s all-O3; **43 m 59 s** with `WC_0.c` at O0 | **70–72 us** median per turn, measured | none — a pinned archive for all six targets, O3 for three | **ship** |
| wasm2rs → rustc | never reached codegen | unmeasured, and not faster by construction: same wasm semantics at the same opt level | G2: one 717k-line function and no splitter (`WASM2RS-SWITCH.md`) | **frozen** |
| direct wasm→LLVM→native (Wasmer) | **672.5 s** to a native artifact (11 m 13 s), 6,346 MiB, 4 threads (run `48302358201`); 589.8 s compile-only (run `48121335562`) | LLVM O3 from SSA; plausibly ≥ wasm2c, **unmeasured** | **output is a 339 MB `DYN` image with 11 undefined Wasmer runtime calls and imports in a vmctx table**; six of the 11 are its EH ABI; the compiler is **BUSL-1.1**, `wasmer-vm` is MIT/Apache-2.0 | **not a drop-in object** |
| Wasmtime AOT (Cranelift), the measured reference | 130.4 s | ~14% behind LLVM upstream | `aarch64-pc-windows-msvc` panics `function too large`; 331 imports and a 4 GiB shared memory not yet brought up | reference only |

Two rules follow from the numbers, not from taste:

- **wasm2rs is not a runtime play.** It emits Rust and leaves rustc/LLVM to
  compile it, so the result is the same wasm semantics at the same opt level;
  its prize is compile parallelism plus readable source, and that prize is
  unreachable until a top-level statement splitter exists.
- **"wasm2native" either means wasm2c or it means a runtime.** Both GitHub
  projects under that name link a support library, and one of them is a wasm2c
  variant; direct-to-machine-code means Cranelift (fast compile, ~14% behind
  LLVM) or Wasmer's LLVM backend (7.6.0's compiler is BUSL-1.1, its runtime
  MIT/Apache-2.0; parked, not resolved). There is no *turnkey* third thing that is
  native, O3-quality and runtime-free — but the shape is not impossible, it is
  unpackaged: WAVM already emits the native object, and `wasc` shows the ~50
  lines of C that stand in for the runtime. What does not exist is a tool that
  emits that object *and* the runtime part for you.

**What is left, and where.** Three gates, none of which the runner probe
answers.

1. **Host ABI.** The native artifact needs 11 runtime calls (six of them
   Wasmer's exception ABI) and a `VMContext` with 348 function slots at
   Wasmer's offsets. Until that shim runs, the direct route compiles but does
   not instantiate. Removing the table instead of filling it is the plan in
   [`WASM2LLVM.md`](WASM2LLVM.md).
2. **Turn cost.** Compile-only was measured; `engine_us_median` under Wasmer
   with the 331 imports and the 4 GiB shared memory is not. It needs the same
   `WEBLOX_RUN_TURNS=600 WEBLOX_WARMUP_TURNS=60` harness, and it is the only
   thing that can move this route above or below wasm2c's 70–72 us.
3. **Licence.** BUSL-1.1 applies to the compiler only (`Change Date: four
years from publication, Change License: MPL 2.0`); `wasmer-vm`, which defines
ten of the eleven runtime calls, is `MIT OR Apache-2.0 WITH LLVM-exception`,
and the eleventh is libstdc++/libc++abi. Distributing an artifact built by the
BUSL compiler, or the fork itself, is the part that needs a decision — parked
by the owner on 2026-12-09, so it does not gate implementation.

Neither can run on this 7.6 GiB laptop — the C `-O3` compile peaks at 4.85 GB
resident and `MemAvailable` here was **922 MiB** on 2026-12-08 — so both are
runner jobs. The compile probe lives in `kingdudely/workflow-tests` so it does
not need a push here.

## 3. What that would change in this repository

Replaced or deleted:

| Today | With Wasmtime AOT |
| --- | --- |
| 2,409,937,745 B C archive, six pins in `deps/pins.env` | one `.cwasm` per target (405,249,680 B measured for linux-x64) |
| macOS O3 engine build, 4 h 23 m 45 s, 1 h 36 m under the cap | removed: both macOS targets compile on Linux in 114.2 s and 124.1 s (§2) |
| osxcross + SDK for the engine link | still needed for the **host** (`wgpu`/Metal, `winit`/AppKit) |
| 342 `w2c_env_*` definitions, `#[unsafe(no_mangle)]`, bindgen | one `Linker`/host-function surface — still 331 imports, no C ABI |
| `rt-shim.c` 53 lines, `g_wasm_rt_jmp_buf` | traps are `Result`/`WasmtimeError`; no TLS seam |
| clang in the engine build | not used |

Kept: every host module, the `corosensei` fibre runtime, and the scheduler
logic (`thread.rs`, `mailbox.rs`, `deferred.rs`, `atomics.rs`, `host_info.rs`).
Those implement the JSPI-style imports *on the host side*, so they do not
disappear the way they would under wasm2rs — the module does not use the
stack-switching proposal (`features: atomics, simd, exceptions`), so the fibres
stay ours either way.

## 4. Limits and unproven claims

- **Windows arm64.** The one target that does not compile: `wasmtime compile
  --target aarch64-pc-windows-msvc` panics `function too large` after 112 s,
  while the other five targets accept the same module. That is the same
  717k-line function that blocks G2, reached through the object writer instead
  of rustc, so the AOT route does not remove the function-split requirement on
  that target. Aarch64 Windows is already a problem there for a second reason:
  `corosensei` does not support it (`RUST-VS-C.md` §2).
- **The Python bindings cannot cross-compile.** Setting
  `Config.target = "aarch64-apple-darwin"` and compiling **segfaulted** (exit
  139, no message). Use the Rust crate or CLI with `all-arch`; do not conclude
  anything about the engine from the wheel.
- **Turn cost.** wasm2c measures 70-72 us median per turn. Cranelift has no O3
  tier: its highest level is `opt-level=2` (`speed`), which is what the 130.4 s
  measurement already used, and upstream measures that generated code ~14%
  behind LLVM's. The gap on this workload is **unknown** and is the
  G4-equivalent gate. Measure it with the same harness before changing the
  engine.
- **Instantiation.** 331 host imports and a 4 GiB *shared* memory have not been
  brought up under Wasmtime. Shared memories are reserved eagerly, so the
  reservation size on a 16 GiB runner is **unknown**.
- **Artifact pinning.** A `.cwasm` is tied to the Wasmtime version and the
  target. Six targets means six artifacts and a version pin that is stricter
  than a source pin, because a mismatch is a load error rather than a rebuild.
- **"Pure Rust" is a build property, not a source-code property.** If the goal
  is that a reader can inspect the engine, this does not deliver it.

## 5. Reproducing

```sh
python3 -m venv /tmp/wtvenv && /tmp/wtvenv/bin/pip install wasmtime
/tmp/wtvenv/bin/python - <<'PY'
import wasmtime, time, resource
data = open("build/wasm2rs-spike/WebClient.wasm","rb").read()
eng = wasmtime.Engine()
t = time.time(); m = wasmtime.Module(eng, data)
print("compile", round(time.time()-t, 1), "s")
print("serialised", len(m.serialize()), "B")
print("peak RSS MiB", resource.getrusage(resource.RUSAGE_SELF).ru_maxrss // 1024)
PY
```

Cross-target:

```sh
cargo install wasmtime-cli --version 51.0.0 --features all-arch --root /tmp/wtcli
/tmp/wtcli/bin/wasmtime compile --target aarch64-apple-darwin \
  -o /tmp/WebClient.cwasm build/wasm2rs-spike/WebClient.wasm
```

The module is the pinned one: 104,059,139 B, SHA-256 `89741c54…` (`WASM_SHA256`
in `deps/pins.env`).

The direct-route probe lives outside this repository, in
`github.com/kingdudely/workflow-tests` (`.github/workflows/wasm2llvm-probe.yml`
and `probe/llvm-probe`): run `48121335562` is the 589.8 s harness measurement
and run `48114180959` the 16 m 48 s CLI one. It needs **LLVM 23** — wasmer 7.6
depends on inkwell 0.11 with `llvm23-1-prefer-static` — installed from
`apt.llvm.org/noble`, whose `llvm-svn.asc` is 404 as of 2026-12-08, so the
workflow uses `[trusted=yes]`. In 7.6 the knobs are builder methods
(`opt_level`, `num_threads(NonZero<usize>)`), the fields are private, and the
engine is built with `wasmer_compiler::EngineBuilder` (`wasmer::EngineBuilder`
is not re-exported).

The native-artifact gate is `.github/workflows/wasm2llvm-gate.yml` in the same
repo; run `48302358201` is the 672.5 s / 6,346 MiB / 339,004,872 B measurement
and the 11-symbol undefined list. It also writes per-function `.o` files and
pre/post-opt IR when a debug directory is passed.
