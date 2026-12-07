# Switching the engine to wasm2rs

Status 2026-12-07: G1 (transpile) passes. G2 (compile the generated crate)
fails on the free 16 GiB runner: the runner lost communication 54m2s into
`cargo check` even with 32 GB of swap. G3 and G4 are blocked behind G2, so the
switch is **blocked under the free-runner constraint**. **wasm2c remains the
only validated engine.** The measured host comparison and the decision are in
[`RUST-VS-C.md`](RUST-VS-C.md). No existing wasm-to-Rust tool changes that; a
pure-Rust engine that compiles the wasm instead of transpiling it is measured
separately in [`PURE-RUST-ENGINE.md`](PURE-RUST-ENGINE.md).

## Why switch

wasm2c makes the host pay for a C ABI at every import: 342 `w2c_env_*`
definitions, `#[unsafe(no_mangle)]` on each, a link step that drops
unreferenced codegen units, and a 53-line C shim because stable Rust cannot
address `g_wasm_rt_jmp_buf`, a C thread-local. wasm2rs emits ordinary Rust: the
imports become one `impl Imports for Host`, the exports become `&mut self`
methods, and there is no archive, no `extern "C"` boundary and no C shim. That
is the whole argument for switching, and it is a good one.

## Pin

crates.io 0.7.0 cannot transpile this module: it rejects `I32x4MinS` (and
MinU/MaxS/MaxU). The fix is PR #493, which adds all 12 integer SIMD min/max
operators.

| | |
| --- | --- |
| PR | https://github.com/hirosassa/wasm2rs/pull/493 |
| State (checked 2026-12-07, GitHub API) | open, not merged, `mergeable_state: unstable` |
| Commits / diff | 1 commit, +28/−0, 2 files |
| Head | `kingdudely:add-integer-simd-min-max` at `f1ce5ff5c1ebc1291d73f38ed227aab96a65eb4e` |
| Fork used by the spike | `https://github.com/kingdudely/wasm2rs`, rev above |

`deps/pins.env` carries `WASM2RS_REPO`/`WASM2RS_REV`. Move to the crates.io
release as soon as it contains the patch.

## Gates

| Gate | What it proves | State |
| --- | --- | --- |
| G1 | The pinned wasm transpiles | **measured, passes** |
| G2 | The generated crate compiles | **failed on 16 GiB**; needs a generator change, or a runner whose RAM requirement is unmeasured (16 GiB + 32 GB swap was not enough) |
| G3 | Instantiate, run `__wasm_call_ctors`, run one `main_loop_iteration` | unmeasured; needs an `Imports` impl |
| G4 | Turn time is acceptable against wasm2c | unmeasured |

### G1, measured 2026-12-07

Input: the pinned `WebClient.wasm`, 104,059,139 bytes, SHA-256
`89741c54aa3b845fb9d3a229078189dac423c22fae0b5049596d3c9451e017d2`
(checked against `WASM_SHA256`).

The fork was installed with
`cargo install --git <repo> --rev f1ce5ff5… --root tool wasm2rs`; the release
build took 36.05 s.

| Run | Wall | Peak RSS | Output | Files |
| --- | --- | --- | --- | --- |
| default names | 18.7 s | 746.4 MiB | 2.1 GB | 926 |
| `--named-imports --named-exports` | 18.2 s | 720.5 MiB | 2.1 GB | 926 |

`--named-imports --named-exports` is mandatory for a maintainable host. Without
it the trait is `fn import0`, `fn import1`, …; with it the same method is
`fn env_emscripten_init_main_thread_js`.

The named output is a crate at the output path: `Cargo.toml`, `lib.rs` (22 MB),
628 `funcs_*.rs` (largest `funcs_347.rs`, 50 MB) and one `data_*.bin` per data
segment. `Cargo.toml` is edition 2024, `[lib] path = "lib.rs"`, and the release
profile is `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`.

Shape of the interface:

- `pub trait Imports` declares **622** methods, but only **331** are required
  (`env_*`, ending in `;`).  The other 291 are provided `call_*` helpers with
  bodies and need no implementation.  The required count matches the dump's
  331 `[host trait]` imports exactly.
- `Instance<H: Imports + Clone + Send + 'static>` — `new(SharedMemory, H)`,
  plus exports as methods: `__wasm_call_ctors`, `_embind_initialize_bindings`,
  `main_loop_iteration`, `_emscripten_thread_init`, `_emscripten_tls_init`,
  `emscripten_stack_set_limits`, `_emscripten_stack_restore`,
  `emscripten_call_start`, `pthread_self`.
- Traps are a `Wasm2RsTrap` enum (`lib.rs:79`), not a longjmp buffer.

### Native in wasm2rs

`--dump` marks 17 of the 342 `env` imports `[native WASI]`, and the host never
implements them.  The ones that matter here:

`_emscripten_init_main_thread_js`, `_emscripten_thread_mailbox_await`,
`__pthread_create_js`, `_emscripten_thread_cleanup`,
`_emscripten_notify_mailbox_postmessage`, `emscripten_resize_heap`,
`_emscripten_thread_set_strongref`, plus `emscripten_get_now`, `exit`,
`emscripten_exit_with_live_runtime`, `emscripten_check_blocking_allowed` and
the six WASI preview1 calls.

That is the entire scheduler surface the wasm2c host ports by hand.  In a
wasm2rs world `thread.rs`, `mailbox.rs`, `host_info.rs` and the atomics hooks
have no host-side counterpart; the generated `Instance` owns them.  **Nothing
is deleted from this repository**: wasm2c is still the shipping path and the
switch is blocked, so those files stay until the switch actually lands.

"Native" does not mean equivalent.  `src/codegen/wasi.rs` maps
`_emscripten_thread_mailbox_await`, `_emscripten_thread_cleanup` and
`_emscripten_thread_set_strongref` to `EmscriptenNoop1`, and
`_emscripten_notify_mailbox_postmessage` to `EmscriptenNoop2`: the generated
bodies do nothing.  `emscripten_resize_heap` is generated as `{ 0 }`, i.e.
always failure.  The wasm2c `mailbox.rs` and `host_info.rs` implement real
wakeups and a real grow; wasm2rs stubs them.  For constructors that may be
harmless, but for worker wakeups and memory growth it is a semantic gap that
G3/G4 must measure, not a free deletion of boilerplate.

The generated `emscripten_pthread_create_js` is an inherent `Instance` method
(`lib.rs:365965` in the current named output) that spawns a `std::thread` and
runs `_emscripten_thread_init` / `_emscripten_tls_init` / the start routine /
`_emscripten_thread_exit`.  It is not a host import, so the host cannot
override it without changing wasm2rs.

The 331 required methods are the JS surface: by class over all 342 env imports,
`gl` 103, `webgpu` 61, `emscripten` 75, `other` 66, `opfs` 15,
`webtransport` 12, `embind` 10.

`--reentrant-imports` is rejected for this module: `reentrant_imports with an
imported memory, table or global`.  A host import cannot call an export.  The
native thread imports avoid needing that during constructors, but any later
callback that must re-enter the instance needs a different design.

### G2

The generated crate is 2.1 GB of Rust.  This machine has 7.6 GiB of RAM
(3.8 GiB available), so compiling it here would swap or OOM; the gate is
`.github/workflows/wasm2rs-spike.yml` on a runner.

Measured 2026-12-07 on `ubuntu-24.04` (16 GiB), no swap: the runner dies 49 s
into `cargo check`, always with no compiler diagnostic.  Available memory
falls from 13,911 MB to 138 MB in 45 s, then the agent receives SIGTERM (exit
143), so that failure is memory exhaustion, not a type error.

With 32 GB of swap (`/swapfile-wasm2rs`), run `47857146931` started at
15:41:31Z and the hosted runner **lost communication with the server** at
16:35:33Z, 54m2s later, while `cargo check` was still in progress.  GitHub
uploaded no step log (`BlobNotFound`), so the cause of that death is not
captured; it is consistent with the same memory exhaustion reaching RAM+swap,
not proven.

The shape explains it.  The crate is 26,632,023 lines in one Rust crate, and
`funcs_0.rs` is a **single** 717,119-line function, `func348` (the Emscripten
init function).  It has no `match pc` dispatch and no numeric arms, so
`--split-dispatch=128` changes nothing: the split transpile takes 19.8 s,
still produces 2.1 GB in 628 `funcs_*.rs`, and `funcs_0.rs` is byte-for-byte
717,119 lines.  `funcs_per_file` only groups whole functions into files; it
cannot split one function.  A 16-functions-per-file transpile is worse: 24.9 s,
9,776 files and 26,686,911 lines, with `funcs_0.rs` still 717,119 lines.  One crate is one rustc process, so there is no C-style translation-unit split to
bound peak memory, and `cargo -j` cannot parallelise 628 modules that live in
one crate.  Cores and nightly's parallel frontend do not fix this: measured on
generated proxies, `-Zthreads=8` made a single 16k-statement function **slower**
(3.42 s to 4.36 s) while making the same statements as 200 functions 1.87x
faster.  The function split comes first.  See
[`RUST-VS-C.md`](RUST-VS-C.md#6-parallelising-the-build-on-linux-x64).

#### Why the existing split flag does not reach `func348`

Measured 2026-12-07 by instrumenting a scratch copy of the pinned fork (the
clone in `build/wasm2rs-src`; both patched files were reverted and
`WASM2RS_REV` is unchanged). `func348` is **287,580 IR nodes at depth 62**.
The flatten gate in `src/codegen/func/calls.rs` is
`depth > FLATTEN_DEPTH_THRESHOLD` (40) **and** `can_flatten`; `can_flatten`
(`src/codegen/ir.rs`) rejects any `Node::Try` or a conditionless `if`.
`func348` passes the depth test and **fails on `try`**: the probe counted 586
`try` rejections in the module, and `funcs_0.rs` contains 9,286
`catch_unwind` occurrences. Only 31 of 156,294 generated functions are
flattened. `--split-dispatch` splits a flattened dispatch and nothing else, so
it cannot touch a function that is never flattened.

The viable generator fix is therefore a **top-level statement splitter**, not
`--split-dispatch`: `func348` has 299,499 top-level statement lines and 5,533
top-level labelled blocks, and the longest run between two top-level statements
is 9,218 lines. Splitting there bounds each part to ~9.2k lines (~78x smaller).
A branch can only target an enclosing block, and a top-level block opens and
closes within one top-level statement, so no label crosses a part; `try`
regions stay whole inside a part and keep their `catch_unwind` form. Locals
(101) would move to a shared state struct and `return` to a control code. This
is a generator feature, not a flag on the existing flattener, and it has not
been implemented. See [`RUST-VS-C.md`](RUST-VS-C.md#4-how-to-fix-g2).

A larger GitHub-hosted runner is the obvious way out, but larger runners are
available only to organizations and enterprises on GitHub Team or Enterprise
Cloud, are billed per minute even for public repositories, and need a credit
card and a spending limit (GitHub docs, checked 2026-12-07:
https://docs.github.com/en/actions/reference/runners/larger-runners).  This
repository is owned by a personal account, so the `runner` input cannot reach
one today.

G2 is therefore **blocked**, not merely unmeasured.  It needs either a
wasm2rs generator change that splits the 717k-line init function into bounded
units, or a runner with more memory than 16 GiB RAM + 32 GB swap (the exact
requirement has not been measured).  Until then the wasm2c engine stays the
shipping path.

### G3

`tools/gen_wasm2rs_host.py` reads the 331 required methods from the generated
`lib.rs` and emits a host crate whose imports all `unimplemented!()`.  When it
runs, it instantiates the module, runs `__wasm_call_ctors`, the embind bindings
and one `main_loop_iteration`.  The first panic names the first import the
engine really needs; that is the next thing to port, not all 331 at once.

`.github/workflows/wasm2rs-spike.yml` builds the host against the same target
directory and runs it under a 180 s guest timeout.  `_emscripten_init_main_thread_js`
is generated natively; the mailbox await is a no-op, not the wasm2c behavior.
The first missing import is therefore expected to be a JS-side one, but no run
has confirmed it: G3 has never built.

## What carries over

The scheduler *logic* is engine-neutral; the ABI wrappers are not.

| Module | Carries | Replaced |
| --- | --- | --- |
| `fibers.rs` | corosensei fibres, registry, park/resume, root launch | trap capture through `g_wasm_rt_jmp_buf`; `rt-shim.c` |
| `deferred.rs` | queue, root registry, 1 ms turn floor | funcref dispatch; it backs the host imports `env_emscripten_async_call`, `env_schedule_main_loop` and `env_emscripten_asm_const_async_on_main_thread` |
| `mailbox.rs` | **nothing** | wasm2rs emits no-ops for await/post; not equivalent |
| `atomics.rs` | **nothing** | `SharedMemory` implements wait/notify natively |
| `thread.rs` | **nothing** | generated `pthread_create_js` uses `std::thread` |
| `host_info.rs` | **nothing** | `emscripten_resize_heap` is generated as `{ 0 }` |
| `imports.rs` (326 stubs) | nothing | one 331-method `Imports` impl |
| `rt-shim.c` (53 lines) | nothing | deleted |

## Freeze

Until G2 and G3 pass, **do not port new wasm2c imports**. Only port scheduler
logic that appears in the carry-over table above. Every additional
`w2c_env_*` implementation is work the switch throws away.

This is why the worker port (`_pthread_create_js` and the per-worker pump) was
frozen while the switch looked viable: wasm2rs implements `__pthread_create_js`
natively.  G2 has now failed and wasm2c remains the shipping path, so that
freeze no longer applies.  The worker port is the next piece of wasm2c work if
the host is to get past constructors; it is not part of this change.

## Risks

- **Compile resources.** 2.1 GB / 26.6M lines in one crate; G2 dies on 16 GiB
  (49 s without swap, 54 min with 32 GB of swap and then the runner is lost).
  A 717k-line init function is the bulk of it and no current flag splits it:
  it fails `can_flatten` on `try`, so the existing split-dispatch path never
  sees it.  A failure here means wait for wasm2rs's large-module story to
  improve, not "try harder".
- **622 vs 342 imports.** Reconcile before writing the host.
- **Trap model.** `Wasm2RsTrap` is typed; the fibre runtime's C trap buffer and
  `weblox_rt_try` do not exist in the generated crate. How a trap crosses a
  fibre must be designed, not ported.
- **Threads.** The generated instance is `Send` and takes a `SharedMemory`, but
  the emscripten pthread path (worker instantiation, mailbox word, JSPI futex)
  is unmeasured.
- **Fork dependency.** Unreviewed commit, pinned by rev. Acceptable for a
  spike; replace with the release after #493 merges.
- **Disk.** 2.1 GB source plus a target directory on a hosted runner. The
  workflow removes `target/` between G2 and G3 builds and uploads logs only.

## Running it

Local G1 (the transpile; output goes to the gitignored `build/`):

```sh
mkdir -p build/wasm2rs-spike && cd build/wasm2rs-spike
source ../../deps/pins.env
curl -fsSL -o WebClient.wasm \
  "https://setup.rbxcdn.com/webclient/$WASM_VERSION/WebClient.wasm"
sha256sum WebClient.wasm    # must equal $WASM_SHA256
cargo install --git "$WASM2RS_REPO" --rev "$WASM2RS_REV" --root "$PWD/tool" wasm2rs
./tool/bin/wasm2rs --named-imports --named-exports \
  WebClient.wasm engine_rs 256 8000000
```

G2/G3 run in `.github/workflows/wasm2rs-spike.yml`. It is manual only and takes
the rev from `deps/pins.env` unless overridden.
