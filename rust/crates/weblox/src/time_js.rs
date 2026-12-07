//! Port of `src/time_js.c`.
//!
//! The engine's musl calls these instead of the host libc.  Behaviour matches
//! the pinned WebClient.js:
//!
//! - `_gmtime_js` writes 8 `tm` fields and returns 0, or 1 for an
//!   unrepresentable time.
//! - `_localtime_js` writes those 8 plus `isdst` and `gmtoff` at offset 36.
//! - `_mktime_js` reads 9 fields, normalises with `mktime`, writes them back
//!   and returns seconds.
//! - `_tzset_js` writes the standard offset in seconds west of UTC, the
//!   daylight flag, and two `UTC+HHMM` names in the caller's buffer.

use core::ffi::c_void;
use core::ptr;

use weblox_host::Memory;

fn memory() -> Memory {
    // SAFETY: `g_mem` is allocated before the engine can call an import.
    unsafe {
        Memory::from_raw_parts(
            weblox_engine::g_mem.data,
            weblox_engine::g_mem.size as usize,
        )
    }
}

fn get_i32(addr: u32) -> i32 {
    let mem = memory();
    match mem.bytes(addr, 4) {
        Some(b) => i32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        None => 0,
    }
}

fn put_i32(addr: u32, value: i32) {
    let mem = memory();
    if let Some(p) = mem.ptr(addr, 4) {
        // SAFETY: `p` covers four bytes, checked by `ptr`.
        unsafe { ptr::write_unaligned(p.cast::<i32>(), value.to_le()) };
    }
}

fn write_tm8(addr: u32, tm: &libc::tm) {
    put_i32(addr, tm.tm_sec as i32);
    put_i32(addr + 4, tm.tm_min as i32);
    put_i32(addr + 8, tm.tm_hour as i32);
    put_i32(addr + 12, tm.tm_mday as i32);
    put_i32(addr + 16, tm.tm_mon as i32);
    put_i32(addr + 20, tm.tm_year as i32);
    put_i32(addr + 24, tm.tm_wday as i32);
    put_i32(addr + 28, tm.tm_yday as i32);
}

fn write_tm9(addr: u32, tm: &libc::tm) {
    write_tm8(addr, tm);
    put_i32(addr + 32, tm.tm_isdst as i32);
}

// The `libc` crate exposes `tzset` on Windows only; declare the POSIX one.
#[cfg(unix)]
unsafe extern "C" {
    fn tzset();
}

#[cfg(unix)]
fn utc_tm(t: libc::time_t) -> Option<libc::tm> {
    let mut tm: libc::tm = unsafe { core::mem::zeroed() };
    // SAFETY: `tm` is valid writable storage and `t` is a valid time value.
    if unsafe { libc::gmtime_r(&t, &mut tm) }.is_null() {
        None
    } else {
        Some(tm)
    }
}

#[cfg(windows)]
fn utc_tm(t: libc::time_t) -> Option<libc::tm> {
    let mut tm: libc::tm = unsafe { core::mem::zeroed() };
    // SAFETY: `tm` is valid writable storage and `t` is a valid time value.
    if unsafe { libc::gmtime_s(&mut tm, &t) } != 0 {
        None
    } else {
        Some(tm)
    }
}

#[cfg(unix)]
fn local_tm(t: libc::time_t) -> Option<libc::tm> {
    let mut tm: libc::tm = unsafe { core::mem::zeroed() };
    // SAFETY: `tm` is valid writable storage and `t` is a valid time value.
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        None
    } else {
        Some(tm)
    }
}

#[cfg(windows)]
fn local_tm(t: libc::time_t) -> Option<libc::tm> {
    let mut tm: libc::tm = unsafe { core::mem::zeroed() };
    // SAFETY: `tm` is valid writable storage and `t` is a valid time value.
    if unsafe { libc::localtime_s(&mut tm, &t) } != 0 {
        None
    } else {
        Some(tm)
    }
}

#[cfg(unix)]
fn c_mktime(tm: *mut libc::tm) -> i64 {
    // SAFETY: the caller passes a valid `tm`.
    unsafe { libc::mktime(tm) as i64 }
}

#[cfg(windows)]
fn c_mktime(tm: *mut libc::tm) -> i64 {
    unsafe extern "C" {
        #[link_name = "_mktime64"]
        fn mktime64(tm: *mut libc::tm) -> i64;
    }
    // SAFETY: the caller passes a valid `tm`.
    unsafe { mktime64(tm) }
}

#[cfg(windows)]
fn c_mkgmtime(tm: *mut libc::tm) -> i64 {
    unsafe extern "C" {
        #[link_name = "_mkgmtime64"]
        fn mkgmtime64(tm: *mut libc::tm) -> i64;
    }
    // SAFETY: the caller passes a valid `tm`.
    unsafe { mkgmtime64(tm) }
}

#[cfg(unix)]
fn gmtoff(tm: &libc::tm) -> i64 {
    tm.tm_gmtoff as i64
}

#[cfg(windows)]
fn gmtoff(tm: &libc::tm) -> i64 {
    // No `tm_gmtoff` on Windows: derive it from the local/UTC difference.
    let mut copy = unsafe { ptr::read(tm) };
    let as_utc = c_mkgmtime(&mut copy);
    let mut local = unsafe { ptr::read(tm) };
    let as_local = c_mktime(&mut local);
    as_local - as_utc
}

fn offset_minutes(t: libc::time_t) -> i64 {
    match local_tm(t) {
        Some(tm) => -gmtoff(&tm) / 60,
        None => 0,
    }
}

fn format_utc_name(out: &mut [u8; 17], minutes_west: i64) {
    let a = minutes_west.abs();
    let sign = if minutes_west > 0 { '-' } else { '+' };
    let name = format!("UTC{sign}{:02}{:02}", a / 60, a % 60);
    out.fill(0);
    out[..name.len()].copy_from_slice(name.as_bytes());
}

fn mktime_parts(year: i32, mon: i32, mday: i32) -> libc::time_t {
    let mut tm: libc::tm = unsafe { core::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = mon;
    tm.tm_mday = mday;
    tm.tm_isdst = -1;
    c_mktime(&mut tm) as libc::time_t
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_0x5Fgmtime_js(_env: *mut c_void, time_s: u64, tm_ptr: u32) -> u32 {
    let Some(tm) = utc_tm(time_s as libc::time_t) else {
        return 1;
    };
    write_tm8(tm_ptr, &tm);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_0x5Flocaltime_js(
    _env: *mut c_void,
    time_s: u64,
    tm_ptr: u32,
) -> u32 {
    let t = time_s as libc::time_t;
    let Some(tm) = local_tm(t) else {
        return 1;
    };
    write_tm9(tm_ptr, &tm);
    put_i32(tm_ptr + 36, gmtoff(&tm) as i32);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_0x5Fmktime_js(_env: *mut c_void, tm_ptr: u32) -> u64 {
    let mut tm: libc::tm = unsafe { core::mem::zeroed() };
    tm.tm_sec = get_i32(tm_ptr) as _;
    tm.tm_min = get_i32(tm_ptr + 4) as _;
    tm.tm_hour = get_i32(tm_ptr + 8) as _;
    tm.tm_mday = get_i32(tm_ptr + 12) as _;
    tm.tm_mon = get_i32(tm_ptr + 16) as _;
    tm.tm_year = get_i32(tm_ptr + 20) as _;
    tm.tm_wday = get_i32(tm_ptr + 24) as _;
    tm.tm_yday = get_i32(tm_ptr + 28) as _;
    tm.tm_isdst = get_i32(tm_ptr + 32) as _;

    let t = c_mktime(&mut tm);
    if t == -1 {
        return u64::MAX;
    }
    write_tm9(tm_ptr, &tm);
    t as u64
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_0x5Ftzset_js(
    _env: *mut c_void,
    timezone_ptr: u32,
    daylight_ptr: u32,
    tzname_ptr: u32,
    tzname_buf: u32,
) {
    // SAFETY: `tzset` takes no arguments and only updates libc's zone state.
    #[cfg(unix)]
    unsafe {
        tzset()
    };
    #[cfg(windows)]
    unsafe {
        libc::tzset()
    };

    let now = unsafe { libc::time(ptr::null_mut()) };
    let year = local_tm(now).map(|tm| tm.tm_year + 1900).unwrap_or(1970);

    let winter = offset_minutes(mktime_parts(year, 0, 1));
    let summer = offset_minutes(mktime_parts(year, 6, 1));

    put_i32(timezone_ptr, (winter * 60) as i32);
    put_i32(daylight_ptr, i32::from(summer != winter));
    if tzname_ptr == 0 || tzname_buf == 0 {
        return;
    }

    let mut winter_name = [0u8; 17];
    let mut summer_name = [0u8; 17];
    format_utc_name(&mut winter_name, winter);
    format_utc_name(&mut summer_name, summer);

    let (first, second) = if summer < winter {
        (&winter_name, &summer_name)
    } else {
        (&summer_name, &winter_name)
    };

    let mem = memory();
    if mem.ptr(tzname_buf, 34).is_none() {
        return;
    }
    // SAFETY: the two 17-byte slots were bounds-checked above.
    unsafe {
        ptr::copy_nonoverlapping(first.as_ptr(), mem.ptr(tzname_buf, 17).unwrap(), 17);
        ptr::copy_nonoverlapping(second.as_ptr(), mem.ptr(tzname_buf + 17, 17).unwrap(), 17);
    }
    put_i32(tzname_ptr, tzname_buf as i32);
    put_i32(tzname_ptr + 4, tzname_buf.wrapping_add(17) as i32);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Unix epoch is deterministic UTC: 1970-01-01, Thursday, yday 0.
    #[test]
    fn gmtime_epoch_writes_utc_fields() {
        let mut backing = [0u8; 64];
        let saved = unsafe { (weblox_engine::g_mem.data, weblox_engine::g_mem.size) };
        // SAFETY: this is the only test that touches the guest globals, and the
        // saved values are restored before it returns.
        unsafe {
            weblox_engine::g_mem.data = backing.as_mut_ptr();
            weblox_engine::g_mem.size = backing.len() as u64;
        }

        let rc = unsafe { w2c_env_0x5Fgmtime_js(ptr::null_mut(), 0, 0) };
        assert_eq!(rc, 0);
        assert_eq!(get_i32(0), 0, "sec");
        assert_eq!(get_i32(4), 0, "min");
        assert_eq!(get_i32(8), 0, "hour");
        assert_eq!(get_i32(12), 1, "mday");
        assert_eq!(get_i32(16), 0, "mon");
        assert_eq!(get_i32(20), 70, "year");
        assert_eq!(get_i32(24), 4, "wday");
        assert_eq!(get_i32(28), 0, "yday");

        // SAFETY: restore the globals exactly as they were.
        unsafe {
            weblox_engine::g_mem.data = saved.0;
            weblox_engine::g_mem.size = saved.1;
        }
    }
}
