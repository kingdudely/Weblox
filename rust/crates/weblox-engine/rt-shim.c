/* The only C in the Rust host.
 *
 * `g_wasm_rt_jmp_buf` is `WASM_RT_THREAD_LOCAL` (wasm-rt-impl.h).  bindgen can
 * only emit a plain `extern` static for it, and stable Rust has no
 * `#[thread_local]`, so a Rust access compiles to a GOT load of the symbol's
 * TLS *offset* rather than this thread's address.  These functions are the
 * seam: they are compiled against the runtime's own header, so the C compiler
 * emits the correct TLS access.  The exposed ABI is plain bytes, which keeps
 * the Rust side independent of `jmp_buf` layout on every target.
 *
 * `weblox_rt_try` exists for a second reason: `setjmp` must be called from a
 * frame that is still alive when the trap longjmps back.  A Rust helper
 * function would return before the wasm call, leaving the buffer pointing at a
 * dead frame.  A C frame that calls `body` directly stays alive for the whole
 * call, exactly like the `wasm_rt_impl_try()` macro in generated code.
 */
#include "wasm-rt-impl.h"
#include "wasm-rt-exceptions.h"

#include <stddef.h>
#include <string.h>

typedef void (*weblox_rt_body)(void*);

size_t weblox_rt_trap_buffer_size(void) {
  return sizeof(wasm_rt_jmp_buf);
}

/* Both return the bytes copied, or 0 when `cap` is too small.  The callers
 * check that, so an unexpected `jmp_buf` can never overflow the Rust buffer. */
size_t weblox_rt_trap_save(void* out, size_t cap) {
  if (cap < sizeof(wasm_rt_jmp_buf)) return 0;
  memcpy(out, &g_wasm_rt_jmp_buf, sizeof(wasm_rt_jmp_buf));
  return sizeof(wasm_rt_jmp_buf);
}

size_t weblox_rt_trap_load(const void* in, size_t cap) {
  if (cap < sizeof(wasm_rt_jmp_buf)) return 0;
  memcpy(&g_wasm_rt_jmp_buf, in, sizeof(wasm_rt_jmp_buf));
  return sizeof(wasm_rt_jmp_buf);
}

/* Mirrors the expansion of `wasm_rt_impl_try()` in wasm-rt-impl.h. */
int weblox_rt_try(weblox_rt_body body, void* arg) {
  int trap;
  WASM_RT_SAVE_STACK_DEPTH();
  wasm_rt_set_unwind_target(&g_wasm_rt_jmp_buf);
  trap = WASM_RT_SETJMP(g_wasm_rt_jmp_buf);
  if (trap == 0) {
    body(arg);
  }
  return trap;
}
