# Ideas and deferred decisions

Not a plan of record. Each entry says what it is, what it would buy, and what is
already known. Numbers are measured unless marked **unknown**.

## Scope: one engine pin, re-checked every update

Every count, size, hash and import name here is a **snapshot of one client
build**, not a property of "the engine". Unless an entry says otherwise the
build is `version-1ef59424f70d4932` (`WC.h` `d44188d6…`), the pin when this was
written (2026-12-01). The pin moved to `version-aef21dbbee1e453e` (0.749) on
2026-12-03; entries that name `1ef` keep their original numbers.

A client update can add or remove imports, change an asset size, change an
asm-const key, or change a hook's arity. When `WASM_VERSION` moves, re-run
`docs/ENGINE-UPDATE.md` (`tools/wasm_imports.py` for imports,
`tools/fsindex_to_meta.py` for `data/meta.json`) before trusting any number
here. An entry marked **unknown** has not been measured on any build.

## 1. Embed the client asset list instead of shipping `data/meta.json`

### What the file actually is

`data/meta.json` is the **client asset index**, not engine metadata. It is a
flat `[{"path","size"}]` array: **2,913 entries**, **226,145 B** on disk, for
**129,098,078 B** of assets. It is generated from
`data/WebClient.fsindex.txt` (**56,239 B**) by `tools/fsindex_to_meta.py`,
because the `1ef` deployment serves no `data/meta.json` (403) and
`WasmPlayer.js` loads the fsindex instead (`data/README.md`).

`vfs.c` registers every path and size with the engine's VFS. The size is not
advisory: a stale one fails at boot with `No verified patch could be loaded`,
and the `want=` in that message is the stale size.

At startup `register_metadata()` tries, in order:

1. `WC_META`, if set;
2. `<executable-dir>/data/meta.json`;
3. `<executable-dir>/../share/weblox/data/meta.json`;
4. `data/meta.json` relative to the **working directory**;
5. `WEBLOX_SOURCE_DIR/data/meta.json`, dev builds only;
6. a four-entry compiled-in manifest whose sizes are all `1`.

Step 6 is not a usable list. It exists so the engine throws inside
`initialize()` with a named path instead of an empty VFS. Steps 2 and 3 were
added on 2026-12-05, so the shipped bundle works from any working directory.

### Is the separate file required?

No. Nothing in the list is dynamic: `WEBLOX_ASSET_BASE` in `vfs.c` is a
`#define` naming `version-1ef59424f70d4932-RobloxWebClient/`, so the client
version is already compiled into the binary. The asset list is exactly as
version-bound as the code, and shipping it as a loose file only adds a
working-directory requirement.

### Proposal

Embed the list at build time (CMake `file(READ)` into a generated array, or an
assembled object) and keep `WC_META` as the override. Drop the cwd-relative
candidate; keep the source-tree fallback for dev builds.

- **Buys:** `bin/weblox` runs from any directory; `share/weblox/data/meta.json`
  leaves the package; one less file for the tarball and the copy list.
- **Costs:** ~226 KB in the binary (<0.25% of the 98.9 MB Linux binary; Windows
  and macOS delta **unknown**), one CMake rule, one C array, install-rule and
  workflow copy-list changes, docs.
- **Keep:** `WC_META` — pointing a build at a regenerated index is how a new
  client build gets smoke-tested before a re-pin.

The executable-relative alternative was implemented on 2026-12-05 (steps 2 and
3 above), which fixes the user-facing bug with less work but keeps the file
requirement. Embedding remains the smaller package: one file, no lookup order.

### Do not confuse it with `share/weblox/meta.json`

That one is the host/engine **pairing record**, generated from
`cmake/meta.json.in`: host version, engine pin, opt level, asset name and
SHA-256, `WC.h` SHA-256, toolchain. No file under `src/` opens it; it is for
packagers and humans, and should stay a file.

## 2. Host backlog

Ordered by what the current docs imply, not by size.

1. **Publish — workflow in place, not yet exercised.** A `workflow_dispatch`
   with `publish=true` runs `build-host`'s `publish` job, which attaches the
   SDK and runnable archives to the pinned engine Release. A dispatch without
   `publish` remains artifact-only. As of 2026-12-05 nothing has been
   published, so the job is still untested.
2. **Third-party discovery in `weblox.pc`.** The `.pc` names SDL3, curl,
   ngtcp2, nghttp3 and OpenSSL but neither bundles nor locates them. A consumer
   without them on the default search path fails to link. How much of this can
   be solved with `Requires.private` versus a documented prefix is **unknown**.
3. **Audio / text-input / timezone ports.** `HOST-PARITY.md` is explicit: a
   missing Pluto `.c` file is not automatically a missing import. The audit is
   in section 4 below: audio and text input are real, `web_video.c` is not a
   video decoder, and the WebSocket imports are unimplemented in both hosts.
   The 110-name split is `1ef`; regenerate the stub list for a new header
   before planning a port.
4. **Executor packaging.** The executor stays out of the public release; it
   consumes host + engine libraries. That is the reason the 236 KB archive
   exists, and it is not exercised by CI.

## 3. Engine and build decisions

**Shipping stays all-O3.** The pinned 0.749 bundles are all-O3, and
`wc0_opt` defaults to empty, meaning "same as `opt`". Working on the host does
not touch this: no leg of `build-host` compiles the engine, and `host-smoke`
consumes the same pinned archive every push.

**`wc0_opt` stays as a measurement escape hatch.** Demoting `WC_0.c` alone is a
**2.23x** build win on linux-x64 (43 m 59 s against 1 h 38 m 13 s) and **2.92x**
on windows-x64 (29 m 56 s against 1 h 27 m 24 s), run `46713292685`. It is not
shipped because the runtime cost is real: ~4 µs per engine turn, **+5.6%** on
this box, where `present_us_median` is 50.2 ms. The variant name carries the
opt level, so it can never replace a pinned all-O3 asset.

Deferred, both **unknown**:

- **macOS engine builds on Ubuntu.** Measured 2026-12-06: Homebrew LLVM 18.1.8
  finishes the arm64 O3 set in 4 h 23 m 45 s (`WC_0.c` 13,491 s), and macOS x64
  needs 10,654 s for that unit, so the 3x gap to Linux's 4,084 s is the hosted
  macOS runner, not the compiler. The durable fix is to cross-compile the
  Mach-O archive on `ubuntu-24.04` and keep native `host-smoke` as the gate;
  not attempted for the engine yet (`docs/ENGINE.md`).
- **A rendered-scene benchmark with vsync off.** The current harness is a
  non-rendered loop and `present_us_median` dominates it, so it cannot compare
  two engines on anything but startup and turn cost.

## 4. Source reuse: `~/pluto-roblox`

### What is actually there

`kingdudely/pluto-roblox` is a fork of `Goofy-LLC/pluto-roblox` with a single
commit (`4841dd6`, "Initial Pluto source"). **No license is detected**: the
GitHub license API returns 404 for both the fork and upstream (checked
2026-12-01). Nothing may be copied into the public Weblox tree until that is
resolved.

The host is `weblox-windows-host/`, Windows/MinGW only, and is pinned to the
retired `f807b21caba84809` engine: its `WC.h` is **233,354 B / 4,366 lines /
`112c40e4…`**, against `1ef`'s **288,369 B / 5,384 lines / `d44188d6…`** in
Weblox. Its own README claims **269 / 277** imports implemented for that older
module. Weblox still has **110** generated no-op imports from the pinned `1ef`
header (`build-static/stubs.c`): **59** GPU names, **12** text-input names,
**9** WebSocket names, **4** time/zone names, and 26 assorted. (The older
`build/` tree's 45 came from the retired `f807` header, not `1ef`.)

`.weblox-build/weblox-restore` is a clone of Weblox at `9a8b283`, older than
the current `5f68712`; it adds nothing.

### What is worth taking

| Pluto file | Lines | Fit in Weblox |
| --- | --- | --- |
| `web_audio.c` | 208 | real; SDL3 only, no Win32 calls |
| `web_input.c` text-input section | ~200 of 1,311 | the 7 text imports + `SDL_EVENT_TEXT_INPUT` |
| `smoke.c` `_gmtime_js` / `_localtime_js` / `_mktime_js` / `_tzset_js` | ~100 | already implemented in `src/time_js.c`; reference only |

**Audio is the clean win.** It calls `w2c_WebClient_FMOD_JS_MixFunction` (in the
`1ef` header) and dispatches seven `emscripten_asm_const` keys. Pluto's keys
(8686439, 8686645, 8685650, 8686089, 8685627, 8686417, 8686142) are `f807`'s
and do not exist in `1ef`; the equivalent `1ef` closures are in the
9112xxx–9118xxx range (sample rate 9115514 / 9117655 / 9118217, DSP 9111979,
and the worklet/mix keys between). `src/asm_const.c` now keys those to
constants. Wiring needs an SDL audio device for `audio_frequency` (the window
currently initialises `VIDEO | EVENTS | GAMEPAD` only) and a service call after
`weblox_deferred_pump` in `main.c`, mapped to the `1ef` keys rather than
copied from Pluto.

**Text input is an adaptation, not a copy.** The import signatures are
byte-identical between `f807` and `1ef`, and the two exports it calls
(`on_virtual_text_changed`, `on_return_pressed`) exist in `1ef`; but Pluto
addresses guest memory as `env->memory->data` and keeps state in its own
`struct WebInput`, while Weblox uses `guest_ptr` and the `weblox_instance`
global. Expect ~200 lines, not 1,300: the rest of `web_input.c` is
keyboard/mouse/gamepad listeners Weblox already implements in `window_sdl.c`.

### What is not worth taking

- `web_video.c` (**1,596 lines**) is the OpenGL ES implementation, not video
  decoding. Weblox has `gl.c` + `window_sdl.c`; this duplicates them.
- `web_transport.c` (1,191 lines plus a Rust `wtransport` helper) is the
  transport Weblox replaced with ngtcp2/nghttp3.
- `web_games_api.c` and `web_ipc.c` are Win32 services (`windows.h`,
  `winhttp.h`, `bcrypt.h`), not wasm imports.
- `weblox_overlay.cpp` is C++/ImGui; Weblox is C11 and ships no overlay.
- **The WebSocket imports are not implemented there either.** `smoke.c`
  returns `(u32)-1` from `emscripten_websocket_new` and `(u32)-3` from every
  other one, so Pluto cannot close that gap.
- **There is no WebGPU surface to take.** Pluto's `f807` header predates the
  59 `wgpu*` / `emwgpu*` imports in `1ef`. Weblox defines all 59 and forwards
  them to `webgpu_dispatch()`; the wrapper-pointer table that keys the
  engine's `emwgpuCreate*` handles is in place, and the 0.749 WebGPU path
  renders a visible frame (2026-12-05).

This comparison is a 2026-12-01 snapshot: Weblox at `1ef`, Pluto at `f807`. If
Pluto's host is updated or the Weblox pin moves, redo the table; do not assume
its gaps and matches survive either change.

### The executor is not separable yet

`web_luau.c` is 6,028 lines and is compiled into the Windows host;
`luau_bridge.cpp` hooks engine internals by function index
(`WC_2.c::w2c_WebClient_f110130`), and `web_games_api.c` / `web_ipc.c` use
WinHTTP and Windows keyboard-layout APIs. Deleting `weblox-windows-host/`
would delete the executor with it. Making Pluto "only the executor" means
first rebasing it onto the Weblox host package (`docs/RELEASE.md`), which is a
port, not a deletion. It would also stay outside the public release
(`docs/HOST-PARITY.md`).

### Recommendation

Use Pluto as a reference for audio, text-input glue and the time functions; do
not vendor its host. Resolve the license question before any line is copied,
and tag the Pluto repo before deleting anything.

## Before starting host features

1. Decide item 1 (embedding). It changes the install tree, the tarball copy
   list, and the docs; doing it after feature work means touching them twice.
2. Decide the release shape (item 2.1). Same workflow, same packaging step.
3. Use the section 4 audit before any port decision. Audio, text input and the
   four time functions are the reusable parts; `web_video.c` and the WebSocket
   surface are not.
