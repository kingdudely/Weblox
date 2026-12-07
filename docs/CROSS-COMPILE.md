# Cross-compiling everything from `ubuntu-24.04`

The rewrite is built on **one** GitHub Actions runner, `ubuntu-24.04`, and
cross-compiled to every pinned target.  There is no macOS runner and no
Windows runner.  The workflow is `.github/workflows/rust.yml`.

## Target matrix

| Rust target | Toolchain on the Linux runner | Engine archive | Status |
| --- | --- | --- | --- |
| `x86_64-unknown-linux-gnu` | native `cc` | `engine-linux-x64-static-o3.tar.zst` | built + self-tested |
| `aarch64-unknown-linux-gnu` | `gcc-aarch64-linux-gnu` | `engine-linux-arm64-*` | **no pin** |
| `x86_64-pc-windows-msvc` | `cargo-xwin` (MSVC CRT + SDK) | `engine-windows-x64-static-o3.tar.zst` | built |
| `aarch64-apple-darwin` | `mbround18/setup-osxcross@v3` | `engine-macos-arm64-static-o3.tar.zst` | built |
| `x86_64-apple-darwin` | `mbround18/setup-osxcross@v3` | `engine-macos-x64-*` | **no pin** |

The pinned archives are the ones in `deps/pins.env`:
`ENGINE_LINUX_STATIC_O3_SHA256`, `ENGINE_WINDOWS_STATIC_O3_SHA256` and
`ENGINE_MACOS_STATIC_O3_SHA256`.  The addresses are selected per target in
`CMakeLists.txt` (`LINUX`, `WINDOWS`, `MACOS`); `LINUX_ARM64`, `MACOS_X64`
and `WINDOWS_ARM64` have no pin yet, so a target whose archive is missing
fails the configure instead of silently picking the wrong slice.

**Consequence:** the cross-compile matrix can build and link only the targets
whose engine archive exists.  Linux arm64, macOS x64 and Windows arm64 are
"unknown" until `build-engine` publishes those archives.  Do not describe
them as supported before that.

## macOS from Linux

Apple does not ship the macOS SDK in a redistributable form.  The CI uses
[`mbround18/setup-osxcross@v3`](https://github.com/mbround18/setup-osxcross),
which builds [osxcross](https://github.com/tpoechtrager/osxcross) and
downloads a repackaged SDK from the public
[`joseluisq/macosx-sdks`](https://github.com/joseluisq/macosx-sdks) release.
The workflow pins SDK `13.3`, which contains both `x86_64` and `arm64`
slices.

The action sets:

- `CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER`
- `CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER`
- the matching `*_RUSTFLAGS` (`-undefined dynamic_lookup`)
- `OSXCROSS_TARGET`

First run of the action is about 9 minutes (it compiles the toolchain); the
action caches `osxcross/target` and the cargo registry.  Later runs reuse it.

**Licensing caveat, stated plainly:** the SDK is Apple-proprietary.  Using a
repackaged copy is common in CI but is not a licence Apple grants for
redistribution.  This is a CI convenience, not a statement that the SDK can
be vendored into the repository.  Do not commit the SDK or an SDK tarball.

## Windows from Linux

`cargo-xwin` downloads the Microsoft CRT and Windows SDK and drives
`clang-cl` + `lld-link`.  It requires accepting the Microsoft SDK licence;
the workflow runs it non-interactively inside CI.  The exact command is:

```sh
cargo xwin build --workspace --release \
  --manifest-path rust/Cargo.toml \
  --target x86_64-pc-windows-msvc
```

`cargo xwin` is installed with `taiki-e/install-action`.

## Linux arm64 from Linux

```sh
sudo apt-get install -y gcc-aarch64-linux-gnu
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
  cargo build --release --target aarch64-unknown-linux-gnu
```

## Reproduce the whole matrix

```sh
# native
cargo build --workspace --release --manifest-path rust/Cargo.toml
rust/target/release/weblox --self-test

# linux arm64
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
  cargo build --workspace --release --manifest-path rust/Cargo.toml \
  --target aarch64-unknown-linux-gnu

# windows
cargo xwin build --workspace --release --manifest-path rust/Cargo.toml \
  --target x86_64-pc-windows-msvc

# macOS: run the osxcross action first, then
cargo build --workspace --release --manifest-path rust/Cargo.toml \
  --target aarch64-apple-darwin
```

## What this does not cover

- **macOS x86_64 and Windows arm64 engine archives** are not pinned, so those
  host targets cannot link the engine yet.
- **`wgpu` feature parity** is measured on Vulkan (Linux) only so far.  Metal
  and DX12 compile in CI; running them is a separate validation.
- **`wasm2rs`** is not in this workflow.  The engine crate is still the
  wasm2c archive; see `docs/RUST-REWRITE.md`.
