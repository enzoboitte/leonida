//! D3D12.X on host D3D12.
//!
//! D3D12.X records commands from code inlined into the title, which writes
//! packets into the command list while its put pointer is below a limit and
//! calls the list's method otherwise. Our lists keep the limits at zero, so
//! every command arrives here as a call, to be run on host D3D12. The
//! title's GPU addresses are CPU addresses (console memory is unified).
//!
//! [`device`] is the device object titles create, [`dxgi`] its adapter side,
//! [`resource`] heaps and resources, [`fence`] fences, [`queue`] command
//! queues, [`list`] command allocators and lists, [`descriptor`]
//! descriptor heaps, [`root`] root signatures, [`query`] query heaps,
//! [`signature`] command signatures, [`pipeline`] pipeline states,
//! [`frame`] frame pacing, [`object`] what all console graphics objects
//! share, [`console`] which console model the title sees. Planned:
//! `present` (swap chain).

// Title code is x86-64, and calls what this crate hands it with the Windows x64
// convention (`extern "win64"`), which exists only on x86-64: elsewhere the crate is empty.
#![cfg(target_arch = "x86_64")]

// Off Windows only the parts with no host device build (the macOS port has no GPU
// back end yet), so code the Windows paths use goes unused there.
#![cfg_attr(not(windows), allow(dead_code, unused_variables, unused_imports, unused_mut))]

#[cfg(target_os = "macos")]
pub mod metal;
#[cfg(target_os = "macos")]
pub mod metal_ir;
#[cfg(target_os = "macos")]
pub mod metal_present;
#[cfg(target_os = "macos")]
pub mod metal_window;
pub mod adapter;
#[cfg(all(windows, feature = "diagnostics"))]
mod capture;
#[cfg(windows)]
mod cardmeter;
#[cfg(all(windows, feature = "diagnostics"))]
mod renderdoc;
#[cfg(all(windows, feature = "diagnostics"))]
mod shot;
pub mod console;
#[cfg(all(windows, feature = "diagnostics"))]
mod copystat;
pub mod descriptor;
pub mod device;
#[cfg(windows)]
mod drvwatch;
#[cfg(windows)]
mod fpsbox;
#[cfg(windows)]
mod spread;
#[cfg(windows)]
mod draw;
pub mod dxgi;
pub mod fence;
pub mod frame;
#[cfg(windows)]
pub mod framelog;
#[cfg(windows)]
mod host;
#[cfg(any(windows, test))]
mod heap_readiness;
#[cfg(windows)]
mod indirect;
#[cfg(any(windows, test))]
mod independent;
#[cfg(windows)]
mod inplace;
pub mod list;
pub mod object;
pub mod pipeline;
#[cfg(windows)]
mod plaincopy;
#[cfg(windows)]
mod primitive;
#[cfg(all(windows, feature = "diagnostics"))]
mod profile;
pub mod query;
pub mod queue;
#[cfg(windows)]
mod queue2;
#[cfg(any(windows, test))]
mod readback;
pub mod resource;
pub mod root;
pub mod root_format;
#[cfg(windows)]
mod sampler;
#[cfg(windows)]
pub mod shader_cache;
#[cfg(windows)]
mod memory;
#[cfg(windows)]
mod shadow;
#[cfg(windows)]
mod tiles;
pub mod signature;
#[cfg(windows)]
mod texture;
#[cfg(windows)]
mod watch;
#[cfg(windows)]
mod texback;
#[cfg(windows)]
mod wcback;

#[cfg(windows)]
pub use host::on_failure;

/// Makes the host device and hands the translator the facts the shader cache
/// keys on (widest wave, view heap limit), as a run does before its first
/// shader. The offline warm-up calls it so its translations land under the
/// run's key. False: there is no host device.
#[cfg(windows)]
pub fn probe_translation_host() -> bool {
    descriptor::host::probe_view_limit();
    host::host().is_some()
}
#[cfg(windows)]
pub use inplace::{title_memory_freeing, title_memory_section, title_memory_view};
#[cfg(windows)]
pub use watch::{
    Remapping, title_memory_reading, title_memory_remapped, title_memory_remapping,
    title_memory_written, writing as kernel_will_write,
};
#[cfg(windows)]
pub use wcback::title_memory_write_combined;
