# macOS: Metal Shader Converter, root signatures without d3d12.dll, the title's allocator

## Shaders to Metal

`leonida_gpu::metal_ir::convert` hands the DXIL `leonida-shader` writes to Apple's Metal Shader
Converter (`libmetalirconverter.dylib`, installed by Apple's package in `/usr/local/lib`; opened
at run time, `LEONIDA_METAL_IR` gives another path) and returns a `metallib`. Without the library
every conversion fails with a message that says where to get it. `stub_vs`/`stub_ps` moved from
the Windows-only `emit/host.rs` to `emit/stub.rs` so the Mac can make test shaders.

Tested (Apple M5, macOS 26.6, Rosetta 2, converter beta 4): the stub pixel shader converts to a
fragment library that Metal loads and finds its function in; the same with a version 1.1 root
signature of 16 root constants passed through `IRRootSignatureCreateFromDescriptor`.

## Root signatures without a host d3d12.dll

`root_format.rs` reads D3D12 root signature descriptions (1.0, 1.1, 1.2), writes them as the
`RTS0` part of a DXBC container and reads such blobs back. When there is no host
`D3D12SerializeRootSignature`/`D3D12SerializeVersionedRootSignature`/deserializer (macOS),
`root.rs` uses it: the blob and the deserializer are our own COM objects. With it the title gets
past its root signature serialization and creates the D3D12.X device.

## The title's allocator on macOS

The first `int3` the title hit after the device (a check that its 64 MiB budget scope is left
nearly whole) came from GPU resources not going through the title's XMem hooks: on macOS the
device did not call `resource::use_allocator(XMemAlloc, XMemFree)` as the Windows path does.
It does now, and that check passes without `LEONIDA_SKIP_BREAKPOINTS`.

## Diagnostics

Crash reports name an address in another title image as `title+off (image at base)`, print up
to 16 frames, and with `LEONIDA_SKIP_BREAKPOINTS` and `LEONIDA_TRACE_IMPORTS` print the
registers and the last imports at a skipped breakpoint. Opening a file logs its host path at
debug level.

## Still open

The next `int3` is a pool's out-of-memory handler: the pool gets its buffer later in start-up
than the read that uses it. The cause is not known yet.
