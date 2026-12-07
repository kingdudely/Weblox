# Rust host vs C host: the measured comparison

Status 2026-12-07. This file compares the two host trees and the two engine
paths using only numbers that were measured in this repository. Where a number
does not exist it says **unknown** and how to get it; nothing here is estimated
from source size or from another project.

Short version: **the Rust host is the direction, the wasm2c engine is the
engine.** The Rust host is smaller than the C host only because most of the C
host is not ported yet, and the wasm2rs engine has never compiled. Neither fact
is a reason to stop the Rust work or to switch the engine.

## 1. Host source

Measured 2026-12-07 with `wc -l` on the tracked sources.

| | C host | Rust host |
| --- | --- | --- |
| Files | 50 (`src/*.c`, `src/*.h`) | 18 `.rs` + 1 `.c` |
| Lines | 19,073 | 7,320 `.rs` + 53 `rt-shim.c` (7,373 total) |
| Generated / mechanical | 0 | 4,095 (`weblox/src/imports.rs`, 326 `w2c_env_*` stubs) |
| Hand-written | 19,073 | 3,278 |
| Runtime gate | live join, 1,165 presents / 30 s | `SMOKE_OK`, `CTORS_OK`, `TURN_OK` |
| Live join | yes | **no** |
| Turn timing | `engine_us_median` 70-72 us | **unknown** (G4 blocked) |
| Binary | 373,831,856 B (O3, `build/weblox`) | 408,321,952 B (**debug**, `rust/target/debug/weblox`) |

The binary sizes are not comparable: the Rust figure is an unoptimised debug
build of a host that does not yet contain the window, network or GPU modules.
The C figure is a release build linked against the pinned O3 archive. Do not
quote either as smaller until both are the same profile and the same feature
set.

`--turn` and `--ctors` are real engine runs against the pinned wasm2c archive,
not unit tests: the Rust host instantiates the same 4 GiB shared-memory module
the C host does, runs `__wasm_call_ctors`, `_embind_initialize_bindings` and one
`main_loop_iteration`. See
[`RUST-REWRITE.md#scheduler-bring-up-landed-2026-12-07`](RUST-REWRITE.md#scheduler-bring-up-landed-2026-12-07).

## 2. What the Rust host actually replaces

| C module | Rust replacement | State |
| --- | --- | --- |
| `guest.h`, `mem.c` | `weblox-host/src/{guest,mem}.rs` | ported |
| six WASI preview1 imports | `weblox-engine/src/wasi.rs` | ported, CI-guarded |
| `atomics.c` | `weblox-engine/src/atomics.rs` | ported; JSPI parked-waiter path missing |
| `time_js.c` | `weblox/src/time_js.rs` | ported |
| `webtransport.c` framing | `weblox-host/src/webtransport.rs` | datagram prefix only |
| `fibers.c` | `weblox-engine/src/fibers.rs` + `corosensei` + `rt-shim.c` | ported |
| `thread.c`, `mailbox.c`, `deferred.c`, `host_info.c` | `weblox-engine/src/{thread,mailbox,deferred,host_info}.rs` | ported enough for `CTORS_OK`/`TURN_OK`; `_pthread_create_js` still a stub |
| `gl.c`, `webgpu.c`, `window_sdl.c`, `http.c`, `websocket.c`, `vfs.c`, `fs.c`, `opfs.c`, `fetch.c`, `embind.c`, `prepare.c`, `web_audio.c`, `text_input.c` | not ported | **about 15k C lines remain** |

So the honest ratio today is **3,278 hand-written Rust lines replacing roughly
4,000 C lines**, i.e. parity, not a rewrite dividend. The dividend is expected
from the remaining ~15k lines, which in Rust use `wgpu`, `winit`, `reqwest`,
`quinn`, `tungstenite`, `cpal` instead of Dawn, libcurl + OpenSSL, ngtcp2 +
nghttp3 and SDL3 — and which are therefore cross-compilable from one Linux
runner. That argument is about dependency shape, not line count.

The "Rust is much cleaner" claim does not survive measurement at this stage. It
may survive after the 15k lines are ported; it has not yet.

## 3. Engine path

| | wasm2c (shipping) | wasm2rs (spike) |
| --- | --- | --- |
| Output | 32 C translation units, 2,409,937,745 B | 926 files, 2.1 GB, 26,632,023 lines, **one crate** |
| Transpile | 47 s (generator build 39 s) | 18.2 s, 720.5 MiB peak RSS |
| Compile | O0 17 m 05 s / O3 1 h 38 m 13 s on linux-x64 4 vCPU; macOS O3 4 h 23 m 45 s at LLVM 18.1.8 (Apple clang exceeded the 6 h cap) | `cargo check` dies 49 s in on 16 GiB; 54 m with 32 GB swap, then the runner is lost; **never completed** |
| Instantiate | yes, live | **no** |
| Host seam | 342 `w2c_env_*` definitions + 53-line C shim | 331 required trait methods (622 declared), no C shim |
| Turn cost | 70-72 us median | unknown |
| Reached players | yes (`joinGameSucceeded`, renders) | never ran |

The C ABI seam costs the Rust host **one generated 4,095-line file and one
53-line C file**. That is the entire wasm2c tax as measured here. It is real,
but it is not what makes the port expensive: the remaining ~15k lines of host
modules cost the same to port on either engine.

### Why `--split-dispatch` did not help

Measured 2026-12-07 by instrumenting a scratch copy of the pinned wasm2rs fork
(the clone in `build/wasm2rs-src`, reverted afterwards; the pin is unchanged).

- `func348`, the Emscripten init function, is **717,119 lines**, **287,580 IR
  nodes**, nesting **depth 62**.
- Only **31** of 156,294 generated functions are flattened (`loop { match pc }`).
- The flatten gate is `depth > FLATTEN_DEPTH_THRESHOLD` (40) **and**
  `can_flatten`, which rejects any `Node::Try` (wasm exception handling) or a
  conditionless `if`. `func348` passes the depth test and **fails
  `can_flatten` on `try`**; the probe counted 586 `try` rejections in the
  module. `funcs_0.rs` contains 9,286 `catch_unwind` occurrences.
- `--split-dispatch` only splits an already-flattened function. Since
  `func348` is never flattened, the flag is a no-op on it: a split transpile
  produced a byte-identical 717,119-line function.

So the blocker is not a missing CLI flag. It is that the only split mechanism
requires a flat dispatch, and flat dispatch has no lowering for `try`.

## 4. How to fix G2

Three routes to make the G2 build finish, cheapest first. None has been
implemented; none is proven. A fourth option that sidesteps G2 entirely — a
pure-Rust engine that compiles the wasm itself — is measured in
[`PURE-RUST-ENGINE.md`](PURE-RUST-ENGINE.md).

### A. Split the function at top-level statement boundaries

The body is mostly a flat statement sequence inside one function: **299,499
top-level statement lines**, **5,533 top-level labelled blocks**, and the
longest run between consecutive top-level statements is **9,218 lines**.
Splitting at those boundaries would emit parts of at most ~9.2k lines, about
**78x smaller** than 717,119.

Why this is semantically safe where a naive `match pc` split is not:

- A wasm branch can only target an *enclosing* block. A top-level block opens
  and closes within one top-level statement, so every `break 'lN` stays inside
  the same part; no label crosses a part boundary.
- `try` regions stay whole inside a part, so `catch_unwind` needs no new
  lowering — this is exactly what blocks route B.
- Locals (101 in `func348`) move into a state struct passed as `&mut`; `return`
  becomes a small control code. The fork already emits a shared state struct
  for split dispatches, so part of the machinery exists.

Work: a wasm2rs generator feature (a new top-level splitter, not a flag on the
existing one), then re-pin the fork and rerun G2. Verification is a build on a
runner; generation alone can be checked locally (18-25 s).

### B. Teach the flattener `try`

Then the existing `--split-dispatch` applies. This is larger: `can_flatten`
rejects `try` because the flat dispatch relies on `catch_unwind` scaffolding
that has no flat form, and a `return` from inside a `try` body already needs a
function-wide escape signal. Not a small patch.

### C. A runner with more memory

Unknown requirement. 16 GiB RAM + 32 GB swap was not enough. Do not quote
">48 GB" until it is measured: run the same `cargo check` under
`/usr/bin/time -v` on a machine with 64 GiB and record peak RSS, or add a
preflight that fails below a measured threshold. Larger GitHub-hosted runners
are organization/enterprise only, billed, with a card and spending limit; this
repository is on a personal account.

### D. Do not transpile: Wasmtime AOT

G2 is a source problem, not a module problem. Wasmtime 51 compiles the pinned
module function by function in **130.4 s / 4,327 MiB** on this 7.6 GiB machine
and serialises 405,249,680 B, where 26.6M lines of Rust need more than 16 GiB
+ 32 GB swap. It removes the C archive, the C shim and clang from the engine
build, and five of the six targets cross-compile from one Linux runner in
112-130 s (`aarch64-pc-windows-msvc` panics `function too large` — the same
717k-line function). It is a binary artifact rather than Rust source, though.
See
[`PURE-RUST-ENGINE.md`](PURE-RUST-ENGINE.md).

`--entry-exports` is not a route: `func348` is reachable from
`__wasm_call_ctors`. Splitting into more files (`funcs_per_file`) groups whole
functions only; it cannot split one function.

## 5. The cross-platform argument

This is the strongest reason to keep wasm2rs on the roadmap, and it is worth
stating with the current matrix rather than as a feeling.

Today the **host** already cross-compiles from one `ubuntu-24.04` runner to
five targets (`rust.yml`: `x86_64-unknown-linux-gnu`,
`aarch64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, `aarch64-apple-darwin`,
`x86_64-apple-darwin`). Until 2026-12-07 what stopped three of them was the
**engine archive**, not the host toolchain: `deps/pins.env` pinned only
linux-x64, windows-x64 and macos-arm64, so linux-arm64, macos-x64 and
windows-arm64 built host crates with no engine link. All six now have a pinned
archive (O0 only for the two arm64 targets), but `rust.yml` still fetches only
the original three. See [`CROSS-COMPILE.md`](CROSS-COMPILE.md#target-matrix).

With wasm2rs the engine is ordinary Rust source, so in principle the same
`cargo build --target` covers it: no per-target C archive, no per-platform
clang, and none of the 4 h 24 m macOS C compile. That is
a real advantage, not a cosmetic one — but the build has never run, so it is
a design property, not a measurement.

Three measured caveats keep it from changing the engine decision today:

- **It has not compiled for one target.** G2 fails on 16 GiB for linux-x64;
  a six-target matrix multiplies a build that does not yet finish once.
- **wasm2c is not actually capped at three targets.** `build-engine.yml`
  already has all six hosted legs, and since 2026-12-07 `deps/pins.env` pins an
  archive for each (O0 only for the two arm64 targets). The remaining macOS
  constraint is 1 h 36 m of headroom under the 6 h cap — a CI cost, not a
  compiler limitation.
- **The host's hard cross-compile costs remain either way.** Metal, AppKit and
  CoreAudio still need the macOS SDK (`wgpu`, `winit`, `cpal`), and Windows
  MSVC still needs the CRT/SDK via `cargo-xwin`. wasm2rs removes the engine
  archive, not the framework SDK.

So: keep wasm2rs for the cross-platform story, but do not sell it as shipped
cross-platform until it compiles once and then builds per target. The Rust
host rewrite already delivers most of the day-to-day cross-compile win because
it replaces Dawn, libcurl + OpenSSL, ngtcp2 + nghttp3 and SDL3 with crates.

## 6. Parallelising the build on linux-x64

"Use all the compute" is not a flag. Measured against what Rust and Cargo
expose today:

- **One crate is one rustc process.** Cargo's `-j` parallelises *crates*, and
  a crate's codegen units after that. The generated output is 628
  `funcs_*.rs` **modules inside one crate** (`lib.rs` declares `mod funcs_0;`
  … `mod funcs_627;`), so `cargo -j4` has one unit of work. Extra cores stay
  idle; `cargo check` also does no codegen, so `codegen-units`, LTO settings
  and the Cranelift backend cannot help the failing step at all.
- **Stable is sequential in the frontend.** The workspace pins stable 1.98.1.
  The parallel frontend became the nightly default with `nightly-2026-11-14`
  (2 threads), tunable with `-Zunstable-options --jobs-frontend=N` (Rust blog,
  2026-11-16). It parallelises *items*: a single 717k-line function is one
  item, so it cannot be split across threads. The same post reports average
  `cargo check` speedups of 1.28x (2 threads), 1.61x (4) and 1.79x (8), and
  warns that higher thread counts raise compiler memory — the binding
  constraint here, not speed.
- **Crate-shattering is the proven lever.** Feldera's SQL-to-Rust compiler
  emitted ~100k lines in one crate, 30-45 min to build; emitting **1,106
  crates**, each exporting one function with a top-level crate wiring them,
  took the build to **150.24 s** and kept every core busy (2025-04-15). The
  precondition is that each generated unit is a standalone function with
  explicit inputs — no shared mutable instance.

The free `ubuntu-24.04` runner is **4 vCPU / 16 GiB** (macOS is 3 vCPU / 7 GB),
so the ceiling on that leg is 4x, not "all the compute". A GitHub larger runner
is organization-only and billed (see §4), so 4 cores is what G2 can have.

### Measured: what each lever actually buys

Measured 2026-12-07 on this machine (8 vCPU, 7.6 GiB, rustc 1.98.1 stable) with
generated **proxies**, not the real crate: straight-line statement sequences with
a branch per statement, in throw-away crates under `build/splitbench`. Peak RSS
is `getrusage(RUSAGE_CHILDREN).ru_maxrss` from a fresh wrapper per run, so it
includes cargo. The proxy is a shape test — a mechanism check — and its absolute
numbers must not be scaled to `func348` (the largest proxy is 32k lines; the real
function is 717k).

**Lever 1, one function vs the same statements in 200 functions:**

| Statements | One function | Peak RSS | 200 functions | Peak RSS | Memory ratio |
| --- | --- | --- | --- | --- | --- |
| 4,000 | 0.99 s | 200.5 MiB | 0.65 s | 132.9 MiB | 1.5x |
| 8,000 | 1.63 s | 365.5 MiB | 1.21 s | 189.4 MiB | 1.9x |
| 16,000 | 3.42 s | 797.8 MiB | 2.86 s | 288.1 MiB | **2.8x** |

Both columns grow with size, but the one-function column grows much faster: the
memory ratio widens 1.5x → 1.9x → 2.8x as the same code gets longer. Splitting a
function at top-level statements is therefore worth more the bigger the function
is, which is exactly the direction `func348` sits in.

**Lever 2, one crate vs 40 crates holding the same 200 functions:**

| | `-j1` | `-j8` | Peak child RSS |
| --- | --- | --- | --- |
| 1 crate | 2.31 s | 2.86 s | 288.2 MiB |
| 40 crates | 3.74 s | **1.25 s** | **80.3 MiB** |

Three things fall out of this table. The crate split is **1.85x faster on 8
cores**; it is also **3.6x lower peak memory**, because each rustc sees one small
crate instead of one big one; and on a single core it is **1.6x slower** (3.74 s
vs 2.31 s), so the win is parallelism and unit size, not smaller units by
themselves. Our runner has 4 vCPU, not 8, so the wall-clock gain there is
**unmeasured** and will be smaller.

**Lever 3, the parallel frontend on the same two crates:**

| crate | off | `-Zthreads=4` | `-Zthreads=8` |
| --- | --- | --- | --- |
| one 16k-statement function | 3.42 s | 4.70 s | 4.36 s |
| 200 functions | 2.86 s | **1.53 s** | 1.76 s |

This is the clearest result of the three. `-Zthreads` **cannot help a single
function** — it makes it slower, because the function is one item and the thread
pool is pure overhead. On the many-function crate the same flag is **1.87x
faster**, which is close to the 1.79x the Rust blog reports at 8 threads. So the
frontend threads multiply the split; they do not replace it.

The flag was accepted by **stable 1.98.1** under `RUSTC_BOOTSTRAP=1`, which is
how it was measured. That is an unsupported escape hatch for a measurement, not
a CI configuration; on nightly it is on by default (2 threads) and is set with
`-Zunstable-options --jobs-frontend=N`.

**A negative result: the generic `Instance<H>` is not the problem.** The
generated crate puts all 156,294 functions inside one
`impl<H: Imports + Clone + Send + 'static> Instance<H>` and resolves
`self.imports.env_*` against a 622-method trait bound, which looked like a
plausible frontend multiplier and is what the 2024 wasm2rs author suspected when
his own 122 MB of generated code stalled in
`rustc_trait_selection::…::normalize_with_depth_to`
([forum post](https://users.rust-lang.org/t/trying-to-compile-122-mb-worth-of-generated-code/112770)).
Measured proxy, 622 trait methods and 200 methods calling them: generic impl
**0.28 s / 90.4 MiB**, concrete-host impl **0.28 s / 90.4 MiB** — identical. At
200 methods the generic shape costs nothing measurable, so de-genericising the
generated output is not worth a generator change on this evidence.

### Distributed builds do not remove the single-crate limit

Every distributed Rust build in use today distributes **rustc invocations**, and
one invocation is one crate. None of them can split a crate or a function.

- **sccache-dist** does distribute Rust compilation (Mozilla builds Firefox with
  it), not just cache it. But it hands one compile request per rustc call to one
  build server, so a 26.6M-line crate is still one machine's problem. It also
  needs a Linux scheduler and build server, `bubblewrap`, and a server run as
  root — none of which a GitHub-hosted runner can provide (no inbound network).
- **Buck2 / Bazel remote execution** (BuildBuddy, EngFlow, BuildBarn) is the
  other route, and `buck2-rustc-bootstrap` shows Rust compiling this way. Same
  granularity: one action per crate. Adopting Buck2 would also mean replacing
  cargo in this repository, for zero gain on the one crate that fails.

So there is no "parallel method" being missed. The upstream project's own
evidence says the same thing: `--split-dispatch` defaults to 512 under
`--component` because "the jco component's three 40 K-line dispatches did not
finish in LLVM at `-C opt-level=1` whole, and build in minutes as parts"
(`wasm2rs` CLI reference, read 2026-12-07). Splitting is the mechanism their own
build already depends on.

What that means here, in order:

1. **Split `func348` first** (§4A). The measured proxy says this is where the
   memory goes: 2.8x at 32k lines and widening. This bounds frontend memory per
   function, which is what currently kills the run; it does not require crates.
2. **Then decide about crates.** The measured proxy says 40 crates buy 1.85x on
   8 cores and 3.6x lower peak RSS, but 1.6x *slower* on one core. Making each
   of the 628 `funcs_*` modules its own crate would let `cargo -j4` use the
   cores, but the part functions need `&mut Instance<H>` and its private
   fields/methods. They would have to become free functions over a public
   `Instance` surface (inherent `impl`s cannot cross crates), which is an API
   change to the generated output. Feldera did not have this problem because
   its units take explicit circuit/catalog arguments.
3. **Frontend threads are last and multiply the split.** Measured 1.87x on a
   many-function crate and *slower* on one big function, so the flag only pays
   after step 1. It also raises compiler memory, the binding constraint here,
   and needs nightly for support (see the `RUSTC_BOOTSTRAP` note above).

So the cheap path is not "more cores on Ubuntu"; it is "make the function
smaller", then optionally "make the output many crates", then threads. The
first is required for the other two to matter, and the measured numbers above
are the reason to do them in that order.

## 7. Decision

**Keep going with Rust, on the wasm2c engine.**

- The Rust host already passes the same engine gates as the C host's smoke
  test, and its remaining work is host modules whose Rust replacements are
  chosen and pinned. Switching that work back to C would throw away the
  `CTORS_OK`/`TURN_OK` result and the fibre port.
- The engine stays wasm2c. wasm2rs has never compiled this module, and its
  blocker is a generator feature plus an unmeasured memory requirement. A host
  rewrite does not depend on it: the seam is 4,095 generated lines and a
  53-line shim.
- Do not delete `thread.rs`, `mailbox.rs`, `host_info.rs` or the scheduler
  logic. They are what makes the Rust host run; the wasm2rs "native"
  replacements are no-ops for mailbox wakeups and `resize_heap` today.

What would change the decision:

- **Toward wasm2rs:** route A lands in the fork and G2 passes on 16 GiB, then
  G3 runs ctors + a turn and G4 shows turn time within the wasm2c spread
  (70-72 us today).
- **Away from Rust:** a host module turns out to need C for correctness or a
  target, or the crate stack cannot meet a shipping platform (e.g. Windows
  arm64). Record it in `RUST-REWRITE.md`; C is allowed where it is the better
  tool.

## 8. Reproducing the numbers

```sh
# host source
wc -l src/*.c src/*.h
find rust/crates -name '*.rs' -o -name '*.c' | xargs wc -l

# Rust host gates (needs build/engine/WC.h and the pinned archive)
cd rust && cargo build -p weblox
./target/debug/weblox --self-test --ctors --turn

# engine shape
cd build/wasm2rs-spike
./tool/bin/wasm2rs --named-imports --named-exports WebClient.wasm out 256 8000000
wc -l out/funcs_0.rs
```

The probe that produced the depth/node/`try` numbers patched
`src/codegen/func/{calls,ir}.rs` in the scratch clone, rebuilt it, transpiled,
and reverted both files; the pinned `WASM2RS_REV` was never modified.
