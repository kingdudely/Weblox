//! Guest linear-memory boundary.
//!
//! The wasm ABI speaks `u32` offsets into linear memory; the host must never
//! treat them as native pointers.  This is the Rust replacement for
//! `src/guest.h`: every access is bounds-checked against the live memory size.

use core::slice;

/// A view over the engine's linear memory.
///
/// The memory is owned by the engine runtime and outlives every host call, so
/// this type holds a raw pointer plus the current length and performs every
/// access through [`Memory::ptr`].
pub struct Memory {
    base: *mut u8,
    size: usize,
}

impl Memory {
    /// # Safety
    ///
    /// `base` must point to at least `size` readable and writable bytes that
    /// remain mapped for the lifetime of this value.
    pub unsafe fn from_raw_parts(base: *mut u8, size: usize) -> Self {
        Self { base, size }
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn base(&self) -> *mut u8 {
        self.base
    }

    /// Bounds-checked pointer for `need` bytes at `address`.
    pub fn ptr(&self, address: u32, need: usize) -> Option<*mut u8> {
        let a = address as usize;
        if self.base.is_null() || a > self.size || need > self.size - a {
            return None;
        }
        // SAFETY: the range was checked against `size` above.
        Some(unsafe { self.base.add(a) })
    }

    pub fn bytes(&self, address: u32, len: usize) -> Option<&[u8]> {
        self.ptr(address, len)
            .map(|p| unsafe { slice::from_raw_parts(p, len) })
    }

    pub fn bytes_mut(&mut self, address: u32, len: usize) -> Option<&mut [u8]> {
        self.ptr(address, len)
            .map(|p| unsafe { slice::from_raw_parts_mut(p, len) })
    }

    /// NUL-terminated UTF-8 string, or `""` for an invalid address.
    pub fn str(&self, address: u32) -> &str {
        let a = address as usize;
        let Some(rest) = self.bytes(address, self.size.saturating_sub(a)) else {
            return "";
        };
        let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        core::str::from_utf8(&rest[..end]).unwrap_or("")
    }
}
