# Cross-compiling everything from `ubuntu-24.04`

The rewrite is built on **one** GitHub Actions runner, `ubuntu-24.04`, and
cross-compiled to every pinned target.  There is no macOS runner and no
Windows runner.  The workflow is `.github/workflows/rust.yml`.

## Target matrix

| Rust target | Toolchain on the Linux runner | Engine archive | Status |
| --- | --- | --- | --- |
| `x86_64-unknown-linux-gnu` | native `cc` | `engine-linux-x64-static-o3.tar.zst` | built + self-tested |
| `aarch64-unknown-linux-gnu` | `gcc-aarch64-linux-gnu` | `engine-linux-arm64-*` | host crates only; O0 pinned, not fetched |
| `x86_64-pc-windows-msvc` | `cargo-xwin` (MSVC CRT + SDK) | `engine-windows-x64-static-o3.tar.zst` | built (archive fetched) |
| `aarch64-apple-darwin` | `mbround18/setup-osxcross@v3` | `engine-macos-arm64-static-o3.tar.zst` | built (archive fetched) |
| `x86_64-apple-darwin` | `mbround18/setup-osxcross@v3` | `engine-macos-x64-*` | host crates only; O0/O3 pinned, not fetched |

The engine archive is not rebuilt on every Rust run.  The workflow downloads
the three pinned `engine-<platform>-static-o3.tar.zst` assets from the
`WASM_VERSION` release, checks each against its `deps/pins.env` SHA-256, and
extracts it to `build/engine-<platform>`.  Each cargo invocation points at that
directory with `WEBLOX_ENGINE_DIR`; `rust/crates/weblox/build.rs` then chooses
the target's whole-archive flag (`--whole-archive`, `-force_load` or
`/WHOLEARCHIVE`).  A local build without `WEBLOX_ENGINE_DIR` still looks in
`build/engine`, which is what the CMake host build produces.

The workflow still fetches only the three original O3 archives:
`ENGINE_LINUX_STATIC_O3_SHA256`, `ENGINE_WINDOWS_STATIC_O3_SHA256` and
`ENGINE_MACOS_STATIC_O3_SHA256`.  Since 2026-12-07 `deps/pins.env` also pins
`LINUX_ARM64` and `WINDOWS_ARM64` (O0 only; no O3 is published) and
`MACOS_X64` (O0 and O3), so a CMake host build on those targets now selects an
archive instead of failing configure.  `rust.yml` does not download them yet,
and skips the engine link for those targets.

**Consequence:** the Rust cross-compile matrix still links only the three
original targets; the other three have archives now but no download step.
`host-smoke` on those runners is the gate: it had been failing only because no
pin existed.  Do not describe them as supported until it is green.

## macOS from Linux

### Why an SDK is needed at all

Rustup ships a prebuilt `std` for `aarch64-apple-darwin` and
`x86_64-apple-darwin`, so `cargo build --target ...` compiles Rust to Mach-O
object files without any Apple SDK.  The SDK is needed at **link** time:

- the linker resolves `libSystem` symbols through Apple's `.tbd` stubs, not a
  regular `.so`;
- `wgpu` links Metal, `winit` links AppKit, `cpal` links CoreAudio; each
  `-framework` needs the SDK's framework stubs;
- C headers from `WC.h`'s includes (and any `cc` build later) come from the
  SDK's sysroot.

There is no native Rust-only switch for this.  The closest thing is Zig:
`zig cc`/`cargo-zigbuild` ships its own `libSystem.tbd` stubs and libc headers,
so a plain Rust binary that links **no frameworks** can be cross-linked from
Linux without an SDK.  That does not cover this host: `wgpu` (Metal), `winit`
(AppKit) and `cpal` (CoreAudio) are framework consumers.  `cargo-zigbuild`
also expects `SDKROOT` once frameworks are involved, exactly like osxcross.

### The SDK source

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

It does not export a C compiler.  The Rust workspace has one C file
(`weblox-engine/rt-shim.c`, the thread-local trap buffer), so `rust.yml` finds
`${triple}*-clang` under `$OSXCROSS_TARGET/bin` and exports
`CC_aarch64_apple_darwin` / `CC_x86_64_apple_darwin` for `cc`.  cargo-xwin sets
`CC_x86_64_pc_windows_msvc` itself.  Neither cross leg has run in Actions yet,
so those two builds are unverified.

First run of the action is about 9 minutes (it compiles the toolchain); the
action caches `osxcross/target` and the cargo registry.  Later runs reuse it.

**Licensing caveat, stated plainly:** the SDK is Apple-proprietary.  Using a
repackaged copy is common in CI but is not a licence Apple grants for
redistribution.  This is a CI convenience, not a statement that the SDK can
be vendored into the repository.  Do not commit the SDK or an SDK tarball.

### Bring your own SDK

`joseluisq/macosx-sdks` is only a mirror.  The supported alternative is to
extract `MacOSX13.3.sdk` from Xcode or the Command Line Tools you are licensed
to use, upload it as a private CI artifact, and point osxcross at that tarball
instead of the action's default URL.  The workflow does not do that today; the
SDK URL is an input to `setup-osxcross@v3`, so changing it is a workflow edit,
not a code change.  A macOS runner is the third option and deliberately not
used: the requirement is one Linux runner.

### Zigbuild, universal2 and ad-hoc signing

`cargo-zigbuild` does support `--target universal2-apple-darwin`: it builds
`x86_64-apple-darwin` and `aarch64-apple-darwin` and combines the two into one
Mach-O (confirmed in its README, not run in this repository).  It does **not**
remove the SDK requirement for this host.  `cargo-zigbuild` lists `SDKROOT` as
an input and sets `PKG_CONFIG_SYSROOT_DIR` from it for Apple targets; Zig's own
`libSystem.tbd` and libc headers only cover a binary that links no frameworks,
while `wgpu` (Metal), `winit` (AppKit) and `cpal` (CoreAudio) each need the
SDK's framework stubs.  Switching from osxcross would trade a cached, working
toolchain for the same SDK requirement, so it is not done.

A pre-packaged SDK downloaded from a public mirror is the same Apple-proprietary
artifact described above; downloading it does not change the licence position.
The first osxcross run is about 9 minutes and the action caches it, so the
workflow does not pay a from-source compile on every run.

Ad-hoc signing is real and runs on Linux: `rcodesign sign` (the
`apple-codesign` project) produces the same ad-hoc signature shape as
`codesign -s -`, and Apple Silicon needs at least an ad-hoc signature for an
arm64 Mach-O to execute.  It does **not** clear Gatekeeper.  A distributed
download still needs a Developer ID signature and notarization (Apple Developer
Program); `rcodesign` can do both with credentials.

The workflow installs pinned `rcodesign` 0.29.0 (x86_64 Linux musl, SHA-256
`dbe85cedd8ee4217b64e9a0e4c2aef92ab8bcaaa41f20bde99781ff02e600002`) and
ad-hoc signs `rust/target/aarch64-apple-darwin/release/weblox` after the
build.  `rcodesign verify` prints its own "known to be buggy" warning and
failed when tested on a re-signed Mach-O, so the workflow checks that
`rcodesign print-signature-info` reports `ADHOC` instead.  Notarization is not
done: it needs a Developer ID certificate and App Store Connect credentials,
which this repository does not have.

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
# native (build/engine is the CMake engine directory)
WEBLOX_ENGINE_DIR=build/engine \
  cargo build --workspace --release --manifest-path rust/Cargo.toml
rust/target/release/weblox --self-test

# linux arm64 (no engine archive pinned: host crates only)
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
  cargo build --release -p weblox-host -p weblox-gpu \
  --manifest-path rust/Cargo.toml --target aarch64-unknown-linux-gnu

# windows
WEBLOX_ENGINE_DIR=build/engine-windows-x64 \
  cargo xwin build --workspace --release --manifest-path rust/Cargo.toml \
  --target x86_64-pc-windows-msvc

# macOS: run the osxcross action first, then
WEBLOX_ENGINE_DIR=build/engine-macos-arm64 \
  cargo build --workspace --release --manifest-path rust/Cargo.toml \
  --target aarch64-apple-darwin
```

## What this does not cover

- **macOS x86_64 and Windows arm64 engine archives** are not pinned, so those
  host targets cannot link the engine yet; Linux arm64 and macOS x64 also have
  no archive, so the workflow builds only the host crates there.
- **`wgpu` feature parity** is measured on Vulkan (Linux) only so far.  Metal
  and DX12 compile in CI; running them is a separate validation.
- **`wasm2rs`** is not in this workflow.  The engine crate is still the
  wasm2c archive; see `docs/RUST-REWRITE.md`.
