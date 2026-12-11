#!/usr/bin/env python3
"""Generate driver import stubs/shims from a wasm manifest.

Usage: gen_driver_imports.py <manifest.txt> <out.rs>

Every import gets a #[no_mangle] stub with the pure wasm
signature (multi-result via repr(C) structs) returning zero,
warn-once to stderr — the same posture as the Rust host's
generated imports (rust/crates/weblox/src/imports.rs).
Symbols in REAL (below) are skipped: they are defined for real
in driver/src/host.rs (copy-adapted from weblox-engine).
"""
import re, sys

# Symbols implemented for real in driver/src/host.rs.
REAL = {
    "wasi_snapshot_preview1_clock_time_get",
    "wasi_snapshot_preview1_environ_sizes_get",
    "wasi_snapshot_preview1_environ_get",
    "wasi_snapshot_preview1_fd_pread",
    "wasi_snapshot_preview1_proc_exit",
    "wasi_snapshot_preview1_random_get",
    "w2c_env_emscripten_async_call",
    "w2c_env_schedule_main_loop",
    "w2c_env_emscripten_resize_heap",
    "w2c_env__emscripten_thread_mailbox_await",
    "w2c_env__emscripten_notify_mailbox_postmessage",
    "w2c_env__emscripten_thread_cleanup",
    "w2c_env__emscripten_init_main_thread_js",
    "w2c_env_emscripten_get_now",
    "w2c_env_emscripten_date_now",
    "w2c_env_emscripten_asm_const_int",
    "w2c_env_emscripten_asm_const_double",
    "w2c_env_emscripten_asm_const_int_sync_on_main_thread",
    "w2c_env_emscripten_asm_const_async_on_main_thread",
    "w2c_env__emscripten_receive_on_main_thread_js",
    "w2c_env__embind_register_function",
    "w2c_env___asyncjs__rbxFutexWaitMainJspi",
    "w2c_env_emscripten_console_log",
    "w2c_env_emscripten_console_warn",
    "w2c_env_emscripten_console_error",
    "w2c_env_read_host_info_int",
    "w2c_env_read_host_info_string",
    "w2c_env_get_hardware_concurrency",
    "w2c_env_emscripten_num_logical_cores",
    "w2c_env_emscripten_get_heap_max",
    # Fibre/worker model (driver/src/fibers.rs, adapted from
    # rust/crates/weblox-engine/src/fibers.rs + src/thread.c).
    "w2c_env___asyncjs__create_suspended_fiber_js",
    "w2c_env___asyncjs__fiber_transfer_js",
    "w2c_env_fiber_destroy_js",
    "w2c_env_emscripten_unwind_to_js_event_loop",
    "w2c_env_emscripten_exit_with_live_runtime",
    "w2c_env___pthread_create_js",
    # HTTP fetch (driver/src/fetch.rs, ports of src/http.c +
    # src/fetch.c).
    "w2c_env_emscripten_start_fetch",
    "w2c_env_emscripten_fetch_free",
    "w2c_env__emscripten_fetch_get_response_headers_length",
    "w2c_env__emscripten_fetch_get_response_headers",
    "w2c_env_js_fetch_file",
    # OPFS (driver/src/opfs.rs, port of src/opfs.c).
    "w2c_env_rbx_opfs_install_helpers",
    "w2c_env_rbx_opfs_close",
    "w2c_env___asyncjs__rbx_opfs_category_list",
    "w2c_env_rbx_opfs_free",
    "w2c_env___asyncjs__rbx_opfs_file_size",
    "w2c_env___asyncjs__rbx_opfs_get",
    "w2c_env_rbx_opfs_read_sync_if_cached",
    "w2c_env___asyncjs__rbx_opfs_get_buffer_offset",
    "w2c_env___asyncjs__rbx_opfs_delete_old_cache",
    "w2c_env___asyncjs__rbx_opfs_list_sized",
    "w2c_env___asyncjs__rbx_opfs_remove_batch",
    "w2c_env___asyncjs__rbx_opfs_clear",
    "w2c_env___asyncjs__rbx_opfs_remove",
    "w2c_env___asyncjs__rbx_opfs_get_buffer",
    "w2c_env___asyncjs__rbx_opfs_open",
    "w2c_env___asyncjs__rbx_opfs_list",
    "w2c_env___asyncjs__rbx_opfs_set",
    "w2c_env___asyncjs__rbx_opfs_contains",
    "w2c_env___asyncjs__rbx_opfs_get_offset",
    # Misc (driver/src/host.rs tail section: src/time_js.c,
    # src/misc_imports.c, src/host_info.c excerpts, src/window_sdl.c
    # no-window getters).
    "w2c_env__gmtime_js",
    "w2c_env__localtime_js",
    "w2c_env__mktime_js",
    "w2c_env__tzset_js",
    "w2c_env_emscripten_outn",
    "w2c_env_emscripten_errn",
    "w2c_env_emscripten_runtime_keepalive_push",
    "w2c_env_js_web_client_page_visible",
    "w2c_env_js_keyboard_layout_status",
    "w2c_env_emscripten_get_device_pixel_ratio",
    "w2c_env_get_effective_device_pixel_ratio",
    "w2c_env_has_keyboard",
    "w2c_env_has_mouse",
    "w2c_env_is_mobile_browser",
    "w2c_env_is_touch_mobile",
    "w2c_env_is_touch_screen_device",
    "w2c_env_emscripten_get_num_gamepads",
    "w2c_env_emscripten_set_canvas_element_size",
    "w2c_env_emscripten_get_element_css_size",
    "w2c_env_emscripten_get_canvas_element_size",
    "w2c_env_set_crash_attribute",
    "w2c_env_report_crash",
}

RTYPE = {
    "i32": "i32", "i64": "i64", "f32": "f32", "f64": "f64",
    "v128": "V128", "funcref": "*mut core::ffi::c_void",
    "externref": "*mut core::ffi::c_void", "exnref": "*mut core::ffi::c_void",
}
ZERO = {
    "i32": "0", "i64": "0", "f32": "0.0", "f64": "0.0",
    "v128": "V128 { lo: 0, hi: 0 }",
    "funcref": "core::ptr::null_mut()", "externref": "core::ptr::null_mut()",
    "exnref": "core::ptr::null_mut()",
}

def parse_manifest(path):
    out = []
    pat = re.compile(r"^import func (\S+) symbol=(\S+) index=(\d+) \(func(?: \(param (.*?)\))?(?: \(result (.*?)\))?\)\s*$")
    for line in open(path):
        m = pat.match(line.strip())
        if not m:
            continue
        mod_name, sym, idx, params, results = m.groups()
        p = params.split() if params else []
        r = results.split() if results else []
        out.append((sym, int(idx), p, r))
    return out

def main():
    manifest, out_path = sys.argv[1], sys.argv[2]
    imports = parse_manifest(manifest)
    lines = []
    lines.append("// @generated by tools/wasm2llvm/gen_driver_imports.py from the pinned")
    lines.append("// manifest. DO NOT EDIT by hand; regenerate when the pin changes.")
    lines.append("// Zero-returning warn-once stubs for every import not implemented")
    lines.append("// for real in host.rs (mirrors the Rust host's generated imports).")
    lines.append("#![allow(non_snake_case, dead_code)]")
    lines.append("")
    lines.append("use core::ffi::c_void;")
    lines.append("use std::sync::atomic::{AtomicBool, Ordering};")
    lines.append("")
    lines.append("#[repr(C)]")
    lines.append("#[derive(Clone, Copy, Default)]")
    lines.append("pub struct V128 { pub lo: u64, pub hi: u64 }")
    lines.append("")
    # multi-result structs
    multi = {}
    for sym, idx, params, results in imports:
        if len(results) > 1:
            multi[idx] = results
    for idx, results in sorted(multi.items()):
        fields = ", ".join(f"f{i}: {RTYPE[t]}" for i, t in enumerate(results))
        lines.append("#[repr(C)]")
        lines.append("#[derive(Clone, Copy, Default)]")
        lines.append(f"pub struct Ret{idx} {{ {fields} }}")
    lines.append("")
    lines.append("fn driver_log() -> bool {")
    lines.append("    static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();")
    lines.append("    *CACHED.get_or_init(|| std::env::var_os(\"DRIVER_LOG\").is_some())")
    lines.append("}")
    lines.append("")
    n_real = n_stub = 0
    for sym, idx, params, results in imports:
        if sym in REAL:
            n_real += 1
            continue
        n_stub += 1
        args = ", ".join(f"_a{i}: {RTYPE[t]}" for i, t in enumerate(params))
        arglist = ", ".join(f"_a{i}" for i in range(len(params)))
        lines.append("#[unsafe(no_mangle)]")
        lines.append(f'pub unsafe extern "C" fn {sym}({args}) -> {"()" if not results else (RTYPE[results[0]] if len(results) == 1 else f"Ret{idx}")} {{')
        lines.append(f'    static FIRED: AtomicBool = AtomicBool::new(false);')
        lines.append(f'    if driver_log() {{ eprintln!("[imp] {sym}"); }}')
        lines.append(f'    if !FIRED.swap(true, Ordering::Relaxed) {{ eprintln!("[stub] {sym}"); }}')
        if not results:
            pass
        elif len(results) == 1:
            lines.append(f"    return {ZERO[results[0]]};")
        else:
            fields = ", ".join(f"f{i}: {ZERO[t]}" for i, t in enumerate(results))
            lines.append(f"    return Ret{idx} {{ {fields} }};")
        lines.append("}")
        lines.append("")
    open(out_path, "w").write("\n".join(lines))
    print(f"generated {out_path}: {n_stub} stubs, {n_real} real (skipped), {len(multi)} multi-result structs")

if __name__ == "__main__":
    main()
