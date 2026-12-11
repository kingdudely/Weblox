//! OPFS (Origin Private File System) imports: port of
//! `src/opfs.c`. Files live under `WC_OPFS` (default
//! `data/opfs`), one subdirectory per category
//! (`rbx-storage-<category>` in the browser; here plain
//! category directories, registered by name in paths like
//! `<category>/<file>`). Stubbing these made RbxStorage report
//! "Function not implemented" in the C host (opfs.c header);
//! in the driver the stubs additionally returned success-shaped
//! zeroes without writing output parameters.
//!
//! Deviations: directory enumeration order is `read_dir` order
//! (the C host's SDL enumeration order is likewise unspecified);
//! `remove_batch` truncates overlong lines instead of
//! re-chunking them as the C loop does. Everything else mirrors
//! `src/opfs.c`, including its quirks: `set` does not create
//! the category directory, empty files are skipped in listings
//! but still "contained", and `category_list` always reports
//! size/count even when no listing pointer is returned.

#![allow(non_snake_case, dead_code)]

use crate::host::{self, guest_str};

extern "C" {
    fn wasm_malloc(size: u32) -> u32;
    fn wasm_free(ptr: u32);
}

fn opfs_root() -> String {
    match std::env::var("WC_OPFS") {
        Ok(v) if !v.is_empty() => v,
        _ => "data/opfs".to_string(),
    }
}

fn opfs_path(name: &str) -> Option<std::path::PathBuf> {
    if name.is_empty()
        || name.contains("..")
        || name.contains('\r')
        || name.contains('\n')
        || name.len() >= 1024
    {
        return None;
    }
    Some(std::path::Path::new(&opfs_root()).join(name))
}

fn ensure_root() {
    let _ = std::fs::create_dir_all(opfs_root());
}

/// Load a whole OPFS file; None only when missing/unreadable
/// (an existing empty file is Some(vec![]), as in C where the
/// malloc'd buffer is non-NULL).
fn load(name: &str) -> Option<Vec<u8>> {
    let path = opfs_path(name)?;
    std::fs::read(path).ok()
}

fn put_u32(addr: u32, value: u32) {
    let _ = unsafe { host::guest_write_pub(addr, &value.to_le_bytes()) };
}

fn put_u64(addr: u32, value: u64) {
    let _ = unsafe { host::guest_write_pub(addr, &value.to_le_bytes()) };
}

/// Guest malloc + copy (opfs.c malloc_copy); writes the length
/// to `out_len` (0 on failure, including missing input).
fn malloc_copy(data: Option<&[u8]>, out_len: u32) -> u32 {
    let Some(data) = data else {
        put_u32(out_len, 0);
        return 0;
    };
    if data.len() > u32::MAX as usize {
        put_u32(out_len, 0);
        return 0;
    }
    let ptr = unsafe { wasm_malloc(if data.is_empty() { 1 } else { data.len() as u32 }) };
    if ptr == 0 {
        put_u32(out_len, 0);
        return 0;
    }
    if !data.is_empty() {
        match unsafe { host::guest_ptr_pub(ptr, data.len()) } {
            Some(dst) => unsafe {
                core::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len())
            },
            None => {
                put_u32(out_len, 0);
                return 0;
            }
        }
    }
    put_u32(out_len, data.len() as u32);
    ptr
}

/// Guest malloc with optional NUL (opfs.c alloc_guest).
fn alloc_guest(data: &[u8], nul: bool) -> u32 {
    let total = data.len() + if nul { 1 } else { 0 };
    let ptr = unsafe { wasm_malloc(total as u32) };
    if ptr == 0 {
        return 0;
    }
    match unsafe { host::guest_ptr_pub(ptr, total) } {
        Some(dst) => {
            if !data.is_empty() {
                unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len()) };
            }
            if nul {
                unsafe { core::ptr::write(dst.add(data.len()), 0) };
            }
            ptr
        }
        None => 0,
    }
}

fn copy_guest_slice(dst: u32, src: &[u8]) {
    if src.is_empty() {
        return;
    }
    if let Some(out) = unsafe { host::guest_ptr_pub(dst, src.len()) } {
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), out, src.len()) };
    }
}

fn rm_rf(path: &std::path::Path) {
    if path.is_dir() {
        let _ = std::fs::remove_dir_all(path);
    } else {
        let _ = std::fs::remove_file(path);
    }
}

// ---------------------------------------------------------------------------
// Directory listings.
// ---------------------------------------------------------------------------

struct ListBuilder {
    text: String,
    total: u64,
    count: u32,
}

impl ListBuilder {
    fn add_file(&mut self, size: u64, prefix: &str, file: &str, sized: bool) {
        let line = if sized {
            format!("{size}\t{prefix}/{file}")
        } else {
            format!("{prefix}/{file}")
        };
        if line.len() >= 1200 {
            return;
        }
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        self.text.push_str(&line);
        self.total += size;
        self.count += 1;
    }
}

/// Append every non-empty regular file directly inside `dir`
/// under display prefix `prefix`.
fn list_dir(builder: &mut ListBuilder, dir: &std::path::Path, prefix: &str, sized: bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        builder.add_file(meta.len(), prefix, &entry.file_name().to_string_lossy(), sized);
    }
}

fn list_files(totalp: u32, countp: u32, sized: bool) -> u32 {
    put_u64(totalp, 0);
    put_u32(countp, 0);
    ensure_root();
    let mut builder = ListBuilder {
        text: String::new(),
        total: 0,
        count: 0,
    };
    if let Ok(entries) = std::fs::read_dir(opfs_root()) {
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            let category = entry.file_name().to_string_lossy().into_owned();
            list_dir(&mut builder, &entry.path(), &category, sized);
        }
    }
    let mut ptr = 0;
    if builder.count != 0 {
        ptr = alloc_guest(builder.text.as_bytes(), true);
        if ptr != 0 {
            put_u64(totalp, builder.total);
            put_u32(countp, builder.count);
        }
    }
    ptr
}

// ---------------------------------------------------------------------------
// Imports (signatures from the pinned manifest).
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__rbx_opfs_clear() -> i32 {
    ensure_root();
    if let Ok(entries) = std::fs::read_dir(opfs_root()) {
        for entry in entries.flatten() {
            if entry.metadata().map(|m| m.is_dir()).unwrap_or(false) {
                rm_rf(&entry.path());
            }
        }
    }
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__rbx_opfs_delete_old_cache() -> i32 {
    let path = std::path::Path::new(&opfs_root()).join("rbx-storage");
    if !path.exists() {
        return 1;
    }
    rm_rf(&path);
    if path.exists() { 0 } else { 1 }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__rbx_opfs_contains(p: u32) -> i32 {
    if load(&guest_str(p)).is_some() {
        1
    } else {
        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__rbx_opfs_file_size(p: u32) -> i32 {
    load(&guest_str(p)).map(|b| b.len() as i32).unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__rbx_opfs_get(p: u32, lenp: u32) -> i32 {
    let body = load(&guest_str(p));
    malloc_copy(body.as_deref(), lenp) as i32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__rbx_opfs_get_buffer(
    p: u32,
    dst: u32,
    n: u32,
) -> i32 {
    let Some(body) = load(&guest_str(p)) else {
        return 0;
    };
    let take = (n as usize).min(body.len());
    copy_guest_slice(dst, &body[..take]);
    take as i32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__rbx_opfs_get_buffer_offset(
    p: u32,
    dst: u32,
    n: u32,
    off: u32,
    limit: u32,
) -> i32 {
    let Some(body) = load(&guest_str(p)) else {
        return 0;
    };
    let want = (limit as usize).min(n as usize);
    let off = off as usize;
    if off >= body.len() || want == 0 {
        return 0;
    }
    let take = want.min(body.len() - off);
    copy_guest_slice(dst, &body[off..off + take]);
    take as i32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__rbx_opfs_get_offset(
    p: u32,
    lenp: u32,
    off: u32,
    n: u32,
) -> i32 {
    let body = load(&guest_str(p));
    match body {
        Some(body) if (off as usize) < body.len() => {
            let off = off as usize;
            let take = (n as usize).min(body.len() - off);
            malloc_copy(Some(&body[off..off + take]), lenp) as i32
        }
        _ => {
            put_u32(lenp, 0);
            0
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__rbx_opfs_category_list(
    namep: u32,
    with_paths: u32,
    totalp: u32,
    countp: u32,
) -> i32 {
    put_u64(totalp, 0);
    put_u32(countp, 0);
    let name = guest_str(namep);
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return 0;
    }
    let dir = std::path::Path::new(&opfs_root()).join(&name);
    if !dir.is_dir() {
        return 0;
    }
    let mut builder = ListBuilder {
        text: String::new(),
        total: 0,
        count: 0,
    };
    // C category_list enumerates with sized=0: the listing lines
    // are unsized; only the totalp/countp out-params carry sizes.
    list_dir(&mut builder, &dir, &name, false);
    put_u64(totalp, builder.total);
    put_u32(countp, builder.count);
    let mut ptr = 0;
    if with_paths != 0 && builder.count != 0 {
        ptr = alloc_guest(builder.text.as_bytes(), true);
        if ptr == 0 {
            // C reports -1 so the caller does not treat the
            // category as empty when the listing cannot allocate.
            put_u32(countp, u32::MAX);
        }
    }
    ptr as i32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__rbx_opfs_list(totalp: u32, countp: u32) -> i32 {
    list_files(totalp, countp, false) as i32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__rbx_opfs_list_sized(
    totalp: u32,
    countp: u32,
) -> i32 {
    list_files(totalp, countp, true) as i32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__rbx_opfs_open(p: u32, w: u32) {
    let _ = (p, w);
    ensure_root();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__rbx_opfs_remove(p: u32) -> i32 {
    let Some(path) = opfs_path(&guest_str(p)) else {
        return 0;
    };
    if std::fs::remove_file(path).is_ok() {
        1
    } else {
        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__rbx_opfs_remove_batch(listp: u32) -> i32 {
    let list = guest_str(listp);
    let mut count = 0u32;
    for line in list.split('\n') {
        if line.is_empty() {
            continue;
        }
        let name: String = line.chars().take(511).collect();
        if let Some(path) = opfs_path(&name) {
            if std::fs::remove_file(path).is_ok() {
                count += 1;
            }
        }
    }
    count as i32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__rbx_opfs_set(p: u32, data: u32, n: u32) -> i32 {
    if n == 0 {
        return 0;
    }
    let Some(src) = (unsafe { host::guest_ptr_pub(data, n as usize) }) else {
        return 0;
    };
    let Some(path) = opfs_path(&guest_str(p)) else {
        return 0;
    };
    ensure_root();
    let bytes = unsafe { core::slice::from_raw_parts(src, n as usize) };
    if std::fs::write(path, bytes).is_ok() {
        1
    } else {
        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_rbx_opfs_close(p: u32) {
    let _ = p;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_rbx_opfs_free(p: u32) {
    if p != 0 {
        unsafe { wasm_free(p) };
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_rbx_opfs_install_helpers(a: u32, b: u32, c: u32) {
    let _ = (a, b, c);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_rbx_opfs_read_sync_if_cached(
    p: u32,
    dst: u32,
    off: u32,
    n: u32,
) -> i32 {
    let Some(body) = load(&guest_str(p)) else {
        return -1;
    };
    let off = off as usize;
    if off >= body.len() {
        return 0;
    }
    let take = (n as usize).min(body.len() - off);
    copy_guest_slice(dst, &body[off..off + take]);
    take as i32
}
