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

- `pub trait Imports` — **622** methods, all named `env_*`, e.g.
  `env_emscripten_init_main_thread_js`, `env_asyncjs_rbx_futex_wait_main_jspi`.
- `Instance<H: Imports + Clone + Send + 'static>` — `new(SharedMemory, H)`,
  plus exports as methods: `__wasm_call_ctors`, `_embind_initialize_bindings`,
  `main_loop_iteration`, `_emscripten_thread_init`, `_emscripten_tls_init`,
  `emscripten_stack_set_limits`, `_emscripten_stack_restore`,
  `emscripten_call_start`, `pthread_self`.
- Traps are a `Wasm2RsTrap` enum (`lib.rs:79`), not a longjmp buffer.

622 trait methods against 342 `w2c_env_*` imports in `WC.h` is **not
explained** yet. Reconcile the counts before G3; it may be aliases or
per-module duplicates.

### G2

The generated crate is 2.1 GB of Rust. This machine has 7.6 GiB of RAM
(3.8 GiB available), so compiling it here would swap or OOM; the gate is
`.github/workflows/wasm2rs-spike.yml` on a runner. The workflow overrides the
generated `codegen-units = 1` / `lto = "thin"` profile because those settings
on 2.1 GB are the most likely way to exhaust the runner.

### G3

Needs an `Imports` implementation for all 622 methods. Start with the three
imports that unblocked wasm2c's constructors
(`env_emscripten_init_main_thread_js`, `env_emscripten_thread_mailbox_await`,
`env_emscripten_resize_heap`), stub the rest, and record the first trap or
`unimplemented!` that fires. Do not port the other 619 to make G3 pass.

## What carries over

The scheduler *logic* is engine-neutral; the ABI wrappers are not.

| Module | Carries | Replaced |
| --- | --- | --- |
| `fibers.rs` | corosensei fibres, registry, park/resume, root launch | trap capture through `g_wasm_rt_jmp_buf`; `rt-shim.c` |
| `deferred.rs` | queue, root registry, 1 ms turn floor, mailbox sentinel | funcref-table dispatch and `sys::w2c_WebClient_*` calls |
| `mailbox.rs` | registry, signal/await/postmessage rules, condvar | `w2c_env_*` wrappers become `Imports::env_*` |
| `atomics.rs` | waiter registry, timeout and 4 ms service loop | `wasm_rt_atomic_*` hooks, `g_mem` reads, JS waiter path |
| `thread.rs` | init ordering, ready flag, deferred main init | `sys::w2c_WebClient_0x5F*` calls become `Instance` methods |
| `host_info.rs` | `resize_heap` body | the wrapper itself |
| `imports.rs` (326 stubs) | nothing | one `Imports` impl |
| `rt-shim.c` (53 lines) | nothing | deleted |

## Freeze

Until G2 and G3 pass, **do not port new wasm2c imports**. Only port scheduler
logic that appears in the carry-over table above. Every additional
`w2c_env_*` implementation is work the switch throws away.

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
