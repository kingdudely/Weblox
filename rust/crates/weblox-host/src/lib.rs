//! Host-side modules for the pure-Rust rewrite.
//!
//! Ported so far: the guest linear-memory boundary (the Rust equivalent of
//! `src/guest.h`).  Everything else is still in the legacy C host and is
//! migrated here one module at a time.

pub mod guest;
pub mod mem;
pub mod webtransport;

pub use guest::Memory;

/// Startup smoke test.  Keeps the same `SMOKE_OK` contract as the C host so
/// CI can gate both builds with one phrase.
pub fn self_test() -> anyhow::Result<()> {
    let mut backing = vec![0u8; 4096];
    backing[0..6].copy_from_slice(b"guest\0");
    backing[64..77].copy_from_slice(b"webtransport\0");

    // SAFETY: `backing` is alive for the whole test and the `Memory` view does
    // not outlive it.
    let mem = unsafe { Memory::from_raw_parts(backing.as_mut_ptr(), backing.len()) };

    assert_eq!(mem.str(0), "guest");
    assert_eq!(mem.str(64), "webtransport");
    assert!(
        mem.ptr(4096, 1).is_none(),
        "one past the end must be rejected"
    );
    assert!(mem.ptr(4095, 2).is_none(), "an overrun must be rejected");
    assert!(mem.bytes(0, 1).is_some());

    println!("UNIT_OK mem={}", mem.size());
    Ok(())
}
