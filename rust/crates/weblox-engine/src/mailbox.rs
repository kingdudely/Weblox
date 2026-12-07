//! Emscripten pthread mailboxes (port of `src/mailbox.c`).
//!
//! One thread asks another to run a JS-side task.  The ring is a condition
//! variable instead of `Atomics.notify` on a shared word.  The main thread
//! never blocks (Chrome delivers the ring as a message and returns to wasm
//! immediately), so it pumps the deferred queue and returns.
//!
//! `Atomics.notify` does not need a waiter: the word is set whether or not the
//! target is parked, so a signal can arrive before the target arms its
//! mailbox.  Creating the box on first use keeps that signal.

use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Condvar, Mutex};

use crate::{deferred, fibers};

const MAILBOX_LIMIT: usize = 64;

struct Mailbox {
    id: u32,
    used: bool,
    armed: bool,
    sig: bool,
    cond: Condvar,
}

// `Condvar` is not `Clone`; the registry owns every box and never hands out
// references across the lock.
static REGISTRY: Mutex<Vec<Mailbox>> = Mutex::new(Vec::new());
static MAIN_ID: AtomicU32 = AtomicU32::new(0);

fn log(args: core::fmt::Arguments<'_>) {
    use std::io::Write;
    let _ = std::io::stderr().write_fmt(args);
}

macro_rules! mblog {
    ($($arg:tt)*) => { log(format_args!($($arg)*)) };
}

/// Find the box, creating it when `create` is set.
fn ensure(id: u32, create: bool) -> Option<usize> {
    let mut boxes = REGISTRY.lock().unwrap();
    if let Some(index) = boxes.iter().position(|b| b.used && b.id == id) {
        return Some(index);
    }
    if !create || boxes.len() >= MAILBOX_LIMIT {
        return None;
    }
    boxes.push(Mailbox {
        id,
        used: true,
        armed: false,
        sig: false,
        cond: Condvar::new(),
    });
    Some(boxes.len() - 1)
}

pub fn set_main(id: u32) {
    MAIN_ID.store(id, Ordering::Release);
    mblog!("[mailbox] main id={id}\n");
}

pub fn main_id() -> u32 {
    MAIN_ID.load(Ordering::Acquire)
}

/// Mark the target's mailbox word.  Safe without an armed waiter: the signal
/// is kept, so the next `mailbox_await` sees it.
pub fn signal(id: u32) -> bool {
    let Some(index) = ensure(id, true) else {
        return false;
    };
    {
        let mut boxes = REGISTRY.lock().unwrap();
        let mailbox = &mut boxes[index];
        mailbox.sig = true;
        mailbox.cond.notify_all();
    }
    // The guest's mailbox word is the pthread struct itself (WebClient.js's
    // `Fr(e)` arms `Atomics.waitAsync(m, e>>>2, e)`).  A worker's event loop
    // parks there in wasm; the post must release it.
    crate::atomics::wake_addr(id);
    true
}

pub fn cleanup(id: u32) {
    let mut boxes = REGISTRY.lock().unwrap();
    if let Some(index) = boxes.iter().position(|b| b.used && b.id == id) {
        boxes.remove(index);
    }
}

/// The page's worker glue calls this once in `cmd:2`, before the start
/// routine.  `Atomics.waitAsync` only arms the wait; it never blocks.
pub fn mailbox_await(id: u32) {
    if ensure(id, true).is_none() {
        return;
    }
    mblog!(
        "[mailbox] await id={id} main={}\n",
        fibers::on_main_thread() as u32
    );
    if fibers::on_main_thread() {
        // Atomics.waitAsync style: arm, run a loop turn, return at once.
        // The pump checks the Emscripten ring; it is the JS side of the same
        // duty as `Atomics.waitAsync`'s callback.
        unsafe {
            let inst = fibers::instance();
            deferred::pump(inst);
        }
        let mut boxes = REGISTRY.lock().unwrap();
        if let Some(mailbox) = boxes.iter_mut().find(|b| b.used && b.id == id) {
            mailbox.sig = false;
        }
        return;
    }
    let mut boxes = REGISTRY.lock().unwrap();
    if let Some(mailbox) = boxes.iter_mut().find(|b| b.used && b.id == id) {
        mailbox.armed = true;
    }
}

/// `_emscripten_notify_mailbox_postmessage(target, self)`.
pub fn postmessage(target: u32, self_id: u32) {
    mblog!(
        "[mailbox] notify target={target} self={self_id} main={}\n",
        fibers::on_main_thread() as u32
    );
    // WebClient.js's `_s(target, self)`:
    //   target == self -> setTimeout(run_check_mailbox)   (local turn)
    //   target == main -> postMessage to main; main drains its ring
    //   otherwise      -> postMessage to that worker
    if target == 0 || target == main_id() {
        deferred::mailbox_pending();
        return;
    }
    if target == self_id {
        deferred::mailbox_local();
        return;
    }
    signal(target);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_0x5Femscripten_thread_mailbox_await(
    _env: *mut c_void,
    id: u32,
) {
    mailbox_await(id);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_0x5Femscripten_notify_mailbox_postmessage(
    _env: *mut c_void,
    target: u32,
    self_id: u32,
) {
    postmessage(target, self_id);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_0x5Femscripten_thread_cleanup(_env: *mut c_void, id: u32) {
    mblog!("[mailbox] cleanup id={id}\n");
    signal(id);
    cleanup(id);
}
