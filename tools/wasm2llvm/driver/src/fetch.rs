//! HTTP fetch imports for the wasm2llvm driver: ports of
//! `src/http.c`'s `emscripten_start_fetch` family and
//! `src/fetch.c`'s `js_fetch_file` + disk cache, for this
//! engine's pure-signature ABI (guest offsets, `wasm_malloc`
//! for response staging, descriptor-table callbacks).
//!
//! Deviations from the C host, all driver-scoped:
//! - Transport is per-job libcurl easy performs on a small pool
//!   of IO threads. The C host drives one `CURLM*` with a shared
//!   connection/TLS pool and up to 12 active transfers; jobs here
//!   get no cross-request connection reuse.
//! - The C host's `thread_local` header table / completion ring
//!   become owner-keyed state: the driver runs many guest
//!   threads (main + worker fibres) on ONE OS thread, so TLS
//!   would conflate them. The owner key is the guest
//!   `pthread_self` (g3) captured at `start_fetch`. Main-thread
//!   jobs finish on the scheduler host stack (the C host's
//!   `weblox_http_pump` placement in `src/main.c`) and worker
//!   jobs inside the worker mailbox service (the
//!   `weblox_worker_service` order in `src/deferred.c`:
//!   check_mailbox, then http pump).
//! - Up to 8 completions are finished and up to 8 queued
//!   callbacks delivered per pump. The C host finishes 8 but
//!   delivers 1 callback per pump call; the driver's pumps run
//!   at turn/mailbox cadence, bounded like `drain_queue`.
//! - The join-reply gameFqdn patch (`http.c` `patch_join`,
//!   yyjson) is not ported: a join reply reaches the guest with
//!   whatever `gameFqdn` the server sent.
//! - `js_fetch_file`'s remote path performs synchronously on
//!   the caller (the C host parks the calling fibre instead);
//!   local-mirror hits — the common path — wait on nothing.
//! - A body over the 256 MiB cap finishes with empty data
//!   (the C host delivers the partial buffer libcurl kept).
//!
//! Linux-only for now (links libcurl, like the C host).

#![allow(non_snake_case, dead_code)]

use core::ffi::{c_char, c_void};
use std::collections::VecDeque;
use std::ffi::CString;
use std::sync::{Condvar, Mutex, Once};
use std::time::Instant;

use crate::host::{self, guest_str};

// ---------------------------------------------------------------------------
// Guest struct layout (src/http.c's fetchXHR block; offsets measured
// against the pinned build by the C host).
// ---------------------------------------------------------------------------

const FETCH_URL: u32 = 8;
const FETCH_DATA: u32 = 12;
const FETCH_NUM_BYTES: u32 = 16;
const FETCH_DATA_OFFSET: u32 = 24;
const FETCH_TOTAL: u32 = 32;
const FETCH_READY_STATE: u32 = 40;
const FETCH_STATUS: u32 = 42;
const FETCH_STATUS_TEXT: u32 = 44;
const FETCH_ATTR: u32 = 108;
const ATTR_METHOD: u32 = 0;
const ATTR_ONSUCCESS: u32 = 36;
const ATTR_ONERROR: u32 = 40;
const ATTR_ONREADYSTATECHANGE: u32 = 48;
const ATTR_HEADERS: u32 = 76;
const ATTR_BODY: u32 = 84;
const ATTR_SIZE: u32 = 88;
const HEADER_PAIR_STRIDE: u32 = 8;
const STATUS_TEXT_CAP: usize = 64;

const MAX_BODY: usize = 256 << 20;
const MAX_GHDRS: usize = 128;
const FINISH_BUDGET: usize = 8;
const DELIVER_BUDGET: usize = 8;
const IO_THREADS: usize = 8;

// ---------------------------------------------------------------------------
// libcurl FFI. Option/info numbers measured 2026-12-11 from the
// system header (libcurl 8.14.1, /usr/include/x86_64-linux-gnu/
// curl/curl.h) by compiling a dump program against it; the enum
// values are libcurl ABI-stable.
// ---------------------------------------------------------------------------

const CURLOPT_WRITEDATA: i32 = 10001;
const CURLOPT_URL: i32 = 10002;
const CURLOPT_TIMEOUT: i32 = 13;
const CURLOPT_WRITEFUNCTION: i32 = 20011;
const CURLOPT_REFERER: i32 = 10016;
const CURLOPT_USERAGENT: i32 = 10018;
const CURLOPT_POSTFIELDS: i32 = 10015;
const CURLOPT_HTTPHEADER: i32 = 10023;
const CURLOPT_HEADERDATA: i32 = 10029;
const CURLOPT_CUSTOMREQUEST: i32 = 10036;
const CURLOPT_FAILONERROR: i32 = 45;
const CURLOPT_POSTFIELDSIZE_LARGE: i32 = 30120;
const CURLOPT_FOLLOWLOCATION: i32 = 52;
const CURLOPT_FORBID_REUSE: i32 = 75;
const CURLOPT_FRESH_CONNECT: i32 = 74;
const CURLOPT_NOSIGNAL: i32 = 99;
const CURLOPT_ACCEPT_ENCODING: i32 = 10102;
const CURLOPT_HEADERFUNCTION: i32 = 20079;
const CURLINFO_RESPONSE_CODE: i32 = 2097154;
const CURL_GLOBAL_ALL: i64 = 3;
const CURLE_OK: i32 = 0;
const CURLE_FAILED_INIT: i32 = 2;

#[repr(C)]
struct CurlSlist {
    data: *const c_char,
    next: *mut CurlSlist,
}

#[link(name = "curl")]
extern "C" {
    fn curl_global_init(flags: i64) -> i32;
    fn curl_easy_init() -> *mut c_void;
    fn curl_easy_setopt(curl: *mut c_void, option: i32, ...) -> i32;
    fn curl_easy_perform(curl: *mut c_void) -> i32;
    fn curl_easy_getinfo(curl: *mut c_void, info: i32, ...) -> i32;
    fn curl_easy_cleanup(curl: *mut c_void);
    fn curl_slist_append(list: *mut CurlSlist, data: *const c_char) -> *mut CurlSlist;
    fn curl_slist_free_all(list: *mut CurlSlist);
    fn curl_easy_strerror(code: i32) -> *const c_char;
}

extern "C" {
    fn wasm_malloc(size: u32) -> u32;
    fn wasm_free(ptr: u32);
    fn wasm_pthread_self() -> u32;
}

struct CurlBuf {
    data: Vec<u8>,
    limit: usize,
    overflow: bool,
}

extern "C" fn curl_append(
    ptr: *mut c_char,
    size: usize,
    nmemb: usize,
    userdata: *mut c_void,
) -> usize {
    let n = size.saturating_mul(nmemb);
    if userdata.is_null() || ptr.is_null() {
        return 0;
    }
    let buf = unsafe { &mut *(userdata as *mut CurlBuf) };
    if buf.overflow || n > buf.limit.saturating_sub(buf.data.len()) {
        buf.overflow = true;
        return 0;
    }
    let src = unsafe { core::slice::from_raw_parts(ptr as *const u8, n) };
    buf.data.extend_from_slice(src);
    n
}

fn curl_global_once() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        curl_global_init(CURL_GLOBAL_ALL);
    });
}

struct PerformOut {
    code: i64,
    rc: i32,
    body: Vec<u8>,
    headers: Vec<u8>,
    overflow: bool,
}

/// One blocking easy perform. Runs on IO threads (async jobs) or
/// the caller (js_fetch_file remote path); never touches guest
/// memory. `fail_on_error` mirrors the C host's two call shapes:
/// start_fetch captures the HTTP code (0), the shared blocking
/// GET treats >=400 as failure (1).
fn http_perform(
    method: &str,
    url: &str,
    headers: &[String],
    body: &[u8],
    capture_headers: bool,
    fail_on_error: bool,
    max_body: usize,
) -> PerformOut {
    curl_global_once();
    let fail = || PerformOut {
        code: 0,
        rc: CURLE_FAILED_INIT,
        body: Vec::new(),
        headers: Vec::new(),
        overflow: false,
    };
    let c_url = match CString::new(url) {
        Ok(c) => c,
        Err(_) => return fail(),
    };
    let c_method = match CString::new(method) {
        Ok(c) => c,
        Err(_) => return fail(),
    };
    let curl = unsafe { curl_easy_init() };
    if curl.is_null() {
        return fail();
    }
    let mut slist: *mut CurlSlist = core::ptr::null_mut();
    for header in headers {
        if let Ok(c_header) = CString::new(header.as_str()) {
            let next = unsafe { curl_slist_append(slist, c_header.as_ptr()) };
            if !next.is_null() {
                slist = next;
            }
        }
    }
    let mut out_buf = CurlBuf {
        data: Vec::new(),
        limit: max_body,
        overflow: false,
    };
    let mut hdr_buf = CurlBuf {
        data: Vec::new(),
        limit: MAX_BODY,
        overflow: false,
    };
    let write_cb = curl_append as usize;
    unsafe {
        curl_easy_setopt(curl, CURLOPT_URL, c_url.as_ptr());
        curl_easy_setopt(curl, CURLOPT_CUSTOMREQUEST, c_method.as_ptr());
        curl_easy_setopt(curl, CURLOPT_USERAGENT, user_agent().as_ptr());
        curl_easy_setopt(curl, CURLOPT_ACCEPT_ENCODING, c"".as_ptr());
        curl_easy_setopt(curl, CURLOPT_FOLLOWLOCATION, 1i64);
        curl_easy_setopt(
            curl,
            CURLOPT_FAILONERROR,
            if fail_on_error { 1i64 } else { 0i64 },
        );
        curl_easy_setopt(curl, CURLOPT_TIMEOUT, 120i64);
        curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1i64);
        curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, write_cb);
        curl_easy_setopt(
            curl,
            CURLOPT_WRITEDATA,
            &mut out_buf as *mut CurlBuf as *mut c_void,
        );
        if capture_headers {
            curl_easy_setopt(curl, CURLOPT_HEADERFUNCTION, write_cb);
            curl_easy_setopt(
                curl,
                CURLOPT_HEADERDATA,
                &mut hdr_buf as *mut CurlBuf as *mut c_void,
            );
        }
        if !slist.is_null() {
            curl_easy_setopt(curl, CURLOPT_HTTPHEADER, slist);
        }
        if !body.is_empty() {
            curl_easy_setopt(curl, CURLOPT_POSTFIELDS, body.as_ptr() as *const c_char);
            curl_easy_setopt(
                curl,
                CURLOPT_POSTFIELDSIZE_LARGE,
                body.len() as i64,
            );
        }
        if std::env::var_os("WC_HTTP_FRESH").is_some() {
            curl_easy_setopt(curl, CURLOPT_FORBID_REUSE, 1i64);
            curl_easy_setopt(curl, CURLOPT_FRESH_CONNECT, 1i64);
        }
    }
    let rc = unsafe { curl_easy_perform(curl) };
    let mut code: i64 = 0;
    unsafe {
        curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &mut code as *mut i64);
        curl_easy_cleanup(curl);
        if !slist.is_null() {
            curl_slist_free_all(slist);
        }
    }
    let overflow = out_buf.overflow || hdr_buf.overflow;
    PerformOut {
        code,
        rc,
        body: out_buf.data,
        headers: hdr_buf.data,
        overflow,
    }
}

// ---------------------------------------------------------------------------
// Identity policy (src/http.c cookie_value / src/ua.c).
// ---------------------------------------------------------------------------

fn user_agent() -> &'static CString {
    static UA: std::sync::OnceLock<CString> = std::sync::OnceLock::new();
    UA.get_or_init(|| {
        let value = match std::env::var("WC_USER_AGENT") {
            Ok(v) if !v.is_empty() => v,
            _ => "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
                  (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36"
                .to_string(),
        };
        CString::new(value).unwrap_or_else(|_| CString::new("").unwrap())
    })
}

fn rbx_user_agent() -> &'static str {
    static RBX: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    RBX.get_or_init(|| match std::env::var("WC_RBX_USER_AGENT") {
        Ok(v) if !v.is_empty() => v,
        _ => "Roblox/Web".to_string(),
    })
}

fn cookie_value() -> &'static str {
    static COOKIE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    COOKIE.get_or_init(|| {
        let raw = match std::env::var("WC_COOKIE") {
            Ok(v) if !v.is_empty() => v,
            _ => {
                let path = match std::env::var("WC_COOKIE_FILE") {
                    Ok(v) if !v.is_empty() => v,
                    _ => "king.txt".to_string(),
                };
                std::fs::read_to_string(&path).unwrap_or_default()
            }
        };
        // weblox clean_cookie: drop CR/LF anywhere, trim whitespace.
        let cleaned: String = raw.chars().filter(|c| *c != '\r' && *c != '\n').collect();
        cleaned.trim().to_string()
    })
}

fn cookie_header() -> Option<String> {
    let cookie = cookie_value();
    if cookie.is_empty() {
        return None;
    }
    if let Some(value) = cookie.strip_prefix(".ROBLOSECURITY=") {
        Some(format!("Cookie: .ROBLOSECURITY={value}"))
    } else {
        Some(format!("Cookie: .ROBLOSECURITY={cookie}"))
    }
}

fn host_of(url: &str) -> &str {
    let after = match url.find("://") {
        Some(i) => &url[i + 3..],
        None => url,
    };
    let end = after.find(['/', ':', '?', '#']).unwrap_or(after.len());
    &after[..end]
}

fn host_is(url: &str, want: &str) -> bool {
    host_of(url).eq_ignore_ascii_case(want)
}

/// The shared blocking-GET identity (weblox_http_get): cookie,
/// rbx-user-agent, Origin and Referer on Roblox hosts only.
fn shared_get_headers(url: &str) -> Vec<String> {
    let roblox = host_is(url, "roblox.com")
        || url.contains(".roblox.com")
        || host_is(url, "rbxcdn.com")
        || url.contains(".rbxcdn.com");
    if !roblox {
        return Vec::new();
    }
    let mut headers = Vec::new();
    if let Some(cookie) = cookie_header() {
        headers.push(cookie);
    }
    headers.push(format!("rbx-user-agent: {}", rbx_user_agent()));
    headers.push("Origin: https://www.roblox.com".to_string());
    headers.push("Referer: https://www.roblox.com/".to_string());
    headers
}

// ---------------------------------------------------------------------------
// Guest helpers.
// ---------------------------------------------------------------------------

fn current_owner() -> u32 {
    let me = unsafe { wasm_pthread_self() };
    if me != 0 {
        me
    } else {
        host::main_ptr()
    }
}

unsafe fn gu32(addr: u32) -> u32 {
    match unsafe { host::guest_ptr_pub(addr, 4) } {
        Some(p) => unsafe { core::ptr::read_unaligned(p as *const u32) },
        None => 0,
    }
}

fn put_u16(addr: u32, value: u16) {
    let _ = unsafe { host::guest_write_pub(addr, &value.to_le_bytes()) };
}

fn put_u32(addr: u32, value: u32) {
    let _ = unsafe { host::guest_write_pub(addr, &value.to_le_bytes()) };
}

fn put_u64(addr: u32, value: u64) {
    let _ = unsafe { host::guest_write_pub(addr, &value.to_le_bytes()) };
}

/// Stage bytes in guest malloc memory; 0 on empty/alloc failure.
fn stage_guest_bytes(bytes: &[u8]) -> u32 {
    if bytes.is_empty() {
        return 0;
    }
    let data = unsafe { wasm_malloc(bytes.len() as u32) };
    if data == 0 {
        return 0;
    }
    match unsafe { host::guest_ptr_pub(data, bytes.len()) } {
        Some(dst) => {
            unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len()) };
            data
        }
        None => {
            unsafe { wasm_free(data) };
            0
        }
    }
}

fn fetch_struct_valid(fetch: u32) -> bool {
    unsafe { host::guest_ptr_pub(fetch, (FETCH_ATTR + ATTR_SIZE + 4) as usize) }.is_some()
}

// ---------------------------------------------------------------------------
// Disk cache (src/fetch.c): content-addressed CDN paths under
// WC_CONTENT (data/content), query token stripped, headers kept in
// a `<path>.hdr` sidecar. Parent directories are created on write
// (src/fs.c weblox_fs_write_file).
// ---------------------------------------------------------------------------

fn resolve_rel(rel: &str) -> Option<std::path::PathBuf> {
    let rel = rel.trim_start_matches('/');
    if rel.is_empty() || rel.contains("..") {
        return None;
    }
    Some(std::path::Path::new(&host::content_root()).join(rel))
}

fn resolve_url_path(rel: &str) -> Option<std::path::PathBuf> {
    let n = rel.find(['?', '#']).unwrap_or(rel.len());
    if n == 0 || n >= 1024 {
        return None;
    }
    // The token lives in the query; the path alone names the bytes.
    resolve_rel(&rel[..n])
}

fn cache_path_for(url: &str) -> Option<std::path::PathBuf> {
    let scheme_end = url.find("://")? + 3;
    let rest = &url[scheme_end..];
    let host = host_of(url);
    let cdn = host
        .to_ascii_lowercase()
        .ends_with(".rbxcdn.com")
        || host.eq_ignore_ascii_case("contentdelivery.roblox.com");
    if !cdn {
        return None;
    }
    let slash = rest.find('/')?;
    let rel = &rest[slash + 1..];
    if rel.is_empty() {
        return None;
    }
    resolve_url_path(rel)
}

fn sidecar_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(".hdr");
    std::path::PathBuf::from(os)
}

fn write_host_file(path: &std::path::Path, bytes: &[u8]) -> bool {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(path, bytes).is_ok()
}

fn fetch_cache_get(url: &str) -> Option<(Vec<u8>, Option<String>)> {
    let path = cache_path_for(url)?;
    let body = std::fs::read(&path).ok()?;
    if body.is_empty() || body.len() > MAX_BODY {
        return None;
    }
    let headers = std::fs::read_to_string(sidecar_path(&path)).ok();
    Some((body, headers))
}

fn fetch_cache_put(url: &str, body: &[u8], headers: Option<&str>) {
    let Some(path) = cache_path_for(url) else {
        return;
    };
    if !write_host_file(&path, body) {
        return;
    }
    if let Some(headers) = headers.filter(|h| !h.is_empty()) {
        let _ = write_host_file(&sidecar_path(&path), headers.as_bytes());
    }
}

// ---------------------------------------------------------------------------
// Job state. IO threads own transfers; the owner thread (scheduler
// host stack for main, worker mailbox service for workers) finishes
// jobs into guest memory and delivers callbacks.
// ---------------------------------------------------------------------------

struct FetchJob {
    fetch: u32,
    owner: u32,
    method: String,
    url: String,
    headers: Vec<String>,
    body: Vec<u8>,
    cb_ready: u32,
    cb_ok: u32,
    cb_err: u32,
    is_join: bool,
    started: Instant,
    result: Option<FetchResult>,
}

struct FetchResult {
    code: i64,
    rc: i32,
    body: Vec<u8>,
    headers: Vec<u8>,
    overflow: bool,
}

#[derive(Default)]
struct FetchState {
    pending: VecDeque<FetchJob>,
    done: VecDeque<FetchJob>,
    /// (owner, fetch, table index) callbacks awaiting delivery.
    callbacks: VecDeque<(u32, u32, u32)>,
    headers: Vec<(u32, String)>,
    canceled: Vec<u32>,
    io_started: bool,
    io_stop: bool,
    io_handles: Vec<std::thread::JoinHandle<()>>,
}

static FETCH: Mutex<FetchState> = Mutex::new(FetchState {
    pending: VecDeque::new(),
    done: VecDeque::new(),
    callbacks: VecDeque::new(),
    headers: Vec::new(),
    canceled: Vec::new(),
    io_started: false,
    io_stop: false,
    io_handles: Vec::new(),
});
static FETCH_COND: Condvar = Condvar::new();

fn hdr_set(fetch: u32, text: Option<&str>) {
    let mut state = FETCH.lock().unwrap();
    if let Some(slot) = state.headers.iter_mut().find(|(f, _)| *f == fetch) {
        match text {
            Some(text) => slot.1 = text.to_string(),
            None => slot.1.clear(),
        }
        return;
    }
    if let Some(text) = text {
        state.headers.push((fetch, text.to_string()));
    }
}

fn hdr_get(fetch: u32) -> Option<String> {
    let state = FETCH.lock().unwrap();
    state
        .headers
        .iter()
        .find(|(f, text)| *f == fetch && !text.is_empty())
        .map(|(_, text)| text.clone())
}

fn cb_push(owner: u32, fetch: u32, index: u32) {
    if index == 0 {
        return;
    }
    FETCH.lock().unwrap().callbacks.push_back((owner, fetch, index));
}

fn fetch_io_loop() {
    loop {
        let mut job = {
            let mut state = FETCH.lock().unwrap();
            loop {
                if state.io_stop {
                    return;
                }
                if let Some(job) = state.pending.pop_front() {
                    break job;
                }
                state = FETCH_COND.wait(state).unwrap();
            }
        };
        let out = http_perform(
            &job.method,
            &job.url,
            &job.headers,
            &job.body,
            true,
            false,
            MAX_BODY,
        );
        job.result = Some(FetchResult {
            code: out.code,
            rc: out.rc,
            body: out.body,
            headers: out.headers,
            overflow: out.overflow,
        });
        // The request copy is dead weight once performed.
        job.body = Vec::new();
        job.headers = Vec::new();
        FETCH.lock().unwrap().done.push_back(job);
        FETCH_COND.notify_all();
    }
}

fn fetch_io_ensure() {
    let mut state = FETCH.lock().unwrap();
    if state.io_started {
        return;
    }
    state.io_started = true;
    for _ in 0..IO_THREADS {
        state.io_handles.push(std::thread::spawn(fetch_io_loop));
    }
}

/// Stop the IO pool and join it (bounded by the in-flight curl
/// performs' 120 s timeout). Called at process end so libc
/// exit handlers never race a thread inside libcurl.
pub fn shutdown() {
    let handles: Vec<std::thread::JoinHandle<()>> = {
        let mut state = FETCH.lock().unwrap();
        state.io_stop = true;
        std::mem::take(&mut state.io_handles)
    };
    FETCH_COND.notify_all();
    for handle in handles {
        let _ = handle.join();
    }
}

// ---------------------------------------------------------------------------
// Completion finishing (http.c http_finish_jobs / finish_fetch).
// ---------------------------------------------------------------------------

fn finish_fetch(
    owner: u32,
    fetch: u32,
    data: u32,
    len: usize,
    code: i64,
    headers: Option<&str>,
    cb_ready: u32,
    cb_ok: u32,
    cb_err: u32,
) {
    put_u32(fetch + FETCH_DATA, data);
    put_u64(fetch + FETCH_NUM_BYTES, len as u64);
    put_u64(fetch + FETCH_DATA_OFFSET, 0);
    put_u64(fetch + FETCH_TOTAL, len as u64);
    put_u16(fetch + FETCH_READY_STATE, 4);
    put_u16(
        fetch + FETCH_STATUS,
        if code > 0 && code <= 65535 {
            code as u16
        } else {
            0
        },
    );
    let status_text = match code {
        200 => "OK",
        0 => "NetworkError",
        _ => "Error",
    };
    if let Some(dst) = unsafe { host::guest_ptr_pub(fetch + FETCH_STATUS_TEXT, STATUS_TEXT_CAP) }
    {
        let bytes = status_text.as_bytes();
        let n = bytes.len().min(STATUS_TEXT_CAP - 1);
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, n);
            core::ptr::write(dst.add(n), 0);
        }
    }
    hdr_set(fetch, headers);
    cb_push(owner, fetch, cb_ready);
    cb_push(owner, fetch, if (200..300).contains(&code) { cb_ok } else { cb_err });
}

fn finish_one(job: FetchJob) {
    let fetch = job.fetch;
    {
        let mut state = FETCH.lock().unwrap();
        if let Some(pos) = state.canceled.iter().position(|f| *f == fetch) {
            state.canceled.remove(pos);
            return;
        }
    }
    if !fetch_struct_valid(fetch) {
        eprintln!("[http] dropping completion for stale fetch {fetch}");
        return;
    }
    let Some(result) = job.result else {
        return;
    };
    if job.is_join && (200..300).contains(&result.code) && !result.body.is_empty() {
        eprintln!("[http] join reply received (gameFqdn patch not implemented in driver)");
    }
    let headers_text = if result.headers.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(&result.headers).into_owned())
    };
    if result.code == 200 && !result.overflow && job.method.eq_ignore_ascii_case("GET") {
        fetch_cache_put(&job.url, &result.body, headers_text.as_deref());
    }
    let code = if result.rc != CURLE_OK && result.body.is_empty() {
        0
    } else {
        result.code
    };
    let data = if result.overflow {
        0
    } else {
        stage_guest_bytes(&result.body)
    };
    eprintln!(
        "[http] -> {code} {} bytes in {:.0} ms",
        result.body.len(),
        job.started.elapsed().as_secs_f64() * 1000.0
    );
    let len = if result.overflow { 0 } else { result.body.len() };
    finish_fetch(
        job.owner,
        fetch,
        data,
        len,
        code,
        headers_text.as_deref(),
        job.cb_ready,
        job.cb_ok,
        job.cb_err,
    );
}

/// Finish up to FINISH_BUDGET completed jobs owned by `owner` and
/// deliver up to DELIVER_BUDGET queued callbacks for it. Must run
/// on the owner's thread context: scheduler host stack for main,
/// worker mailbox service (worker snapshot installed) for workers.
/// Returns units of progress (jobs finished + callbacks invoked).
pub fn pump_fetch_for(owner: u32) -> usize {
    let mut jobs: Vec<FetchJob> = Vec::new();
    {
        let mut state = FETCH.lock().unwrap();
        let mut i = 0;
        while i < state.done.len() && jobs.len() < FINISH_BUDGET {
            if state.done[i].owner == owner {
                jobs.push(state.done.remove(i).unwrap());
            } else {
                i += 1;
            }
        }
    }
    let mut progress = jobs.len();
    for job in jobs {
        finish_one(job);
    }
    let mut deliver: Vec<(u32, u32)> = Vec::new();
    {
        let mut state = FETCH.lock().unwrap();
        let mut i = 0;
        while i < state.callbacks.len() && deliver.len() < DELIVER_BUDGET {
            if state.callbacks[i].0 == owner {
                let (_, fetch, index) = state.callbacks.remove(i).unwrap();
                deliver.push((fetch, index));
            } else {
                i += 1;
            }
        }
    }
    for (fetch, index) in deliver {
        if unsafe { host::guest_ptr_pub(fetch + FETCH_STATUS_TEXT, STATUS_TEXT_CAP) }.is_none() {
            eprintln!("[http] dropping callback for stale fetch {fetch}");
            continue;
        }
        let Some(fn_ptr) = host::table_desc_fn(index) else {
            continue;
        };
        let f: unsafe extern "C" fn(u32) = unsafe { core::mem::transmute(fn_ptr) };
        host::dlog(format_args!("[http] deliver fetch={fetch} cb={index}\n"));
        crate::guarded("fetch_callback", || unsafe { f(fetch) });
        progress += 1;
    }
    progress
}

/// Main-thread pump (src/main.c places weblox_http_pump after the
/// deferred pump each loop iteration).
pub fn pump_fetch_main() -> usize {
    pump_fetch_for(host::main_ptr())
}

// ---------------------------------------------------------------------------
// emscripten_start_fetch family (src/http.c imports).
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_start_fetch(fetch: u32) {
    let attr = fetch + FETCH_ATTR;
    if !fetch_struct_valid(fetch) {
        eprintln!("[http] invalid fetch object {fetch}");
        return;
    }
    let owner = current_owner();
    let url = guest_str(unsafe { gu32(fetch + FETCH_URL) });
    let mut method = guest_str(attr + ATTR_METHOD);
    if method.is_empty() {
        method = "GET".to_string();
    }
    let cb_ready = unsafe { gu32(attr + ATTR_ONREADYSTATECHANGE) };
    let cb_ok = unsafe { gu32(attr + ATTR_ONSUCCESS) };
    let cb_err = unsafe { gu32(attr + ATTR_ONERROR) };

    if url.is_empty() {
        eprintln!("[http] empty URL for fetch {fetch}");
        hdr_set(fetch, None);
        cb_push(owner, fetch, cb_err);
        return;
    }
    eprintln!("[http] owner={owner} {method} {url}");
    host::dlog(format_args!(
        "[http] fetch={fetch} cb_ready={cb_ready} cb_ok={cb_ok} cb_err={cb_err}\n"
    ));

    let is_join = host_is(&url, "gamejoin.roblox.com") && url.contains("/join");
    let roblox = host_is(&url, "roblox.com") || url.contains(".roblox.com");

    if method.eq_ignore_ascii_case("GET") {
        if let Some((body, headers)) = fetch_cache_get(&url) {
            eprintln!("[http] disk hit {} bytes {url}", body.len());
            let len = body.len();
            let data = stage_guest_bytes(&body);
            finish_fetch(owner, fetch, data, len, 200, headers.as_deref(), cb_ready, cb_ok, cb_err);
            return;
        }
    }

    let mut headers: Vec<String> = Vec::new();
    if roblox {
        if let Some(cookie) = cookie_header() {
            headers.push(cookie);
        }
    }
    if is_join {
        headers.push(format!("rbx-user-agent: {}", rbx_user_agent()));
        headers.push("Origin: https://play.roblox.com".to_string());
        headers.push("Referer: https://play.roblox.com/".to_string());
    }
    // Guest header pairs: [name_ptr, value_ptr] stride 8.
    let mut pair = unsafe { gu32(attr + ATTR_HEADERS) };
    for _ in 0..MAX_GHDRS {
        if pair == 0 || unsafe { host::guest_ptr_pub(pair, 8) }.is_none() {
            break;
        }
        let name_ptr = unsafe { gu32(pair) };
        let value_ptr = unsafe { gu32(pair + 4) };
        if name_ptr == 0 {
            break;
        }
        let name = guest_str(name_ptr);
        if name.is_empty() {
            break;
        }
        let value = if value_ptr != 0 {
            guest_str(value_ptr)
        } else {
            String::new()
        };
        pair += HEADER_PAIR_STRIDE;
        if is_join && name.eq_ignore_ascii_case("rbx-user-agent") {
            continue;
        }
        if roblox && name.eq_ignore_ascii_case("cookie") {
            continue;
        }
        if name.eq_ignore_ascii_case("user-agent") {
            continue;
        }
        headers.push(format!("{name}: {value}"));
    }

    let body_ptr = unsafe { gu32(attr + ATTR_BODY) };
    let body_len = unsafe { gu32(attr + ATTR_SIZE) } as usize;
    let mut body: Vec<u8> = Vec::new();
    if body_ptr != 0 && body_len != 0 {
        match unsafe { host::guest_ptr_pub(body_ptr, body_len) } {
            Some(src) => {
                body = unsafe { core::slice::from_raw_parts(src, body_len) }.to_vec();
            }
            None => eprintln!("[http] invalid request body {body_ptr}/{body_len}"),
        }
    }

    let job = FetchJob {
        fetch,
        owner,
        method,
        url,
        headers,
        body,
        cb_ready,
        cb_ok,
        cb_err,
        is_join,
        started: Instant::now(),
        result: None,
    };
    fetch_io_ensure();
    FETCH.lock().unwrap().pending.push_back(job);
    FETCH_COND.notify_one();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_fetch_free(fetch: u32) {
    hdr_set(fetch, None);
    let mut state = FETCH.lock().unwrap();
    state.canceled.push(fetch);
    state.callbacks.retain(|(_, f, _)| *f != fetch);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env__emscripten_fetch_get_response_headers_length(
    fetch: u32,
) -> i32 {
    match hdr_get(fetch) {
        Some(text) => text.len() as i32,
        None => 0,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env__emscripten_fetch_get_response_headers(
    fetch: u32,
    dst: u32,
    cap: u32,
) -> i32 {
    let Some(text) = hdr_get(fetch) else {
        return 0;
    };
    let bytes = text.as_bytes();
    let n = bytes.len().min(cap as usize);
    if n == 0 {
        return 0;
    }
    match unsafe { host::guest_ptr_pub(dst, n) } {
        Some(out) => {
            unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), out, n) };
            n as i32
        }
        None => 0,
    }
}

// ---------------------------------------------------------------------------
// js_fetch_file (src/fetch.c): synchronous local mirror first, CDN
// remote second, with the mirror updated on remote hits. Return
// values are the C host's: 0 ok, -1 bad/stale/failed, -2 missing
// with no remote base configured.
// ---------------------------------------------------------------------------

fn read_local(path: &std::path::Path, dst: u32, want: u32) -> i32 {
    let Ok(body) = std::fs::read(path) else {
        return -2;
    };
    if want != 0 && body.len() as u64 != want as u64 {
        return -1;
    }
    if body.len() > MAX_BODY {
        return -1;
    }
    if body.is_empty() {
        return 0;
    }
    match unsafe { host::guest_ptr_pub(dst, body.len()) } {
        Some(out) => {
            unsafe { core::ptr::copy_nonoverlapping(body.as_ptr(), out, body.len()) };
            0
        }
        None => -1,
    }
}

fn normalize_double_slash(url: &str) -> String {
    let Some(scheme) = url.find("://") else {
        return url.to_string();
    };
    let prefix = scheme + 3;
    let mut out = String::with_capacity(url.len());
    out.push_str(&url[..prefix]);
    let mut last_slash = false;
    for c in url[prefix..].chars() {
        if c == '/' && last_slash {
            continue;
        }
        out.push(c);
        last_slash = c == '/';
    }
    out
}

fn fetch_remote(url: &str, cache: Option<&std::path::Path>, dst: u32, want: u32) -> i32 {
    let url = normalize_double_slash(url);
    let headers = shared_get_headers(&url);
    let out = http_perform("GET", &url, &headers, &[], false, true, MAX_BODY);
    if out.rc != CURLE_OK || out.overflow {
        let err = unsafe { curl_easy_strerror(out.rc) };
        let msg = if err.is_null() {
            String::new()
        } else {
            unsafe { std::ffi::CStr::from_ptr(err) }.to_string_lossy().into_owned()
        };
        eprintln!("[fetch] GET {url} failed ({msg})");
        return -1;
    }
    if want != 0 && out.body.len() as u64 != want as u64 {
        return -1;
    }
    if !out.body.is_empty() {
        match unsafe { host::guest_ptr_pub(dst, out.body.len()) } {
            Some(dst_ptr) => unsafe {
                core::ptr::copy_nonoverlapping(out.body.as_ptr(), dst_ptr, out.body.len())
            },
            None => return -1,
        }
    }
    if let Some(cache) = cache {
        if write_host_file(cache, &out.body) {
            eprintln!("[fetch] cached {} bytes -> {}", out.body.len(), cache.display());
        }
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_js_fetch_file(urlp: u32, dst: u32, want: u32) -> i32 {
    let url = guest_str(urlp);
    eprintln!(
        "[fetch] js_fetch_file {} want={want}",
        if url.is_empty() { "(null)" } else { &url }
    );
    if url.is_empty() || url.starts_with("data:") || url.starts_with("rbxthumb://") {
        return -1;
    }
    let is_http = url.starts_with("http://") || url.starts_with("https://");
    if !is_http {
        let rel = url.strip_prefix("rbxasset://").unwrap_or(&url);
        let Some(path) = resolve_rel(rel) else {
            eprintln!("[fetch] {url} -> no local resolve");
            return -2;
        };
        let result = read_local(&path, dst, want);
        if result == -1 {
            let _ = std::fs::remove_file(&path); // stale size
        }
        if result != -2 {
            return result;
        }
        let base = match std::env::var("WC_BASE_URL") {
            Ok(v) if !v.is_empty() => v,
            _ => return result,
        };
        let rel = rel.trim_start_matches('/');
        let remote = format!("{base}{rel}");
        if remote.len() >= 2048 {
            return -1;
        }
        return fetch_remote(&remote, Some(&path), dst, want);
    }

    // Absolute URL: the path portion is the cache key (the mirror is
    // authoritative when it holds the exact asset; a size-mismatched
    // copy is stale and dropped for the CDN answer).
    let mut cache: Option<std::path::PathBuf> = None;
    if let Some(scheme) = url.find("://") {
        let rest = &url[scheme + 3..];
        if let Some(slash) = rest.find('/') {
            let rel = &rest[slash + 1..];
            if !rel.is_empty() {
                cache = resolve_url_path(rel);
            }
        }
    }
    if let Some(path) = &cache {
        let local = read_local(path, dst, want);
        if local == 0 {
            eprintln!("[fetch] local hit {} want={want}", path.display());
            return 0;
        }
        if local == -1 {
            let _ = std::fs::remove_file(path);
        }
    }
    fetch_remote(&url, cache.as_deref(), dst, want)
}
