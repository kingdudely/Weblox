# CI

Four GitHub Actions workflows cover the clean C host. They use only stock
CMake (3.20+), Python 3, `zstd` and a C11 compiler; the macOS leg also needs
`ld64.lld`, `generate-c.yml` needs a C++17 compiler because WABT is C++, and
the Windows leg installs the full OpenSSL development package for the
WebTransport stack.
Dawn is not built in CI: `host-smoke.yml` and `build-host.yml` download the
pinned `native-dawn` prebuilt described under [Dawn prebuilt](#dawn-prebuilt)
below.

## Pinned runner images

Every job names an image instead of `-latest`: `ubuntu-24.04` (LTS),
`macos-15` (arm64) and `windows-2022` (Windows Server 2022, VS 2022). The
labels moved during 2026: `ubuntu-latest` is 26.04 (migration
2026-10-19...2026-11-19), `macos-latest` is macOS 26 arm64, and
`windows-latest` is Windows Server 2025 with VS 2026. A pin makes the next
move a deliberate change with a measured run instead of a silent toolchain
swap in the middle of an engine build. The last green runs used the floating
labels, so the first run on the pinned images is their measurement; record
each leg's duration and compiler versions from that run before updating the
tables below.

## `host-smoke.yml`

Portability gate for Linux, Windows and macOS. Runs on `workflow_dispatch`,
`workflow_call`, and pushes to `main` that touch CMake sources, `cmake/`,
`data/`, `deps/`, `src/`, `tools/`, `.github/actions/` or the workflow itself.
Permissions are read-only and runs for the same ref are serialized without
cancelling a running matrix: new pushes queue instead of killing the current
run.

A three-leg matrix (`fail-fast: false`, `bash` shell) verifies the toolchain,
then runs configure, build and `ctest` as separate steps. The check lives in
`.github/actions/verify-toolchain` and is shared by every leg, so a new tool
requirement is added once; it installs `zstd` and, on Windows, the full
OpenSSL development package only when absent, and requires CMake >= 3.20.
Hosted Windows images have shipped OpenSSL as the light install (runtime
DLLs in `system32`, no headers; `actions/runner-images#371`, `#7283`), so
the action checks for `include/openssl/ssl.h`; when it is absent it installs
the full Chocolatey `openssl` package pinned as
`OPENSSL_WINDOWS_CHOCO_VERSION` in `deps/pins.env` and exports
`OPENSSL_ROOT_DIR`, which `FindOpenSSL` reads from the environment.
The macOS leg passes `install-lld: 'true'` because the static link needs
`ld64.lld`; see [`docs/ENGINE.md`](ENGINE.md#linking-on-macos) for
why.  All three legs use the default O3. The macOS O3 asset downloaded on
2026-12-06 is **93,171,132 B** / `17f35…`; its `WC.h` matches
`WC_H_SHA256`, and `deps/pins.env` was updated after the old `9562…` pin
failed the host-smoke hash check.  CMake still falls back to the next
published level (O2, O1, then O0) when a platform has no O3, never to an
unpinned bundle.  That fallback goes *down*: requesting O2 when only O0 and O3
exist selects O0, not O3.  Measured 2026-12-04: the `macos-15` leg of build-engine run
47435430012 acquired a runner and started its steps (it then skipped because
the dispatch selected `platforms=linux-x64`), unlike the macOS leg of run
47145531396, which was cancelled before starting.  Whether the pinned
`macos-15` image, rather than `macos-latest`, is the reason is not proven. Apart from that Windows toolchain install, no distro packages are
installed for libraries: `cmake/Dependencies.cmake` builds pinned curl and
SDL3 source tarballs when system packages are unavailable. Each step tees its output into
`ci-logs/`; the logs are uploaded as an artifact on failure. Before configuring,
the job regenerates `data/meta.json` from `data/WebClient.fsindex.txt` and fails
if the committed file differs, so a stale asset size fails the change that made
it stale instead of surfacing at boot. Every leg consumes the same prebuilt
static archive; no leg compiles the engine.

Host coverage is three legs: `ubuntu-24.04` (linux-x64), `windows-2022`
(windows-x64) and `macos-15` (macos-arm64); `build-host.yml` packages the same
three. `build-engine.yml` has six legs (linux-x64, linux-arm64, macos-arm64,
macos-x64, windows-x64, windows-arm64), but there is no host smoke or host
package leg for linux-arm64 or macos-x64. CMake supports those targets; they
were not built here.

On 2026-12-06 the first run against the datagram change failed Ubuntu and
Windows at `src/webtransport.c:2229` because `wt_dgram_log` sat inside the TLS
guard; it is now unconditional. macOS failed earlier, at configure, on the
stale archive hash. All three are failures the matrix is meant to catch.
Source mode (`-DWEBLOX_ENGINE_MODE=source`) remains the validation path for
generated-C changes; `WEBLOX_ENGINE_OPT=auto` (the default) gives it O0.
`prebuilt` uses the same option to select `engine-<platform>-static-o0` or
`-static-o3` (auto picks O3), so the 0.749 debug host links the published O0
archive instead of recompiling 2.3 GB of C. Shipped bundles are built at O3 by
`build-engine.yml`. A passing test prints
`SMOKE_OK`. No leg sets `continue-on-error`: a green run means Linux and
Windows passed.

`SMOKE_OK` only proves that the engine instantiates; it never joins. The
joined-client check is `tools/dm_smoke.py` (join, schema, DataModel, non-black
frame). It is deliberately **not** a CI leg: it needs a real session cookie,
which is never committed, and the browser client cannot be authenticated from a
hosted runner. Run it locally before a release or after a transport change:

```
WC_COOKIE_FILE=$HOME/mizg.txt python3 tools/dm_smoke.py
```

### macOS runner acquisition

The macOS leg is in the same matrix. Between 2026-11-02 and 2026-11-05 GitHub
cancelled hosted macOS jobs after the scheduler's **15-minute assignment
timeout**, before any step ran (`actions/runner#4833`, community discussion
#211885; annotations "The job was not acquired by Runner of type hosted" and
"Due to capacity constraints, jobs targeting macOS arm64 runners may
experience longer queue times"). It hit arm64 and Intel labels alike, so
changing the label did not move a job to a healthy pool. Run 46462624951 is the
in-repo example: job `142002685353` was queued at 16:30:16 with an empty
`runner_name`, cancelled at 16:45:16, and the run concluded `failure` while
Linux (1 m 41 s) and Windows (3 m 57 s) had passed.

That was a capacity outage, not a property of a shared matrix — splitting the
leg into `host-smoke-macos.yml` moved the red run, it did not prevent it. A
fresh three-leg probe on 2026-11-30 23:09Z (run `46533923261`) acquired all
three runners within a second and passed, so the legs are one matrix again. The
merged matrix's first push run (`46539471592`, `a373789`, 2026-11-30 23:45:50Z)
acquired all three immediately and finished in 3 m 49 s: ubuntu 1 m 16 s, macOS
1 m 47 s (ahead of Windows), windows 3 m 45 s.

The `test-macos-matrix` probe was a temporary branch workflow. Its file is on no
branch now, but the Actions registration outlived the branch and still appears
in the API; it is disabled (`disabled_manually`) and is not a live workflow.

A macOS leg cancelled with an empty `runner_name` and zero steps is
infrastructure: re-run it with `gh run rerun <run-id> --failed`. Do **not**
silence it with `continue-on-error` — the platform is supported, and a genuine
macOS regression must red the gate.

The slower macOS failure is the compile itself. Run `47564885723`'s
`macos-arm64` job was cancelled at **6 h 0 m 18 s** with the annotation `The job
has exceeded the maximum execution time of 6h0m0s`, after 17 of 35 TUs.
`timeout-minutes: 360` equals GitHub's per-job ceiling, so there is no headroom
to raise; a macOS leg must fit in 6 h. That is why the macOS compile uses
Homebrew LLVM 18.1.8 instead of Apple clang, and why the timings artifact now
also carries `compiler.txt` with the `clang --version` that produced the
archive. That switch was measured on 2026-12-06 (run `47599723403`): all 35
units in **4 h 23 m 45 s**, `WC_0.c` **13,491 s**, leaving 1 h 36 m under the
cap. The same compiler on `macos-15-intel` did `WC_0.c` in 10,654 s, so the
remaining gap to Linux is the hosted macOS runner; see
[`ENGINE.md`](ENGINE.md#build-cost).

## `generate-c.yml`

Reusable (`workflow_call`) and manual (`workflow_dispatch`). It checks whether
`generated-c.tar.zst` exists on the Release named by `WASM_VERSION`; if it does,
the job is a no-op. Otherwise it:

1. downloads `WebClient.wasm` from the CDN and verifies `WASM_SHA256`;
2. runs `tools/gen_engine.sh`, the same one command a maintainer runs. It
   configures `tools/wasm2c/CMakeLists.txt`, whose FetchContent verifies
   `WABT_SOURCE_SHA256` and applies `tools/patches/*.patch` with `patch(1)`
   relative to the extracted tree. Do not switch this back to `git apply`:
   FetchContent extracts WABT inside the Weblox worktree, so `git apply`
   resolves paths against the wrong root and can report success without
   changing anything. That bug skipped all three patches on 2026-12-02 and
   made 0.749's `memory.atomic.wait32` hit the writer's `UNIMPLEMENTED` case;
3. translates it, then **fails unless the generated `WC.h` hashes to
   `WC_H_SHA256`** and exactly 32 translation units were produced;
4. packages a deterministic archive (`tar --sort=name`, fixed mtime and
   ownership), checks the compressed bundle against `GENERATED_C_SHA256`, and
   uploads `generated-c.tar.zst`. Without normalization the same generated
   code produced a different hash on every run (measured `cfed6d03` then
   `803ec4ba`), so the pin could never match a fresh generation.

`workflow_dispatch` only appears for a workflow Actions has indexed, which means
one that exists on the default branch. Since 2026-12-05 that is `main`, so a
standalone dispatch of this file works. Before the flip it did not: the default
was `main`, which has no `.github` directory at all. The other route still
works — delete `generated-c.tar.zst` from the Release and run
`build-engine.yml`, whose `generate_c` job recreates it before the matrix
starts.

The `WC.h` check is the gate: a generator, patch or pin mismatch changes the
header, and the job fails instead of publishing a bundle that cannot link
against the pinned header. The bundle check is a second, narrower gate: the
compressed hash is what CMake verifies for `WEBLOX_ENGINE_MODE=source`, so a
changed zstd build fails here with the new hash named instead of breaking every
consumer later. `force` regenerates an existing asset. `tools/gen_engine.sh`
prints configure, generator-build and translation times separately, so a
runner run records all three. Measured on a Linux x86-64 dev machine: 39 s to
build the generator, 47 s to translate, 32 TUs, ~2.3 GB. The 0.749 run
(`46932993883`) measured **20 s** of translation and **2,409,937,745 B** in 32
units; deterministic packaging took **419 s**. `WC.h` is
`5f58ea91…` and the reproducible bundle is `683533f2…`.

## `build-engine.yml`

Manual (`workflow_dispatch`) builder for the prebuilt engine bundles. Inputs:

- `opt` — optimisation level for the generated C (default `O0`; dispatch
  `O3` for a release asset).
- `force` — overwrite assets that already exist on the Release (default false).
- `debug` — embed generated-C line tracing in a Linux bundle.
- `publish` — upload the bundle (default true). Set `publish=false` to compile
  and time a bundle without touching the pinned asset; this is the measurement
  mode for `opt=O3`.
- `wc0_opt` — optimisation for `WC_0.c` only (default empty, i.e. same as
  `opt`). The name carries the variant
  (`engine-<platform>-static-o3-wc0o0.tar.zst`), so a demoted unit can never
  replace a pinned all-O3 asset. Measured with `opt=O3 wc0_opt=O0
  publish=false` (run `46713292685`): 43 m 59 s on linux-x64 and 29 m 56 s on
  windows-x64.
- `platforms` — comma-separated subset of
  `linux-x64,linux-arm64,macos-arm64,macos-x64,windows-x64,windows-arm64`
  (default `all`). A leg outside the list exits in its second step and uploads
  no `timings-<platform>` artifact, so a skipped leg cannot be mistaken for a
  measurement.

Before the toolchain step, each matrix leg resolves the target asset name and
looks it up on the Release. If it is already published and `force` is not set,
all compile, archive and package steps are skipped. Without that check a
re-dispatch at an already-published opt recompiled the whole engine (17 min at
O0, 4 h at O3) only to skip the upload at the end.

The concurrency group is `build-engine-<publish>`, so publishing runs still
serialize but a `publish=false` measurement can run beside them. GitHub keeps
only one *pending* run per group: dispatching a second one cancels the first
even with `cancel-in-progress: false`. That cancelled O2 run `47602999903`
when the six-leg matrix run was dispatched seven minutes later.

There is no `push` trigger. A push run carries no inputs, so it would default
to `opt=O0` and `publish=true` and could publish a development bundle; the
three push runs measured on 2026-11-30 were also all `cancelled` with zero jobs
while queued behind an in-flight dispatch. Use `workflow_dispatch`.

A `generate_c` job calls `generate-c.yml` first (`needs:`), so a missing
`generated-c.tar.zst` is generated and verified before the matrix starts. There
is no separate `prepare` job: each job resolves the Release through the shared
`.github/actions/engine-release` action, so the tag logic exists once and a
missing Release is created idempotently. The three-platform matrix then
downloads the asset, verifies its compressed hash and **re-checks the extracted
`WC.h` against `WC_H_SHA256`**; there is no unpinned `ci-local-wasm2c-generated`
fallback any more. It compiles the generated `WC_*.c` together with the
vendored WABT runtime and pinned SIMDE headers in parallel, then archives them
into `engine-<platform>-static-<opt>.tar.zst`. The opt level is part of the name
so a rebuild cannot silently replace a pinned asset. The bundle is uploaded to
the Release named by `WASM_VERSION` with three retries and an idempotent skip
when the asset already exists (unless `force` is set). A concurrency group
prevents two runs from racing on the Release asset endpoints.

Each compile is timed individually. The step prints the ten slowest translation
units and the totals, and uploads the full list as `timings-<platform>`
(retained with the run even when the build fails). Each line is
`<seconds> <bytes> <file>`, so a slow unit can be compared with its size
instead of guessed at. A bare
`wait` returns success when a parallel child fails, so the loop waits on every
pid explicitly and the job fails on the first bad TU instead of archiving an
incomplete object set. The archive step checks that `rt-wasm-rt-impl.o` is in
the library, because the host links the archive only and the runtime has no
other carrier.

### Compile cache

Each matrix leg wraps the compiler in `ccache`. The key is
`ccache-<platform>-<opt><variant>-<ccache version>-<hash of deps/pins.env and
tools/make_overlay.py>`. A client update changes `WC_H_SHA256` in
`deps/pins.env` and therefore starts cold by design. A runtime-only change
(`deps/wabt/`) leaves all 32 generated TUs byte-identical, which is the case
the cache exists for. The compiler is not a key input: `compiler_check=string`
puts its identity into every object's hash, so a compiler upgrade misses each
object instead of returning one built by a different compiler.

`max_size` is 1.5 GB per platform, so the six platforms and both opt levels
exceed the 10 GB per-repository Actions cache limit; overflow evicts
oldest-first and costs time, never correctness. `CCACHE_NOHASHDIR` keeps the
checkout path out of the hash, and the absolute `-ivfsoverlay` path is stable
on hosted runners. A cache hit shows as roughly 0 s in the timings artifact, so
the `ccache stats` block at the end of **Compile engine objects** is the record
of hit rate; a run without it did not use the cache. The package is installed
from apt, Homebrew or Chocolatey on the hosted image, and a missing `ccache`
fails the step rather than silently compiling uncached.

If `force` is used, the new archive bytes change: update the corresponding
`ENGINE_*_SHA256` value in `deps/pins.env` in the same commit, otherwise host
downloads will fail hash verification.

The package leg builds with `-DWEBLOX_DAWN_PREBUILT=ON`. The SDK now carries
the pinned Dawn library (`libwebgpu_dawn.*`, or `webgpu_dawn.lib` plus DLLs on
Windows) and `weblox.pc` adds `-lwebgpu_dawn`; the archive's `wgpu*` references
are expected and resolve from the same prefix. The runnable binary is linked
with an `$ORIGIN`/`@loader_path` rpath and ships the shared library beside it,
so the bundle needs no `LD_LIBRARY_PATH`. `host-smoke` uses the same default and
proves the link separately.

## `build-host.yml`

Packages the host in the shapes described in `docs/RELEASE.md`. Manual
(`workflow_dispatch`) and reusable (`workflow_call`); there is no tag trigger and
no host tag. The three-leg matrix uses the shared `verify-toolchain` action
and the same `data/meta.json` freshness check as `host-smoke`, configures with
`CMAKE_INSTALL_PREFIX` pointed at a staging directory (the `.pc` bakes it),
builds, runs `ctest`, installs and packages the result.

The build is deliberately the shipping configuration, not the smoke one:
Dawn is ON, `WEBLOX_USE_SYSTEM_DEPS=OFF` builds the pinned SDL3 and curl
sources (so the bundle does not depend on the runner), and
`WEBLOX_SDL3_CONSOLE=OFF` gives SDL3 a real X11/Wayland/macOS/Win32 video
backend. The Linux leg installs the X11, Wayland, EGL/GLES and audio
development headers those backends need. `host-smoke` keeps the console-only
path, so it stays fast and needs no distro packages.

Each leg also extracts its own `weblox-<platform>.tar.zst` under `$RUNNER_TEMP`
and runs `--self-test` from `/`, requiring `SMOKE_OK`, a `SELFTEST meta=` path
inside that extracted directory, and a non-`unknown` `--version` commit. That is
the step that checks the package rather than the build tree.

Publishing: a `workflow_dispatch` with `publish=true` runs a final `publish`
job that collects the three matrix artifacts and attaches every `.tar.zst` to
the **engine** tag named by `WASM_VERSION` in `deps/pins.env`. The job refuses
to create the Release, checks that every archive's `meta.json` names that pin
and is not dirty, then uploads with `--clobber` (host archives are replaceable;
engine archives are not). A dispatch without `publish` only uploads workflow
artifacts, so it cannot publish by accident.

Each leg checks the installed package rather than the source tree: it copies
`WC.h` into the staging prefix (the engine is a separate package), compiles a
consumer that includes `<weblox/prepare.h>` from the installed headers alone,
requires `weblox.pc` to name both archives with the engine first, and requires
it to name the Dawn backend.

**`pkg-config` on `windows-latest` is Strawberry Perl's shim, not a working
`pkg-config`.** It aborts before printing anything — `Can't locate Pod/Usage.pm
in @INC` — so the Windows leg cannot ask it for `--cflags` or `--libs` (run
`46724328101`). It reads `weblox.pc` as text and compiles the consumer with the
`-I` paths the file would have printed. Do not add a `pkg-config` dependency to
a Windows leg and expect it to work.

The archive check matches the stems `webloxengine` then `webloxhost`, not
`libwebloxengine`: Windows drops the Unix `lib` prefix (`webloxengine.lib`).
The packaging glob is `*webloxhost.*` for the same reason — `libwebloxhost.*`
failed the Windows leg twice (runs `46736841983`, `46740874826`).

The freshness check also caught the line-ending split: `Path.write_text`
emitted CRLF on Windows while `.gitattributes` checks the file out with LF,
so the Windows leg of host-smoke run `47532587605` failed the comparison. The
generator now writes bytes and always emits LF.

The full consumer **link** is a local Linux check, not a CI one. The runners
build SDL3 and curl from source, so a link through the `.pc` would resolve
`-lSDL3`/`-lcurl` against those static archives and fail on their own transitive
dependencies — testing the SDK layout rather than this package. The link is
verified on Linux against system SDL3/curl/OpenSSL (`docs/HOST-PARITY.md`).

Measured on run `46741730868` (`027341d`), before the Dawn/GUI change:
linux-x64 3 m 26 s, windows-x64 6 m 07 s and macos-arm64 7 m 23 s (after a
5-minute queue). The host tarballs were 236,507 B / 249,707 B / 225,832 B and
the pre-linked binary tarballs 98,911,458 B / 100,509,135 B / 131,847,934 B.

Measured on run `47535516860` (`f03e0ec`, 2026-12-05), the Dawn + GUI shipping
configuration: linux-x64 5 m 05 s, windows-x64 7 m 04 s and macos-arm64
5 m 51 s. Host tarballs: 5,291,852 B / 9,997,260 B / 1,984,405 B. Runnable
tarballs: 139,285,135 B / 147,413,472 B / 130,173,567 B; zips: 188,842,229 B /
201,682,345 B / 180,618,915 B. The Windows SDK includes the three Dawn DLLs
(`webgpu_dawn.dll`, `dxcompiler.dll`, `dxil.dll`) and the four VC++ runtime
DLLs (`msvcp140.dll`, `msvcp140_atomic_wait.dll`, `vcruntime140.dll`,
`vcruntime140_1.dll`) in `lib/`; without them it was only 338,199 B and could
link but not run. The macOS leg re-signs the `install_name_tool`-edited binary
and dylib and requires `codesign --verify` to pass. The exact Linux tarball was
extracted under `/tmp` and run from `/tmp`: exit 0, `EXPERIENCE JOINED`, `[gpu]
shaders=84 pipelines=15 command_buffers=15 draws=404 presents=15` after 20 s.

## Hash pinning

`deps/pins.env` is the single source of truth for every download. CMake reads
`WASM_VERSION`, `ENGINE_LINUX_STATIC_SHA256`, `ENGINE_MACOS_STATIC_SHA256`,
`ENGINE_WINDOWS_STATIC_SHA256`, `WC_H_SHA256`, `GENERATED_C_SHA256`,
`SIMDE_SHA256`, `WABT_VERSION` and `WABT_SOURCE_SHA256`, `CURL_SHA256`, `SDL3_SHA256`,
`YYJSON_SHA256` and `MINICORO_SHA256`, plus `DAWN_VERSION`/`DAWN_SHA256`,
`NATIVE_DAWN_VERSION` and the six platform `NATIVE_DAWN_*_SHA256` values,
`NGTCP2_VERSION`/`NGTCP2_SHA256`, `NGHTTP3_VERSION`/`NGHTTP3_SHA256` and
`SFPARSE_VERSION`/`SFPARSE_SHA256` (nghttp3's git submodule).
`cmake/FetchAsset.cmake` passes each hash to
`file(DOWNLOAD ... EXPECTED_HASH SHA256=...)`, so a tampered or stale asset is
rejected before it is unpacked. `build-engine.yml` applies the same rule to
the generated-C bundle and SIMDE tarball with an explicit SHA-256 check before
use. Nothing is trusted based on the URL alone.

## Optional native backends

`cmake/Dependencies.cmake` fetches the pinned ngtcp2 and nghttp3 tarballs with
the curl + `file(SHA256)` + `FetchContent SOURCE_DIR` pattern used for curl and
SDL3. It configures each once into `${build}/assets/<name>-build` with
`ENABLE_LIB_ONLY=ON`, `ENABLE_STATIC_LIB=ON`, `ENABLE_SHARED_LIB=OFF` and
`BUILD_TESTING=OFF`, then links the resulting archives once into `weblox`.
`WEBLOX_HAVE_NGTCP2`, `WEBLOX_HAVE_NGHTTP3` and `WEBLOX_HAVE_NGTCP2_TLS` are
defined only when the corresponding archive is actually linked; a failed
download, failed nested build or missing TLS provider leaves the original
no-op logging path and the smoke test intact. OpenSSL is the only TLS
provider, on all three platforms: with development files present,
`libngtcp2_crypto_ossl` supplies the QUIC handshake. Hosted Windows images
have shipped only the light runtime, so `verify-toolchain` installs the full
package as above. Without OpenSSL the original no-op logging path remains and
the smoke test still passes; the stack stays optional for consumers.
**Corrected 2026-12-04:** it is not present on every leg.  Host-smoke run
47435423468 compiled the Linux leg with the QUIC backend absent (`wt_conn.qc`
and `NGTCP2_QLOG_WRITE_FLAG_FIN` were undeclared), while the Windows leg
compiled the QUIC code without OpenSSL and failed only at the unguarded keylog
callback.  The host must compile with any subset; the guards now do.

### Dawn prebuilt

Dawn is pinned at commit `1e975e28f98a0285e44150a7f64b3bb89f27c719`
(`DAWN_VERSION`) and shipped as the `native-dawn` v0.1.6 prebuilt. CMake
downloads the platform archive, verifies its SHA-256, checks the `version`,
`target` and `dawn` fields in the archive's `build.json`, and links the
library. `WEBLOX_DAWN_PREBUILT=OFF` restores the no-op path; explicit
`WEBLOX_DAWN_INCLUDE_DIR` / `WEBLOX_DAWN_LIBRARY` still win.

The from-source `build-dawn.yml` was deleted. Six attempts at it took
13m43s–25m14s each (**2h05m34s** of measured job time) and never produced a
usable library for this pin. The only linkable artifact came from the older
`2dc7e645…` pin: tar 2,947,153 B, library 9,939,672 B, 311 exports, and it
crashed against the new headers. The prebuilt was available before those
attempts. See [`docs/DAWN.md`](DAWN.md) for the archive table and every run.

A real WebGPU backend is enabled when `WEBLOX_DAWN_PREBUILT=ON` (the default)
or when an explicit `webgpu_dawn` library and `webgpu/webgpu.h` are given; that
defines `WEBLOX_HAVE_DAWN`. Native-window surfaces are compiled when a CMake
compile probe finds the platform descriptor in the installed header (on by
default, `-DWEBLOX_DAWN_SURFACE=OFF` to disable).

`webgpu.c` implements a real Dawn instance, adapter and device with the WebGPU
C API and forwards known names from `webgpu_dispatch()` to real Dawn functions.
`webtransport.c` implements QUIC connect, TLS/ALPN `h3`, certificate pin
verification from `joinScript`, an HTTP/3 CONNECT stream, stream DATA in both
directions, DATAGRAM send/receive and close, all guarded by SDL3 (timers) and
guarded platform socket headers.

The CONNECT response is validated: `:status` is captured by `recv_header` and
must be 2xx, otherwise `rbx_wasm_rna_on_connect_error` fires with code `-4` and
the status is logged. DATAGRAM completion comes from ngtcp2's
`ack_datagram`/`lost_datagram` callbacks, keyed by the guest's `(hi, lo)` id, so
`on_datagram_acked` no longer fires merely because the packet was written.
Remaining `WT_TODO` item: unsolicited engine stream IDs are tracked but not
mapped to new QUIC bidi streams. It does not affect transport setup or the smoke
test. The whole QUIC/h3 path only compiles when the pinned ngtcp2/nghttp3
archives are fetched, so a default build does not cover it — verify changes
against `build-static`, which has them.

GLES dispatch resolves every imported `gl*` symbol through
`SDL_GL_GetProcAddress` (or GLAD when built), queries real context attributes,
and returns invalid GL values rather than fabricated capabilities when an entry
point is missing.

## Pinned runner images, measured

`build-engine.yml` keeps `fail-fast: false`, and Publish is a per-job step, so
a leg that dies does not cancel or block the others: run `47445526632` lost its
linux-x64 runner but macOS still published `engine-macos-arm64-static-o3.tar.zst`
and Windows republished O3.  Re-running only the failed platform
(`platforms=linux-x64`) is enough to finish the set, and did: run `47473647819`
published Linux O3 in 2 h 6 m 46 s (03:30:52Z -> 05:37:38Z) while the macOS and
Windows legs skipped in 5 s and 15 s.

The matrices run `ubuntu-24.04`, `macos-15` (arm64) and `windows-2022`;
`generate-c.yml` uses `ubuntu-24.04`. On those images `host-smoke` run
`47179252908` (2026-12-03) failed on Linux and Windows with the stale O3
engine hash (`db58dcae…`, the 1ef archive) because the branch still pinned
the old value: `FetchAsset.cmake` rejected the download before unpacking.
That is the intended failure mode for a partial bump, not a runner problem.
The macOS leg was cancelled before starting (no runner), same as the macOS O3
leg of `build-engine` run `47145531396`.

The runner label pins the OS image, and the image decides `clang`. It is not
pinned, so treat a label bump as a codegen bump until `verify-toolchain` checks
a version. Archive size does not measure that: Linux O3 archives built by the
same clang 18.1.3 a few hours apart came out at 126,355,803 B and 97,508,779 B
for the same module
([`docs/ENGINE.md`](ENGINE.md#the-toolchain-is-not-pinned)).

On Windows the same run printed `ngtcp2 TLS backend unavailable; connect()
reports an error` while configuring the nested ngtcp2, so the Windows host
has no WebTransport TLS backend even though `build-engine` succeeded there.
Treat Windows WebTransport as untested until that configure line changes.

## `wasm2rs-spike.yml`

Manual (`workflow_dispatch`) measurement for the engine switch in
[`WASM2RS-SWITCH.md`](WASM2RS-SWITCH.md).  It downloads `WebClient.wasm` from
the same pinned URL as `generate-c.yml` and verifies `WASM_SHA256`, installs
wasm2rs from `WASM2RS_REPO` at `WASM2RS_REV` (`deps/pins.env`, overridable by
input), transpiles with `--named-imports --named-exports`, then runs
`cargo check` (G2), optionally `cargo build --release`, generates the
331-import host with `tools/gen_wasm2rs_host.py`, and runs constructors plus
one turn (G3).  It uploads logs and sizes only, never the 2.1 GB crate.  G1 is
measured (18.2 s, 720.5 MiB, 2.1 GB in 926 files); G3 records the first
unimplemented host import rather than passing or failing the job.
