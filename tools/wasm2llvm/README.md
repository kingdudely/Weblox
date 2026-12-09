# tools/wasm2llvm

Our own direct WebAssembly → LLVM translator for Weblox. Status:
**milestone 0 (census) implemented 2026-12-09**; emission milestones
next. Read `docs/WASM2LLVM.md` (Weblox root) for the full plan and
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
  symbols (existing `w2c_env_*` names for `env.*`, host-provided
  `weblox_memory_base` for the imported memory), statics for
  globals/table/tags, guard-page checked memory, statically linked
  into the host binary.

## Dependencies (deliberately minimal)

- `wasmparser` — parsing, validation, operator visitation.
- `inkwell` (LLVM 23 in CI, matching Wasmer 7.6) — arrives with the
  emission milestones; census builds without it on purpose.
- `rayon` — arrives with parallel per-function translation.

Not walrus (mutation IR, incomplete EH/GC-type coverage), not llvmkit
(inkwell is what Wasmer/Wasker actually ship on).

## Commands

```sh
# from this directory
cargo test                                        # fixture unit tests (seconds)
cargo run --release -- census <file.wasm>       # full operator census
cargo run --release -- manifest <file.wasm>     # import/export signature manifest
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
1. Skeleton emission (inkwell): signatures, imports as declared
   symbols, init (globals/data segments), exports as trapping stubs.
   Gate: link a stub host; `nm -u` == 348 imports + memory + libcalls.
2. Numeric + structured control (phis at merges), locals/globals.
3. Memory loads/stores + bulk ops + host size/grow symbols.
4. Tables + `call_indirect` (bounds + structural type-id check).
5. SIMD subset from the census. 6. Atomics. 7. Tail calls.
8. EH (`try_table`/`throw` → native landing pads; DWARF first, COFF
   later — stock Wasmer panics on COFF, measured).
9. Full module at full O3, six triples from Ubuntu, symbol manifests.
10. Turn harness vs wasm2c's 70–72 µs; targeted wasm-opt pre-pass
    (measured −24% downstream Wasmer compile, run 48323527160)
    re-evaluated against this translator.

Iteration budget: edit → fixture verdict <10 s, edit → link-and-run
<60 s, full module only in CI (`wasm2llvm-census.yml` pattern,
path-filtered). Heavy compiles never run on the dev laptop.
