# The engine block

The engine is the official Roblox WebClient compiled from WebAssembly to C by
`wasm2c`, then to a native library. The host links it and never edits it.

> **Build scope.** Numbers in this file name the build they came from
> (`aef21dbb`, 0.749, is the current pin; `1ef` and `f807` are retired). A
> client update changes imports, sizes, timings and sometimes the opt-level
> floor; re-measure, do not scale.

Everything here is addressed by **`version-<clientVersionUpload>-RobloxWebClient`**
— the exact upstream client build. A library and the wasm it came from can
therefore never drift apart.

## Where the wasm comes from

```
https://setup.rbxcdn.com/webclient/version-<clientVersionUpload>-RobloxWebClient/WebClient.wasm
```

`<clientVersionUpload>` is resolved once, by hand, and pinned in
`deps/pins.env` as `WASM_VERSION`:

```
https://clientsettings.roblox.com/v2/client-version/WebClientApp
```

Verified for the current pin (`deps/pins.env`, 2026-12-05):

| Field | Value |
| --- | --- |
| `clientVersionUpload` | `version-aef21dbbee1e453e` |
| client version | `0.749.0.7491426` |
| wasm size | 104,059,139 bytes |
| wasm SHA-256 | `89741c54aa3b845fb9d3a229078189dac423c22fae0b5049596d3c9451e017d2` |

The retired pin `version-1ef59424f70d4932` (`0.748.0.7481526`) served
`WebClient.wasm` at 102,268,042 B, SHA-256
`be370a4446dcfce62635f7e6d271526b15e2099507fb7250b2d3360eacd4a61f`. The 0.749
build serves `WebClient.js` at **171,077 B**, SHA-256
`c09b2ddb0466f5945c9ef6fac72637443b79a0629c43d53ceb12d334166c3462`. The C is
regenerated and pinned: `WC.h` 290,078 B / `5f58ea91…`, **348 imports** (342
`env` functions + 6 WASI; the `We` object also carries `memory` and
`emscripten_has_asyncify`, which are not function imports), 32 TUs /
2,409,937,745 B, and `generated-c.tar.zst` `683533f2…`. All three
platforms have published O0 static archives (rebuilt by run `47441818668` on
2026-12-04), each carrying the same `WC.h`; they are
pinned in `deps/pins.env`. The import audit leaves
**0 stubs**; the five imports new in 0.749 (`rbx_opfs_category_list`,
`rbx_opfs_delete_old_cache`, `clear_crash_attribute`,
`emscripten_get_visibility_status` and
`emscripten_set_visibilitychange_callback_on_thread`) are implemented. The two
WebTransport probe imports are implemented. The 0.749 O3 archives exist for
all three platforms. Run `47564885723` (2026-12-05) rebuilt linux-x64
(**97,508,779 B**, SHA-256 `79ed5670…`, 2 h 38 m) and windows-x64
(**103,399,907 B**, `fbb83613…`, 1 h 45 m) with the trap hook. The
macos-arm64 asset downloaded on 2026-12-06 is **93,171,132 B** /
`17f35f31…`; its `include/WC.h` is `5f58ea91…` and it contains
`lib/libwebloxengine.a`. The old **120,740,121 B** / `95621875…` pin failed
the host-smoke hash check, so `deps/pins.env` now names the current asset. The
leg compiles with Homebrew LLVM 18.1.8 (see [Build cost](#build-cost)). Every published 0.749 archive carries `WC.h` `5f58ea91…`, so any of
them pairs with this header. The Linux archive has now been three sizes for
that one header (97,517,327 B on 2026-12-03, 126,355,803 B on 2026-12-05,
97,508,779 B later on 2026-12-05); see
[the toolchain note](#the-toolchain-is-not-pinned).

**Dispatch from `main`.** `main` carries the 0.749 pins; before 2026-12-05
the default `host-c` still pinned `version-1ef59424f70d4932`, so a
`workflow_dispatch` without `--ref` resolved the **1ef** Release. Measured
2026-12-03: run `47144121872` did exactly that, logged
`TAG: version-1ef59424f70d4932`, and skipped both platform jobs in 16 s with
`engine-linux-x64-static-o3.tar.zst is already published`. The 0.749 Release
held five assets — O0 for linux/macos/windows, `generated-c.tar.zst`,
`simde-v0.8.2.tar.gz` — and no O3 asset. The working dispatch is
`gh workflow run build-engine.yml --ref engine/aef21dbb -f opt=O3 -f publish=true -f force=true -f platforms=all`;
run `47145531396` started on that ref at 2026-12-03T16:01:07Z. Its macOS leg was
cancelled before it started: `The job was not acquired by Runner of type hosted
even after multiple attempts` (runner capacity). The set was finished later by
`47445526632` (macOS) and the `platforms=linux-x64` rerun `47473647819` (Linux);
a cancelled leg can still be retried with `gh run rerun 47145531396 --failed`.
The build only
compiles objects and runs `llvm-ar`; cross-building the Mach-O archive on an
Ubuntu runner needs a macOS SDK/sysroot and has not been attempted for the
engine — see [Removing the macOS compile from the critical
path](#removing-the-macos-compile-from-the-critical-path). The fastest
build-time lever, if a variant archive is acceptable, is `opt=O3, wc0_opt=O0`:
**2.23x** on linux-x64 (1 h 38 m -> 44 m) and **2.92x** on windows-x64
(1 h 27 m -> 30 m), for ~4 us/turn (+5.6%) on the fixed-turn harness. It is not
the shipped configuration — see [An opt-level
escape](#an-opt-level-escape-for-the-one-giant-function).

Two endpoint traps, both verified:

- **`WindowsPlayer` is the wrong endpoint.** Same client version, different
  upload hash (`version-2c6fd5e09aaf4cfa`), and both `WebClient.wasm` and
  `InExperience.rbxm` return **403** on it.
- **`play.roblox.com` HTML contains no version.** The public-beta
  `/games/start?placeId=1818` page is a 4,623 B Next.js shell whose
  `__NEXT_DATA__` has empty `pageProps`; the join runs in its client chunks. It
  is resolved at runtime by the page's own loader. Do not scrape it.

### Recovered runtime trap: unaligned shared atomic

Measured 2026-12-02 under gdb on the 0.749 O0 archive. `wasm_rt_trap` fired
with `WASM_RT_TRAP_UNALIGNED` (9) from
`i64_atomic_load_shared_unchecked` ← `i64_atomic_load_shared` ←
`w2c_WebClient_f146299` ← `f146298` ← `f4569` ← `f4597` ← `f553` ←
`main_loop_iteration`. The guest address was `0xf78906` (`6 mod 8`), so the
8-byte atomic load was unaligned. The surrounding bytes contain a 2-byte
prefix followed by three host PIE pointers at `+6`, `+14` and `+22`
(`0x55559053cc20`, `0x55558fcfadb0`, `0x55559053cbb8`), i.e. a native
64-bit-pointer object copied into a wasm32 slot. `weblox_deferred_service`
catches the trap and the root continues, so it is not the start blocker. The
writer is unidentified; no generated C or `WC-impl.h` was edited. The dump
above is the durable record; `--trap-trace` reproduces the backtrace on a new
run.

## Release assets

One Release per client version, tagged exactly `WASM_VERSION`:

| Asset | What |
| --- | --- |
| `engine-<platform>-static-<opt>.tar.zst` | **the supported shape**: `.a`/`.lib` + `include/WC.h` |
| `generated-c.tar.zst` | `WC*.c`, `WC.h`, `WC-impl.h` — source mode and rebuilds |
| `WC.h` | optional standalone header; present on `1ef`, absent on the 0.749 Release |

Prebuilt verifies the archive's `include/WC.h` against `WC_H_SHA256` before
compiling, so a mismatched engine/header pair fails at configure time instead
of reaching a stub at run time. Source mode verifies the `WC.h` inside
`generated-c.tar.zst` the same way.

The opt level is part of the asset name. Without it, a rebuild at a different
`opt` silently replaces an asset whose SHA-256 is pinned in `deps/pins.env`,
and every consumer fails hash verification. That happened once; the naming rule
is the fix.

O1 and O2 are not published for 0.749: `deps/pins.env` has O0 and O3 only.
`-DWEBLOX_ENGINE_OPT=O2` therefore falls back O2 -> O1 -> O0, not to O3, and
the warning can be missed. Measured 2026-12-06: the O0 fallback self-tests but
made **3 presents** in a 30 s live run, while O3 made about **1,165**. Use O3
for a performance build, or source mode with O2 for a real O2 compile (not
measured here).

**Static only.** No `.so`, `.dylib` or `.dll` is produced or shipped. A static
archive has no export table, so the PE 65,535-symbol ceiling does not exist and
there is no import library or DLL search path to get wrong. See
[`ENGINE-ARTIFACTS.md`](ENGINE-ARTIFACTS.md).

Measured: a linux-x64 static link has **no** engine dependency, bakes in
170,846 `w2c_WebClient_*` symbols, and passes the smoke test. The `1ef` O3
executable was **296,473,616 bytes** and its O0 development build 962 MB,
because unoptimised generated C plus whole-archive is ~1.1 GB of object code.
On the 0.749 archives the same host measures **375,194,368 B** (O3, `build-o3`,
`engine-linux-x64-static-o3.tar.zst`) and **984,010,672 B** (O0, `build-749`,
`engine-linux-x64-static-o0.tar.zst`); both link without an engine dependency
and pass the smoke test.

## How it is built

Generation runs once per client version and is cached as a Release asset, not
repeated per platform. `generate-c.yml` builds the generator from
`tools/wasm2c/CMakeLists.txt`: FetchContent downloads the pinned **WABT release
tarball** (`WABT_VERSION` + `WABT_SOURCE_SHA256`, the same 1.0.42 tarball as
`deps/wabt/`), `PATCH_COMMAND` applies `tools/patches/*.patch`, and only
`wasm2c` is built. It then translates `WebClient.wasm` and checks the generated
`WC.h` against `WC_H_SHA256`. If the asset already exists the job is a no-op;
`build-engine.yml` calls it as `needs:` before the matrix. Locally,
`tools/gen_engine.sh <WebClient.wasm>` is the same path.

Measured on a Linux x86-64 dev machine: generator build **39 s**, translation
**47 s**, 32 TUs, ~2.3 GB, and the generated `WC.h` is byte-identical to the
pin (`d44188d6…`). The 93 s generation figure elsewhere in these docs is from
the slower machine that produced the published bundle; the invocation is the
same.

Per translation unit:

```
clang -w -O3 -DWASM_RT_MAX_CALL_STACK_DEPTH=4096 -fno-stack-protector -pipe \
      -ivfsoverlay <overlay> -I<generated> -Ideps/wabt -Isimde [-fPIC] -c WC_<n>.c
```

The 32 translation units are compiled in parallel (`nproc`, capped at 3 on
macOS because its runners have 7 GB). Then one archive step per platform:

| OS | Link |
| --- | --- |
| Linux | `llvm-ar rcs libwebloxengine.a *.o` |
| macOS | `llvm-ar rcs libwebloxengine.a *.o` |
| Windows | `llvm-ar rcs webloxengine.lib *.o` |

**Atomic symbols.** The old `f807` `WC-impl.h` contains no-op wait/notify
stubs; `tools/make_overlay.py` substitutes a corrected copy at compile time.
The new `1ef` header declares `wasm_rt_atomic_*`, and `src/atomics.c`
implements them, so the new bundle needs no atomic redirect; the overlay still
provides `--trap-trace`. No released header is ever edited, and every platform
gets identical code.

## Symbol surface, and the Windows ceiling

The old shared `engine-linux-x64.so` exported 169,886 `w2c_WebClient_f*`
functions, 31 `wasm_rt_*` and 7 `wasm2c_WebClient_*`. Those numbers are kept as
history.

**PE has a hard export limit** — measured:

```
lld-link: error: too many exported symbols (got 66000, max 65535)
```

65,535 is hard, and the module has 169,886 functions, so exporting everything in
a DLL is impossible. That is why the shared path needed a curated `.def` and
why it is gone: a static `.lib` has no export table at all. Nothing in the
supported build depends on a symbol being reachable through an export table.

## Build cost

Serial baseline, O3, three legs in parallel — total wall clock **118 m 53 s**:

| Leg | Duration |
| --- | --- |
| macos-arm64 (3 vCPU M1) | 78 m 39 s |
| linux-x64 (4 vCPU) | 91 m 31 s |
| windows-x64 (4 vCPU) | 118 m 40 s |

The compile loop is now parallel. The `f807` O3 run (`46337305984`) measured
**53 m 16 s** on linux-x64, **53 m 03 s** on macos-arm64 and **1 h 05 m 54 s**
on windows-x64 — total wall clock **65 m 54 s**. The parallel O0 run took
**21 m 06 s**.

The `1ef` O3 run (`46357319020`, same 32 TUs) took **2 h 25 m 08 s** on
linux-x64, **4 h 11 m 02 s** on macos-arm64 and **1 h 17 m 20 s** on
windows-x64 — total wall clock **4 h 11 m 13 s**, with macOS the critical path.

The follow-up O3 re-measurement (`188dd81`, run `46497731647`, same 32 TUs)
recorded per-TU timing: **1 h 38 m 13 s** on linux-x64, **1 h 27 m 24 s** on
windows-x64 and **5 h 02 m 41 s** on macos-arm64. The macOS job also waited
**10 m 03 s** for a runner, so the run took **5 h 13 m** wall clock.

**The 6 h cap is now the binding limit (2026-12-06).** Run `47564885723`'s
`macos-arm64` job compiled for **6 h 0 m 18 s** and was cancelled by
`timeout-minutes: 360`, GitHub's per-job maximum. Its `timings-macos-arm64`
artifact, uploaded `always()`, holds the partial file: **17 of 35** units,
**29,984 s** summed, with `WC_0.c` at **17,521 s** — 1.37x the 12,832 s in run
`46497731647`. The 18 missing units are `WC_3`–`WC_9`, `WC_24`–`WC_31` and the
three `rt-*` objects. This set does not fit in 6 h under Apple clang, and the
5 h 02 m leg above was an optimistic sample rather than a stable baseline.

**The gap: 2.7x-3.1x compile time on macOS.** Summed over the 35 objects, the
per-TU times macOS recorded are **27,789 s** against Linux's **10,393 s** and
Windows's **9,109 s** — 2.7x and 3.1x on identical sources. Those sums are
wall clock per TU under concurrency, so they are not CPU time (a true figure
needs `getrusage` or `/usr/bin/time` around each clang); what rules out pure
descheduling is occupancy: 27,789 s over an 18,161 s leg at 3 jobs is 51%
busy, Linux's 10,393 s over 5,893 s at 4 jobs is 44%. Same occupancy, 2.7x the
time, so the macOS units are individually slower. It is not one pathological
unit: `WC_0.c` (202,456,889 B) is 12,832 s on macOS versus 4,084 s on Linux and
3,651 s on Windows, and other units range from 1.2x to 3.7x. The macOS runner
also has 3 vCPU where the other legs have 4, but each object is compiled by one
clang per vCPU, so core count alone does not explain the sum. That leaves three
candidates — Apple clang's optimizer, the virtualized M1, and memory
contention from three concurrent clangs on 7 GB. The measurement below
separates them.

**Where `WC_0.c` goes.** Measured on the pinned `generated-c.tar.zst`
(`GENERATED_C_SHA256` verified), the file is 3,563,508 lines. The dominant
unit is one function: `w2c_WebClient_0x5F_wasm_call_ctors_0` is **1,217,150
lines** (1,206,580-2,423,729) and runs once at instantiation. At O3 it is the
obvious superlinear candidate. `init_globals` is **17** lines and `init_data_instances`
**3,691**; the ~745k lines between them are the data-segment byte arrays
(`data_segment_data_w2c_WebClient_d*`), and the ~173k lines before
`__wasm_call_ctors` are element-segment initializers. The rest is engine
bodies and 94,443 `wrap_*` thunk definitions. `WC_30.c` alone is 126 MB and
compiles in 298 s; `WC_1..31` carry the bulk of the engine. `WC_0.c` is 23.5x
slower at O3 than O0 (4,084 s vs 174 s) while the whole build is 4.7x — the
obvious suspect is the single 1.2 M-line run-once function, not the data. A per-file opt
level or `optnone` on `__wasm_call_ctors` is the obvious candidate for the
cheapest lever. It is a live option now, and neither half of its cost is
guessed: the runtime side is measured (`ctors_ms`, see
[Comparing engine builds](#comparing-engine-builds)) and the build side has its
method in [An opt-level escape for the one giant
function](#an-opt-level-escape-for-the-one-giant-function).

**Compiler, not just runner.** The 5 h 02 m macOS job used **Apple clang
21.0.0**; the Linux leg used **Ubuntu clang 21.1.8** and Windows **clang
20.1.8**. `WC_0.c` at O3 is 4,084 s on Linux, 3,651 s on Windows and 12,832 s
on macOS. Two upstream-clang legs land within 12% of each other; Apple clang
on the M1 is 3.1x the Linux time. That is consistent with an Apple-clang
optimizer problem on the 1.2 M-line function, but the runner is not excluded
yet. The `macos-15-arm64` runner readme (image `20261130.0572.1`) lists
**Homebrew LLVM 18.1.8** at `$(brew --prefix llvm@18)/bin/clang` — the same
major as the clang 18.1.3 behind the pinned Linux archive, and preinstalled,
unlike the `llvm@20` keg the macOS 26 image advertises. `build-engine.yml` now
exports that path as `CC` on macOS and fails if it is missing, instead of
letting `clang` resolve to Apple's. Native Mach-O, same `-O3`, no cross
toolchain. The leg ran: `WC_0.c` landed at **13,491 s**, near 12,800 s rather
than 4,000 s, so Apple clang was not the cause. The extra `macos-15-intel` leg
(10,654 s, same clang) rules out arm64 as well; the hosted macOS runner is.
Cross-compiling the archive on Ubuntu is therefore the route, not a fallback
(see [Removing the macOS compile from the critical
path](#removing-the-macos-compile-from-the-critical-path)).

**Contention is the third candidate.** The ratios are not size-monotonic:
`WC_24` is 1.17x and `WC_11` 1.20x, while `WC_16` is 3.74x and `WC_15` 3.67x.
`WC_0` runs for 3.5 h beside two other clangs on a 7 GB runner, so which TUs
overlap it can change their wall time. A 20-minute screen on one macOS runner —
`WC_30.c` alone with Apple clang and with Homebrew LLVM — separates the three
candidates: near 300 s alone means contention, near 840 s with Apple and
near 300 s with Homebrew means the compiler, near 840 s with both means the
runner. The full LLVM 18 leg answers the compiler question but not contention:
at 3 jobs on 3 vCPU every unit competes, and the x64 leg's 10,654 s shows the
platform is slower regardless. Separating contention from single-core speed
would need the one-unit screen, and it would no longer decide anything: even a
perfectly scheduled macOS leg stays ~3x Linux.

**The LLVM 18 rebuild fits, narrowly (measured 2026-12-07).** Run `47599723403`
(commit `c0be40e`) compiled the macOS arm64 O3 set with Homebrew clang
**18.1.8** and published it: all 35 units in **4 h 23 m 45 s** of compile time
(02:54:26Z -> 07:18:11Z), with `WC_0.c` at **13,491 s**. That is 1.30x faster
than Apple clang's 17,521 s, but still **3.3x** Linux's 4,084 s. The same
workflow on `macos-15-intel` (Homebrew clang 18.1.8, x86-64, 4 vCPU) took
**10,654 s** for `WC_0.c` and finished all 35 units in 3 h 48 m 53 s. Same
compiler version, same sources, same core count as Linux, still 2.6x slower:
the hosted macOS runner is the cause, not Apple clang and not arm64. The arm64
leg has **1 h 36 m** of headroom under the 6 h cap, and a hook-carrying macOS
O3 archive is still required for every client update.

**Reopened (2026-11-30).** Build speed is active again; the earlier "keep
three native builds, accept 5 h" decision is superseded. The first measurement
was the compiler switch itself, not a toolchain rewrite.

The O0 run (46494254684, commit `7d7dc20`) records the same artifact. Linux took
**17 m 05 s**, Windows **16 m 55 s**; macOS was cancelled after 15 m 01 s before
any step (runner acquisition). `WC_0.c` was the slowest unit at **174 s** on
Linux and **158 s** on Windows; the Linux job spent **2,231 CPU-seconds** on 35
objects, so its four-job floor is `max(174, 2231/4 ≈ 558 s)` — O0 is balanced,
not one-TU-bound. Each platform uploads `timings-<platform>` with `<seconds> <bytes> <file>` lines. The O3
re-measurement above is that artifact: it puts the 4 h 11 m critical path on the
macOS runner, not the bundle. These O3 archives are now pinned in
`deps/pins.env`. A whole-build **O2 has never been measured or published**:
`build-engine.yml` accepts `opt=O2` and CMake lists O2 in the fallback chain,
but no `ENGINE_*_STATIC_O2_SHA256` exists, so nothing has ever selected it. The
cheap measurement is `opt=O2 publish=false` on one platform; until then O2 is a
supported name, not a tested artifact.

## Other architectures

Measured 2026-12-06 against GitHub's hosted-runner reference: standard public
runners exist for `macos-15-intel` (x64, 4 vCPU / 14 GB), `ubuntu-24.04-arm`
(arm64, 4 vCPU / 16 GB) and `windows-11-arm` (arm64, 4 vCPU / 16 GB); all are
free and unlimited on a public repository. The 6 h cap that killed the macOS
leg is not the obstacle there — the platform identity is.

`build-engine.yml` now has all six hosted legs: `linux-x64` on
`ubuntu-24.04`, `linux-arm64` on `ubuntu-24.04-arm`, `macos-arm64` on
`macos-15`, `macos-x64` on `macos-15-intel`, `windows-x64` on `windows-2022`
and `windows-arm64` on `windows-11-arm`. The engine archive does not link
Dawn, so a prebuilt leg needs no Dawn archive; `deps/pins.env` already carries
`NATIVE_DAWN_*` hashes for all six targets for the host bundles.

The two new arm64 legs did compile once the clang 22 suppression landed.
`windows-arm64` had failed in `Compile engine objects` with clang **22.1.8**
because the generated C passes `wasm_rt_shared_memory_t *` where a
`wasm_rt_memory_t *` is expected; the workflow at that run's head (`0d15fef`)
does not carry the `-Wno-incompatible-pointer-types` that `cc72b95` adds. With
that fix, run `47752047862` (2026-12-07) compiled `linux-arm64` O0 in **11 m 55 s**
and `windows-arm64` O0 in **8 m 57 s**, and published 142,841,947 B
(`b2a9fc46…`) and 142,130,381 B (`b07e7a8f…`). The same run built `macos-x64`
O0 in 15 m 57 s; its O3 came from run `47698657932` in 3 h 48 m 53 s. All four
carry `WC.h` `5f58ea91…`.

`CMakeLists.txt` now derives `WEBLOX_PLATFORM` from `CMAKE_SYSTEM_PROCESSOR`
(`windows-arm64`, `macos-x64`, `linux-arm64`), so a native runner names its own
bundle instead of the OS default. `deps/pins.env` now pins all six targets:
`macos-x64` at O0 and O3, the two arm64 targets at O0 only, because no O3
archive exists for them and `auto` therefore falls back to O0 with a warning.
The Dawn side is ready: `deps/pins.env` carries all six `NATIVE_DAWN_*` hashes
and `cmake/Dependencies.cmake` selects them from `CMAKE_SYSTEM_PROCESSOR`. The
order of host cost is linux-arm64, then macos-x64, then windows-arm64, which
additionally needs the ARM64 VC++ runtime path in the bundle. What remains is
`host-smoke` on the three new runners: it failed before the pins existed with
"no O0..O3 engine archive is pinned", not on a host defect, so that gate is the
next thing to run before those platforms are called supported.

## An opt-level escape for the one giant function

`w2c_WebClient_0x5F_wasm_call_ctors_0` is 1,217,150 lines and runs once at
instantiation. Its measured runtime at O3 is **45 ms** (`ctors_ms` on the dev
box described under [Comparing engine builds](#comparing-engine-builds)). That
is the entire runtime exposure of any opt level applied to this one function:
everything else in this file is about what the level costs to *build*.

Four variants exist. What each one actually changes:

| Variant | Mechanism | What else loses O3 | Where it runs |
| --- | --- | --- | --- |
| all-O3 (shipped) | — | — | — |
| whole `WC_0.c` at O2/O1/O0 | one `-O` flag for the TU | the other 94,443 `wrap_*` thunks and the rest of the file | `build-engine` `opt` input |
| the ctors function at O0 | `#pragma clang optimize off` around the definition, injected by a VFS overlay | nothing | a `make_overlay.py` change |
| the ctors function in its own TU at O1/O2 | overlay splits the definition out of `WC_0.c` | nothing | a source transformation; the most invasive |

The thunks are why the one-flag route is not free: `wrap_*` are the engine's
function-table entries, so O1 on that TU would put 94,443 dispatch stubs below
O3 as well. Clang has no per-function `O1`/`O2` (`optimize("O2")` is a GCC
attribute), so the surgical choices are "this one function at O0" or "split it
out and give that TU O1".

Measured build-time anchors, same sources, GitHub-hosted runners:

| | linux-x64 4 vCPU | windows-x64 4 vCPU | macos-arm64 3 vCPU |
| --- | --- | --- | --- |
| `WC_0.c` at O3 | 4,084 s | 3,651 s | 12,832 s |
| `WC_0.c` at O0 | 174 s | 158 s | unknown (leg cancelled) |
| whole build at O3 | 1 h 38 m 13 s | 1 h 27 m 24 s | 5 h 02 m 41 s |
| whole build at O0 | 17 m 05 s | 16 m 55 s | unknown (leg cancelled) |
| `WC_0.c` O3/O0 | 23.5x | 23.1x | unknown |

Homebrew LLVM 18.1.8, measured 2026-12-06: `WC_0.c` **13,491 s** on
`macos-15` (arm64, 3 vCPU) and **10,654 s** on `macos-15-intel` (x64, 4 vCPU),
all 35 units in 4 h 23 m 45 s and 3 h 48 m 53 s. The macOS rows above stay as
the Apple-clang comparison; see [Build cost](#build-cost).

**Demoting `WC_0.c` alone is a 2.2x-2.9x build win on the runners, not 23x.**
Run `46713292685` (commit `3756ea6`) dispatched `build-engine` with `opt=O3`,
`wc0_opt=O0`, `publish=false` and `platforms=linux-x64,windows-x64`; nothing
was published, and the macOS leg exited in 8 s without producing timings:

```
gh workflow run build-engine.yml -f opt=O3 -f wc0_opt=O0 \
  -f publish=false -f platforms=linux-x64,windows-x64
```

| Leg | `WC_0.c` at O0 | leg wall clock | same leg at all-O3 | speed-up |
| --- | --- | --- | --- | --- |
| linux-x64 | **206 s** | **43 m 59 s** | 1 h 38 m 13 s | 2.23x |
| windows-x64 | **193 s** | **29 m 56 s** | 1 h 27 m 24 s | 2.92x |
| macos-arm64 | not dispatched | 8 s (skipped) | 5 h 02 m 41 s | — |

With `WC_0.c` demoted the leg stops being one-unit-bound: the slowest unit is
`WC_18.c` (405 s) on Linux and `WC_30.c` (264 s) on Windows, and the four-job
floor becomes the remaining 31 units — `max(405, 8,366/4)` = 2,092 s on Linux
and `max(264, 5,461/4)` = 1,365 s on Windows, against 2,639 s and 1,796 s of
wall clock. The rest is pack-out of the tail. Those two totals (8,366 s and
5,461 s) are summed per-TU wall times under four concurrent jobs, not CPU time,
so they are comparable only with the all-O3 total measured the same way
(10,393 s and 9,109 s).

That makes the trade explicit: whole-TU O0 takes the leg to 17 m 05 s /
16 m 55 s, and demoting only `WC_0.c` lands at 44 m / 30 m with every other
unit still at O3. The runtime side of the `WC_0.c` demotion alone is the ~4 us
per turn measured below.

**The surgical variant is measured, and it is worth little.** On the 8-core
x86-64 dev box, back to back in one session with the same clang 19.1.7 and the
same `-O3`, `WC_0.c` took **5,855 s** as generated and **4,531 s** with
`#pragma clang optimize off` wrapped around
`w2c_WebClient_0x5F_wasm_call_ctors_0` — **1.29x, 22.6% less**. The pragma was
verified in the emitted IR (the wrapped function gets `noinline nounwind
optnone`, its neighbours keep O3) and the overlay was confirmed in the running
process, so this is not a missed redirect. Taking the one giant function out of
the optimiser therefore leaves the other ~154k functions and 94,443 `wrap_*`
thunks of `WC_0.c` still compiling at O3, and that is where the 23.5x lives.

Those two absolute times are not comparable to the runner table above: this box
has 7.8 GB of RAM and 19 GB of swap, the all-O3 compile peaked at 4.85 GB
resident and swapped, and the pragma variant peaked near 1.8 GB. The ratio comes
from one machine in one session; the runner numbers do not.

**A whole `WC_0.c` at O0 is the only variant that approaches the O0 build
cost, and it measured 231 s against 5,855 s** (25.3x) in the same session. It
is not the lighter process while it runs: the O3 compile peaked at 4.85 GB
resident and O0 was observed at 4.28 GB. Its object (66,661,552 B at O3) is
0.07% from the pinned archive's `WC_0.o` (66,612,528 B), so the local stand-in
is the same code.

Its open question is runtime, and the fixed-turn harness answers what it can.
Three interleaved 600-turn runs per build on an idle box, pinned archive with
only `WC_0.o` replaced:

| `WC_0.c` | `engine_us_median` | `engine_us_p95` | `ctors_ms` |
| --- | --- | --- | --- |
| O3 | 70, 72, 71 | 173, 187, 173 | 51, 53 (cold 249) |
| ctors `optnone` | 78, 75, 73 | 255, 208, 232 | 54, 68 (cold 260) |
| O0 | 76, 75, 70 | 185, 199, 154 | 62, 58, 70 |

O0 costs ~4 us per engine turn (71 -> 75 us, +5.6%) and does not measurably
slow `ctors_ms`. Four microseconds is far below the frame: `present_us_median`
is 50,225 us on every build because the swap waits on vsync, so the engine phase
is 0.1% of a turn. This workload therefore cannot show a player-visible
difference, and equally cannot rule one out — it is not a rendered scene.
Deciding that needs a visible window with a real frame.

`WC_0.c` at **O1** and **O2** remain unmeasured; O2 is expected to stay near O3
because the expensive passes run in both pipelines (an estimate, not a
measurement). If a middle level is ever wanted, O1 is the one to measure, never
O2.

The decision needs two numbers from the *same* build: compile time and
`BENCH ctors_ms`. A variant that halves the build and adds 40 ms to startup is
worth taking; one that adds a second is not. `ctors_ms` is 45 ms at O3 on the
pinned binary (51-70 ms on the larger hybrid binaries measured here), so a
per-function change can only ever be worth that much; a whole-TU change is felt
in every frame through the thunks, so it must be judged on `engine_us_median` at
a fixed turn count (see [Comparing engine builds](#comparing-engine-builds)),
not on `ctors_ms`. Any non-O3 archive is a different artifact name
(`engine-<platform>-static-<opt>.tar.zst`), so it cannot replace a pinned O3
asset by accident.

## Removing the macOS compile from the critical path

The measured route is to compile the Mach-O **archive** on `ubuntu-24.04` and
keep a native macOS job only as the gate. Nothing links on the build leg: the
engine step is `clang -c` per translation unit plus `llvm-ar`, and `llvm-ar`
writes a Mach-O archive from Mach-O objects on any host. The repository already
proves the toolchain half: `.github/workflows/rust.yml` builds, links and
ad-hoc signs `aarch64-apple-darwin` and `x86_64-apple-darwin` hosts on
`ubuntu-24.04` with osxcross (SDK 13.3) and `rcodesign`; no Apple runner is
involved.

What the engine leg needs:

1. an osxcross/SDK checkout on the Ubuntu job (`mbround18/setup-osxcross`, as
   `rust.yml` uses), or Zig's bundled macOS headers;
2. `CC=<triple>-clang --target=arm64-apple-macos13` (osxcross clang already
   defaults to the triple);
3. the same `-O3`, overlay, SIMDE and WABT inputs as the native leg;
4. `llvm-ar rcs libwebloxengine.a obj/*.o`, then the existing packaging.

The gate stays native and already exists: `host-smoke` on `macos-15` downloads
the published archive, links it whole (`-force_load`) and must print
`SMOKE_OK`. A cross-built archive therefore cannot ship without running on a
real Mac, and that gate is minutes rather than hours.

Unverified, and the reason this is a plan rather than a landed change: the
macOS generated-C compile has never been run with osxcross or Zig, so header
availability, `wasm-rt`'s Darwin paths and object/archiving compatibility are
untested for the engine. The first dispatch should be `publish=false` on
`platforms=macos-arm64`, which writes no asset; its archive then goes through
the native smoke gate before any pin changes. The expected cost is the Linux
figure (4,084 s for `WC_0.c`, ~1 h 40 m for the set), not the macOS one, but
that is a projection until the run exists.

## Comparing engine builds

`src/main.c` prints machine-readable timings on every run:

```
BENCH startup_ms=<entry to instantiate done> preinit_ms=<host setup> instantiate_ms=<engine>
```

and, in a `WEBLOX_RUN_MS` run (which needs SDL3 and fibers):

```
BENCH ctors_ms=<__wasm_call_ctors> prepare_ms=<host> first_frame_ms=<after root spawn>
      loop_ms=<loop wall> frame_us=<loop_ns / turns / 1000> turns=<loop iterations>
```

The first line prints unconditionally, so `ctest` already records
`instantiate_ms` on all three `host-smoke` legs. `now_ns()` is
`CLOCK_MONOTONIC` / `QueryPerformanceCounter`; the older `wall_ms()` is a
calendar clock that NTP can step and is not used for any timing.

Measured on an 8-core x86-64 dev box with the pinned
`engine-linux-x64-static-o3.tar.zst` (`WC.h` = `d44188d6…`) and SDL3 3.2.10:

| Run | `startup_ms` | `preinit_ms` | `instantiate_ms` | `ctors_ms` | `first_frame_ms` | `frame_us` | `turns` |
| --- | --- | --- | --- | --- | --- | --- | --- |
| plain | 223 | 210 | 12 | — | — | — | — |
| `WEBLOX_RUN_MS=3000` | 223 | 210 | 13 | 45 | 3 | 84,461 | 70 |

`WEBLOX_RUN_MS` is a lower bound on loop duration, not an upper one: the
deadline is tested between frames, and 84 ms frames turned a 3,000 ms budget
into 5,912 ms. It is not the right knob for comparing engines either, because
the loop contains `SDL_GL_SwapWindow` and `window_sdl.c` requests vsync
(`SDL_GL_SetSwapInterval(1)`), so a turn can wait on the display rather than on
the engine.

Use a fixed turn count and compare the engine phase, not the frame:

```
WEBLOX_RUN_TURNS=600 WEBLOX_WARMUP_TURNS=60 ./build-o3/weblox
```

`engine_us_median` / `engine_us_p95` cover `weblox_deferred_pump` only; the
swap has its own `present_us_median`, and the event, HTTP and WebTransport
pumps are in `host_us_median`. Same machine, same host binary, same turn count.

The old command pair below still works, but `prebuilt` and `source` differ in
more than the engine optimisation: a `source` build compiles its own copy of the
WABT runtime into `wc_runtime`, while `prebuilt` links the copy inside the
archive. For a clean A/B, link the same host objects against two engine
archives (swap `build/engine/lib/libwebloxengine.a` and relink) so only the
generated C differs. `weblox_fetch_asset` stamps by hash and will not restore a
swapped archive, so keep that in a measurement-only build directory.

**The 1ef `-o0` archives are not the pinned module; the 0.749 O0 set is.** The
1ef `-o0` assets carry `include/WC.h` 233,354 B / 4,366 lines / `112c40e4…`,
with **0** GPU names, the 13-argument `rbx_wasm_rna_connect_js`, no
`js_web_client_ms_since_navigation` and 3,032 data-segment flags: the retired
`f807` surface. The 1ef pinned header is 288,369 B / 5,384 lines / `d44188d6…`,
240 GPU names, 14 arguments, 3,689 flags. The 0.749 O0 archives (rebuilt by
`47441818668` on 2026-12-04) carry `include/WC.h` 290,078 B / `5f58ea91…`, which is exactly
the 0.749 pin, so they are a valid half of an A/B on that generation.

A 0.749 A/B uses the published 0.749 O3 archive on any of the three platforms.
macOS's O3 archive appeared on 2026-12-05 but no A/B has been measured there;
the only measured fair comparison is still prebuilt-O0 against
`source -DWEBLOX_ENGINE_OPT=O0` on the same host objects.

```
cmake -S . -B build-o3 -DCMAKE_BUILD_TYPE=Release
cmake --build build-o3 -j
WEBLOX_RUN_TURNS=600 WEBLOX_WARMUP_TURNS=60 ./build-o3/weblox

cmake -S . -B build-o0 -DCMAKE_BUILD_TYPE=Release \
  -DWEBLOX_ENGINE_MODE=source -DWEBLOX_ENGINE_OPT=O0
cmake --build build-o0 -j
WEBLOX_RUN_TURNS=600 WEBLOX_WARMUP_TURNS=60 ./build-o0/weblox
```

O0 source compilation of the whole bundle measured 17 m 05 s on a 4-vCPU
runner. The 0.749 per-platform O0 archives are now published and pinned
(`build-engine` `47441818668`); select one with `prebuilt` and
`-DWEBLOX_ENGINE_OPT=O0`. Compare archives only after the same client
generation has both levels, and check that both carry the same `WC_H_SHA256`.

To measure a demoted `WC_0.c` on the real runners without publishing anything,
dispatch `build-engine` with `publish=false`, `opt=O3` and `wc0_opt=<level>`.
Only `WC_0.c` takes the second flag, every other unit stays at O3, and the
asset name carries the variant, so nothing pinned can be overwritten. The
per-TU timings artifact is `timings-<platform>-wc0<level>`;
`platforms=linux-x64,windows-x64` skips the macOS leg, whose compile is the
long pole. A skipped leg uploads no timings artifact, so it cannot be mistaken
for a measurement.

## Test builds at O0, production at O3

The policy is explicit: **O0 while debugging, O3 for release.** Both use the
same pinned generated C; only the opt level and the link shape differ.

Test/debug build (engine `libwc_generated.a` at O0, host `libwebloxhost.a` at
Release/O3, executable `weblox`):

```sh
cmake -S . -B build-o0 -DCMAKE_BUILD_TYPE=Release \
  -DWEBLOX_ENGINE_MODE=source -DWEBLOX_ENGINE_OPT=O0
cmake --build build-o0 -j2
```

Production build (default `prebuilt`, auto-selected O3): downloads the pinned
`engine-<platform>-static-o3.tar.zst`, links it whole-archive, and never
recompiles generated C:

```sh
cmake -S . -B build-o3 -DCMAKE_BUILD_TYPE=Release
cmake --build build-o3 -j
```

Debug build against the published O0 archive (no generated-C compile):

```sh
cmake -S . -B build-prebuilt-o0 -DCMAKE_BUILD_TYPE=Release \
  -DWEBLOX_ENGINE_MODE=prebuilt -DWEBLOX_ENGINE_OPT=O0
cmake --build build-prebuilt-o0 -j
```

A bare `prebuilt` configure on this branch pins 0.749
(`version-aef21dbbee1e453e`) and selects the 0.749 O3 archive, so it passes the
`WC.h` check; the 0.749 O0 build above is the debugging path, not the only one.
All three platforms now select the 0.749 O3 archive; macOS's was published on
2026-12-05 and pinned.

Do not ship a `source` build: the O0 development executable was **962 MB**
because unoptimised generated C plus whole-archive is ~1.1 GB of object code;
the `1ef` O3 executable was **296,473,616 B** and the 0.749 O3 one measures
**375,194,368 B**. The O0 whole-bundle compile
measured **17 m 05 s** on a 4-vCPU Linux runner. On this 8-core dev box the
measured peak for `WC_0.c` alone is **4.28 GB**, and total RAM is 7.6 GB, so
cap `-j` (2 is safe here) rather than starting eight clangs.

The test track is now 0.749: use the 0.749 O0 archive, or source mode on the
0.749 generated C. Do not pair a 0.749 host with the 1ef O3 archive or the 1ef
generated C: imports bind by name, and a missing name is a stub, not a compile
error. `prebuilt` rejects the pair at configure time by checking the archive's
`include/WC.h` against `WC_H_SHA256`.

## Linking on macOS

The `1ef` archive puts ~370 MB of arm64 code into one `__TEXT`:

| Section | Size |
| --- | --- |
| `__TEXT` | `0x16ab0000` = 380,043,264 B |
| `__text` | `0x16147848` = 370,444,360 B |

arm64 `b`/`bl` reach ±128 MB (134,217,728), so a Mach-O image this size cannot
encode its own calls and the linker must insert branch islands or thunks.
Measured on `macos-26-arm64`:

| Linker | Result |
| --- | --- |
| Apple ld-prime (default) | fails: `fixup error (kind=arm64_b26)` at `_main`+0x34, `displacement=370445196` (run 46439081510) |
| `ld64.lld --slop_scale=100` | fails: `createThunk: FIXME: thunk range overrun` (run 46448289779) |
| `ld64.lld --slop_scale=32768` | fails the same way (run 46474528579, lld 23.1.6) |
| `ld64.lld --slop_scale=4000000` | **links; smoke passes** (run 46476201055, job 3 m 42 s) |
| `-ld_classic` | still linking after 28 min; removed in Xcode 27 |

LLD's `--slop_scale` counts thunks of 12 B, and in 23.1.6 it is **not
padding**: `TextOutputSection::finalize` uses `slopScale * 12` only as the
reserve it compares with the next input section's end before deferring a
thunk, while `createThunk` appends to the end of the section and aborts once
that end is more than 128 MB past the call site. The largest input section in
the pinned archive is **27,242,984 B**, so 32768 (393 KB) was two orders of
magnitude short; 4,000,000 (48 MB) covers a full section step. LLD's default
is **256**. The host objects link before the archive, which puts `_main` early
and makes the 370 MB jump a *forward* branch — the case the budget exists for.

A macOS link attempt is cheap: the leg downloads the pinned archive and links,
so job 1,419,622,611,167 took **2 m 19 s**. The 4 h figure above is the engine
compile, not the link.

The wait is the cost. That run was created at 15:15:54 and the macOS job only
started at 15:41:33: **25 m 39 s of `macos-latest` queueing** before a 2 m 19 s
link. Budget ~30 min wall clock per macOS answer and do not treat the link as
the bottleneck.

Worse, a queued macOS job can die before it starts. Run 46462624951 queued job
`142002685353` at 16:30:16 with an empty `runner_name` and zero steps, then
cancelled it at 16:45:16 — **15 m 00 s, no code involved**. That is the
scheduler's 15-minute runner-acquisition timeout under a capacity incident
(2026-11-02…05; `actions/runner#4833`, community #211885), not a property of
the matrix, and a re-run usually gets a working machine. macOS is back in the
`host-smoke` matrix; a three-leg probe on 2026-11-30 23:09Z (run
`46533923261`) acquired all three runners within a second. Retry a cancelled
macOS job with `gh run rerun <run-id> --failed`.

**Long term.** Upstream is replacing fixed slop with a multipass island/thunk
planner ([RFC, 2026-10-15](https://discourse.llvm.org/t/lld-mach-o-rfc-a-flexible-multipass-algorithm-for-branch-range-extension/92527));
PR #193372 already removes the slop reservation and reports `no more space for
a new thunk`. Expect `--slop_scale` to move or disappear, so re-measure this
section on an LLVM upgrade. If macOS ever has to link without a cooperating
linker, the durable answer is to partition the image so no `__TEXT` exceeds
128 MB (several dylibs), which is the standard relocation-overflow mitigation.

## Updating to a new client build

Follow [`ENGINE-UPDATE.md`](ENGINE-UPDATE.md) — it is the checklist, including
the import audit, the pin bump, the generator step and the three-platform gate.
The short version:

1. resolve `clientVersionUpload` from `/client-version/WebClientApp`
2. download the wasm and JS; record size and SHA-256
3. audit imports with `tools/wasm_imports.py` and read `WebClient.js`
4. regenerate the C with a recorded `wasm2c` version
5. update every pin in one commit
6. build the engine at O3 on all three platforms
7. re-check the 19 named exports (there are no `f<number>` hooks)
8. run `host-smoke` (Linux, Windows, macOS); all three legs must pass,
   re-running the macOS job if it is cancelled before it starts

## The toolchain is not pinned

Added 2026-12-05. `verify-toolchain` only checks that `clang` exists, and
`build-engine.yml` compiles with whatever `clang` the runner image ships. That
is still not a fixed compiler, but archive size does not measure it:

| `engine-linux-x64-static-o3.tar.zst` | Built | `clang` in `.comment` | `libwebloxengine.a` |
| --- | --- | --- | --- |
| 97,508,779 B, `79ed5670…` | 2026-12-05, run `47564885723` | Ubuntu clang 18.1.3 (1ubuntu1) | 520,022,864 B |
| 126,355,803 B, `3de3e78f…` | 2026-12-05, run `47473647819` | Ubuntu clang 18.1.3 (1ubuntu1) | 763,407,744 B |
| 97,517,327 B, `6053487e…` | 2026-12-03, run `47145531396` | Ubuntu clang 21.1.8 (6ubuntu1) | not kept |

The first two rows are the correction. An earlier version of this section
explained the 29.6% gap as codegen from 21.1.8 versus 18.1.3; the 2026-12-05
rebuild used 18.1.3 as well and landed at the 2026-12-03 size, so the compiler
string does not explain it. Both 18.1.3 archives carry `WC.h` `5f58ea91…` and
the same 35 members, and their `WC_0.o` has the same 99,771 undefined symbols
and the same section names, but 92,791,848 B against 73,017,040 B (`.text`
35,880,679 B vs 26,886,592 B, `.rela.text` 20,671,072 B vs 9,945,744 B): the
larger object leaves roughly twice as many calls across translation-unit
boundaries, which is what a lower effective optimisation level looks like.
`build-engine.yml` is byte-identical at both runs' commits and the generated
`WC_*.c` byte counts match in both `timings-linux-x64` artifacts, so the flag
text and the input were the same. **The cause is unknown**, and the 126 MB
archive has since been replaced on the Release, so it can no longer be
examined; settling it needs the archive kept together with the build's full
`clang --version` and `clang -###` output.

What the two runs do show is that an engine archive depends on the image of the
day, which is not what [`docs/RELEASE.md`](RELEASE.md) promises: the published
archive holds only `include/WC.h` and `lib/libwebloxengine.a`, with no
`meta.json` and no recorded toolchain (measured 2026-12-05).

To pin it: select `CC` explicitly in `verify-toolchain` (install
`clang-<major>` when the image lacks it), fail on a version that differs from a
`pins.env` entry, and write that version into the archive. Until then, compare
engine builds only within one image.

## Resolved questions

- **Generator.** The retired `f807` shared bundle's generator is unknown. The
  `1ef` bundle is WABT **1.0.42** plus `tools/patches/0001..0003`, built by
  FetchContent from the same 1.0.42 release tarball vendored in `deps/wabt/`.
  Do not mix generator and runtime versions.  The vendored runtime is nearly
  verbatim: `wasm-rt-impl.c` adds a weak `weblox_wasm_trap_notify` call at the
  top of `wasm_rt_trap`, so the host can dump its import ring at the fault site
  (2026-12-05).  `WASM_RT_TRAP_UNALIGNED` unwinds like every other trap — a
  2026-12-03..05 detour returned for it, removed because V8 rejects those
  accesses — and `wasm_rt_trap` is `WASM_RT_NO_RETURN`, as upstream.  Re-check
  the hook on a WABT update.
- **Imports.** The old `f807` `WC.h` misses 63 imports. The new `1ef` `WC.h`
  declares **336 of 342** and has **0 missing**, including the 61-import WebGPU
  surface and the two web-client hooks. The pinned O3 archives are the `1ef`
  build — the linux archive's `include/WC.h` hashes to `d44188d6…` — so the
  shipped engine has that surface. See
  [`ENGINE-SOURCE.md`](ENGINE-SOURCE.md) and
  [`ENGINE-PRIOR-ART.md`](ENGINE-PRIOR-ART.md).
