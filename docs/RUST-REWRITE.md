# Pure-Rust rewrite

Status: scaffold + first port landed on `host-rs-experimental`.  Branch only;
`main` stays on the C host.  The old `host-rs/` crate (C modules through
`cc`) is **reference only** and is not the future.

## Goal

Replace the C host with a pure-Rust host, built and cross-compiled from one
`ubuntu-24.04` runner.  "No keeping" means a module is ported by moving its
behaviour into `rust/`, not by wrapping the C file.  The only C left in the
process is the wasm2c engine archive, and that is temporary until
[wasm2rs](https://github.com/hirosassa/wasm2rs) can replace it.

## Workspace

```
rust/
  Cargo.toml                  workspace
  rust-toolchain.toml         stable + rustfmt + clippy
  crates/
    weblox/                   binary: CLI, logging, startup
    weblox-host/              guest memory, import layer, host modules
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

`weblox --self-test` prints `SMOKE_OK mem=4096` from the Rust memory view.
It is a unit-level gate, not a replacement for the engine smoke test yet.

## Migration phases

1. **Scaffold + cross-compile** (landed).  One Linux runner builds Linux x64,
   Linux arm64, Windows MSVC and both macOS arches.  See
   [`CROSS-COMPILE.md`](CROSS-COMPILE.md).
2. **ABI layer.** Generate Rust `w2c_env_*` definitions from the pinned
   `WC.h` and link the wasm2c archive behind an `engine` feature.  This is the
   point where `--self-test` can run the real module.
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
  SDK is downloaded in CI, never committed.
