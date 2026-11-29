# Metal: the start of the GPU back end on macOS

On Windows the console graphics objects of `leonida-gpu` (device, lists, queues, resources,
descriptors) hand their work to Direct3D 12 through `host.rs` and the modules around it (`draw`,
`indirect`, `texture`, `queue2`, about 30,000 lines). macOS has no Direct3D 12; its GPU API is
Metal, so the back end there is a Metal one in place of that layer. This is its first part:
`crates/leonida-gpu/src/metal.rs` (macOS only), through the `objc2-metal` bindings
(Zlib/Apache-2.0/MIT).

- `device()`: Metal's default device.
- `capabilities()`: its name, recommended working set, unified memory, Metal 3 (mesh and object
  shaders), Apple GPU family, ray tracing.
- `run_kernel()`: a Metal Shading Language kernel compiled at run time, run over a shared buffer,
  read back: the whole path from compiling to reading results.

## Measured

Apple M5, macOS 26.6, from an x86-64 process under Rosetta 2, 2026-11-28: name "Apple M5",
working set 26,800,603,136 bytes, unified memory, Metal 3, Apple family 9, ray tracing. A kernel
over 1,000 values gave the right results; a source that is not Metal fails to compile with an
error, as it should.

## What is left (the bulk of the port)

1. Resources: buffers and textures over title memory. Buffers are done: `wrap()` makes a
   Metal buffer over title pages with no copy (`newBufferWithBytesNoCopy`, shared storage), as the
   Windows side wraps title memory. Textures are left.
2. Shaders: `leonida-shader` turns console programs into DXIL. Metal needs Metal IR or MSL. The
   choices: Apple's Metal Shader Converter (DXIL to Metal IR; a free download that needs an Apple
   developer sign-in, not installed here, its coverage of this DXIL unknown), or a second emitter
   in `leonida-shader` writing MSL from its IR. A decision for the project.
3. Root signatures and descriptor heaps as argument buffers; pipelines; render passes from
   render targets; indirect draws and mesh dispatches; queries; fences as Metal events.
4. Presentation: a window with a `CAMetalLayer`.
5. Ray tracing: acceleration structures and intersection queries (Metal has both).

## Tested

`cargo test -p leonida-gpu --target x86_64-apple-darwin --locked metal`: 3 passed (skipped where
there is no Metal device). With the rest of the macOS crates: 172 passed, 6 ignored. Clippy with
`-D warnings` is clean for `x86_64-apple-darwin`, `aarch64-apple-darwin` (where `leonida-gpu` is
empty) and, from the Mac, `x86_64-pc-windows-msvc` (the new dependencies are macOS only).

## Buffers over title memory

`wrap(device, at, len)` makes a Metal buffer over mapped memory with no copy; `dispatch()` runs a
kernel on one. Measured under Rosetta 2 (M5, macOS 26.6): a kernel inverting 16 KiB of an
anonymous mapping's words left them inverted where the CPU reads them, with no copy back. The
process sees 4 KiB pages under Rosetta (`getconf PAGESIZE`: 4096 under `arch -x86_64`, 16384
natively); buffers must start and end on them. Whether Metal takes a no-copy buffer that is 4 KiB
but not 16 KiB aligned was not tried (the mapping in the test was 16 KiB aligned).

## Presentation: a Metal layer

`Surface` is a `CAMetalLayer` of the title's size (BGRA8, readable): `present_clear` clears its
next image to a colour and presents it, and can read the pixels back through a blit into a shared
buffer. Tested under Rosetta 2 without a window: four images presented, the last read back as the
colour asked for. Not done: the window (an AppKit `NSWindow` whose view shows the layer, on the
main thread while the title runs on its own), and presenting the title's own frames.

## The window

`leonida_gpu::metal_window::show` puts a `Surface`'s layer in an AppKit window (titled, closable,
resizable, centred) and runs its events on the main thread. `leonida run --execute` on macOS
starts the title on its thread and keeps the main thread in that window while the title runs; a
closed window ends the title, as quitting one does on a console. `LEONIDA_NO_WINDOW=1` (off by
default) runs without one, as the macOS run test does. Run with the stand-in exe under Rosetta 2:
the window opened and closed with the title, no error. The window shows a black image: the
title's frames do not reach the surface yet.

## Render targets and presents (2026-11-29)

`metal_present.rs`: a title resource gets a Metal texture (2D, its size and target format) the
first time a view of it is used; `ClearRenderTargetView` clears it in a render pass, and a
present draws the plane's texture into the window's layer, scaled, with a small built-in MSL
pipeline. Run on the M5 under Rosetta 2: the title's first clear and first present reached
the window (a 3840x2160 RGBA8 target). The title clears only to black (0, 0, 0, 0) in that run,
so the window stays black until draws run: work runs when it is recorded, not in list order,
and draws are not translated yet. That is the next part: pipelines from translated shaders
through the Metal Shader Converter, root signatures and descriptor heaps as argument buffers,
vertex and index buffers over title memory, textures uploaded and detiled.
