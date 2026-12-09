# wasm2c patches

## Patch application is verified (2026-12-02)

`apply_patches.py` used to prefer `git apply` whenever `git` existed. FetchContent
extracts WABT under `build-wasm2c/_deps/`, which is inside the Weblox worktree,
so `git apply` resolved `a/src/c-writer.cc` against the Weblox root and returned
0 without touching the WABT tree; `--reverse --check` also returned 0, so the
script reported every patch "already applied". The 0.749 module uses
`memory.atomic.notify`/`wait32`, and the skipped `0001` patch made `wasm2c`
abort in the `AtomicWait`/`AtomicNotify` `UNIMPLEMENTED` case. The script now
prefers `patch(1)` (which applies relative to the source directory) and
reverse-checks the tree after applying, so a silent no-op fails the build.

WABT's stock `wasm2c` (1.0.42) aborts on this module's
`memory.atomic.wait32/wait64/notify`, and its SIMD helpers only accept
unshared memories.  These three patches make the generator emit C for the
Roblox WebClient and make the generated C compile against WABT 1.0.42.

`tools/wasm2c/CMakeLists.txt` applies them via FetchContent's `PATCH_COMMAND`;
`tools/apply_patches.py` is that command and is idempotent. The normal path is
one command, and it also builds the generator from the pinned tarball:

**Build scope.** The patches are tied to WABT 1.0.42 and to the client build
that exposed the bugs. Re-test them on every generator or client update; a
clean `1ef` run is not a guarantee for the next module.

```sh
tools/gen_engine.sh /path/to/WebClient.wasm
```

For a plain WABT tree (the generator build uses the release tarball, not a
clone):

```sh
python3 tools/apply_patches.py <wabt-source-dir> tools/patches
cmake -S <wabt-source-dir> -B build -DCMAKE_BUILD_TYPE=Release -DBUILD_TESTS=OFF
cmake --build build --target wasm2c -j
```

The SIMDE submodule is only needed when compiling the generated C, not when
building `wasm2c`:

```sh
git submodule update --init third_party/simde
```

Generate the bundle:

```sh
build/wasm2c --enable-threads --no-debug-names \
  --module-name=WebClient --num-outputs=32 \
  /path/to/WebClient.wasm -o WC.c
```

## Patches

| File | What it does |
| --- | --- |
| `0001-wasm2c-atomic-wait-notify.patch` | Emits `wasm_rt_atomic_wait32/wait64/notify` with the memory pointer; declares them in `src/template/wasm2c_atomicops.declarations.c`. |
| `0002-wasm2c-shared-simd.patch` | Routes SIMD loads/stores through `GetMemoryAPIString` and adds `*_shared` SIMD helpers, so shared-memory SIMD uses `wasm_rt_shared_memory_t*`. |
| `0003-wasm2c-shared-default32.patch` | Stops appending `_default32` for shared memories. The template defines only `_shared`, and the `_default32` path is typed for unshared `wasm_rt_memory_t`. |

## Provenance and license

`0001` and `0002` come from **GLUE 5**, the GTA V WebAssembly-to-native port
(`mempage4k/glue5`, read through the public fork
`yoyo520956/glue5-se3`, `patches/wabt/`).  GLUE 5's `patches/README.md` states
that each patch is offered under the license of the project it changes, so
these WABT patches are **Apache-2.0**, not GLUE 5's GPL-3.0.  The upstream
GLUE 5 repository was blocked by a Take-Two DMCA notice on 2026-11-18; the fork
and the patch files were still reachable on 2026-11-29.  Keep this attribution
if the patches are submitted upstream.

`0003` is Weblox's fix for Roblox's 32-bit shared memory.  It is not present in
GLUE 5 because GTA V uses 64-bit memory and therefore never takes the
`_default32` path.

Patch SHA-256 (for the local copies):

```
a3593c6429b6b7dbf13544bb657ba56903e381549aeed09f86b42ce14ef8476a  0001-wasm2c-atomic-wait-notify.patch
0e90fb7756e10b4af286a830dadec63f5de2f4b842f974eb2262d6187c23e090  0002-wasm2c-shared-simd.patch
5fc1fecadde4ce7f8ebf97f090a0bea460f324d8f3fb225cca40cfb5438e2934  0003-wasm2c-shared-default32.patch
```

## Measured result

On `version-1ef59424f70d4932`, WABT 1.0.42 with all three patches:

- generation: **93 s**, exit 0
- output: 32 `WC_*.c`, ~2.3 GB; `WC.h` 288,369 B; `WC-impl.h` 8,596,155 B
- imports: **342** total, **336** declared in `WC.h`, **0 missing**
- `_shared_default32` calls: **0**
- `wasm_rt_atomic_wait32` call sites: **2**; `wasm_rt_atomic_notify`: **3**
- `WC_16.c` (52 MB): `clang -std=gnu11 -fsyntax-only` passes in **18 s**, 0 errors

The compiler still emits `-Wincompatible-pointer-types` warnings for
`memory_init`/`memory_copy` on shared memories (WABT types those helpers as
`wasm_rt_memory_t*`); the build uses `-w`, and GLUE 5 suppresses the same
warning with `-Wno-error=incompatible-pointer-types`.

The generated header declares the three atomic functions; `src/atomics.c`
implements them as ordinary host functions.  The new bundle needs no atomic
macro redirect.  `tools/make_overlay.py` keeps the redirect only for the old
`f807` header, whose wait/notify helpers are no-ops, and for `--trap-trace`.

## Upstream status

`0001` (wait/notify) and `0003` (`_default32`) are proposed upstream against
WABT `main` in [WebAssembly/wabt#2925](https://github.com/WebAssembly/wabt/pull/2925)
and `0002` (shared-memory SIMD) in
[WebAssembly/wabt#2926](https://github.com/WebAssembly/wabt/pull/2926); both are
drafts and carry ports of the changes, not these files. Until they merge, the
pinned 1.0.42 plus these patches is the only generator that produces `1ef`:
`main` still aborts in the shared `UNIMPLEMENTED` case for
`AtomicWait`/`AtomicNotify`/`CallRef`/`ReturnCallRef`
(`src/c-writer.cc:4429` at `2cefeba`).

Keep the provenance below if the patches are submitted upstream.

## Why not a standalone compiler?

See [`docs/ENGINE-PRIOR-ART.md`](../../docs/ENGINE-PRIOR-ART.md).  In short:
`w2c2` lacks exception handling, Wastrel lacks SIMD, and Wasmtime/Wasmer/WAMR
are runtimes with their own VMContext ABI.  Patched wasm2c + a hand-written
host is the only production path found that keeps a direct C ABI for this
module; GLUE 5 ships the same architecture for GTA V.  Removing the import
table from the Wasmer route is a one-function change in its translator rather
than a new project — see [`docs/WASM2LLVM.md`](../../docs/WASM2LLVM.md).
