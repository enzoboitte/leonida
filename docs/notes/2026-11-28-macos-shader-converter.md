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

## The next two stops, and their causes

- A pool's out-of-memory check (`int3` in the title's handler): the title names in-memory
  files by an address printed with `%p` and reads it back with `sscanf("%p")`. Our `sscanf` had no `%p`, so it read nothing, the file was not found and
  loading fell back to a path that allocates from a pool not set up yet. `scan` now reads
  `%p` (64-bit hex) and a `0x` prefix for `%x`, as MSVC does.
- An audio start-up check: `xapu.dll` (the Opus decoder) was a stub returning `E_NOTIMPL`
  on macOS. `modules/apu.rs` now builds there too, with our own events.

- A null read through `gs:0x58` in the completion of `XUserAddAsync`: `xasync` ran its work
  and callbacks on host threads, which on macOS have no TEB or TLS for title code. They
  now start as title threads through the loader, as the Win32 thread pool already did.

After these the title loads its archives, signs in the offline user, binds its first
pipelines and presents frames (256 in one run, 2,361 draws asked, none drawn yet: the
Metal back end does not draw). It stops next on a check of its own, not looked at yet.

## XAudio2 on macOS

Of the title's images only Bink (movies) imports `xaudio2_9.dll`. `modules/win32/xaudio2.rs`
replaces the macOS stub that failed `XAudio2Create`: an engine that runs a 10 ms pass on a title
thread, where started source voices take that much of their queued buffers and the voice and
engine callbacks run in XAudio2's order. Nothing is heard yet (no CoreAudio output). Tested by
`source_voices_play_their_buffers_in_time`; not yet seen in a run, since the title stops before
its first movie.

## The audio stop: WASAPI on macOS

The stop about 9 seconds in (an audio command buffer that never drained) came from the title's
audio output: it opens its render device through WASAPI (`CoCreateInstance` of the device
enumerator, `IAudioClient::GetMixFormat`, then `ISpatialAudioClient` and one spatial object
stream with an event). On Windows the host's WASAPI answers; on macOS `CoCreateInstance` refused
every class, the stream was never opened, a lock of the audio engine stayed held and the audio
update ran once. `modules/win32/wasapi.rs` gives one render device, its audio client and the
spatial client; a started stream's event is set every 10 ms and the title fills its stereo
static objects. Nothing is heard yet (no CoreAudio output).

Found by sampling the title's threads from a host thread (`thread_get_state`, a thread's game
id read through its pthread's TSD): the audio thread and another waited on a lock owned by an
idle job worker. Run after the change, Apple M5, Rosetta 2: no stop in 90 s, the audio update
past 16,000 frames, 2,048 frames presented (21,504 draws asked, none drawn yet).
