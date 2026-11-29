//! Translated shaders to Metal: `leonida-shader` writes DXIL, and Apple's
//! Metal Shader Converter (`libmetalirconverter.dylib`, a separate free
//! download) turns it into a Metal library the device loads. The converter
//! is opened at run time, so the build needs nothing; without it, every
//! conversion says what to install.

use std::ffi::{c_char, c_void};
use std::sync::OnceLock;

/// Where Apple's installer puts the library; `LEONIDA_METAL_IR` overrides.
const DEFAULT_PATH: &str = "/usr/local/lib/libmetalirconverter.dylib";

/// A shader stage, numbered as the converter's `IRShaderStage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Vertex = 1,
    Fragment = 2,
    Hull = 3,
    Domain = 4,
    Mesh = 5,
    Amplification = 6,
    Geometry = 7,
    Compute = 8,
}

impl Stage {
    fn from_raw(n: u32) -> Option<Stage> {
        Some(match n {
            1 => Stage::Vertex,
            2 => Stage::Fragment,
            3 => Stage::Hull,
            4 => Stage::Domain,
            5 => Stage::Mesh,
            6 => Stage::Amplification,
            7 => Stage::Geometry,
            8 => Stage::Compute,
            _ => return None,
        })
    }
}

/// The converter's functions we call.
struct Api {
    compiler_create: unsafe extern "C" fn() -> *mut c_void,
    compiler_destroy: unsafe extern "C" fn(*mut c_void),
    set_root_signature: unsafe extern "C" fn(*mut c_void, *const c_void),
    root_signature_create: unsafe extern "C" fn(*const c_void, *mut *mut c_void) -> *mut c_void,
    root_signature_destroy: unsafe extern "C" fn(*mut c_void),
    object_from_dxil: unsafe extern "C" fn(*const u8, usize, u32) -> *mut c_void,
    object_destroy: unsafe extern "C" fn(*mut c_void),
    compile: unsafe extern "C" fn(
        *mut c_void,
        *const c_char,
        *const c_void,
        *mut *mut c_void,
    ) -> *mut c_void,
    object_stage: unsafe extern "C" fn(*const c_void) -> u32,
    lib_create: unsafe extern "C" fn() -> *mut c_void,
    lib_destroy: unsafe extern "C" fn(*mut c_void),
    object_lib: unsafe extern "C" fn(*const c_void, u32, *mut c_void) -> bool,
    lib_size: unsafe extern "C" fn(*const c_void) -> usize,
    lib_bytes: unsafe extern "C" fn(*const c_void, *mut u8) -> usize,
    error_code: unsafe extern "C" fn(*const c_void) -> u32,
    error_destroy: unsafe extern "C" fn(*mut c_void),
}

// SAFETY: plain function pointers into a library that stays loaded.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

fn api() -> Result<&'static Api, String> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(|| {
        let path = std::env::var("LEONIDA_METAL_IR").unwrap_or_else(|_| DEFAULT_PATH.into());
        let c = std::ffi::CString::new(path.clone()).map_err(|e| e.to_string())?;
        // SAFETY: a NUL-terminated path; the library stays loaded for the process.
        let lib = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if lib.is_null() {
            return Err(format!(
                "Metal Shader Converter not found at {path}: install it from \
                 https://developer.apple.com/metal/shader-converter/ (or set LEONIDA_METAL_IR)"
            ));
        }
        macro_rules! symbol {
            ($name:literal) => {{
                // SAFETY: a NUL-terminated name in the library just opened.
                let f = unsafe { libc::dlsym(lib, concat!($name, "\0").as_ptr().cast()) };
                if f.is_null() {
                    return Err(format!("Metal Shader Converter lacks {}", $name));
                }
                // SAFETY: the converter's function of this name has the
                // signature its header gives, which the field declares.
                unsafe { std::mem::transmute_copy(&f) }
            }};
        }
        Ok(Api {
            compiler_create: symbol!("IRCompilerCreate"),
            compiler_destroy: symbol!("IRCompilerDestroy"),
            set_root_signature: symbol!("IRCompilerSetGlobalRootSignature"),
            root_signature_create: symbol!("IRRootSignatureCreateFromDescriptor"),
            root_signature_destroy: symbol!("IRRootSignatureDestroy"),
            object_from_dxil: symbol!("IRObjectCreateFromDXIL"),
            object_destroy: symbol!("IRObjectDestroy"),
            compile: symbol!("IRCompilerAllocCompileAndLink"),
            object_stage: symbol!("IRObjectGetMetalIRShaderStage"),
            lib_create: symbol!("IRMetalLibBinaryCreate"),
            lib_destroy: symbol!("IRMetalLibBinaryDestroy"),
            object_lib: symbol!("IRObjectGetMetalLibBinary"),
            lib_size: symbol!("IRMetalLibGetBytecodeSize"),
            lib_bytes: symbol!("IRMetalLibGetBytecode"),
            error_code: symbol!("IRErrorGetCode"),
            error_destroy: symbol!("IRErrorDestroy"),
        })
    })
    .as_ref()
    .map_err(Clone::clone)
}

/// Whether the converter can be used here.
pub fn available() -> bool {
    api().is_ok()
}

/// A converted shader: its stage and a Metal library (`metallib` bytes).
#[derive(Debug, Clone)]
pub struct Converted {
    pub stage: Stage,
    pub metallib: Vec<u8>,
}

/// Converts `dxil` (a DXIL container) into a Metal library. With
/// `root_signature` (an `IRVersionedRootSignatureDescriptor`, laid out as
/// D3D12's versioned descriptor), resources are bound as it says; without,
/// the converter derives a layout of its own.
///
/// # Safety
/// `root_signature` is null or a valid versioned root signature descriptor.
pub unsafe fn convert(dxil: &[u8], root_signature: *const c_void) -> Result<Converted, String> {
    let api = api()?;
    // SAFETY: the converter's own objects, each destroyed once below.
    unsafe {
        let compiler = (api.compiler_create)();
        if compiler.is_null() {
            return Err("the converter could not make a compiler".into());
        }
        let mut signature = std::ptr::null_mut();
        if !root_signature.is_null() {
            let mut error = std::ptr::null_mut();
            signature = (api.root_signature_create)(root_signature, &mut error);
            if signature.is_null() {
                let code = if error.is_null() {
                    0
                } else {
                    (api.error_code)(error)
                };
                if !error.is_null() {
                    (api.error_destroy)(error);
                }
                (api.compiler_destroy)(compiler);
                return Err(format!(
                    "the converter refused the root signature (error {code})"
                ));
            }
            (api.set_root_signature)(compiler, signature);
        }
        let input = (api.object_from_dxil)(dxil.as_ptr(), dxil.len(), 0);
        let mut error = std::ptr::null_mut();
        let output = (api.compile)(compiler, std::ptr::null(), input, &mut error);
        let result = if output.is_null() {
            let code = if error.is_null() {
                0
            } else {
                (api.error_code)(error)
            };
            Err(format!("the converter refused the shader (error {code})"))
        } else {
            let raw = (api.object_stage)(output);
            let lib = (api.lib_create)();
            let r = match Stage::from_raw(raw) {
                Some(stage) if (api.object_lib)(output, raw, lib) => {
                    let mut metallib = vec![0u8; (api.lib_size)(lib)];
                    (api.lib_bytes)(lib, metallib.as_mut_ptr());
                    Ok(Converted { stage, metallib })
                }
                _ => Err(format!("the converter gave no Metal library (stage {raw})")),
            };
            (api.lib_destroy)(lib);
            (api.object_destroy)(output);
            r
        };
        if !error.is_null() {
            (api.error_destroy)(error);
        }
        (api.object_destroy)(input);
        if !signature.is_null() {
            (api.root_signature_destroy)(signature);
        }
        (api.compiler_destroy)(compiler);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_foundation::NSString;
    use objc2_metal::{MTLDevice, MTLLibrary};

    #[test]
    fn a_translated_pixel_shader_becomes_a_metal_function() {
        if !available() {
            eprintln!("skipped: {}", api().err().unwrap_or_default());
            return;
        }
        let Some(device) = crate::metal::device() else {
            eprintln!("skipped: no Metal device");
            return;
        };
        let ps = leonida_shader::emit::stub::stub_ps();
        // SAFETY: no root signature.
        let converted = unsafe { convert(&ps.dxil, std::ptr::null()) }.expect("converted");
        assert_eq!(converted.stage, Stage::Fragment);
        assert!(!converted.metallib.is_empty());
        let data = dispatch2::DispatchData::from_bytes(&converted.metallib);
        let library = device
            .newLibraryWithData_error(&data)
            .expect("Metal loads the library");
        let names = library.functionNames();
        assert!(names.count() >= 1, "one function at least");
        let name: objc2::rc::Retained<NSString> = names.objectAtIndex(0);
        assert!(library.newFunctionWithName(&name).is_some());
    }

    /// Our version 1.1 descriptions are what the converter reads as its own.
    #[test]
    fn the_converter_takes_our_root_signatures() {
        use crate::root_format::{Body, Layout, Parameter, V1_1};
        if !available() {
            return;
        }
        let layout = Layout {
            version: V1_1,
            parameters: vec![Parameter {
                kind: 1,
                visibility: 0,
                body: Body::Constants { register: 0, space: 0, count: 16 },
            }],
            samplers: Vec::new(),
            flags: 1,
        };
        let native = layout.native(V1_1);
        let ps = leonida_shader::emit::stub::stub_ps();
        // SAFETY: a version 1.1 description that outlives the call.
        let converted = unsafe { convert(&ps.dxil, (&raw const native.desc).cast()) };
        assert_eq!(converted.expect("converted").stage, Stage::Fragment);
    }
}
