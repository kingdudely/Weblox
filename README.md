# Weblox — C host

A clean, portable C11 host for the wasm2c-generated Roblox WebClient engine.
No browser, no C++, no Rust, no generated-source edits.

`main` is the default branch and the C host. `isolated-web-app` holds the older
Isolated Web App build under an unrelated history (root `7a9000c`, no merge
base with this one); it is not built and CI does not target it.

## Build

Requires CMake 3.20+, `zstd`, Python 3 and a C11 compiler. WebTransport is
ngtcp2 + nghttp3 + OpenSSL on every platform; OpenSSL development files are
optional for the host (without them the transport stays on its logging no-op
path) and CI installs them on Windows.

```sh
cmake -S . -B build
cmake --build build -j
ctest --test-dir build --output-on-failure
```

CMake reads `deps/pins.env`, downloads the pinned engine bundle and `WC.h` from
the Release named by `WASM_VERSION`, verifies SHA-256, and generates the import
stubs from `WC.h`.  All three `host-smoke` legs use the default O3; the macOS
O3 archive was published on 2026-12-05 and pinned, so no platform falls back
to O0.  See [`docs/CI.md`](docs/CI.md#host-smokeyml). It also downloads the pinned `native-dawn` v0.1.6 prebuilt,
verifies its SHA-256, and links it; `-DWEBLOX_DAWN_PREBUILT=OFF` is only for
bisecting a build without WebGPU. A passing smoke test prints `SMOKE_OK`.

### Run a downloaded bundle

`build-host` publishes one archive per platform, `host-<platform>.tar.zst` (the
SDK) and `weblox-<platform>.tar.zst` (the runnable client). Both are `.tar.zst`
and both are attached to the engine tag the host was built against; there is no
host version and no host tag. Each extracts to a single directory holding the
executable, its shared libraries and `data/meta.json`. Run the executable; the
working directory does not matter.

```sh
tar --zstd -xf weblox-linux-x64.tar.zst
./weblox-linux-x64/weblox --place-id 1818
```

The option names are the ones `~/Boblox` and `~/Rum` use:

| Option | Meaning |
| --- | --- |
| `--place-id N` | place to join (default `189707`) |
| `--roblosecurity V` | a `.ROBLOSECURITY` value, or a `.ROBLOSECURITY=` header; `$ROBLOX_ROBLOSECURITY` also works |
| `--self-test` | instantiate the engine, check the asset list, print `SMOKE_OK`, exit |
| `--input-test` | run the DOM keyboard/text-input contract test, print `INPUT_OK`, exit |
| `--version` | build commit, client version and engine pin |
| `--help`, `-h` | the same list |

With no `--self-test` or `--input-test` the client runs until the window closes or Ctrl+C.
`WEBLOX_RUN_MS` and `WEBLOX_RUN_TURNS` bound a run; every `WC_*` variable still
configures it, and a flag is only a spelling for the variable it sets
(`--place-id` → `WC_PLACE`, `--roblosecurity` → `WC_COOKIE`). Exit codes: 0
success, 2 bad option, 3 startup failed.

`weblox --version` prints the commit the binary was built from, because the
host has no version of its own:

```
weblox (linux-x64)
  commit  4e461be4aa9f (dirty)
  client  0.749.0.7491426
  engine  version-aef21dbbee1e453e-RobloxWebClient static O3
  wc.h    5f58ea91…
```

On Windows extract the tarball and run `weblox.exe`; on macOS extract and run
`weblox-macos-arm64/weblox`. The macOS bundle is ad-hoc signed, **not
notarized** (notarization needs a paid Apple Developer account and a Developer
ID certificate), so Gatekeeper blocks a double-click on a downloaded copy.
Clear the download attribute once:

```sh
xattr -dr com.apple.quarantine weblox-macos-arm64
```

Right-click → Open also works. WebGPU is built in: `data/meta.json`
is found beside the executable and Dawn is loaded through `$ORIGIN` (Linux) or
`@loader_path` (macOS). No installer is needed; a cookie is the only input the
bundle does not carry.

Offline: drop the bundle and header into `.cache/engine/` and point
`WEBLOX_ASSET_DIR` at it — nothing is fetched twice.

`cmake --install` writes the host package: `libwebloxhost.a`, the headers,
`weblox.pc` and `meta.json`. Configure with the prefix it will be installed to,
because `weblox.pc` bakes `CMAKE_INSTALL_PREFIX`. The engine is a separate
package extracted into the same prefix; see
[`docs/RELEASE.md`](docs/RELEASE.md). The package installs the pinned Dawn library next to
`libwebloxhost.a` and adds `-lwebgpu_dawn` to `weblox.pc`, so a consumer gets
the real WebGPU backend; the runnable bundle keeps the same shared library
next to the executable. See [`docs/DAWN.md`](docs/DAWN.md).

## Engine modes

| Mode | Flag | What it does | Use |
| --- | --- | --- | --- |
| `prebuilt` | default | downloads `engine-<platform>-static-<opt>.tar.zst` selected by `WEBLOX_ENGINE_OPT`, links the static archive | all three platforms, shipping and O0 debugging |
| `source` | `-DWEBLOX_ENGINE_MODE=source` | downloads `generated-c.tar.zst`, compiles 688 MiB of C locally | generated-C validation, debugging |

`WEBLOX_ENGINE_OPT=auto` (the default) picks O3 for `prebuilt` and O0 for
`source`; both modes accept an explicit O0/O1/O2/O3. Shipped bundles are built
at O3 by `build-engine.yml`. The 0.749 O3 archives exist for all three
platforms. Linux (97,508,779 B, SHA-256 `79ed5670…`) and Windows (103,399,907 B,
`fbb83613…`) were rebuilt by run `47564885723` on 2026-12-05 and carry the trap
hook. macOS is 93,171,132 B / `17f35f31…`, published by run `47599723403` on
2026-12-06: Homebrew LLVM 18.1.8 compiled all 35 units in 4 h 23 m 45 s, with
`WC_0.c` at 13,491 s, so the leg has 1 h 36 m of headroom under GitHub's 6 h
job cap (see Findings). Every extracted `WC.h` hashes to `5f58ea91…`, the same module
as the generated C. The O0 archives remain for the debug loop. The compiler is
not pinned, and two Linux O3 builds from the same clang 18.1.3 differ by 47% in
size, so an archive's size says nothing about its module — see
[`docs/ENGINE.md`](docs/ENGINE.md#the-toolchain-is-not-pinned). A host
built with `build-o3` (`cmake -S . -B build-o3`, default `auto`) boots to
`SMOKE_OK mem=4294967296`, `startup_ms=552`, `join: initialized dm` and exits
0.

Static is the only shipped shape: a `.a`/`.lib` has no export table, so the PE
65,535-symbol ceiling and the old DLL's missing-`wasm_rt_*` problem do not
exist. Whole-archive linking is required — see `docs/ENGINE.md`.

## Layout

| Path | What |
| --- | --- |
| `src/` | host sources; imports are named exactly as in generated `WC.h` |
| `src/host.h`, `src/guest.h` | guest-memory access; every address is a bounds-checked `u32` |
| `deps/wabt/` | WABT 1.0.42 runtime, pinned for ABI compatibility |
| `deps/pins.env` | every download hash, single source of truth |
| `cmake/FetchAsset.cmake` | hash-verified download and unpack |
| `tools/gen_stubs.py` | generates no-op imports from `WC.h` |
| `tools/cdp_join.py` | Chrome DevTools harness: answers the playtest gate, injects the cookie, records the page's wasm imports/exports and every page and worker request, websocket and WebTransport |
| `tools/dm_smoke.py` | local joined-client check: join, schema, DataModel and a non-black frame (needs a session cookie; not a CI leg) |
| `tools/make_overlay.py` | old-bundle atomic redirect + trap tracing; the new bundle needs no redirect |
| `tools/patches/` | pinned wasm2c patches for `1ef` generation |
| `tools/wasm2c/` | FetchContent project that builds the pinned, patched generator |
| `tools/apply_patches.py` | idempotent `tools/patches/*.patch` application |
| `tools/fsindex_to_meta.py` | converts the client index to the list `vfs.c` registers |
| `tools/wasm_imports.py` | audits the wasm import section against `WC.h` |
| `tools/engine_diff.py` | diffs two engine builds' import sets and named exports (wasm or `WC.h`) |
| `data/` | `WebClient.fsindex.txt` and the generated `meta.json` asset list |
| `tests/` | ctest unit tests; `guest_bounds` checks every guest-memory bound |
| `CMakePresets.json` | `default`, `debug` (source O0) and `bundle` (Dawn + GUI SDL3) |
| `LICENSE`, `NOTICE` | MIT for the host sources; third-party and Roblox-engine carve-outs |
| `.clang-format`, `.editorconfig`, `.gitattributes` | formatting and line-ending defaults |
| `.github/workflows/` | `build-engine.yml`, `build-host.yml`, `generate-c.yml`, `host-smoke.yml` |
| `cmake/meta.json.in`, `cmake/weblox.pc.in`, `cmake/build_info.h.in` | the packaged host's engine pairing, full link line and build stamp |
| `.github/actions/verify-toolchain/` | the tool/repo check both host workflows share |
| `.github/actions/engine-release/` | the Release resolver both engine workflows share |

## Documentation

| File | Contents |
| --- | --- |
| [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) | the two blocks, import surface, fibers, threads, memory |
| [`docs/ENGINE.md`](docs/ENGINE.md) | engine pins, how it is built, symbol limits, update procedure |
| [`docs/DAWN.md`](docs/DAWN.md) | why Dawn is a pinned prebuilt, the platform archives, and the measured source-build attempts |
| [`docs/RELEASE.md`](docs/RELEASE.md) | release streams, artifact set, build order |
| [`docs/CI.md`](docs/CI.md) | all workflows in detail, dependency pinning |
| [`docs/IMPORTS.md`](docs/IMPORTS.md) | the import surface: which names are implemented, which are stubs, and how to audit a new header |
| [`docs/WEBTRANSPORT-STACK.md`](docs/WEBTRANSPORT-STACK.md) | libwtf/picoquic comparison and why ngtcp2 + nghttp3 stays |
| [`docs/ENGINE-SOURCE.md`](docs/ENGINE-SOURCE.md) | what is inside the wasm, the JS loader contract, the WebGPU discrepancy |
| [`docs/JOIN.md`](docs/JOIN.md) | gamejoin request, loader handoff, host pre-join, the replication stream |
| [`docs/FETCH.md`](docs/FETCH.md) | asset fetching: blocking vs JSPI imports, connection reuse, the content mirror and the engine-fetch cache |
| [`docs/RENDERING.md`](docs/RENDERING.md) | WebGPU-first decision, GL fallback gate, the visible-frame measurements |
| [`docs/ENGINE-UPDATE.md`](docs/ENGINE-UPDATE.md) | the per-client engine update runbook |
| [`data/README.md`](data/README.md) | the client asset index and how to regenerate it |
| [`docs/INEXPERIENCE.md`](docs/INEXPERIENCE.md) | `InExperience.rbxm` contents, bytecode layout, signatures |
| [`docs/ENGINE-ARTIFACTS.md`](docs/ENGINE-ARTIFACTS.md) | static-only decision, CI matrix, cross-platform gaps |
| [`docs/REFERENCE-BUILDS.md`](docs/REFERENCE-BUILDS.md) | builder history and its non-obvious decisions |
| [`docs/RUST-REWRITE.md`](docs/RUST-REWRITE.md) | pure-Rust rewrite: workspace, ported modules, crate choices, phases |
| [`docs/RUST-VS-C.md`](docs/RUST-VS-C.md) | measured Rust-host vs C-host comparison, engine-path costs, the keep-going decision |
| [`docs/CROSS-COMPILE.md`](docs/CROSS-COMPILE.md) | one `ubuntu-24.04` runner, all targets, osxcross/cargo-xwin requirements |
| [`docs/ENGINE-PRIOR-ART.md`](docs/ENGINE-PRIOR-ART.md) | native C-ABI compiler survey and why patched wasm2c wins |
| [`docs/PURE-RUST-ENGINE.md`](docs/PURE-RUST-ENGINE.md) | what already transpiles wasm to Rust, and the measured Wasmtime AOT alternative |
| [`docs/WASM2LLVM.md`](docs/WASM2LLVM.md) | the direct-call engine plan: the source seam, the runtime ladder, the 11 libcalls, the open unknowns |
| [`docs/HOST-PARITY.md`](docs/HOST-PARITY.md) | Pluto → Weblox module map and the host package |
| [`docs/ORACLE.md`](docs/ORACLE.md) | Chrome as the only oracle: procedure, outputs, rules of evidence |
| [`docs/IDEAS.md`](docs/IDEAS.md) | open ideas: embedding the asset list, host backlog, deferred engine work, what is reusable from `pluto-roblox` |
| [`AGENTS.md`](AGENTS.md) | rules for AI agents — documentation duty, hard constraints |

**Contributors and agents: update `docs/FINDINGS.md` in the same change that
produces a new finding.** Add a one-liner here if it should be visible from
the README.


## Findings

See [`docs/FINDINGS.md`](docs/FINDINGS.md) for the running log of measured
findings. Newest entries are first. Add new findings there (with a one-liner
here if it needs to be visible from the README).

- **Our own wasm2llvm census is in-tree, and targeted wasm-opt cuts the
  downstream compile 24%.** `tools/wasm2llvm` (wasmparser census +
  manifest, milestone 0) measured the pinned module at 41,961,153
  operators / 418 distinct (`TryTable` 357k, SIMD 204 distinct, no
  relaxed-SIMD/MemoryGrow/table ops). In workflow-tests run
  `48323527160` the targeted Binaryen pre-pass made Wasmer's compile
  527.281 s vs 696.681 s stock; Wasmer cross-compile works for
  ELF/Mach-O codegen but panics on COFF. We build our own translator
  (inkwell, pure signatures, direct symbols) instead of forking — see
  [`tools/wasm2llvm/README.md`](tools/wasm2llvm/README.md) (2026-12-09).
  Milestone 1 skeleton emission has landed (pure-signature imports as
  external symbols, static globals/table/data init,
  `weblox_import_refs` link-gate scaffold; defined bodies still trap).
  Milestone 2 landed next: scalar numeric ops + structured control
  with SSA phis translate for real; bodies using memory/SIMD/EH ops
  still stub (counted) until their milestones. Milestone 3 followed:
  checked scalar loads/stores + bulk memory ops against the host's
  `weblox_memory_base`/`weblox_memory_len` variables. Milestone 4
  added tables + checked `call_indirect` via per-function
  descriptors `{fn_ptr, canonical_type_id}`: 87,511 bodies
  translate (+11,290), zero translate-errors (run `48364745168`).
  Milestone 5 added the full regular SIMD set: 96,374 bodies
  translate (+8,863), zero translate-errors (run `48367979798`).
  Milestone 6 added the full atomics set: 105,400 bodies
  translate (+9,026), zero translate-errors (run `48376150603`); only EH stubs remain.
  Milestone 8 added EH (`try_table`/`throw` via a libc
  setjmp-handler stack): all 156,294 bodies translate, 0
  stubbed (run `48598793278`), emitted chunked+parallel in
  198.65 s after single-module emission died three times
  under memory pressure. Guard-page elision (memory32)
  followed: emit 117.62 s, RSS 6.3 GiB, object 797.5 MB
  (run `48600939803`). Milestone 7 tail calls and
  milestone 9 step 1 followed: curated O2 pipelines
  (object 355.9 MB at 1,249 s emit, own CI job) and
  six-triple emission all green (run `48632795138`).
  Milestone 10 driver update (2026-12-11): a br_table dedupe
  bug (repeated depths landing on wrong merges) corrupted
  guest float formatting and blocked `initialize()`; fixed
  with regression fixtures. The driver now runs engine main,
  JSPI fibres, and worker-as-fibre threads to steady-state
  turns (600 sampled, median 2 µs release in idle
  no-network state — not comparable to wasm2c's 70–72 µs
  joined-game turns or the C host's 32 µs dummy-condition
  pump median). Real fetch/OPFS/time/canvas imports followed,
  plus a host-snapshot fix (nested dispatch poisoned turn
  roots with worker globals → `4472ae0-Event,10` panic): the
  engine now reaches the C host's dummy-cookie endpoint
  (`joinGameFailed state=12`) through `launchUGCGame`.
- **The direct-call engine is a patch, not a rewrite — and it may not be worth
  it.** The Wasmer import boundary is one function,
  `imported_func()` in `lib/compiler-llvm/src/translator/intrinsics.rs`, which
  GEPs `vmctx`, loads `{body, vmctx}` and calls indirectly; replacing it with a
  declared `extern "C"` symbol is the whole fork. Ten of the 11 undefined
  runtime calls live in `wasmer-vm` (MIT OR Apache-2.0 WITH LLVM-exception),
  and the compiler's BUSL-1.1 changes to MPL-2.0 four years after publication.
  The gate that still decides everything is turn cost against wasm2c's measured
  70–72 µs; wasm2c keeps shipping until it is beaten. See
  [`docs/WASM2LLVM.md`](docs/WASM2LLVM.md) (2026-12-09).
- **Wasmer's "native artifact" is a 339 MB shared image, not a linkable `.o` —
  and the 348 imports are not symbols.** Measured 2026-12-09 on the pinned
  module (run `48302358201`): 672.5 s, 6,346 MiB, `ELF ... shared object` of
  339,004,872 B, 157,548 exported symbols, **11** undefined Wasmer runtime calls
  and **zero** wasm import names. Imports load through a `vmctx` table, so a
  host must fill 348 slots and implement 11 runtime calls (six are Wasmer's
  exception ABI) instead of defining 348 `extern "C"` symbols; the linker can
  no longer catch a missing import. Native mode also forces PIC: +14.0% wall
  and 2.03x peak RSS over the 589.8 s compile-only run. See
  [`docs/PURE-RUST-ENGINE.md`](docs/PURE-RUST-ENGINE.md#wasmer-emits-a-runtime-coupled-shared-image-not-a-linkable-object-2026-12-09-measured).
- **The import surface fits a plain C ABI, so a native host needs no lowering.**
  Decoded from the pinned module's type and import sections (2026-12-09): 348
  imported functions (342 `env`, 6 WASI), 205 void and 143 returning one value,
  **zero** multi-result and **zero** `funcref`/`externref` signatures, 0–14
  parameters. That means no struct returns, no indirect imports and no adapter
  layer — `extern "C"` signatures are the whole contract on the wasm2c binding
  (`w2c_env_*`), and `llvm-nm --undefined-only` on that object lists them. This
  is the module's wasm-side signature, not every compiler's binding: the Wasmer
  artifact above leaves none of those names as symbols. See
  [`docs/PURE-RUST-ENGINE.md`](docs/PURE-RUST-ENGINE.md#the-import-abi-is-plain-c-measured).
- **WAVM emits a native object under BSD-3, but `WAVM_ENABLE_RUNTIME=OFF` means
  "parse/validate only".** It disables the compiler with the runtime, so it is
  not an AOT-without-runtime switch; a runtime-free object means compiling with
  the runtime on and linking only the object, as `wavm-aot-generator` and `wasc`
  do (wasc's replacement runtime is "less than 50 lines of C" in most cases).
  WAVM 2026-04 has not been run against this module. See
  [`docs/PURE-RUST-ENGINE.md`](docs/PURE-RUST-ENGINE.md#wavm-is-the-bsd-3-route-and-its-runtime-switch-does-not-do-what-its-name-suggests).
- **wasm2llvm2native at full O3 compiles this module in 9 m 50 s — 10x faster
  than the C route at the same `-O3`.** Measured on a 4-vCPU `ubuntu-24.04`
  runner (`wasmer-compiler-llvm` 7.6, `LLVMOptLevel::Aggressive`): 589.8 s,
  3,118 MiB, 389% CPU, against 5,893 s for wasm2c + clang `-O3` and 2,639 s for
  the `WC_0.c`-at-O0 config. The lever is per-function parallel compilation,
  which one C translation unit cannot use. The module compiles — GC types and
  all — so the remaining gates are turn cost (unmeasured) and the BUSL-1.1
  licence. See
  [`docs/PURE-RUST-ENGINE.md`](docs/PURE-RUST-ENGINE.md#decision) (2026-12-08).
- **Skipping the C frontend is worth 17.4% of the build, and the C route's
  unoptimised floor is still 7.9x Wasmtime.** The whole linux-x64 build is
  1,025 s at O0 against 5,893 s at O3, so a direct wasm→LLVM translator that
  keeps O3 lands near 1 h 21 m, not 130 s; only not running LLVM's O3 pipeline
  reaches 130 s, which is Cranelift. Beating wasm2c at *runtime* is a separate
  axis worth single-digit microseconds per turn on the measured harness. See
  [`docs/PURE-RUST-ENGINE.md`](docs/PURE-RUST-ENGINE.md#skipping-the-c-frontend-is-a-17-idea-and-the-floor-is-1025-s)
  (2026-12-08).
- **Cranelift's distance from LLVM is optimizer breadth, and `wasm2native` is
  still wasm2c.** LWN counts ~10 ISLE optimization groups against LLVM's 96
  passes; published gaps run from ~14% to 31.6x on one loop case, so "fork it
  to O3" means porting passes, not changing a level. The `wasm2native`
  projects are wasm2c variants that link a support library; Wasmer's
  `create-exe` links a headless libwasmer. None removes the C/LLVM compile.
  See
  [`docs/PURE-RUST-ENGINE.md`](docs/PURE-RUST-ENGINE.md#how-far-behind-llvm-is-cranelift-really)
  (2026-12-08).
- **Cranelift's top level is 2, not 3, and Winch cannot compile this module.**
  `wasmtime compile -O help` lists `opt-level=0|1|2|s` with default `2`, and
  Cranelift's settings are `none`/`speed`/`speed_and_size` — so the 130.4 s
  AOT compile was already at the ceiling and "make it O3" has no target.
  Winch, the single-pass baseline compiler, reaches `function[348]` in 7.4 s
  and stops on GC types, which need function-references it does not support.
  A wasm→LLVM front end can save at most the `-O0` parse time — 17.4% of the
  1 h 38 m 13 s `-O3` C build — because the rest is LLVM's optimizer.
  Wasmer's LLVM backend is the shipping version of that idea and is unmeasured
  here. See
  [`docs/PURE-RUST-ENGINE.md`](docs/PURE-RUST-ENGINE.md#why-it-is-130-s-and-why-there-is-no-o3-to-turn-on)
  (2026-12-08).
- **No existing tool gets wasm2rs past G2, but a pure-Rust engine already runs
  this module.** `--split-dispatch` only splits a *flattened* dispatch and
  `func348` is never flattened, so 0.7.0 cannot divide it; `davnavr/wasm2rs`,
  `unwasm` and `herkos-core` were checked and none is a candidate for a 104 MB
  module. Wasmtime 51 AOT-compiles the pinned module on this 7.6 GiB laptop in
  **130.4 s at 4,327 MiB peak RSS**, producing a 405,249,680 B artifact — where
  26.6M lines of generated Rust die at 16 GiB. It needs no legacy-exception
  opt-in, and five of the six shipping targets cross-compile from one Linux
  runner in 112-130 s each; `aarch64-pc-windows-msvc` panics `function too
  large` — the same single function that blocks G2. Turn cost is unproven.
  See [`docs/PURE-RUST-ENGINE.md`](docs/PURE-RUST-ENGINE.md) (2026-12-07).
- All six engine targets now have a published archive and a pin. The arm64
  legs failed on clang 22.1.8 before `cc72b95` added
  `-Wno-incompatible-pointer-types`, then compiled in 11 m 55 s (linux-arm64)
  and 8 m 57 s (windows-arm64) and published O0; macos-x64 has O0 and O3
  (3 h 48 m 53 s). All four `WC.h` files hash to `5f58ea91…`. `host-smoke` on
  the three new runners is the remaining gate. See
  [`docs/ENGINE.md`](docs/ENGINE.md#other-architectures) (2026-12-07).
- The macOS O3 engine build now fits the 6 h cap with Homebrew LLVM 18.1.8, but
  only just: all 35 units in 4 h 23 m 45 s, `WC_0.c` 13,491 s. macOS x64 with
  the same clang takes 10,654 s for that unit while Linux takes 4,084 s, so the
  gap is the hosted macOS runner, not Apple clang or arm64; the durable fix is
  to build the Mach-O archive on `ubuntu-24.04` and gate it with native
  `host-smoke`. See [`docs/ENGINE.md`](docs/ENGINE.md#build-cost) (2026-12-07).
- What each build lever buys, measured on generated proxies (8 vCPU, rustc
  1.98.1): splitting one 16k-statement function into 200 functions cuts peak
  RSS **2.8x** (797.8 → 288.1 MiB) and the ratio widens with size; the same 200
  functions as 40 crates are **1.85x faster on 8 cores** and **3.6x lower
  memory**, but 1.6x slower on one core; `-Zthreads=8` is **1.87x faster** on
  the many-function crate and **slower** on the single function (3.42 → 4.36 s).
  A concrete host instead of `Instance<H>` measured identical, and sccache-dist
  / Buck2 distribute rustc invocations, not a crate — so the order is split the
  function, then crates, then threads.  See
  [`docs/RUST-VS-C.md`](docs/RUST-VS-C.md#measured-what-each-lever-actually-buys)
  (2026-12-07).
- The JSPI fibre runtime is Rust now: `weblox-engine/src/fibers.rs` (1,214
  lines) replaces `src/fibers.c`, with `corosensei` doing the stack switch.
  The only C is a 53-line `rt-shim.c`: `g_wasm_rt_jmp_buf` is thread-local and
  stable Rust cannot address a C thread-local, so the trap buffer crosses the
  language boundary as opaque bytes.  `--self-test` still passes; a temporary
  park/resume probe returned its resume code (7) and reaped the root.  See
  [`docs/RUST-REWRITE.md`](docs/RUST-REWRITE.md#the-port-landed-2026-12-07)
  (2026-12-07).
- The Rust host runs the real constructors and one engine turn:
  `--self-test --ctors` exits 0 with `CTORS_OK`, `--self-test --turn` exits 0
  with `TURN_OK`.  The 45 s ctor spin needed three imports, not the scheduler:
  `_emscripten_init_main_thread_js`, `_emscripten_thread_mailbox_await` and
  `emscripten_resize_heap`, plus the deferred queue and mailbox registry.
  Stubs log at WARN, so `RUST_LOG=warn` is required to see which one fired;
  without it the spin looked silent.  `_pthread_create_js` and the worker pump
  remain stubs (2026-12-07).
- The fibre stack switch does not need hand-written asm: `corosensei` 0.3.4
  (MIT/Apache, `cfg-if` + `scopeguard`) covers x86_64 Linux/macOS/Windows and
  aarch64 Linux/macOS, and maps one-to-one onto minicoro's four calls.  Its
  `unwind` feature must stay off, and the trap buffer, shadow-stack copy-out
  and continuation registry remain hand-written; `wasmtime-fiber` is the
  fallback if Windows arm64 becomes a target.  See
  [`docs/RUST-REWRITE.md`](docs/RUST-REWRITE.md#stack-switching-which-crate-replaces-minicoro)
  (2026-12-07).
- Pure-Rust rewrite started in `rust/` (workspace: `weblox`, `weblox-host`,
  `weblox-engine`, `weblox-gpu`); CI on `ubuntu-24.04` cross-compiles Linux
  x64/arm64, Windows x64 MSVC and both macOS arches via osxcross, no
  macOS/Windows runner. The real wasm2c engine now instantiates from pure
  Rust (`SMOKE_OK mem=4294967296`); the fibre runtime, constructors and one
  turn are ported, and the worker path remains (2026-12-07).
- WASI previews 2 and 3 are component ABIs, so the wasm2c engine's six preview1
  imports cannot call a 2/3 host function from this build; implementing them
  would add dead code, not compatibility.  Preview 3 async has no wasm2c
  lowering.  The import audit already turns any newly imported name into a
  self-naming stub; see
  [`docs/RUST-REWRITE.md`](docs/RUST-REWRITE.md#wasi-previews-and-which-library-could-implement-them)
  (2026-12-07).
- The engine's WASI surface is guarded in CI: `tools/check_wasi_imports.py`
  fails if a new pin adds or drops a WASI function, or if one lacks a Rust
  implementation (2026-12-07).
- macOS cross-build: `cargo-zigbuild --target universal2-apple-darwin` works on
  Linux but still needs `SDKROOT` for Metal/AppKit/CoreAudio framework stubs,
  so osxcross stays.  `rcodesign` 0.29.0 ad-hoc signs the arm64 binary in CI,
  which an arm64 Mach-O needs, but that does not clear Gatekeeper or replace
  notarization; see
  [`docs/CROSS-COMPILE.md`](docs/CROSS-COMPILE.md#zigbuild-universal2-and-ad-hoc-signing)
  (2026-12-07).
- WASI's milestones are Preview 1 (0.1, frozen 45-function core module),
  Preview 2 (0.2, components/WIT) and Preview 3 (0.3, native async, ratified
  2026-06-11); the engine's six imports are all 0.1.  `fusedwasi` — a C/Python
  host built for wasm2c — covers 0.1 and 0.2 but no 0.3; it is recorded as the
  fallback if the wider preview1 surface is ever needed, since pure Rust is a
  preference rather than a requirement, in
  [`docs/RUST-REWRITE.md`](docs/RUST-REWRITE.md#wasi-previews-and-which-library-could-implement-them)
  (2026-12-07).
- WASI Preview 1 (`wasi_snapshot_preview1`) is a flat 45-function POSIX-style
  module; the 0.749 engine imports six, all hand-written in Rust.  Of the Rust
  implementations, only `wasi-common` is runtime-agnostic; `wasmtime-wasi`,
  `wasmi_wasi` and `wasmer-wasi` need their own runtime, and `wasip1` is
  guest-side only.  Keeping the six hand-written is recorded in
  [`docs/RUST-REWRITE.md`](docs/RUST-REWRITE.md#wasi-previews-and-which-library-could-implement-them)
  (2026-12-07).
- Present drops are zero; `WEBLOX_PRESENT_MODE=immediate` fixes perceived
  input/camera lag. Audio is ported via SDL3 with a lock-free SPSC ring buffer
  (~85 ms latency, matching ScriptProcessorNode quantum) (2026-12-07).
- The published Windows O3 bundle silently lacked WebTransport and died with
  `no available transport` after a successful join; `build-host` now fails the
  configure instead of publishing that binary (2026-12-07).
- Bundled VC++ 14.29 runtime DLLs crashed `MSVCP140.dll` on Windows 11; the
  packaging step now picks the newest VC redist directory (2026-12-07).
- slproweb removed the pinned OpenSSL 3.5.4 installer; 3.5.10 is served with a
  hash that disagrees with its published JSON (2026-12-07).
- Rust vs C, measured: the Rust host is 3,278 hand-written lines against
  19,073 C lines, but it has ported only the guest/WASI/scheduler/fibre
  surface — about 15k C lines (window, GL/WebGPU, HTTP, WebSocket, audio,
  input, VFS/OPFS) remain, so the current ratio is parity, not a rewrite win.
  The C ABI seam costs 4,095 generated lines plus a 53-line shim.  The
  strongest argument for wasm2rs is cross-platform — the host builds for five
  targets from one runner, but the prebuilt engine is pinned for only three —
  though it is unrealised until the crate compiles once.  More cores do not
  rescue G2: the 628 generated modules are one crate (one rustc process), and
  nightly's parallel frontend parallelises items, not one 717k-line function.
  Decision: keep Rust as the host and wasm2c as the engine.  See
  [`docs/RUST-VS-C.md`](docs/RUST-VS-C.md#5-the-cross-platform-argument)
  (2026-12-07).
- `--split-dispatch` cannot split the 717k-line init function: measured on a
  scratch fork copy, `func348` is 287,580 IR nodes at depth 62 and fails
  `can_flatten` on wasm `try` regions (586 rejections; 9,286 `catch_unwind`
  in `funcs_0.rs`), and only 31 of 156,294 generated functions are flattened.
  The fix is a top-level statement splitter: 299,499 top-level statement lines
  and a 9,218-line maximum run would give parts ~78x smaller.  See
  [`docs/WASM2RS-SWITCH.md`](docs/WASM2RS-SWITCH.md#why-the-existing-split-flag-does-not-reach-func348)
  (2026-12-07).
- wasm2rs 0.7.0 cannot transpile the Roblox WebClient: unsupported
  `I32x4MinS` (and MinU/MaxS/MaxU) SIMD ops. The patch adding all 12 integer
  min/max ops is PR https://github.com/hirosassa/wasm2rs/pull/493, still open
  (checked 2026-12-07: head `f1ce5ff5`, +28/−0). The fork transpiles the
  pinned wasm in 18.2 s (720.5 MiB peak RSS, 2.1 GB in 926 files with
  `--named-imports`), with 331 required host imports; the 17 thread, mailbox
  and heap imports are native, but the mailbox and heap ones are stubs (no-op
  await/post, `resize_heap -> 0`), so the wasm2c scheduler port is not carried
  without a semantic gap.  Compiling it exhausts a 16 GiB runner's memory 49 s
  into `cargo check` (13,911 MB to 138 MB available, then SIGTERM).  A 32 GB
  swapfile got 54 minutes into the check before the hosted runner lost
  communication; the init function is one 717k-line function and
  `--split-dispatch` does not split it (a 16-functions-per-file transpile is
  worse: 9,776 files).  Larger runners are organization-only, so G2 is blocked
  and wasm2c stays the engine. See
  [`docs/WASM2RS-SWITCH.md`](docs/WASM2RS-SWITCH.md) (2026-12-07).
