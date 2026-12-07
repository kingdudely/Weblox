#include "host.h"
#include "webgpu.h"
#include <stdint.h>

u32 w2c_env_emwgpuBufferGetConstMappedRange(struct w2c_env* a0, u32 a1, u32 a2, u32 a3) { return 0; }
void w2c_env_emwgpuBufferMapAsync(struct w2c_env* a0, u32 a1, u64 a2, u64 a3, u32 a4, u32 a5) { }
void w2c_env_emwgpuBufferUnmap(struct w2c_env* a0, u32 a1) { }
void w2c_env_emwgpuDelete(struct w2c_env* a0, u32 a1) { }
u32 w2c_env_emwgpuDeviceCreateBuffer(struct w2c_env* a0, u32 a1, u32 a2, u32 a3) { return 0; }
void w2c_env_emwgpuDeviceCreateShaderModule(struct w2c_env* a0, u32 a1, u32 a2, u32 a3) { }
void w2c_env_emwgpuDeviceDestroy(struct w2c_env* a0, u32 a1) { }
u32 w2c_env_emwgpuGetPreferredFormat(struct w2c_env* a0) { return 0; }
void w2c_env_emwgpuShaderModuleGetCompilationInfo(struct w2c_env* a0, u32 a1, u64 a2, u32 a3) { }
u64 w2c_env_wgpuBufferGetSize(struct w2c_env* a0, u32 a1) { return 0; }
u32 w2c_env_wgpuCommandEncoderBeginComputePass(struct w2c_env* a0, u32 a1, u32 a2) { return 0; }
u32 w2c_env_wgpuCommandEncoderBeginRenderPass(struct w2c_env* a0, u32 a1, u32 a2) { return 0; }
void w2c_env_wgpuCommandEncoderCopyBufferToBuffer(struct w2c_env* a0, u32 a1, u32 a2, u64 a3, u32 a4, u64 a5, u64 a6) { }
void w2c_env_wgpuCommandEncoderCopyTextureToBuffer(struct w2c_env* a0, u32 a1, u32 a2, u32 a3, u32 a4) { }
void w2c_env_wgpuCommandEncoderCopyTextureToTexture(struct w2c_env* a0, u32 a1, u32 a2, u32 a3, u32 a4) { }
u32 w2c_env_wgpuCommandEncoderFinish(struct w2c_env* a0, u32 a1, u32 a2) { return 0; }
void w2c_env_wgpuCommandEncoderPopDebugGroup(struct w2c_env* a0, u32 a1) { }
void w2c_env_wgpuCommandEncoderPushDebugGroup(struct w2c_env* a0, u32 a1, u32 a2) { }
void w2c_env_wgpuCommandEncoderResolveQuerySet(struct w2c_env* a0, u32 a1, u32 a2, u32 a3, u32 a4, u32 a5, u64 a6) { }
void w2c_env_wgpuComputePassEncoderDispatchWorkgroups(struct w2c_env* a0, u32 a1, u32 a2, u32 a3, u32 a4) { }
void w2c_env_wgpuComputePassEncoderEnd(struct w2c_env* a0, u32 a1) { }
void w2c_env_wgpuComputePassEncoderPopDebugGroup(struct w2c_env* a0, u32 a1) { }
void w2c_env_wgpuComputePassEncoderPushDebugGroup(struct w2c_env* a0, u32 a1, u32 a2) { }
void w2c_env_wgpuComputePassEncoderSetBindGroup(struct w2c_env* a0, u32 a1, u32 a2, u32 a3, u32 a4, u32 a5) { }
void w2c_env_wgpuComputePassEncoderSetPipeline(struct w2c_env* a0, u32 a1, u32 a2) { }
u32 w2c_env_wgpuDeviceCreateBindGroup(struct w2c_env* a0, u32 a1, u32 a2) { return 0; }
u32 w2c_env_wgpuDeviceCreateBindGroupLayout(struct w2c_env* a0, u32 a1, u32 a2) { return 0; }
u32 w2c_env_wgpuDeviceCreateCommandEncoder(struct w2c_env* a0, u32 a1, u32 a2) { return 0; }
u32 w2c_env_wgpuDeviceCreateComputePipeline(struct w2c_env* a0, u32 a1, u32 a2) { return 0; }
u32 w2c_env_wgpuDeviceCreatePipelineLayout(struct w2c_env* a0, u32 a1, u32 a2) { return 0; }
u32 w2c_env_wgpuDeviceCreateQuerySet(struct w2c_env* a0, u32 a1, u32 a2) { return 0; }
u32 w2c_env_wgpuDeviceCreateRenderPipeline(struct w2c_env* a0, u32 a1, u32 a2) { return 0; }
u32 w2c_env_wgpuDeviceCreateSampler(struct w2c_env* a0, u32 a1, u32 a2) { return 0; }
u32 w2c_env_wgpuDeviceCreateTexture(struct w2c_env* a0, u32 a1, u32 a2) { return 0; }
u32 w2c_env_wgpuDeviceGetLimits(struct w2c_env* a0, u32 a1, u32 a2) { return 0; }
u32 w2c_env_wgpuDeviceHasFeature(struct w2c_env* a0, u32 a1, u32 a2) { return 0; }
u32 w2c_env_wgpuInstanceCreateSurface(struct w2c_env* a0, u32 a1, u32 a2) { return 0; }
void w2c_env_wgpuQueueSubmit(struct w2c_env* a0, u32 a1, u32 a2, u32 a3) { }
void w2c_env_wgpuQueueWriteBuffer(struct w2c_env* a0, u32 a1, u32 a2, u64 a3, u32 a4, u32 a5) { }
void w2c_env_wgpuQueueWriteTexture(struct w2c_env* a0, u32 a1, u32 a2, u32 a3, u32 a4, u32 a5, u32 a6) { }
void w2c_env_wgpuRenderPassEncoderDraw(struct w2c_env* a0, u32 a1, u32 a2, u32 a3, u32 a4, u32 a5) { }
void w2c_env_wgpuRenderPassEncoderDrawIndexed(struct w2c_env* a0, u32 a1, u32 a2, u32 a3, u32 a4, u32 a5, u32 a6) { }
void w2c_env_wgpuRenderPassEncoderEnd(struct w2c_env* a0, u32 a1) { }
void w2c_env_wgpuRenderPassEncoderPopDebugGroup(struct w2c_env* a0, u32 a1) { }
void w2c_env_wgpuRenderPassEncoderPushDebugGroup(struct w2c_env* a0, u32 a1, u32 a2) { }
void w2c_env_wgpuRenderPassEncoderSetBindGroup(struct w2c_env* a0, u32 a1, u32 a2, u32 a3, u32 a4, u32 a5) { }
void w2c_env_wgpuRenderPassEncoderSetIndexBuffer(struct w2c_env* a0, u32 a1, u32 a2, u32 a3, u64 a4, u64 a5) { }
void w2c_env_wgpuRenderPassEncoderSetPipeline(struct w2c_env* a0, u32 a1, u32 a2) { }
void w2c_env_wgpuRenderPassEncoderSetScissorRect(struct w2c_env* a0, u32 a1, u32 a2, u32 a3, u32 a4, u32 a5) { }
void w2c_env_wgpuRenderPassEncoderSetStencilReference(struct w2c_env* a0, u32 a1, u32 a2) { }
void w2c_env_wgpuRenderPassEncoderSetVertexBuffer(struct w2c_env* a0, u32 a1, u32 a2, u32 a3, u64 a4, u64 a5) { }
void w2c_env_wgpuRenderPassEncoderSetViewport(struct w2c_env* a0, u32 a1, f32 a2, f32 a3, f32 a4, f32 a5, f32 a6, f32 a7) { }
void w2c_env_wgpuSurfaceConfigure(struct w2c_env* a0, u32 a1, u32 a2) { }
u32 w2c_env_wgpuTextureCreateView(struct w2c_env* a0, u32 a1, u32 a2) { return 0; }
u32 w2c_env_wgpuTextureGetDepthOrArrayLayers(struct w2c_env* a0, u32 a1) { return 0; }
u32 w2c_env_wgpuTextureGetDimension(struct w2c_env* a0, u32 a1) { return 0; }
u64 w2c_env_wgpuTextureGetUsage(struct w2c_env* a0, u32 a1) { return 0; }
bool webgpu_init(void) { return false; }
bool webgpu_ready(void) { return false; }
void webgpu_shutdown(void) { }
void webgpu_pump(void) { }
void* webgpu_instance_handle(void) { return 0; }
u32 webgpu_device_handle(void) { return 0; }
bool webgpu_create_surface(void* native_window, void* native_display) { return false; }
void* webgpu_surface_handle(void) { return 0; }
bool webgpu_surface_active(void) { return false; }
u64 webgpu_presents(void) { return 0; }
void webgpu_present(u32 device, u32 texture, u32 command_buffer) { }
u32 webgpu_dispatch(const char* name, const u64* args, u32 argc) { return 0; }
