# wasm2llvm: an engine that links like a normal object

Status 2026-12-10, branch `host-rs-experimental`. **Milestones 0–9 (step 1) are
implemented, plus chunked parallel emission**: `tools/wasm2llvm`
(this repo) contains the census + signature-manifest tool, the
inkwell skeleton emitter, numeric/control body translation,
checked memory/bulk-memory translation, tables +
`call_indirect`, the regular SIMD set, atomics, and EH
described below. **All 156,294 defined bodies of the pinned
module translate** (gate run `48598793278`: 0 stubbed, emit
198.65 s chunked); remaining unsupported surface is tail
calls (0 sites pinned), relaxed SIMD (0 sites), and
GC/old-EH operators (absent).
This file records the plan, the source locations and the
measured facts that bound it, so the work can start without repeating the
survey. Numbers are measured in this repository unless marked *estimate* or
**unknown**, and each unknown names how to measure it.

**Decision (2026-12-09): we write our own translator instead of forking
Wasmer's.** `tools/wasm2llvm` is a standalone Rust crate in this repo
(binary named `wasm2llvm`), built on `wasmparser` + inkwell + rayon.
Wasmer/WAMR/WAVM/Wasker/MLIR are references and test oracles, not build
inputs. Target shape is stricter than the original step list below:
pure wasm signatures, no vmctx/instance pointer anywhere, static
globals/table/tags, engine-defined `weblox_memory_base` variable the
host assigns its mapping to, imports as direct
`extern "C"` symbols (existing `w2c_env_*` names for `env.*`).

The goal: `WebClient.wasm` becomes native code that links into this host as an
ordinary object, with the 348 imports resolved by the linker as `extern "C"`
symbols — no import table, no lookup, no Wasmer object in the final link. The
module-state pointer stays; see [Keep the vmctx](#keep-the-vmctx).

## What the stock backend actually emits

Measured 2026-12-09 on the pinned module: CI run `48302358201`,
`.github/workflows/wasm2llvm-gate.yml` in `kingdudely/workflow-tests`,
`wasmer-compiler-llvm` 7.6, `LLVMOptLevel::Aggressive`, 4 threads,
`experimental_artifact(true)`, nothing instantiated.

| | value |
| --- | --- |
| wall | **672.5 s** |
| peak RSS | **6,346 MiB** |
| artifact | **339,004,872 B** `ELF 64-bit LSB shared object` (`DYN`), static-pie |
| undefined dynamic symbols | **11** |
| wasm import names among them | **none** |
| `DT_NEEDED` | none |

So the plan of record — "one relocatable `.o`, 348 plain `extern "C"` imports,
the linker catches a missing one" — is not what the backend produces. Every
function takes a `vmctx*` first argument, and an imported call is lowered in
`lib/compiler-llvm/src/translator/intrinsics.rs`, `imported_func()` (from line
1909):

```rust
let offset = offsets.vmctx_vmfunction_import(function_index);
let vmfunction_import_ptr = gep(ctx_ptr_value, offset);            // vmctx + offset
let body_ptr   = load(struct_gep(vmfunction_import_ptr, body));     // load 1
let vmctx_ptr  = load(struct_gep(vmfunction_import_ptr, vmctx));    // load 2
let include_m0 = load(struct_gep(vmfunction_import_ptr, include_m0_param));
```

Five IR operations to reach a function pointer, then an indirect call. No
symbol named after the import is ever created — which is why a 10-line probe
module importing `env.log` has no `log` symbol in its image.

## The seam

The patch is smaller than "rewrite the ABI layer". Three places:

| Where | What it decides | Change |
| --- | --- | --- |
| `lib/compiler-llvm/src/translator/intrinsics.rs`, `imported_func()` | how an imported function is reached | declare `module.add_function(mangled_name, wasm_sig, External)` and drop the GEP + two loads |
| `lib/compiler-llvm/src/abi.rs`, `func_type_to_llvm(..., Some(offsets), func_type, m0)` | the signature | for imports, the wasm signature verbatim: no `vmctx`, no `m0` |
| `FunctionCache` (same file) | per-import cached values | `vmctx` and `imported_include_m0_param` become dead for imports |

Everything else is reused untouched: memory lowering, tables, SIMD, EH
structure, the LLVM pass pipeline. `lib/compiler/src/engine/resolver.rs`
(which builds `VMFunctionImport` at instantiation) simply leaves the path for a
static build.

**`m0` is already handled.** `lib/compiler-llvm/src/config.rs:147` sets
`enable_m0: true` by default, documented as "passes pointer to the first memory
as a hidden first argument" (`config.rs:435`). `code.rs:2226` records the
exception that matters here: m0 is omitted when the target is a host function
or a function in another module. So imports do not need a fourth change; the
m0 parameter is already not passed to them. (An earlier note claimed 6.0.1
defaults it off. Not re-checked here — **unverified**.)

## Keep the vmctx

The plan said "no vmctx". That is the wrong target and it is what makes the
fork look like a rewrite: `vmctx` is the module instance state — linear memory
base, globals, table, tags. Something must point at those, and wasm2c pays for
its equivalent too (`wasm_rt_memory_t`, a globals array, the table).

What has to go is the **import indirection**: the part that costs the linker
check, the 348 slots and the null-slot segfaults. Keep the pointer, drop the
slots. One register held live per function is the entire cost.

So the target shape is: native code + one module-state pointer + imports as
direct `extern "C"` symbols.

## The runtime ladder

Each rung trades recoverability, not correctness. Line counts for L0 are
measured on the pinned runtime; L1–L3 are *estimates* from the plan, not
measurements.

| Rung | Shape | Size | Source |
| --- | --- | --- | --- |
| **L0** generic | WABT runtime + generated import trampolines | **1,618 lines** (666 `.c`) | measured, `deps/wabt/` |
| **L1** thin, dynamic | `mmap` + import table filled by lookup | ~100–150 *estimate* | — |
| **L2** thin + static link | imports are link-time symbols | ~20–40 *estimate* | — |
| **L3** + baked data segments, fatal traps | the `mmap` and nothing else | ~10–20 *estimate* | — |
| **L4** | impossible | — | someone must map the memory and supply the imports |

L0 measured 2026-12-09 from `deps/wabt/` (WABT 1.0.42): `wasm-rt-impl.c` 422,
`wasm-rt-mem-impl.c` 171, `wasm-rt-exceptions-impl.c` 73 — 666 lines of `.c` —
plus `wasm-rt.h` 744, `wasm-rt-exceptions.h` 140, `wasm-rt-impl.h` 68, for
1,618 lines total. An earlier verbal figure of 1,234 lines is not reproducible
from this pin and is superseded by these counts.

The floor is L3, and it is not new code: the host already maps the memory and
already implements every import. Two caveats at the low rungs, both real:

- the wasm stack shares the host's stack, so it needs a guard;
- the engine creates pthreads workers, so each thread needs its own setup. How
  much of the engine is actually multi-threaded per-turn is **unknown**; it is
  the one thing that could push the line count back up.

## The 11 undefined symbols

Ten live in `wasmer-vm` (`lib/vm/`); the eleventh is the standard C++
personality. Checked in the 7.6.0 tree on 2026-12-09.

| Symbol | Defined in | What a thin host needs |
| --- | --- | --- |
| `wasmer_vm_raise_trap` | `lib/vm/src/libcalls.rs` | `abort()` with a message; wasm2c uses `setjmp`/`longjmp` |
| `wasmer_vm_memory32_copy` | same | `memcpy` within the mapping |
| `wasmer_vm_memory32_init` | same | `memcpy` from the data image |
| `wasmer_vm_imported_memory32_fill` | same | `memset` |
| `wasmer_vm_data_drop` | same | no-op once segments are copied, or drop the image |
| `wasmer_vm_alloc_exception` | same | allocate the exnref payload |
| `wasmer_vm_exception_into_exnref` | same | wrap it |
| `wasmer_vm_read_exnref` | same | tag/payload accessors |
| `wasmer_vm_throw` | same | start the unwind |
| `wasmer_eh_personality2` | `lib/vm/src/libcalls/eh/gcc.rs` | the personality routine |
| `__gxx_personality_v0` | libstdc++ / libc++abi | link the C++ runtime, or reimplement |

Five are `memcpy`/`memset`/`abort`. Six are exception handling, and the module
carries two tags, so they are not a dead corner — this is the largest single
risk in the whole plan, larger than the import rewrite.

## What the pinned module actually contains (census, measured)

Measured 2026-12-09 with `tools/wasm2llvm census` on the pinned module
(104,059,139 B, sha256 `89741c54…`), streaming parse, single thread:
**19.9 s** wall on the dev laptop (release build). Reproduce:
`cargo run --release --manifest-path tools/wasm2llvm/Cargo.toml -- census <WebClient.wasm>`
(CI: `.github/workflows/wasm2llvm-census.yml`, artifact `census.txt`).

| census fact | value |
| --- | --- |
| type entries (all func types) | 904 |
| imports | 349 = 348 func + 1 memory (`env.memory`) |
| defined functions / code bodies | 156,294 |
| tables / defined globals / tags / exports | 1 / 15 / 2 / 86 |
| elem segments / data segments (data_count) | 1 / 3,682 |
| start function index | 351 |
| total declared locals (expanded) | 636,487 |
| total operators | **41,961,153** |
| distinct operator variants used | **418** |

Category findings that scope the translator (counts are occurrences):

- **EH is hot, not a corner:** `TryTable` 357,414, `ThrowRef` 228,160,
  `Throw` 4. The two declared tags are exercised constantly, so the
  landing-pad/personal­ity design is on the critical path.
- **SIMD:** 204 distinct v128 operators, 699,952 sites
  (`V128Store` 171,946, `V128Const` 116,162, `V128Load` 101,650,
  `I8x16Shuffle` 31,089 …). Relaxed-SIMD operators: **none**.
- **Atomics:** 33 distinct, 163,907 sites, dominated by
  `I32AtomicRmwAdd` (112,223). `MemoryAtomicWait32` 2, `MemoryAtomicNotify` 3.
- **Absent (do not build):** `MemoryGrow` (0; only `MemorySize` 3),
  table get/set/grow/size/fill/copy/init, `RefFunc`/`RefNull`/`RefIsNull`,
  return-call operators, relaxed SIMD. `CallIndirect` 245,535 uses the
  single funcref table populated by the one elem segment.
- Bulk memory: `MemoryCopy` 22,160, `MemoryFill` 19,406,
  `MemoryInit` 3,683, `DataDrop` 3,681.
- Scalar loads/stores dominate: `I32Load` 2,495,384, `I32Store` 1,411,546,
  `I64Load` 301,041, `I64Store` 497,634 (full histogram in the census output).

## Milestone 1 skeleton emission (implemented 2026-12-09)

`tools/wasm2llvm emit <in.wasm> <out.o> [--triple T] [--ir FILE]`
(feature `llvm19` locally/in the gate job, `llvm23` also selectable —
inkwell 0.11 carries both feature sets, so the LLVM version is a
Cargo feature, not a code fork). The emitter consumes the
LLVM-free `plan` module (`parse_plan`: types/imports/globals with
evaluated const inits/tables/tags/exports/elems/data/start; bodies
skipped, so fixture iteration stays in seconds locally and the
pinned-module plan parse measures 2.3 s release). Measured plan
facts for the pinned module: table initial 162,735 with one active
elem segment of 162,734 items; **all 3,682 data segments passive
(8,844,392 B), zero active**; 15 globals (all mutable i32 consts);
2 tags (both type 0).

Skeleton ABI choices, now fixed by fixtures:

- Pure wasm signatures: no vmctx, no hidden arguments. The one
  exception is multi-result functions, which return an LLVM struct
  of their results (imports included; the stub-host generator
  emits matching C struct typedefs).
- Imports are external declarations named `w2c_env_*` /
  `<module>_<name>`; defined functions are internal stubs named
  `weblox_f<index>` whose body is `unreachable`; function exports
  are external trapping wrappers under the export name; memory/
  global/table/tag exports are real LLVM aliases.
- `weblox_memory_base` is a `ptr` variable *defined* (null) in the
  engine object; the host declares it `extern`, assigns its
  mapping, then calls `weblox_init`. (First cut had it as an
  external declaration; the LLVM verifier rejects aliases to
  declarations — "Alias must point to a definition" — measured in
  the fixture tests. Engine-defined also keeps one owner.)
- `weblox_init` runs active-data `memcpy`s (none in the pinned
  module, so no `memcpy` undefined symbol there), then calls the
  start function. Table contents are a static initializer composed
  from the table init expression + active elem segments — no
  per-element stores in init. Passive data blobs are internal
  constant globals, referenced by milestone 3's segment table
  (below) so the backend keeps them.
- `weblox_import_refs` scaffold: an external array taking the
  address of every imported function (+ the memory-base variable).
  Without it, declaration-only imports emit no relocations and the
  link gate would pass vacuously. It is removed when real call
  sites (milestone 2+) reference imports directly.
- Object emission at opt level 0 (`RelocMode::PIC`); full O3 is
  milestone 9. Bounds traps arrived with milestone 3 (below).

Gate (`.github/workflows/wasm2llvm-emit.yml`, `llvm19-gate` job):
fixture tests on LLVM 19 *and* 23, pinned-module skeleton object,
`nm -u` must equal the 348 manifest import symbols (+ `memcpy`
iff active data exists), and the object must link against the
generated stub host (`wasm2llvm stub-host`). Numbers from the
first gate run are recorded in [`FINDINGS.md`](FINDINGS.md).

## Milestone 2 bodies (implemented 2026-12-09)

`src/body.rs` translates defined-function bodies over inkwell:
one explicit frame stack per function, operand stack as SSA
values, phis at block/if merges (collected from fall-through +
branch predecessors; a single predecessor needs no phi), loop
header phis for loop params seeded from the pre-header and
completed by back-edges, dead-code tracking after
`br`/`return`/`unreachable` until a merge with a real precedent
revives reachability. Locals are allocas (declared locals
zero-initialized — measured fixture failure when forgotten);
mem2reg promotion is left to the optimizer pipeline (milestone
9). Supported: full scalar i32/i64/f32/f64 ops incl. clz/ctz/
popcnt and rotates (`llvm.fshl/fshr` with masked counts —
oversized LLVM shifts are poison), saturating truncs
(`llvm.fptosi.sat` overload order (result, arg) — fixture
verified), float min/max/copysign via `llvm.minimum`/
`llvm.maximum`/`llvm.copysign` (NaN-propagating, wasm-shaped),
conversions/reinterprets/extends, `select`, locals/globals,
direct `call` (multi-result struct results extracted), `br_table`,
`ref.null/func/is_null`. Export wrappers now forward to the real
body (or import) instead of trapping.

Unsupported-operator policy: a pre-scan (`first_unsupported_op`)
runs before any emission; a body containing one (EH → 8;
memory ops landed in milestone 3, tables/`call_indirect` in
milestone 4, SIMD in milestone 5, and atomics in milestone 6,
all below)
keeps its trapping stub and is counted in the emit stats as
`stubbed_unsupported <op> <count>` (first unsupported op per
function). A mid-translation error deletes partial blocks and
falls back the same way (`translate-error`), so one body cannot
poison the module build — the count makes such fallbacks visible
in CI rather than silent. The `weblox_import_refs` scaffold
stays: stubbed functions may still be an import's only caller,
so the `nm` gate would otherwise under-report.

Known semantic gaps at milestone 2 (explicit, gated later):
integer div/rem by zero and trapping float→int conversions
lower to LLVM instructions with poison (not trap) behaviour on
overflow/zero — explicit trap checks ride with the
memory-guard milestone. Fixture tests (29 total under
`--features llvm19`, incl. 17 JIT-executed body tests) cover
loops with params/locals, block/if phis, `br_table`, early
return merging, dead code, globals, multi-result calls, and the
unsupported-stub path; the full pinned module runs only in CI
(`wasm2llvm-emit.yml` asserts at least one translated body —
measured counts/timings in [`FINDINGS.md`](FINDINGS.md)). The
`nm` gate's permitted non-import undefined symbols are now
`memcpy` plus the libm names LLVM lowers `llvm.ceil/floor/trunc/
rint` to at the baseline triple (measured on the pinned module:
`ceil, ceilf, floor, floorf, rintf, trunc`).

## Milestone 3 memory (implemented 2026-12-09)

Scalar loads/stores (all widths, sign/zero-extending) and the
bulk operators (`memory.size/grow/copy/fill/init`, `data.drop`)
translate on memory 0, for both memory32 and memory64 index
types (the address is zero-extended to i64 for the pointer
arithmetic; sub-word stores truncate, float accesses load/store
the float type directly). Pinned-module gate numbers (counts,
timings, object/RSS cost of the explicit guards) are in
[`FINDINGS.md`](FINDINGS.md), milestone-3 entry, CI run
`48357803862`; the 90 translate-errors that run exposed were
root-caused afterwards to return/br operand-stack truncation
destroying below-frame values (see the top FINDINGS entry,
run `48360151256`: 90 → 0).

Host contract, fixed by the linked-object fixtures:

- `weblox_memory_len` (bytes) joins `weblox_memory_base` as an
  engine-defined variable the host assigns before `weblox_init`.
  Bounds checks load it per access — no host call on the hot
  path, and the optimizer can hoist the load until a grow/call
  may clobber it.
- `memory.grow` forwards to the host `weblox_memory_grow`
  (address-typed pages in/out, `-1` on failure). A successful
  grow must update base/len before returning; a failed one
  leaves both unchanged. The stub-host generator emits a
  failing grow so link gates resolve it.
- `weblox_data_len` is an internal `i64` array with one entry
  per data segment: passive segments start at their byte
  length, active segments at 0 (their dropped post-init state;
  `weblox_init`'s copies then need no length fixups).
  `data.drop` stores 0; `memory.init` checks against the
  current entry. Empty segments point at a dummy byte so
  zero-length copies use a valid pointer.

Checks are explicit and overflow-free (`len <= limit &&
addr <= limit - len` in u64, checked *before* any copy for the
bulk ops, which then run as `llvm.memcpy/memmove/memset` with
alignment 1). The trap block calls `llvm.trap` before
`unreachable` — measured locally (2026-12-09): a bare
`unreachable` block emitted at O0 falls through padding and
segfaulted at a random address (exit 139); with `llvm.trap` the
same out-of-bounds load dies with SIGILL (exit 132). Access
alignment is set to 1: wasm permits unaligned accesses
regardless of the memarg hint, so the hint must not be promised
to the optimizer. Guard-page elision of the checks is
milestone-9 work; until then the checks are the semantics.

Fixture note (measured): MCJIT bakes defined-global addresses
at finalize time, so `add_global_mapping` cannot redirect
`weblox_memory_base/len` for JIT tests (`memory.size` read the
JIT's own zero). Memory fixtures therefore use a linked-object
harness instead — emit a real `.o`, link a small C driver
implementing the host contract, run it, assert on stdout. This
is slower per test (~cc invocation) but exercises the exact
host ABI the real host will use. 35 fixture tests total under
`llvm19` (6 new memory tests: scalar loads/stores incl.
unaligned + sign extension, size/grow forwarding, fill/copy
overlap, init/drop/active lengths, memory64, bounds-check IR).

Still unsupported in this area: multi-memory and GC-array
memarg targets (stubbed by name via the pre-scan's
memory-index guard). SIMD memory ops landed in milestone 5
(below) and atomics in milestone 6 (below).

## Milestone 4 tables + call_indirect (implemented 2026-12-09)

A funcref is a pointer to a per-function descriptor
`weblox_desc<index>` holding `{ fn_ptr, canonical_type_id }`.
Canonical ids dedup structurally identical signatures in the
type section, so the `call_indirect` check is structural
(fixture-measured: same signature under two type indices
matches; the pinned module's 904 types canonicalize too).
Descriptors were chosen over a parallel per-table type array
because a runtime `table.set`/`fill`/`grow` value carries its
type id with it — a parallel array cannot recover the type
of an arbitrary funcref operand.

`call_indirect` sequence: pop index + args, bounds-check the
index against `weblox_table<i>_len` (i64, initial = table
initial size), load the descriptor, trap on null, load +
compare the canonical type id, then `call` the descriptor's
function pointer with the call site's LLVM function type.
Traps use the milestone-3 `llvm.trap` blocks. Tables are
mutable descriptor arrays sized to their declared maximum
when bounded (16M cap) else their initial size;
`table.get/set/size/fill/copy/init`, `elem.drop` and bounded
`table.grow` translate (copy/init as `llvm.memmove`/
`llvm.memcpy` over the pointer array after checking all
ranges — `table.copy` overlap is memmove semantics, checked
against Node; fill/grow fill via a counted loop). Unbounded
`table.grow` stubs its containing function, counted like any
unsupported operator. Passive elem segments get descriptor
arrays and live lengths in `weblox_elem_len`; active and
declared segments start dropped at 0 (Node-measured).
`ref.func` returns the descriptor pointer, as do global and
table/elem constant initializers.

Pinned-module gate (CI run `48364745168`, both jobs green):
87,511 translated (+11,290), zero `translate-error`, no
`CallIndirect` stubs (asserted in the workflow), emit
88.38 s / 5,291,372 KiB RSS / object 165,855,440 B,
undefined still 359. The descriptor-per-function cost
(156,642 globals, defined symbols 165,307 → 322,723) is the
measured price; restricting descriptors to referenced
functions is a recorded follow-up once emit cost matters
more than the SIMD/atomics/EH milestones ahead of it.
45 fixture tests under llvm19 (8 new: dispatch +
duplicate-type canonicalization, multi-result indirect,
table64, get/set/fill, memmove-overlap copy, init/drop,
grow, and linked-object trap tests for null/OOB/type
mismatch).

## Milestone 5 SIMD (implemented 2026-12-09)

The full regular fixed-width SIMD set translates (`do_simd`
in `src/body.rs`, wired into the operator loop ahead of the
scalar match; the pre-scan's supported list grew in lockstep
and its memory-index guard now covers the SIMD memarg ops).
A v128 operand-stack value is the existing `<16 x i8>` LLVM
type from milestone 1. Lane operations bitcast to the lane
vector type (`<16 x i8>`, `<8 x i16>`, `<4 x i32>`,
`<2 x i64>`, `<4 x f32>`, `<2 x f64>`), emit the native LLVM
vector instruction, and bitcast back:

- **Memory:** `v128.load/store` plus the 8x8/16x4/32x2
  sign/zero-extending loads, splat loads, zero loads, and
  load/store-lane forms — all through the milestone-3
  checked-load path (range guard against `weblox_memory_len`,
  alignment 1).
- **Lanes:** splat (scalar truncated/splat-shuffled),
  extract (with sign/zero-extension to i32 for sub-i32
  lanes), replace (insertelement), `i8x16.shuffle`
  (shufflevector with a constant mask), `i8x16.swizzle`
  (dynamic index: per-lane select chains over extracted
  bytes, out-of-range → 0).
- **Integer lanes:** comparisons (icmp → i1 mask vector →
  sext to lane width), add/sub/mul, saturating add/sub via
  `llvm.{s,u}{add,sub}.sat.*`, min/max via icmp+select,
  `avgr_u` via the overflow-free rounding form
  `(a&b) + ((a^b)>>u 1) + ((a^b)&1)`, shifts (count masked
  modulo lane bits, scalar-splatted to a vector shift),
  abs/neg/popcnt, all_true/bitmask via lane-extract
  reductions, and the v128 bitwise set incl. bitselect.
- **Cross-width:** extend low/high (shuffle half + sext/
  zext), extadd-pairwise (even/odd shuffles + extend +
  add), extmul low/high, `i32x4.dot_i16x8_s`, narrow with
  saturating clamp-selects before trunc, and
  `i16x8.q15mulr_sat_s` (widen to i32, rounding add,
  ashr 15, clamp, trunc).
- **Float lanes:** add/sub/mul/div, ceil/floor/trunc/
  nearest/abs/sqrt via the `llvm.*` intrinsics on vectors,
  NaN-propagating min/max via `llvm.minimum/maximum`,
  pmin/pmax via compare+select, comparisons via fcmp +
  sext + bitcast, and the lane conversions (convert,
  trunc_sat, promote-low, demote-zero, convert-low).

Relaxed-SIMD operators remain unsupported and stub their
containing function (zero sites in the pinned module,
census); the old `V128Load` unsupported-fixture now uses a
relaxed-swizzle stub case instead.

Pinned-module gate (CI run `48367979798`, both jobs green):
96,374 translated (+8,863), zero `translate-error`, no
regular-SIMD stub lines (asserted in the workflow), emit
233.10 s / 9,086,256 KiB RSS / object 286,041,472 B,
undefined still 359 (vector intrinsics added no externs at
the baseline triple). The stub histogram is now `TryTable`
37,636, then atomics, then `Throw` 3. 50 fixture tests
under llvm19 (5 new SIMD tests, incl. a linked-object
memory test with an out-of-bounds v128 trap).

## Milestone 6 atomics (implemented 2026-12-09)

The full threads-proposal memory set translates (`do_atomic`
in `src/body.rs`, wired into the operator loop next to
`do_simd`; the pre-scan's supported list and memory-index
guard grew in lockstep): atomic loads/stores and RMW
add/sub/and/or/xor/xchg/cmpxchg at every width (i32: full,
8U, 16U; i64: full, 8U, 16U, 32U), `memory.atomic.notify`,
`memory.atomic.wait32/wait64`, and `atomic.fence`. GC, table
and global atomic operators stay unsupported (no sites in
the pinned module).

Lowering choices, oracle-measured 2026-12-09 (wasm2c probe
output + Node 20/V8 behaviour; details in FINDINGS):

- **Ordering is `seq_cst` everywhere** — wasm2c's shared
  helpers are C11 default-ordering (seq_cst) atomics and
  its fence is `memory_order_seq_cst`.
- **Bounds guard, then alignment guard**: the milestone-3
  range check plus a natural-alignment check
  (`eff & (size-1) == 0`, else the same `llvm.trap` block).
  Unaligned atomics trap in V8 and wasm2c; regular loads
  have no such check. Atomic load/store claim the natural
  alignment to the optimizer (sound post-guard);
  atomicrmw/cmpxchg take the pointee type's ABI alignment
  because the LLVM C API exposes no alignment operand for
  them.
- **Widths**: operands truncate to the access width,
  results zero-extend to i32/i64. `cmpxchg` returns field 0
  of LLVM's result struct (the previous value on both
  outcomes — Node-verified; wasm2c's non-shared helper
  returning the expected operand is an upstream bug we did
  not copy).
- **Wait/notify go to the host**:
  `weblox_mem_atomic_notify(u64, i32) -> i32` and
  `weblox_mem_atomic_wait32(u64, i32, i64) -> i32` /
  `..._wait64(u64, i64, i64) -> i32` returning 0 woken /
  1 not-equal / 2 timed-out, timeout a signed nanosecond
  count (negative = infinite). The address is always u64:
  the engine has bounds/alignment-checked it against its
  own memory first, so the host functions take a plain
  guest offset into `weblox_memory_base` and own the
  parking semantics (fibre park on the main thread, block
  on workers — the existing host `atomics.c` logic, to be
  re-pointed at this ABI when the real host integrates).
  Wait on a non-shared memory traps in-engine after the
  guards (Node: it traps even when the value differs) and
  never reaches the host; notify on non-shared memory
  reaches the host and returns 0 there.
- **Atomics on non-shared memory** lower to real LLVM
  atomics (V8 permits them; alignment still traps), rather
  than wasm2c's plain-memcpy flavour for that case.

Pinned-module gate (CI run `48376150603`, both jobs green):
105,400 translated (+9,026), zero `translate-error` / verify
failures, no atomic stub lines (asserted in the workflow),
emit 668.00 s / 10,472,164 KiB RSS / object 326,795,296 B,
undefined 361 (+ notify/wait32 host symbols; wait64 has 0
sites in this build so declares without a relocation). The
stub histogram is now only `TryTable` 50,890 + `Throw` 4 —
EH (milestone 8) is the last stub cause. 54 fixture tests
under llvm19 (4 new: linked RMW/cmpxchg incl. sub-word
wrap and return-old, linked wait/notify, 6 linked trap
cases, IR seq_cst/guard assertions).

## Milestone 8 EH (implemented 2026-12-10)

`try_table`/`throw`/`throw_ref` translate via a libc
setjmp/longjmp handler stack — no personality routine, no
C++ runtime, no call-site changes:

- `weblox_eh_head` is a linked stack of handler nodes
  `{ prev, jmpbuf[256], snap }` (one entry-block alloca per
  catch-bearing try site; catch-less try_tables are plain
  blocks). `try_table` snapshots only the operand-stack
  prefix below the deepest catch target (values above it
  are discarded by the catch transfer — oracle-measured),
  registers its node, and calls `setjmp`.
- `throw` mallocs an exnref object `{tag, nargs, 16-byte
  slots}`, publishes it in `weblox_eh_current`, and
  longjmps to the head node. Landing blocks match the tag
  against the clauses, restore (snapshot prefix below the
  target label + tag operands [+ exnref for `*_ref`]),
  pop the registration, free the snapshot, and branch —
  or pop and longjmp outward, trapping when the stack
  empties (uncaught).
- Handler pops (and snapshot frees) run on **every**
  structured exit: fall-through, `br`, `return`, and
  `br_if`/`br_table` via per-target trampoline blocks (so
  fall-through paths keep their handler).
- Measured shape of the pinned module: 357,414 try_table
  sites, all single-clause, 99.2% `catch_all(_ref)` — those
  emit one landing block that setjmp targets directly
  (no dispatch test, no provably-dead nomatch chain).
- Allocator calls use `__libc_malloc`/`__libc_free` on
  Linux/glibc: the pinned module exports wasm
  `malloc`/`free`, and binding EH allocation to them
  would be a silent mislink in chunked emission.
- Semantics oracle: Deno/V8 15 (Node 20 lacks the current
  proposal): label depth 0 = innermost enclosing block
  (try_table not counted); below-try values discarded on
  catch; `throw_ref` of null traps uncatchably. `rethrow`
  and the old try/catch proposal stay unsupported.
  Snapshot buffers of frames a longjmp skips are leaked
  (documented; bounded by exception frequency).

## Chunked emission (implemented 2026-12-10)

Single-module emission of the pinned module died three
times in CI under memory pressure (exit 143 at ~991 s /
~2,784 s / ~4,400 s of emit; milestone 6 alone peaked at
10.5 GiB RSS — see FINDINGS). Emission is now:

- **Skeleton object**: all shared state defined once —
  memory vars, host-function declarations, 15 globals,
  descriptors, tables + lengths, tags, data/elem blobs,
  EH head/current, export wrappers/aliases, `weblox_init`.
- **Chunk objects**: each declares exactly the shared
  state its function range references (a per-body scan
  collects `call`/`ref.func` targets; declarations are
  deduped per module — a duplicate `add_function` makes
  LLVM rename the definition `weblox_fX.1` and orphan the
  plain name) and defines its range for real (real bodies
  or counted trapping stubs, per-body module verify only
  in debug/test builds or under `WASM2LLVM_VERIFY=1`).
- Chunks build in parallel threads (own LLVM context per
  thread; the skeleton is built first on the main thread),
  then `ld -r` links skeleton + chunks into the final
  object. Peak RSS ≈ skeleton + concurrent chunks.
- The single-module builder remains for fixture tests
  (JIT/linked harnesses) and `--ir` dumps.
- `weblox_import_refs` scaffold deleted: it existed only
  while stubbed bodies might be an import's sole caller;
  with 0 stubs the CI `nm` gate is subset-based (an
  import with no call site emits no relocation).

Gate (run `48598793278`, both jobs green): **156,294
translated, 0 stubbed**, emit 198.65 s, peak RSS
11,749,548 KiB (4 concurrent chunk threads), linked
object 1,326,360,024 B, undefined 365, defined 345,830.

Guard-page elision followed immediately (run
`48600939803`): for memory32, scalar/atomic bounds checks
are omitted under a host contract of a 4 GiB reservation +
PROT_NONE guard pages after `weblox_memory_base`
(out-of-bounds accesses fault instead of `llvm.trap`).
SIMD memory ops keep explicit checks (measured backend
narrowing of v128 loads feeding lane extracts would
silently succeed on partially-OOB accesses), as do bulk
ops, atomic alignment guards, table checks, and every
check for memory64. Emit fell to 117.62 s, peak RSS
6,603,800 KiB, object 797,533,256 B. Elision soundness
at O3 (load narrowing/splitting) must be re-audited in
milestone 9.

## Milestone 9 step 1: optimization pipelines + six triples (2026-12-10)

- `--opt-level 1|2` runs curated new-PM pipelines per chunk
  (mem2reg, early-cse, SCCP, simplifycfg, reassociate,
  DCE/DSE, tailcallelim) plus matching codegen level;
  level 3 is `default<O3>`. InstCombine is excluded from
  the curated strings — it aborts on pinned chunk
  functions at any iteration cap (measured twice). The
  O2 pinned emit measures 1,249.06 s / 6,142,288 KiB RSS /
  355,919,128 B object (run `48632795138`): 10.6× O0 emit
  time (SelectionDAG dominates) for a 55% smaller object.
  It runs as its own CI job (`llvm19-o2` in
  `wasm2llvm-heavy.yml`, manual/nightly only — not on the
  per-push path); the gate job (O0) verdict is ~5 min.
  O2 correctness is
  fixture-proven (EH across mem2reg/setjmp boundaries;
  elision OOB faults still fault at O2).
- Six-triple emission (linux ×2, windows ×2, macos ×2)
  is green in CI: ELF targets link relocatable via
  `ld.lld -r`; Mach-O/COFF have no relocatable linker on
  the Linux runner (measured: `ld64.lld -r`
  unimplemented in LLVM 19, `lld-link` has no `-r`), so
  those emit `<obj>.chunks/` object sets for the final
  host link. EH allocator names key off the target
  triple (`__libc_malloc`/`__libc_free` on Linux only).
- Remaining for milestone 9/10: full `default<O3>` cost/
  benefit once the turn harness can measure runtime, LTO
  strategy across chunk boundaries, real host integration
  (memory reservation, grow, atomic parking), and the
  turn-cost comparison vs wasm2c.

## Milestone 10 status: turn harness gated on host integration (spike 2026-12-11)

A faithful `engine_us_median` comparison needs the real
host pump (`weblox_deferred_pump` calls
`main_loop_iteration` per rAF turn in the wasm2c host).
A minimal driver spike (stub host + 4 GiB reservation)
measured: `weblox_init` completes in ~5 ms under stubs;
wasm malloc/free pairs cost 0.073 µs; the first
`main_loop_iteration` faults at `weblox_f152213+98`
(intrusive-list walk over a zeroed, host-uninitialized
struct; effective fault address base+0xFFFFFFF4, i.e.
the elision guard working as designed). Two further
findings: engine-exported `malloc`/`free` interpose
libc process-wide when linked into an executable
(segfault before `main` — host integration must solve
symbol interposition), and only two imports are called
before the wall (`weblox_mem_atomic_notify` at init,
`clock_time_get` in the loop). Remaining for milestone
10 proper: host integration (import implementations
with real semantics, memory reservation/grow, atomic
parking, interposition solution), then the harness
comparison at O0 and O2.

**Update 2026-12-11 (driver, measured locally):**
constructors now complete with zero contained traps
(~1.4 s) after the C host's inline thread/TLS init in
`_emscripten_init_main_thread_js` (measured funcref holes:
0 — TLS init was the load-bearing half); the prepare
config calls and VFS bootstrap succeed (70 bindings, 0
failures; 2,913 assets registered from `data/meta.json`).
Turns in default mode remain idle (median 5 µs, main never
entered — not comparable to wasm2c's 70–72 µs). The opt-in
engine-main probe (`DRIVER_MAIN_ARGV=1`) enters
`initialize()` and blocks on an infinite futex wait that
only worker roots signal in the C host. Remaining for
milestone 10 proper: the fibre/worker execution model —
noting the wasm2llvm object has a single set of static
globals, so per-worker instances need a design decision —
then O0/O2 turn comparison. Details in
[`FINDINGS.md`](FINDINGS.md) 2026-12-11 driver entry.

**Update 2026-12-11 (br_table fix + fibre/worker scheduler):**
the initialize() wall above traced to a translator bug, not
host semantics: `br_table` target dedupe indexed the per-case
block list by distinct-list position, so repeated depths
landed on wrong merges (guest func 152017's `%f` path skipped
digit generation, reserved ~14 MB strings, and initialize()
futex-waited on garbage; the same path garbled all `%.1f`
guest logs). Fixed with a distinct-parallel block list plus
three regression fixtures (repeated depths, 30-deep void and
value blocks); all 65 llvm19 tests pass. The driver now runs
engine main on a root fibre, JSPI guest fibres, futex
park/resume, and pthread workers as cooperative fibres
(per-fibre snapshot of all 15 guest globals + EH head +
trap depth; workers from a pristine template plus their own
stack/TLS via guest thread init). Measured: `initialize()`
completes, workers spawn with C-identical pointers, 600
turns at median 5 µs (debug) / 2 µs (release) with 0 traps —
idle loading-state numbers, not comparable to the C host's
32 µs dummy-condition pump median or the joined-game
70–72 µs, because the driver has no join/network/render and
samples exclude drain/pump phases. Remaining for milestone
10 proper: a discriminating workload for O0-vs-O2 (heavy CI
object), fetch/network host implementations, GL/WebGPU.

**Update 2026-12-11 (fetch/OPFS/misc + host-snapshot fix):**
fetch (`emscripten_start_fetch` family + `js_fetch_file` with
the `src/fetch.c` disk mirror), OPFS, and the time/canvas/
capability misc imports are now real (libcurl FFI on an IO
pool; owner-keyed completions delivered on the scheduler for
main and in worker mailbox service for workers, mirroring the
C host's pump placement). A driver bug then surfaced: nested
`host_dispatch` overwrote the host snapshot with the creator
fibre's globals during worker creation, so every turn root
ran with worker #1's TCB/TLS/stack and panicked
`4472ae0-Event,10` after the InExperience load. Fixed by
capturing the host snapshot only on the host stack. The
engine now reaches the C host's dummy-condition endpoint
(`joinGameFailed state=12`, no cookie): initialize →
launchUGCGame → join init → scripts/fonts/shaders load →
join failure, 0 contained traps over 200k turns. Idle
post-failure turns (median 2–4 µs) still do not discriminate
opt levels; the discriminating workload is startup-to-join-
failure wall time (15 MB model parse + asset burst), to be
measured against the heavy-workflow O2 object (manual runs
now upload it as an artifact). Remaining: GL/WebGPU context
imports (guest falls back today), input event sources,
join-reply patching + authenticated-user prepare steps for a
real-cookie run. Details in `FINDINGS.md` 2026-12-11
fetch/host-snapshot entry.

## Work order

Each step has a gate; none of them needs this 7.6 GiB laptop, because the
translator demands a runner.

0. **Shim over the stock artifact.** No fork. Fill 348 `VMFunctionImport`
   slots, implement the 10 libcalls, run the turn harness. *Gate:* the artifact
   instantiates and produces `engine_us_median` against wasm2c's measured
   **70–72 µs**. This step is not throwaway — the fork needs the same 10
   libcalls — and it answers the only question that can kill the direction:
   whether LLVM codegen is meaningfully faster per turn at all.
   Measured downstream compile effect of a targeted wasm-opt pre-pass
   on the stock Wasmer compile (workflow-tests run `48323527160`,
   2026-12-09): targeted 30.6 s + 527.281 s = ~558 s vs stock 696.681 s,
   artifact 338,833,352 B vs 339,004,872 B. The O2 preset loses
   end-to-end (78.8 s + 665.123 s). Adopt targeted passes only; re-measure
   against our own translator at milestone 10.
1. **Import lowering.** `imported_func()` → direct declaration. *Gate:*
   `llvm-nm --undefined-only` lists the 348 host names and no
   `vmfunction_import_ptr` remains.
2. **Relocatable output.** The stock path links `-shared -Bsymbolic` with Wild.
   A fork either emits per-function objects for the host to link, or runs
   `ld.lld -r` over them. *Gate:* one `.o` links into a test host with no
   Wasmer object. The per-function object count is **unknown** — the image
   exports 157,548 symbols; count the files the gate writes with
   `--compiler-debug-dir`.
3. **Vendor the libcalls** from `lib/vm` into a small file of our own. *Gate:*
   no `wasmer_*` symbol and no `DT_NEEDED` beyond libc in the final link.
4. **Licence posture.** See below. Not a technical gate.

## Levers, and which already exist in wasm2c

- **Static link** (new). Imports become link-time symbols; the linker replaces
  the 348-slot table as the completeness check.
- **Direct calls** (new). One `call` instead of two loads and an indirect call.
- **Constant memory base** (partial). `m0` already passes memory 0's pointer as
  a hidden argument for engine→engine calls.
- **LTO across the boundary** (already available). `w2c_env_*` is a direct call
  too, so clang `-flto` can inline a host function into wasm2c's code today.
  What wasm2c cannot drop is the 94,443 `wrap_*` thunks and the C-locals stack
  lowering *inside* the engine — that is not a boundary property.
- **Guard-page bounds** (unverified). The host owns the mapping, so a 4 GiB
  reservation with a `PROT_NONE` tail is ours to choose; whether the backend's
  emitted accesses assume that policy or their own checks is **unknown** and
  must be read out of the memory translation before relying on it.

## Licence facts

Recorded, not decided. The owner parked licence questions on 2026-12-09:
implement first, decide distribution later.

| Piece | Licence |
| --- | --- |
| `wasmer-compiler-llvm` (the translator) | BUSL-1.1 (`license-file = LICENSE`) — **Change Date: four years from publication; Change License: MPL 2.0** |
| `wasmer-vm` (10 of the 11 symbols) | `MIT OR Apache-2.0 WITH LLVM-exception` |
| `__gxx_personality_v0` | not Wasmer's: libstdc++ / libc++abi |
| Wasmer repo root `LICENSE` | MIT |

So the runtime half is permissively licensed and can be vendored now; only the
translator is time-boxed, and it expires into MPL-2.0 rather than staying
closed. Distributing an artifact built by it, or shipping the fork, is the part
that needs a decision.

## What is still unknown

| Question | How to measure |
| --- | --- |
| turn cost under LLVM codegen | `WEBLOX_RUN_TURNS=600 WEBLOX_WARMUP_TURNS=60` with the 348 slots filled; compare `engine_us_median` to 70–72 µs |
| exception correctness under the shim | run a path that throws; two tags are declared |
| per-function object count, and whether `ld.lld -r` accepts them | count files from `--compiler-debug-dir`; try the link |
| whether the debug dir emits linkable IR | inspect the extensions and linkage of what it writes (format not recorded) |
| size of the `.o`/archive vs the 339 MB `DYN` | measure after step 2 |
| guard-page assumption of the emitted memory accesses | read the memory translation, then test one out-of-bounds access |
| `m0` default in 6.0.1 | not needed for 7.6; unverified |

## Non-goals

- No interpreter, no JIT at runtime, no dynamic loader — that is the whole point.
- No rewriting of `lib/compiler-llvm`'s memory, table, SIMD or EH lowering.
- No new wasm front end. LLVM cannot read `.wasm`; the translator is Wasmer's.
- No second engine mode in the host until step 0 shows a turn-cost win. wasm2c
  keeps shipping meanwhile.

## Reproducing the inputs

The gate workflow and its probe live outside this repository, in
`github.com/kingdudely/workflow-tests`
(`.github/workflows/wasm2llvm-gate.yml`, `probe/llvm-probe`), run
`48302358201`. It needs LLVM 23 (`inkwell` 0.11, `llvm23-1-prefer-static`) from
`apt.llvm.org`; see [`PURE-RUST-ENGINE.md`](PURE-RUST-ENGINE.md#5-reproducing).

The module is pinned: 104,059,139 B, SHA-256 `89741c54…` (`WASM_SHA256` in
`deps/pins.env`). Its imported memory, decoded from section 2 on 2026-12-09:
`env.memory`, flags `0x03`, **memory32** (`memory64` flag clear), minimum 4,096
pages (256 MiB), maximum 65,536 pages (4 GiB), shared.
