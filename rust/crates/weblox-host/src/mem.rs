//! Port of `src/mem.c`: the memory base/size accessors used by the import
//! layer.  The live [`crate::guest::Memory`] is owned by the engine runtime;
//! these helpers only expose it in the shapes the wasm ABI expects.

use crate::guest::Memory;

pub fn base(mem: &Memory) -> *mut u8 {
    mem.base()
}

pub fn size(mem: &Memory) -> u64 {
    mem.size() as u64
}
