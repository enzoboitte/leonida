//! Root signatures.
//!
//! Serializing goes to the host's `D3D12SerializeRootSignature` (or its
//! versioned form): the description is laid out as on PC, and the blob it
//! returns works as the console's, whose two methods sit in the same slots.
//! The console's own flags (bit 24 and up) are dropped first.
//! Without a host `d3d12.dll` (macOS), [`crate::root_format`] writes and
//! reads the same blobs.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{CStr, c_void};
use std::sync::OnceLock;

use crate::object::{
    self, E_INVALIDARG, HRESULT, Iid, Object, ROOT_SIGNATURE, S_OK, Table, This, guid,
};
use crate::resource::PAGEABLE_IIDS;
use crate::root_format::{Layout, Native, V1_0};

const ROOT_SIGNATURE_IIDS: [Iid; 3] = [
    guid(
        0xc54a6b66,
        0x72df,
        0x4ee8,
        [0x8b, 0xe5, 0xa9, 0x46, 0xa1, 0x42, 0x92, 0x14],
    ),
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

const CONSOLE_FLAGS: u32 = 0xff00_0000;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Desc {
    pub(crate) parameter_count: u32,
    pub(crate) parameters: *const c_void,
    pub(crate) sampler_count: u32,
    pub(crate) samplers: *const c_void,
    pub(crate) flags: u32,
}

/// Every version's description starts with the fields of [`Desc`].
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VersionedDesc {
    pub(crate) version: u32,
    pub(crate) desc: Desc,
}

type Serialize =
    unsafe extern "system" fn(*const Desc, u32, *mut *mut c_void, *mut *mut c_void) -> HRESULT;
type SerializeVersioned =
    unsafe extern "system" fn(*const VersionedDesc, *mut *mut c_void, *mut *mut c_void) -> HRESULT;

/// An export of the host's `d3d12.dll` in System32, looked up once.
fn host_export(cache: &OnceLock<Option<usize>>, name: &CStr) -> Option<usize> {
    *cache.get_or_init(|| {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::LibraryLoader::{
                GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
            };
            let dll: Vec<u16> = "d3d12.dll".encode_utf16().chain([0]).collect();
            // SAFETY: a NUL-terminated name; System32 only.
            let module = unsafe {
                LoadLibraryExW(
                    dll.as_ptr(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
            if module.is_null() {
                return None;
            }
            // SAFETY: a loaded module and a NUL-terminated name.
            unsafe { GetProcAddress(module, name.as_ptr().cast()) }.map(|f| f as usize)
        }
        #[cfg(not(windows))]
        None
    })
}

fn without_console_flags(desc: Desc) -> Desc {
    if desc.flags & CONSOLE_FLAGS != 0 {
        tracing::debug!(
            flags = format_args!("{:#x}", desc.flags),
            "console root signature flags dropped"
        );
    }
    Desc {
        flags: desc.flags & !CONSOLE_FLAGS,
        ..desc
    }
}

/// `d3d12_xs!D3D12SerializeRootSignature`.
pub extern "win64" fn serialize(
    desc: *const Desc,
    version: u32,
    blob: *mut *mut c_void,
    error: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    static FUNCTION: OnceLock<Option<usize>> = OnceLock::new();
    let Some(address) = host_export(&FUNCTION, c"D3D12SerializeRootSignature") else {
        return own_serialize(version, &without_console_flags(desc), blob, error);
    };
    // SAFETY: the export has this signature; it takes what the title passed.
    unsafe {
        std::mem::transmute::<usize, Serialize>(address)(
            &without_console_flags(desc),
            version,
            blob,
            error,
        )
    }
}

/// `d3d12_xs!D3D12SerializeVersionedRootSignature`.
pub extern "win64" fn serialize_versioned(
    desc: *const VersionedDesc,
    blob: *mut *mut c_void,
    error: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let desc = VersionedDesc {
        desc: without_console_flags(desc.desc),
        ..desc
    };
    static FUNCTION: OnceLock<Option<usize>> = OnceLock::new();
    let Some(address) = host_export(&FUNCTION, c"D3D12SerializeVersionedRootSignature") else {
        return own_serialize(desc.version, &desc.desc, blob, error);
    };
    // SAFETY: the export has this signature; it takes what the title passed.
    unsafe { std::mem::transmute::<usize, SerializeVersioned>(address)(&desc, blob, error) }
}

type Deserialize =
    unsafe extern "system" fn(*const u8, usize, *const Iid, *mut *mut c_void) -> HRESULT;

/// `d3d12_xs!D3D12CreateRootSignatureDeserializer`: our blobs are the
/// host's serialization, so the host's deserializer reads them, and its
/// object (IUnknown, then the description getter) is laid out as the
/// console's. The title's upscaler asks with the PC interface id.
pub extern "win64" fn create_deserializer(
    blob: *const u8,
    size: usize,
    iid: *const Iid,
    out: *mut *mut c_void,
) -> HRESULT {
    if blob.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    static FUNCTION: OnceLock<Option<usize>> = OnceLock::new();
    let Some(address) = host_export(&FUNCTION, c"D3D12CreateRootSignatureDeserializer") else {
        // SAFETY: the title passes `size` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(blob, size) };
        let layout = match Layout::decode(bytes) {
            Ok(layout) => layout,
            Err(why) => {
                tracing::warn!(%why, "root signature not read");
                return E_INVALIDARG;
            }
        };
        let object = Box::new(Deserializer {
            object: Object::new(&DESERIALIZER),
            v1_0: layout.native(V1_0),
        });
        return object::hand_out(ROOT_SIGNATURE, object, iid, &DESERIALIZER_IIDS, out.cast());
    };
    // SAFETY: the export has this signature; it takes what the title passed.
    unsafe { std::mem::transmute::<usize, Deserialize>(address)(blob, size, iid, out) }
}

/// Serializes with our own writer, for hosts without `d3d12.dll`; the
/// blob is the same container D3D12 writes.
fn own_serialize(
    version: u32,
    desc: &Desc,
    blob: *mut *mut c_void,
    error: *mut *mut c_void,
) -> HRESULT {
    if !error.is_null() {
        // SAFETY: the title passes room for a pointer.
        unsafe { error.write(std::ptr::null_mut()) };
    }
    // SAFETY: the title's description, valid for its version.
    let layout = match unsafe { Layout::read(version, desc) } {
        Ok(layout) => layout,
        Err(why) => {
            tracing::warn!(%why, "root signature not serialized");
            return E_INVALIDARG;
        }
    };
    if blob.is_null() {
        return E_INVALIDARG;
    }
    let object = Box::new(Blob {
        object: Object::new(&BLOB),
        bytes: layout.encode(),
    });
    let object = Box::into_raw(object).cast::<Object>();
    object::add_ref(object);
    // SAFETY: checked non-null; that reference goes to the title.
    unsafe { blob.write(object.cast()) };
    S_OK
}

/// `ID3DBlob` holding bytes we made.
#[repr(C)]
struct Blob {
    object: Object,
    bytes: Vec<u8>,
}

const BLOB_IIDS: [Iid; 2] = [
    IUNKNOWN,
    guid(
        0x8ba5fb08,
        0x5195,
        0x40e2,
        [0xac, 0x58, 0x0d, 0x98, 0x9c, 0x3a, 0x01, 0x02],
    ),
];
const IUNKNOWN: Iid = guid(0, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);

extern "win64" fn blob_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &BLOB_IIDS).then_some(this);
    object::answer(ROOT_SIGNATURE, iid, found, out)
}
extern "win64" fn blob_release(this: This) -> u32 {
    object::release_boxed::<Blob>(this)
}
extern "win64" fn blob_pointer(this: This) -> *const u8 {
    // SAFETY: `this` is a `Blob`.
    unsafe { &*this.cast::<Blob>() }.bytes.as_ptr()
}
extern "win64" fn blob_size(this: This) -> usize {
    // SAFETY: `this` is a `Blob`.
    unsafe { &*this.cast::<Blob>() }.bytes.len()
}

static BLOB: Table<8> = {
    let mut f = object::missing_table::<ROOT_SIGNATURE, 8>();
    f[0] = blob_query as *const ();
    f[2] = blob_release as *const ();
    f[3] = blob_pointer as *const ();
    f[4] = blob_size as *const ();
    Table(f)
};

/// `ID3D12RootSignatureDeserializer` over our own reading of a blob.
#[repr(C)]
struct Deserializer {
    object: Object,
    v1_0: Native,
}

const DESERIALIZER_IIDS: [Iid; 2] = [
    IUNKNOWN,
    guid(
        0x34ab647b,
        0x3cc8,
        0x46ac,
        [0x84, 0x1b, 0xc0, 0x96, 0x56, 0x45, 0xc0, 0x46],
    ),
];

extern "win64" fn deserializer_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &DESERIALIZER_IIDS).then_some(this);
    object::answer(ROOT_SIGNATURE, iid, found, out)
}
extern "win64" fn deserializer_release(this: This) -> u32 {
    object::release_boxed::<Deserializer>(this)
}
fn deserializer(this: This) -> &'static Deserializer {
    // SAFETY: `this` is a `Deserializer` the title holds a reference to.
    unsafe { &*this.cast::<Deserializer>() }
}
/// `GetRootSignatureDesc`: the version 1.0 description.
extern "win64" fn deserializer_desc(this: This) -> *const Desc {
    &deserializer(this).v1_0.desc.desc
}
static DESERIALIZER: Table<8> = {
    let mut f = object::missing_table::<ROOT_SIGNATURE, 8>();
    f[0] = deserializer_query as *const ();
    f[2] = deserializer_release as *const ();
    f[3] = deserializer_desc as *const ();
    Table(f)
};

#[repr(C)]
struct RootSignature {
    object: Object,
    /// The serialized form, kept for translating pipelines later.
    blob: Vec<u8>,
}

/// Device method.
pub(crate) extern "win64" fn create(
    _: This,
    _nodes: u32,
    blob: *const u8,
    size: usize,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    if blob.is_null() || size == 0 {
        return E_INVALIDARG;
    }
    // SAFETY: the title passes `size` bytes.
    let blob = unsafe { std::slice::from_raw_parts(blob, size) }.to_vec();
    tracing::debug!(size, "root signature");
    let root = Box::new(RootSignature {
        object: Object::new(&FUNCTIONS),
        blob,
    });
    object::hand_out(ROOT_SIGNATURE, root, iid, &ROOT_SIGNATURE_IIDS, out)
}

extern "win64" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &ROOT_SIGNATURE_IIDS).then_some(this);
    object::answer(ROOT_SIGNATURE, iid, found, out)
}
extern "win64" fn release(this: This) -> u32 {
    object::release_boxed::<RootSignature>(this)
}

/// IUnknown 3, object 4, device child 1.
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<ROOT_SIGNATURE, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    Table(f)
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{S_OK, slot};

    /// Without d3d12.dll, our own blob goes through creation and our own
    /// deserializer, console flags dropped.
    #[cfg(not(windows))]
    #[test]
    fn our_serializer_stands_in_for_the_host() {
        let mut parameter = [0u32; 8];
        parameter[0] = 1;
        parameter[2..5].copy_from_slice(&[0, 0, 16]);
        let desc = VersionedDesc {
            version: 2,
            desc: Desc {
                parameter_count: 1,
                parameters: parameter.as_ptr().cast(),
                sampler_count: 0,
                samplers: std::ptr::null(),
                flags: 0x0100_0001,
            },
        };
        let (mut blob, mut error) = (std::ptr::null_mut(), std::ptr::null_mut());
        assert_eq!(serialize_versioned(&desc, &mut blob, &mut error), S_OK);
        assert!(error.is_null());
        let blob = blob.cast_const().cast::<Object>();
        let data = slot::<extern "win64" fn(This) -> *const u8>(blob, 0x18)(blob);
        let size = slot::<extern "win64" fn(This) -> usize>(blob, 0x20)(blob);
        let null = std::ptr::null();
        let mut root = null;
        assert_eq!(
            create(null, 0, data, size, &ROOT_SIGNATURE_IIDS[0], &mut root),
            S_OK
        );
        let mut out = std::ptr::null_mut();
        assert_eq!(
            create_deserializer(data, size, &DESERIALIZER_IIDS[1], &mut out),
            S_OK
        );
        let reader = out.cast_const().cast::<Object>();
        let read = slot::<extern "win64" fn(This) -> *const Desc>(reader, 0x18)(reader);
        // SAFETY: valid while the deserializer lives.
        let read = unsafe { &*read };
        assert_eq!((read.parameter_count, read.flags), (1, 1));
        // SAFETY: one version 1.0 parameter.
        let back = unsafe { read.parameters.cast::<[u32; 8]>().read() };
        assert_eq!((back[0], back[4]), (1, 16));
        for o in [reader, root, blob] {
            slot::<extern "win64" fn(This) -> u32>(o, 0x10)(o);
        }
    }

    /// One 32-bit constant at b0, serialized by the host, then created.
    #[cfg(windows)]
    #[test]
    fn host_serialized_blobs_create_root_signatures() {
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_ROOT_CONSTANTS, D3D12_ROOT_PARAMETER, D3D12_ROOT_PARAMETER_0,
            D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS, D3D12_SHADER_VISIBILITY_ALL,
        };
        let parameter = D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    Num32BitValues: 1,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        };
        let desc = Desc {
            parameter_count: 1,
            parameters: (&raw const parameter).cast(),
            sampler_count: 0,
            samplers: std::ptr::null(),
            flags: 0x0100_0001,
        };
        let (mut blob, mut error) = (std::ptr::null_mut(), std::ptr::null_mut());
        assert_eq!(serialize(&desc, 1, &mut blob, &mut error), S_OK);
        let blob = blob.cast_const().cast::<Object>();
        let data = slot::<extern "win64" fn(This) -> *const u8>(blob, 0x18)(blob);
        let size = slot::<extern "win64" fn(This) -> usize>(blob, 0x20)(blob);
        assert!(size > 0);
        let null = std::ptr::null();
        let mut root = null;
        assert_eq!(
            create(null, 0, data, size, &ROOT_SIGNATURE_IIDS[0], &mut root),
            S_OK
        );
        assert_eq!(slot::<extern "win64" fn(This) -> u32>(root, 0x10)(root), 0);
        slot::<extern "win64" fn(This) -> u32>(blob, 0x10)(blob);
    }

    /// The host's deserializer reads our blobs back (the upscaler's call).
    #[cfg(windows)]
    #[test]
    fn our_blobs_deserialize_on_the_host() {
        use windows::Win32::Graphics::Direct3D12::ID3D12RootSignatureDeserializer;
        use windows::core::Interface;
        let desc = VersionedDesc {
            version: 1,
            desc: Desc {
                parameter_count: 0,
                parameters: std::ptr::null(),
                sampler_count: 0,
                samplers: std::ptr::null(),
                flags: 1,
            },
        };
        let (mut blob, mut error) = (std::ptr::null_mut(), std::ptr::null_mut());
        assert_eq!(serialize_versioned(&desc, &mut blob, &mut error), S_OK);
        let blob = blob.cast_const().cast::<Object>();
        let data = slot::<extern "win64" fn(This) -> *const u8>(blob, 0x18)(blob);
        let size = slot::<extern "win64" fn(This) -> usize>(blob, 0x20)(blob);
        let iid: Iid = ID3D12RootSignatureDeserializer::IID.to_u128().to_be_bytes();
        let iid = guid(
            u32::from_be_bytes(iid[0..4].try_into().unwrap()),
            u16::from_be_bytes(iid[4..6].try_into().unwrap()),
            u16::from_be_bytes(iid[6..8].try_into().unwrap()),
            iid[8..16].try_into().unwrap(),
        );
        let mut out = std::ptr::null_mut();
        assert_eq!(create_deserializer(data, size, &iid, &mut out), S_OK);
        // SAFETY: the host handed out this interface.
        let deserializer = unsafe { ID3D12RootSignatureDeserializer::from_raw(out) };
        // SAFETY: valid while the deserializer lives.
        let read = unsafe { &*deserializer.GetRootSignatureDesc() };
        assert_eq!((read.NumParameters, read.Flags.0), (0, 1));
        slot::<extern "win64" fn(This) -> u32>(blob, 0x10)(blob);
    }

    /// Version 1.0 through the versioned entry point, with a console flag.
    #[cfg(windows)]
    #[test]
    fn versioned_descriptions_serialize_on_the_host() {
        let desc = VersionedDesc {
            version: 1,
            desc: Desc {
                parameter_count: 0,
                parameters: std::ptr::null(),
                sampler_count: 0,
                samplers: std::ptr::null(),
                flags: 0x0200_0001,
            },
        };
        let (mut blob, mut error) = (std::ptr::null_mut(), std::ptr::null_mut());
        assert_eq!(serialize_versioned(&desc, &mut blob, &mut error), S_OK);
        let blob = blob.cast_const().cast::<Object>();
        assert!(slot::<extern "win64" fn(This) -> usize>(blob, 0x20)(blob) > 0);
        slot::<extern "win64" fn(This) -> u32>(blob, 0x10)(blob);
        assert_eq!(
            serialize_versioned(std::ptr::null(), &mut blob.cast_mut().cast(), &mut error),
            E_INVALIDARG
        );
    }
}
