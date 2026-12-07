# Rust host port (`host-rs-experimental`)

Status: superseded by the pure-Rust rewrite in [`RUST-REWRITE.md`](RUST-REWRITE.md).
This file records the earlier incremental port (`host-rs/`, C via `cc`) and is
kept only as history. Branch only; `main` stays on the C host.

## Strategy
- `host-rs/` is a Cargo crate that owns `main()` and compiles the *remaining*
  C host modules via `cc`, so the binary links at every step.
- Port one module at a time: move its functions into `host-rs/src/lib.rs`,
  delete the C file from the `cc` build in `host-rs/build.rs`, verify
  `--self-test` still passes.
- Engine stays on wasm2c until wasm2rs PR #493 lands + CI validates it.

## Ported modules
- `mem.c` → `host-rs/src/lib.rs::mem` (weblox_instance, weblox_mem_base/size). (2026-12-07)

## Dropped dependencies
- Dawn (`WEBLOX_HAVE_DAWN`/`SURFACE`): removed entirely; WebGPU layer is inert
  (`host-rs/webgpu_stubs.c`), GL path is used. Will be replaced by `wgpu`.

## Planned ports (rough order)
1. CI workflow (done: `.github/workflows/host-rs.yml`).
2. WebGPU: replace Dawn with `wgpu` crate (biggest shrink).
3. Networking: quinn (WebTransport) + tungstenite (WebSocket) + reqwest (fetch).
4. Fibers/threads/atomics (tokio or keep C threading).
5. Remaining small modules: fs, time_js, ua, misc_imports, mailbox, opfs, vfs, text_input, deferred, host_info, embind, prepare, window_sdl, gl, http, fetch, websocket, webtransport, web_audio, atomics, futex, abort_debug, asm_const.

## Not started
- Full Rust port of import binding glue (~thousands of lines).