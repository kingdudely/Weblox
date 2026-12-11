# tools/wasm2llvm

Our own direct WebAssembly → LLVM translator for Weblox. Status:
**milestones 0–8 implemented 2026-12-10, plus chunked parallel
emission**: census/manifest, the inkwell skeleton emitter,
numeric/control body translation, checked memory/bulk-memory
translation, tables + `call_indirect`, the full regular SIMD
set, atomics, and EH. All 156,294 pinned-module bodies
translate (0 stubbed); remaining unsupported surface is tail
calls / relaxed SIMD / GC (0 sites pinned each).
Read `docs/WASM2LLVM.md` (Weblox root) for the full plan and
`docs/FINDINGS.md` for measured numbers. This file is the entry point
for humans and other AIs starting here.

## Why ours, why here

- No fork to maintain: Wasmer/WAMR/WAVM/Wasker/MLIR are references and
  test oracles, not build inputs. Their opcode→LLVM mapping decisions
  are studied and reimplemented in our own structure.
- Lives in Weblox as a standalone Cargo package (not in the `rust/`
  host workspace) so host builds never inherit the inkwell/LLVM
  dependency. Binary and package are named `wasm2llvm`; the directory
  can be extracted to its own repo later without restructuring.
- Target shape (non-negotiable, see plan doc): pure wasm signatures,
  no vmctx/instance pointer, imports as direct `extern "C"` link-time
  symbols (existing `w2c_env_*` names for `env.*`, engine-defined
  `weblox_memory_base` variable the host assigns), statics for
  globals/table/tags, guard-page checked memory, statically linked
  into the host binary.

## Dependencies (deliberately minimal)

- `wasmparser` — parsing, validation, operator visitation.
- `inkwell` 0.11, optional and feature-selected: `llvm19` (local
  dev + CI gate) or `llvm23` (matches the Wasmer 7.6 bake-off
  pipeline). Default features build no LLVM at all, so the
  census/manifest/plan/stub-host path stays a seconds-long loop.
- `rayon` — arrives with parallel per-function translation.

Not walrus (mutation IR, incomplete EH/GC-type coverage), not llvmkit
(inkwell is what Wasmer/Wasker actually ship on).

## Commands

```sh
# from this directory
cargo test                                        # fixture unit tests (seconds, no LLVM)
cargo run --release -- census <file.wasm>       # full operator census
cargo run --release -- manifest <file.wasm>     # import/export signature manifest
cargo run --release -- plan <file.wasm>         # structured plan summary (const-eval audit)
cargo run --release -- stub-host <file.wasm> out.c
LLVM_SYS_191_PREFIX=/usr/lib/llvm-19 \
  cargo run --features llvm19 -- emit <file.wasm> out.o [--triple T] [--ir out.ll]
cargo test --features llvm19                    # + LLVM fixture tests (needs LLVM 19)
```

`census` is streaming (flat memory, single thread): measured 19.9 s
on the pinned 104 MB module on the dev laptop (2026-12-09, release
build). Reproduce with
`build/wasm2rs-spike/WebClient.wasm` locally or the CDN URL in
`.github/workflows/wasm2llvm-census.yml` in CI.

## Milestones

0. **Census + manifest (done).** Defines the exact implementation
   checklist: 41,961,153 operators, 418 distinct, over 156,294 bodies.
   Notable: `TryTable` 357,414 / `ThrowRef` 228,160 / `Throw` 4;
   SIMD 204 distinct (699,952 sites); atomics 33 distinct (163,907);
   **no** relaxed-SIMD, `MemoryGrow`, table get/set/grow, ref.func, or
   return-call operators in the pinned module.
1. **Skeleton emission (done).** Pure signatures, imports as
   declared external symbols, static globals/table/data blobs,
   `weblox_init` (active-data memcpy + start call), trapping
   defined stubs + export wrappers, aliases for data exports.
   `weblox_memory_base` is engine-defined (host assigns it);
   `weblox_import_refs` scaffold makes every import relocation
   real so the gate cannot pass vacuously — removed when call
   sites land. Gate (`.github/workflows/wasm2llvm-emit.yml`):
   `nm -u` == 348 imports (+ `memcpy` iff active data), links
   against `stub-host` output. Multi-result = struct return.
2. **Numeric + structured control (done).** Full scalar i32/i64/
   f32/f64 arithmetic (incl. saturating truncs, rotates via
   `llvm.fshl/fshr`, min/max via `llvm.minimum/maximum`),
   conversions/reinterprets/extends, locals (allocas; declared
   locals zero-initialized) and globals, direct calls, and
   block/loop/if with SSA phis at merges + loop-header phis for
   loop params (`src/body.rs`). Unsupported operators
   (memory/SIMD/atomics/EH/call_indirect/…) stub the *function*
   (counted in the emit stats), never a partial body. Known gap:
   div/rem-by-zero and trapping float→int conversions lower to
   LLVM poison semantics pending explicit trap checks.
   29 fixture tests, incl. JIT-executed control-flow cases.
3. **Memory loads/stores + bulk ops (done).** All scalar
   load/store widths (sign/zero-extend, unaligned-safe align 1),
   `memory.size/grow/copy/fill/init` + `data.drop` on memory 0
   (32- and 64-bit index types). Host assigns
   `weblox_memory_base` + `weblox_memory_len` (bytes) before
   `weblox_init`; `memory.grow` forwards to host
   `weblox_memory_grow` (updated base/len on success). Every
   access is range-checked (`len <= limit && addr <= limit-len`)
   against the len variable, traps via `llvm.trap` (bare
   `unreachable` measured to fall through padding at O0);
   bulk ops check before copying and lower to
   `llvm.memcpy/memmove/memset`. `weblox_data_len[i64]` tracks
   segment lengths (active segments start dropped at 0).
   Memory fixtures use a linked-object C-driver harness —
   MCJIT ignores `add_global_mapping` for defined globals
   (measured), so JIT tests cannot set the engine variables.
   37 fixture tests under llvm19 (incl. the return/br
   below-frame-value regressions that took pinned-module
   translate-errors from 90 to 0 — see FINDINGS).
4. **Tables + `call_indirect` (done).** Funcrefs are pointers
    to per-function descriptors `{ fn_ptr, canonical_type_id }`
    (structural type ids dedup identical signatures), so
    `call_indirect` checks bounds (per-table length variable) +
    null + type id, then calls through the descriptor.
    `table.get/set/size/fill/copy/init`, `elem.drop` and
    bounded `table.grow` translate (unbounded grow stubs its
    function); passive elem segments get live lengths,
    active/declared start dropped. Pinned gate: 87,511
    translated (+11,290), zero `translate-error`, emit
    88.38 s / object 165,855,440 B — see FINDINGS. 45 fixture
    tests under llvm19 (8 new, incl. linked trap tests).
5. **SIMD (done).** The full regular fixed-width set over
    `<16 x i8>` values bitcast to lane types: checked
    load/store forms (extend/splat/zero/lane), shuffle,
    swizzle, splat/extract/replace, all lane arithmetic
    (saturating via `llvm.*.sat`, shifts masked mod lane
    bits), cross-width extend/narrow/pairwise/extmul/dot/
    q15, float intrinsics with NaN-propagating min/max, and
    lane conversions. Relaxed-SIMD stays unsupported (0
    sites pinned). Pinned gate: 96,374 translated (+8,863),
    zero `translate-error`, emit 233.10 s / object
    286,041,472 B — see FINDINGS. 50 fixture tests.
6. **Atomics (done).** The full threads set: atomic
    load/store/RMW/cmpxchg at every width as LLVM `seq_cst`
    atomics behind bounds + natural-alignment guards
    (unaligned traps, as in V8/wasm2c), `atomic.fence`, and
    wait/notify forwarded to host `weblox_mem_atomic_*`
    functions (always-u64 checked address; wait traps
    in-engine on non-shared memory). Pinned gate: 105,400
    translated (+9,026), zero `translate-error`, emit
    668.00 s / object 326,795,296 B — see FINDINGS. 54
    fixture tests.
7. **Tail calls (done).** `return_call(_indirect)` +
   `call_ref`/`return_call_ref` with EH pops sequenced
   before the call (0 sites pinned; fixture-proven incl.
   throwing-tail-callee escapes the departed frame).
8. **EH (done).** `try_table`/`throw`/`throw_ref` via a libc
   setjmp/longjmp handler stack (no personality/C++ runtime);
   catch_all sites emit a single landing block. Pinned gate:
   all 156,294 bodies translate, 0 stubbed — see FINDINGS.
   **Chunked emission (done, inserted before the EH gate):**
   skeleton object + parallel per-range chunk objects linked
   with `ld -r`; peak RSS bounded by chunk size × threads
   instead of module size. Emit 198.65 s (was dying ~46–80
   min single-module), object 1,326,360,024 B. 58 fixture
   tests. **Guard-page elision (done, memory32):** scalar/
   atomic bounds checks omitted under a 4 GiB reservation +
   guard-page host contract (SIMD/bulk/alignment checks
   stay) — emit 117.62 s, RSS 6.3 GiB, object 797.5 MB.
9. **Optimization + triples (step 1 done).** Curated
   per-chunk IR pipelines at `--opt-level 1|2` (level 3 =
   `default<O3>` experiment): O2 pinned object 355.9 MB
   (was 797.5 MB at O0) at 1,249 s emit in its own CI job;
   instanalyse abort measured and excluded. Six-triple
   emission green (ELF via `ld.lld -r`; Mach-O/COFF emit
   chunk-object sets — no relocatable linker available).
   Remaining: full-O3 cost/benefit via the turn harness,
   LTO across chunks, host integration.
10. Turn harness vs wasm2c's 70–72 µs; targeted wasm-opt pre-pass
    (measured −24% downstream Wasmer compile, run 48323527160)
    re-evaluated against this translator. **Driver scaffold
    (in progress, 2026-12-11):** `driver/` links the engine
    object with faithful host imports — constructors complete
    with 0 contained traps and prepare+VFS succeed (2,913
    assets); the engine-main probe blocks on the fibre/worker
    wall. Idle turns measure 5 µs and are not yet comparable.
    See [`driver/README.md`](driver/README.md) and FINDINGS.
    **Update:** a br_table dedupe bug (repeated depths landing
    on wrong merges) blocked guest `%f` formatting and hence
    `initialize()`; fixed with regression fixtures. The driver
    now runs engine main + JSPI fibres + worker fibres to
    steady-state turns (600 sampled, median 2 µs release,
    idle/no-network — not yet comparable; see FINDINGS).
    **Update:** real fetch (libcurl, disk-mirror cache), OPFS,
    and time/canvas misc imports; a host-snapshot poison bug
    (nested dispatch overwriting the host snapshot with a
    creator fibre's globals, so turns ran on worker #1's
    TCB/TLS and panicked `4472ae0-Event,10`) is fixed — the
    engine now reaches `launchUGCGame` → join attempt →
    `joinGameFailed state=12`, the C host's dummy-cookie
    endpoint. GL/WebGPU remains the next wall.

Iteration budget: edit → fixture verdict <10 s, edit → link-and-run
<60 s, full module only in CI (`wasm2llvm-census.yml` pattern,
path-filtered). Heavy compiles never run on the dev laptop.
