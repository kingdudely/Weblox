# Engine artifacts: static only

**Decision: ship one static archive per platform. Remove the shared path.**

This supersedes the earlier "build both, ship static, iterate dynamic" plan
carried over from the Pluto docs. The shared path is still present in
`CMakeLists.txt` at the time of writing; it is dead weight and is scheduled for
removal in the next host change.

## Why static won

| Concern | Shared | Static |
| --- | --- | --- |
| Windows export ceiling | PE caps exports at 65,535; the module has 169,886 functions, so a curated `.def` is mandatory | no export table, no cap |
| Engine constants on Windows | require `GetModuleHandleA` + `GetProcAddress` by name (the old `dll_constant` hack) | linked directly |
| Loader surface | rpath / `install_name` / DLL search path / import library | none |
| Version skew at runtime | possible if the wrong library sits next to the exe | impossible, one file |
| Artifacts | one lib + one shared object per platform | one lib per platform |
| Consumer interface | link flags and search paths | one archive + the documented link line |
| Iteration cost | relink a small exe | whole-archive link |

The iteration objection was measured, not assumed:

```
whole-archive link, O0, 1.1 GB archive -> 962 MB executable: 18.96 s
```

Nineteen seconds is acceptable for a host edit. The remaining cost is **size**,
not link time: the O0 archive produces a 962 MB executable. The O3 set is now
published and pinned: `engine-linux-x64-static-o3.tar.zst` is 97,508,779 B
(`79ed5670…`) and Windows 103,399,907 B (`fbb83613…`) after the 2026-12-05
trap-hook rebuild; macOS is 93,171,132 B (`17f35f31…`) from run `47599723403`
on 2026-12-06, compiled by Homebrew clang 18.1.8 in 4 h 23 m 45 s. The earlier
Apple-clang attempt was cancelled at the 6 h job cap.
Optimisation solves the size problem; a shared library is not needed for it.

There is also no consumer that needs shared: the executor is a separate private
build that links the host and engine libraries, and there is one engine instance
per process (the module reserves 2 GiB of shared memory before its own logic
runs). Dynamic plugin loading is not a use case.

## What static requires

The archive must be linked **whole**, not lazily:

- Linux: `-Wl,--whole-archive libwebloxengine.a -Wl,--no-whole-archive`
- macOS: `-Wl,-force_load,libwebloxengine.a`
- Windows: `-Wl,/WHOLEARCHIVE:webloxengine.lib` (the `-Wl,` prefix is required;
  a bare `/WHOLEARCHIVE:` is treated as an input file by the clang driver)

The engine reaches its own code through function-pointer tables that no
undefined symbol points at. An ordinary archive link silently drops those
members and crashes at the first indirect call.

The archive carries the WABT runtime (`wasm_rt_*`), so linking `wc_runtime`
alongside it would collide. Only `source` mode links the runtime separately.

## CI matrix

Each platform builds on its own native runner with clang, not MSVC:

| Runner | Platform | Output |
| --- | --- | --- |
| `ubuntu-24.04` | `linux-x64` | `libwebloxengine.a` |
| `ubuntu-24.04-arm` | `linux-arm64` | `libwebloxengine.a` |
| `macos-15` | `macos-arm64` | `libwebloxengine.a` |
| `macos-15-intel` | `macos-x64` | `libwebloxengine.a` |
| `windows-2022` | `windows-x64` | `webloxengine.lib` |
| `windows-11-arm` | `windows-arm64` | `webloxengine.lib` |

Runner images are pinned rather than `-latest`; the labels moved during 2026
(README, "Runner images are pinned").

MSVC cannot parse the C11 `_Atomic` in the vendored WABT headers. `CC=clang` is
forced on every platform, and `bash` is the shell on all runners.

## Cross-platform status

All six targets publish an archive, and `deps/pins.env` pins each one after a
download and a `WC.h` check against `WC_H_SHA256`:

| Target | Published | Pinned | Note |
| --- | --- | --- | --- |
| `linux-x64` | O0, O3 | O0, O3 | |
| `linux-arm64` | O0 | O0 | O3 not built |
| `macos-arm64` | O0, O3 | O0, O3 | O3 4 h 23 m 45 s |
| `macos-x64` | O0, O3 | O0, O3 | O3 3 h 48 m 53 s |
| `windows-x64` | O0, O3 | O0, O3 | |
| `windows-arm64` | O0 | O0 | O3 not built |

The three newer targets were pinned on 2026-12-07. `host-smoke` on those
runners is the remaining gate: it failed before the pins with "no O0..O3 engine
archive is pinned for <platform>", not on a host defect. Do not claim support
until that gate is green.

Adding a leg means a new asset name, a new pin, and a new `CMAKE_SYSTEM_PROCESSOR`
case in `CMakeLists.txt`.

## Release layout

```
engine-<platform>-static-<opt>.tar.zst
  lib/libwebloxengine.a        (webloxengine.lib on Windows)
  include/WC.h
```

The opt level is part of the name so a rebuild at a different level cannot
silently replace a pinned asset. The `meta.json` named in
[`RELEASE.md`](RELEASE.md) is not produced by the current workflow; that is a
gap, not a feature.

## Removed by this decision

When the code change lands:

- `WEBLOX_ENGINE_LINKAGE` and the `shared` branch in `CMakeLists.txt`
- the Windows `dll_constant` path and `WEBLOX_ENGINE_DLL`
- the legacy `ENGINE_*_SHA256` pins in `deps/pins.env`
- the shared rows in `docs/ENGINE.md` and the release docs

The published legacy assets can stay on the Release for provenance; nothing
will download them.
