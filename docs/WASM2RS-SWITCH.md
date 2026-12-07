# Switching the engine to wasm2rs

Status 2026-12-07: the switch is the decided direction, and G1 (transpile) is
measured. G2 (compile the generated crate), G3 (constructors and one turn) and
G4 (turn-time parity) are open. **wasm2c remains the only validated engine
until G2 and G3 pass.**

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
| G2 | The generated crate compiles | unmeasured; `wasm2rs-spike.yml` |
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
are not carried at all; wasm2rs's `SharedMemory` and thread runtime own them.
It also means G3 can run constructors without a thread port.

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

Measured 2026-12-07 on `ubuntu-24.04` (16 GiB): the runner dies 49 s into
`cargo check`, always with no compiler diagnostic.  Available memory falls
from 13,911 MB to 138 MB in 45 s, then the agent receives SIGTERM (exit 143),
so this is memory exhaustion, not a type error.  The workflow now adds 32 GB
of swap on the runner's 83 GB free disk before G2; it also overrides the
generated `codegen-units = 1` / `lto = "thin"` profile for the later build.
A larger runner is the other way out; the spike takes a `runner` input.

With the 32 GB swapfile the runner survives.  Run `47857146931`, dispatched
2026-12-07T15:41:27Z, was still in `cargo check` more than 16 minutes later.
The check has not completed, so G2 stays open.

### G3

`tools/gen_wasm2rs_host.py` reads the 331 required methods from the generated
`lib.rs` and emits a host crate whose imports all `unimplemented!()`.  It then
instantiates the module, runs `__wasm_call_ctors`, the embind bindings and one
`main_loop_iteration`.  The first panic names the first import the engine
really needs; that is the next thing to port, not all 331 at once.

`.github/workflows/wasm2rs-spike.yml` builds the host against the same target
directory and runs it under a 180 s guest timeout.  The three imports that
unblocked wasm2c's constructors are **native here**, so the first missing
import will be a JS-side one.

## What carries over

The scheduler *logic* is engine-neutral; the ABI wrappers are not.

| Module | Carries | Replaced |
| --- | --- | --- |
| `fibers.rs` | corosensei fibres, registry, park/resume, root launch | trap capture through `g_wasm_rt_jmp_buf`; `rt-shim.c` |
| `deferred.rs` | queue, root registry, 1 ms turn floor | funcref dispatch; it backs the host imports `env_emscripten_async_call`, `env_schedule_main_loop` and `env_emscripten_asm_const_async_on_main_thread` |
| `mailbox.rs` | **nothing** | `_emscripten_notify_mailbox_postmessage` and the await are native |
| `atomics.rs` | **nothing** | `SharedMemory` implements wait/notify natively |
| `thread.rs` | **nothing** | all six thread/init imports are native |
| `host_info.rs` | **nothing** | `emscripten_resize_heap` is native |
| `imports.rs` (326 stubs) | nothing | one 331-method `Imports` impl |
| `rt-shim.c` (53 lines) | nothing | deleted |

## Freeze

Until G2 and G3 pass, **do not port new wasm2c imports**. Only port scheduler
logic that appears in the carry-over table above. Every additional
`w2c_env_*` implementation is work the switch throws away.

This is why the worker port (`_pthread_create_js` and the per-worker pump) is
frozen: wasm2rs implements `__pthread_create_js` natively.  Port it only if
G2 fails and the wasm2c host remains the shipping path.

## Risks

- **Compile resources.** 2.1 GB, `codegen-units = 1`, thin LTO. Unknown wall
  time and peak RSS. This is G2, and a failure here means wait for wasm2rs's
  large-module story to improve, not "try harder".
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
