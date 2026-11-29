//! The audio endpoint API (WASAPI) where the host has none: one render
//! device, its `IAudioClient` and the spatial audio client the title
//! renders through. On Windows the title gets the host's own. The title
//! opens one spatial stream with an event; every 10 ms we signal it and the
//! title fills one buffer per static audio object, which is what keeps its
//! audio engine (and the work that waits on it) going.
//!
//! shortcut: nothing is heard yet: the objects' buffers are taken but not
//! mixed to a host device; send them to CoreAudio for sound. Dynamic
//! objects are not offered (a count of 0), and positions and volumes are
//! accepted and not applied.
#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::time::{Duration, Instant};

const S_OK: i32 = 0;
const E_POINTER: i32 = 0x8000_4003_u32 as i32;
const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
const E_NOTFOUND: i32 = 0x8007_0490_u32 as i32;

const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
/// One period: 10 ms.
const PERIOD_FRAMES: u32 = RATE / 100;
const PERIOD: Duration = Duration::from_millis(10);
/// `IAudioClient`'s buffer: ten periods.
const BUFFER_FRAMES: u32 = PERIOD_FRAMES * 10;
/// `AudioObjectType_FrontLeft | AudioObjectType_FrontRight`.
const STEREO_OBJECTS: u32 = 0x2 | 0x4;

type Guid = [u8; 16];

const fn guid(a: u32, b: u16, c: u16, d: [u8; 8]) -> Guid {
    let (a, b, c) = (a.to_le_bytes(), b.to_le_bytes(), c.to_le_bytes());
    [
        a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d[0], d[1], d[2], d[3], d[4], d[5], d[6],
        d[7],
    ]
}

const IID_IUNKNOWN: Guid = guid(0, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
const CLSID_MM_DEVICE_ENUMERATOR: Guid = guid(
    0xbcde_0395,
    0xe52f,
    0x467c,
    [0x8e, 0x3d, 0xc4, 0x57, 0x92, 0x91, 0x69, 0x2e],
);
const IID_IMM_DEVICE_ENUMERATOR: Guid = guid(
    0xa956_64d2,
    0x9614,
    0x4f35,
    [0xa7, 0x46, 0xde, 0x8d, 0xb6, 0x36, 0x17, 0xe6],
);
const IID_IAUDIO_CLIENT: Guid = guid(
    0x1cb9_ad4c,
    0xdbfa,
    0x4c32,
    [0xb1, 0x78, 0xc2, 0xf5, 0x68, 0xa7, 0x03, 0xb2],
);
const IID_IAUDIO_RENDER_CLIENT: Guid = guid(
    0xf294_acfc,
    0x3146,
    0x4483,
    [0xa7, 0xbf, 0xad, 0xdc, 0xa7, 0xc2, 0x60, 0xe2],
);
const IID_ISPATIAL_AUDIO_CLIENT: Guid = guid(
    0xbbf8_e066,
    0xaaaa,
    0x49be,
    [0x9a, 0x4d, 0xfd, 0x2a, 0x85, 0x8e, 0xa2, 0x7f],
);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: Guid = guid(
    0x0000_0003,
    0x0000,
    0x0010,
    [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71],
);

#[repr(C)]
struct Table<const N: usize>([*const (); N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Table<N> {}

/// An object of ours: its vtable, then what it needs.
#[repr(C)]
struct Object<T: 'static> {
    vtable: &'static [*const ()],
    data: T,
}

// SAFETY: the data of these objects is plain values or locked state.
unsafe impl<T: 'static> Sync for Object<T> {}

fn object<T: 'static>(this: *const Object<T>) -> &'static T {
    // SAFETY: title code calls our methods on objects we made, which live
    // for the process (they are static or leaked).
    unsafe { &(*this).data }
}

/// # Safety
/// `out` is null or writable.
unsafe fn put<T>(out: *mut T, value: T) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: as the caller says.
    unsafe { out.write_unaligned(value) };
    S_OK
}

fn leak<T: 'static>(vtable: &'static [*const ()], data: T) -> usize {
    Box::into_raw(Box::new(Object { vtable, data })) as usize
}

/// `QueryInterface` for objects that answer to one interface.
macro_rules! query {
    ($name:ident, $iid:expr) => {
        extern "win64" fn $name(this: usize, iid: *const Guid, out: *mut usize) -> i32 {
            if iid.is_null() || out.is_null() {
                return E_POINTER;
            }
            // SAFETY: the title's IID and out pointer.
            unsafe {
                if *iid == IID_IUNKNOWN || *iid == $iid {
                    *out = this;
                    return S_OK;
                }
                *out = 0;
            }
            E_NOINTERFACE
        }
    };
}

/// AddRef and Release: our objects live for the process.
extern "win64" fn one(_: usize) -> u32 {
    1
}

extern "win64" fn ok(_: usize) -> i32 {
    S_OK
}

extern "win64" fn ok1(_: usize, _: usize) -> i32 {
    S_OK
}

extern "win64" fn ok2(_: usize, _: usize, _: usize) -> i32 {
    S_OK
}

/// A `WAVEFORMATEXTENSIBLE` of 32-bit float, or a plain float format for
/// one audio object.
fn format(channels: u16, extensible: bool) -> [u8; 40] {
    let mut f = [0u8; 40];
    let block = channels * 4;
    f[..2].copy_from_slice(&(if extensible { 0xfffe_u16 } else { 3 }).to_le_bytes());
    f[2..4].copy_from_slice(&channels.to_le_bytes());
    f[4..8].copy_from_slice(&RATE.to_le_bytes());
    f[8..12].copy_from_slice(&(RATE * u32::from(block)).to_le_bytes());
    f[12..14].copy_from_slice(&block.to_le_bytes());
    f[14..16].copy_from_slice(&32u16.to_le_bytes());
    if extensible {
        f[16..18].copy_from_slice(&22u16.to_le_bytes());
        f[18..20].copy_from_slice(&32u16.to_le_bytes());
        let mask = (1u32 << channels) - 1;
        f[20..24].copy_from_slice(&mask.to_le_bytes());
        f[24..40].copy_from_slice(&KSDATAFORMAT_SUBTYPE_IEEE_FLOAT);
    }
    f
}

/// The title's copy, freed with `CoTaskMemFree`.
fn task_copy(bytes: &[u8]) -> *mut u8 {
    let p = super::com::CoTaskMemAlloc(bytes.len()).cast::<u8>();
    if !p.is_null() {
        // SAFETY: a fresh block of this size.
        unsafe { p.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
    }
    p
}

// The period clock: every started stream's event is set every 10 ms.

struct Clock {
    started: AtomicBool,
    event: AtomicU64,
    /// Frames the device has played since `Start`.
    since: Mutex<Option<Instant>>,
}

impl Clock {
    const fn new() -> Clock {
        Clock {
            started: AtomicBool::new(false),
            event: AtomicU64::new(0),
            since: Mutex::new(None),
        }
    }

    fn start(&'static self) {
        *self.since.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        if self.started.swap(true, SeqCst) {
            return;
        }
        // A host thread: it only sets the title's event.
        std::thread::spawn(move || {
            let mut next = Instant::now();
            while self.started.load(SeqCst) {
                let event = self.event.load(SeqCst);
                if event != 0 {
                    super::sync::SetEvent(event as usize);
                }
                next += PERIOD;
                match next.checked_duration_since(Instant::now()) {
                    Some(wait) => std::thread::sleep(wait),
                    None => next = Instant::now(),
                }
            }
        });
    }

    fn stop(&self) {
        self.started.store(false, SeqCst);
    }

    fn played(&self) -> u64 {
        self.since
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map_or(0, |t| (t.elapsed().as_secs_f64() * f64::from(RATE)) as u64)
    }
}

// IMMDeviceEnumerator, IMMDeviceCollection, IMMDevice, IPropertyStore.

query!(enumerator_query, IID_IMM_DEVICE_ENUMERATOR);

extern "win64" fn enum_endpoints(_: usize, flow: u32, _states: u32, out: *mut usize) -> i32 {
    let collection = if flow == 0 || flow == 2 {
        &RENDER_COLLECTION
    } else {
        &EMPTY_COLLECTION
    };
    // SAFETY: the title's out pointer.
    unsafe { put(out, collection as *const _ as usize) }
}

extern "win64" fn default_endpoint(_: usize, flow: u32, _role: u32, out: *mut usize) -> i32 {
    if flow != 0 {
        // SAFETY: the title's out pointer.
        unsafe { put(out, 0) };
        return E_NOTFOUND;
    }
    // SAFETY: as above.
    unsafe { put(out, &raw const DEVICE as usize) }
}

extern "win64" fn get_device(_: usize, _id: *const u16, out: *mut usize) -> i32 {
    // SAFETY: the title's out pointer.
    unsafe { put(out, &raw const DEVICE as usize) }
}

static ENUMERATOR_METHODS: Table<8> = Table([
    enumerator_query as *const (),
    one as *const (),
    one as *const (),
    enum_endpoints as *const (),
    default_endpoint as *const (),
    get_device as *const (),
    ok1 as *const (), // RegisterEndpointNotificationCallback
    ok1 as *const (), // UnregisterEndpointNotificationCallback
]);

static ENUMERATOR: Object<()> = Object {
    vtable: &ENUMERATOR_METHODS.0,
    data: (),
};

query!(collection_query, IID_IUNKNOWN);

extern "win64" fn collection_count(this: *const Object<u32>, out: *mut u32) -> i32 {
    // SAFETY: the title's out pointer.
    unsafe { put(out, *object(this)) }
}

extern "win64" fn collection_item(this: *const Object<u32>, index: u32, out: *mut usize) -> i32 {
    if index >= *object(this) {
        // SAFETY: the title's out pointer.
        unsafe { put(out, 0) };
        return E_INVALIDARG;
    }
    // SAFETY: as above.
    unsafe { put(out, &raw const DEVICE as usize) }
}

static COLLECTION_METHODS: Table<5> = Table([
    collection_query as *const (),
    one as *const (),
    one as *const (),
    collection_count as *const (),
    collection_item as *const (),
]);

static RENDER_COLLECTION: Object<u32> = Object {
    vtable: &COLLECTION_METHODS.0,
    data: 1,
};
static EMPTY_COLLECTION: Object<u32> = Object {
    vtable: &COLLECTION_METHODS.0,
    data: 0,
};

query!(device_query, IID_IUNKNOWN);

extern "win64" fn activate(
    _: usize,
    iid: *const Guid,
    _context: u32,
    _params: *const c_void,
    out: *mut usize,
) -> i32 {
    if iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: the title's IID.
    let iid = unsafe { *iid };
    let made = if iid == IID_IAUDIO_CLIENT {
        leak(&AUDIO_CLIENT_METHODS.0, AudioClient::default())
    } else if iid == IID_ISPATIAL_AUDIO_CLIENT {
        &raw const SPATIAL as usize
    } else {
        // SAFETY: the title's out pointer.
        unsafe { put(out, 0) };
        return E_NOINTERFACE;
    };
    // SAFETY: as above.
    unsafe { put(out, made) }
}

extern "win64" fn open_property_store(_: usize, _mode: u32, out: *mut usize) -> i32 {
    // SAFETY: the title's out pointer.
    unsafe { put(out, &raw const PROPERTIES as usize) }
}

extern "win64" fn device_id(_: usize, out: *mut *mut u16) -> i32 {
    let id: Vec<u16> = "{0.0.0.00000000}.leonida"
        .encode_utf16()
        .chain([0])
        .collect();
    // SAFETY: the bytes of `id`; the title's out pointer.
    unsafe {
        let bytes = std::slice::from_raw_parts(id.as_ptr().cast::<u8>(), id.len() * 2);
        put(out, task_copy(bytes).cast())
    }
}

extern "win64" fn device_state(_: usize, out: *mut u32) -> i32 {
    // SAFETY: the title's out pointer; DEVICE_STATE_ACTIVE.
    unsafe { put(out, 1) }
}

static DEVICE_METHODS: Table<7> = Table([
    device_query as *const (),
    one as *const (),
    one as *const (),
    activate as *const (),
    open_property_store as *const (),
    device_id as *const (),
    device_state as *const (),
]);

static DEVICE: Object<()> = Object {
    vtable: &DEVICE_METHODS.0,
    data: (),
};

query!(properties_query, IID_IUNKNOWN);

extern "win64" fn properties_count(_: usize, out: *mut u32) -> i32 {
    // SAFETY: the title's out pointer.
    unsafe { put(out, 0) }
}

extern "win64" fn properties_at(_: usize, _: u32, _: *mut c_void) -> i32 {
    E_INVALIDARG
}

/// Every property is empty (`VT_EMPTY`): the title falls back to its
/// defaults.
extern "win64" fn properties_value(_: usize, _key: *const c_void, out: *mut [u64; 3]) -> i32 {
    // SAFETY: the title's PROPVARIANT.
    unsafe { put(out, [0; 3]) }
}

static PROPERTIES_METHODS: Table<8> = Table([
    properties_query as *const (),
    one as *const (),
    one as *const (),
    properties_count as *const (),
    properties_at as *const (),
    properties_value as *const (),
    ok2 as *const (), // SetValue
    ok as *const (),  // Commit
]);

static PROPERTIES: Object<()> = Object {
    vtable: &PROPERTIES_METHODS.0,
    data: (),
};

// IAudioClient and IAudioRenderClient.

#[derive(Default)]
struct AudioClient {
    clock: Clock,
    written: AtomicU64,
    buffer: Mutex<Vec<u8>>,
}

fn clock(client: &'static AudioClient) -> &'static Clock {
    &client.clock
}

impl Default for Clock {
    fn default() -> Clock {
        Clock::new()
    }
}

query!(audio_client_query, IID_IAUDIO_CLIENT);

extern "win64" fn initialize(
    _: usize,
    _share: u32,
    _flags: u32,
    _duration: i64,
    _period: i64,
    _format: *const c_void,
    _session: *const Guid,
) -> i32 {
    S_OK
}

extern "win64" fn buffer_size(_: usize, out: *mut u32) -> i32 {
    // SAFETY: the title's out pointer.
    unsafe { put(out, BUFFER_FRAMES) }
}

extern "win64" fn stream_latency(_: usize, out: *mut i64) -> i32 {
    // SAFETY: the title's out pointer, in 100 ns units.
    unsafe { put(out, PERIOD.as_nanos() as i64 / 100) }
}

/// Frames written and not played yet.
extern "win64" fn current_padding(this: *const Object<AudioClient>, out: *mut u32) -> i32 {
    let c = object(this);
    let pending = c.written.load(SeqCst).saturating_sub(clock(c).played());
    // SAFETY: the title's out pointer.
    unsafe { put(out, pending.min(u64::from(BUFFER_FRAMES)) as u32) }
}

extern "win64" fn format_supported(
    _: usize,
    _mode: u32,
    _f: *const c_void,
    close: *mut usize,
) -> i32 {
    if !close.is_null() {
        // SAFETY: the title's out pointer.
        unsafe { *close = 0 };
    }
    S_OK
}

extern "win64" fn mix_format(_: usize, out: *mut *mut u8) -> i32 {
    // SAFETY: the title's out pointer.
    unsafe { put(out, task_copy(&format(CHANNELS, true))) }
}

extern "win64" fn device_period(_: usize, default: *mut i64, minimum: *mut i64) -> i32 {
    let period = PERIOD.as_nanos() as i64 / 100;
    // SAFETY: the title's out pointers, either may be null.
    unsafe {
        if !default.is_null() {
            *default = period;
        }
        if !minimum.is_null() {
            *minimum = period;
        }
    }
    S_OK
}

extern "win64" fn client_start(this: *const Object<AudioClient>) -> i32 {
    clock(object(this)).start();
    S_OK
}

extern "win64" fn client_stop(this: *const Object<AudioClient>) -> i32 {
    clock(object(this)).stop();
    S_OK
}

extern "win64" fn client_reset(this: *const Object<AudioClient>) -> i32 {
    object(this).written.store(0, SeqCst);
    S_OK
}

extern "win64" fn set_event(this: *const Object<AudioClient>, event: usize) -> i32 {
    clock(object(this)).event.store(event as u64, SeqCst);
    S_OK
}

extern "win64" fn get_service(this: usize, iid: *const Guid, out: *mut usize) -> i32 {
    // SAFETY: the title's IID.
    if !iid.is_null() && unsafe { *iid } == IID_IAUDIO_RENDER_CLIENT {
        let render = leak(&RENDER_METHODS.0, this);
        // SAFETY: the title's out pointer.
        return unsafe { put(out, render) };
    }
    // SAFETY: as above.
    unsafe { put(out, 0) };
    E_NOINTERFACE
}

static AUDIO_CLIENT_METHODS: Table<15> = Table([
    audio_client_query as *const (),
    one as *const (),
    one as *const (),
    initialize as *const (),
    buffer_size as *const (),
    stream_latency as *const (),
    current_padding as *const (),
    format_supported as *const (),
    mix_format as *const (),
    device_period as *const (),
    client_start as *const (),
    client_stop as *const (),
    client_reset as *const (),
    set_event as *const (),
    get_service as *const (),
]);

query!(render_query, IID_IAUDIO_RENDER_CLIENT);

fn render_client(this: *const Object<usize>) -> &'static AudioClient {
    object(*object(this) as *const Object<AudioClient>)
}

extern "win64" fn get_buffer(this: *const Object<usize>, frames: u32, out: *mut *mut u8) -> i32 {
    let mut buffer = render_client(this)
        .buffer
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    buffer.resize(frames as usize * usize::from(CHANNELS) * 4, 0);
    // SAFETY: the title's out pointer; the buffer stays until the next call.
    unsafe { put(out, buffer.as_mut_ptr()) }
}

extern "win64" fn release_buffer(this: *const Object<usize>, frames: u32, _flags: u32) -> i32 {
    render_client(this)
        .written
        .fetch_add(u64::from(frames), SeqCst);
    S_OK
}

static RENDER_METHODS: Table<5> = Table([
    render_query as *const (),
    one as *const (),
    one as *const (),
    get_buffer as *const (),
    release_buffer as *const (),
]);

// ISpatialAudioClient, its format enumerator, streams and objects.

query!(spatial_query, IID_ISPATIAL_AUDIO_CLIENT);

extern "win64" fn static_position(
    _: usize,
    _kind: u32,
    x: *mut f32,
    y: *mut f32,
    z: *mut f32,
) -> i32 {
    // SAFETY: the title's out pointers.
    unsafe {
        put(x, 0.0);
        put(y, 0.0);
        put(z, 0.0)
    }
}

extern "win64" fn native_mask(_: usize, out: *mut u32) -> i32 {
    // SAFETY: the title's out pointer.
    unsafe { put(out, STEREO_OBJECTS) }
}

extern "win64" fn max_dynamic(_: usize, out: *mut u32) -> i32 {
    // SAFETY: the title's out pointer.
    unsafe { put(out, 0) }
}

extern "win64" fn format_enumerator(_: usize, out: *mut usize) -> i32 {
    // SAFETY: the title's out pointer.
    unsafe { put(out, &raw const FORMATS as usize) }
}

extern "win64" fn max_frames(_: usize, _format: *const c_void, out: *mut u32) -> i32 {
    // SAFETY: the title's out pointer.
    unsafe { put(out, PERIOD_FRAMES) }
}

/// `SpatialAudioObjectRenderStreamActivationParams`, in a `VT_BLOB`
/// PROPVARIANT: its event handle is at 24.
extern "win64" fn activate_stream(
    _: usize,
    params: *const u8,
    _iid: *const Guid,
    out: *mut usize,
) -> i32 {
    if params.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a PROPVARIANT: type at 0, blob size at 8, blob pointer at 16.
    let (kind, size, blob) = unsafe {
        (
            params.cast::<u16>().read_unaligned(),
            params.add(8).cast::<u32>().read_unaligned(),
            params.add(16).cast::<*const u8>().read_unaligned(),
        )
    };
    if kind != 0x41 || size < 32 || blob.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the activation parameters, at least 32 bytes.
    let event = unsafe { blob.add(24).cast::<u64>().read_unaligned() };
    let stream: &'static Clock = Box::leak(Box::new(Clock::new()));
    stream.event.store(event, SeqCst);
    let made = leak(&STREAM_METHODS.0, stream as *const Clock as usize);
    tracing::info!("spatial audio stream opened (timed, not heard yet)");
    // SAFETY: the title's out pointer.
    unsafe { put(out, made) }
}

static SPATIAL_METHODS: Table<11> = Table([
    spatial_query as *const (),
    one as *const (),
    one as *const (),
    static_position as *const (),
    native_mask as *const (),
    max_dynamic as *const (),
    format_enumerator as *const (),
    max_frames as *const (),
    ok1 as *const (), // IsAudioObjectFormatSupported
    ok1 as *const (), // IsSpatialAudioStreamSupported
    activate_stream as *const (),
]);

static SPATIAL: Object<()> = Object {
    vtable: &SPATIAL_METHODS.0,
    data: (),
};

query!(formats_query, IID_IUNKNOWN);

extern "win64" fn formats_count(_: usize, out: *mut u32) -> i32 {
    // SAFETY: the title's out pointer.
    unsafe { put(out, 1) }
}

/// The one object format: 48 kHz mono float, owned by the enumerator.
extern "win64" fn formats_get(_: usize, index: u32, out: *mut *const u8) -> i32 {
    static MONO: std::sync::OnceLock<[u8; 40]> = std::sync::OnceLock::new();
    if index != 0 {
        return E_INVALIDARG;
    }
    // SAFETY: the title's out pointer.
    unsafe { put(out, MONO.get_or_init(|| format(1, false)).as_ptr()) }
}

static FORMATS_METHODS: Table<5> = Table([
    formats_query as *const (),
    one as *const (),
    one as *const (),
    formats_count as *const (),
    formats_get as *const (),
]);

static FORMATS: Object<()> = Object {
    vtable: &FORMATS_METHODS.0,
    data: (),
};

query!(stream_query, IID_IUNKNOWN);

fn stream_clock(this: *const Object<usize>) -> &'static Clock {
    // SAFETY: a leaked clock of `activate_stream`.
    unsafe { &*(*object(this) as *const Clock) }
}

extern "win64" fn available_dynamic(_: usize, out: *mut u32) -> i32 {
    // SAFETY: the title's out pointer.
    unsafe { put(out, 0) }
}

extern "win64" fn stream_service(_: usize, _iid: *const Guid, out: *mut usize) -> i32 {
    // SAFETY: the title's out pointer.
    unsafe { put(out, 0) };
    E_NOINTERFACE
}

extern "win64" fn stream_start(this: *const Object<usize>) -> i32 {
    stream_clock(this).start();
    S_OK
}

extern "win64" fn stream_stop(this: *const Object<usize>) -> i32 {
    stream_clock(this).stop();
    S_OK
}

extern "win64" fn begin_update(_: usize, available: *mut u32, frames: *mut u32) -> i32 {
    // SAFETY: the title's out pointers.
    unsafe {
        put(available, 0);
        put(frames, PERIOD_FRAMES)
    }
}

extern "win64" fn activate_object(_: usize, kind: u32, out: *mut usize) -> i32 {
    let made = leak(
        &OBJECT_METHODS.0,
        (kind, Mutex::new(vec![0f32; PERIOD_FRAMES as usize])),
    );
    // SAFETY: the title's out pointer.
    unsafe { put(out, made) }
}

static STREAM_METHODS: Table<11> = Table([
    stream_query as *const (),
    one as *const (),
    one as *const (),
    available_dynamic as *const (),
    stream_service as *const (),
    stream_start as *const (),
    stream_stop as *const (),
    ok as *const (), // Reset
    begin_update as *const (),
    ok as *const (), // EndUpdatingAudioObjects
    activate_object as *const (),
]);

type AudioObject = (u32, Mutex<Vec<f32>>);

query!(object_query, IID_IUNKNOWN);

extern "win64" fn object_buffer(
    this: *const Object<AudioObject>,
    out: *mut *mut f32,
    len: *mut u32,
) -> i32 {
    let mut samples = object(this).1.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: the title's out pointers; the buffer is ours for the process.
    unsafe {
        put(len, (samples.len() * 4) as u32);
        put(out, samples.as_mut_ptr())
    }
}

extern "win64" fn object_active(_: usize, out: *mut i32) -> i32 {
    // SAFETY: the title's out pointer.
    unsafe { put(out, 1) }
}

extern "win64" fn object_kind(this: *const Object<AudioObject>, out: *mut u32) -> i32 {
    // SAFETY: the title's out pointer.
    unsafe { put(out, object(this).0) }
}

extern "win64" fn set_position(_: usize, _: f32, _: f32, _: f32) -> i32 {
    S_OK
}

extern "win64" fn set_volume(_: usize, _: f32) -> i32 {
    S_OK
}

static OBJECT_METHODS: Table<9> = Table([
    object_query as *const (),
    one as *const (),
    one as *const (),
    object_buffer as *const (),
    ok1 as *const (), // SetEndOfStream
    object_active as *const (),
    object_kind as *const (),
    set_position as *const (),
    set_volume as *const (),
]);

/// `CoCreateInstance` for the device enumerator; `None` for other classes.
pub(super) fn create(class: &Guid) -> Option<usize> {
    (*class == CLSID_MM_DEVICE_ENUMERATOR).then_some(&raw const ENUMERATOR as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(object: usize, n: usize) -> *const () {
        // SAFETY: one of our objects: its vtable first.
        unsafe { (*(object as *const Object<()>)).vtable[n] }
    }

    /// The title's path: enumerator, default device, spatial client, a
    /// stream with an event, which is set once the stream starts.
    #[test]
    fn a_spatial_stream_sets_its_event_every_period() {
        let enumerator = create(&CLSID_MM_DEVICE_ENUMERATOR).expect("the enumerator");
        let mut device = 0;
        assert_eq!(default_endpoint(enumerator, 0, 0, &mut device), S_OK);
        let mut spatial = 0;
        assert_eq!(
            activate(
                device,
                &IID_ISPATIAL_AUDIO_CLIENT,
                0,
                std::ptr::null(),
                &mut spatial
            ),
            S_OK
        );
        let mut mask = 0;
        assert_eq!(native_mask(spatial, &mut mask), S_OK);
        assert_eq!(mask, STEREO_OBJECTS);

        let event = super::super::sync::CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
        let mut params = [0u8; 40];
        params[24..32].copy_from_slice(&(event as u64).to_le_bytes());
        let mut variant = [0u8; 24];
        variant[..2].copy_from_slice(&0x41u16.to_le_bytes());
        variant[8..12].copy_from_slice(&40u32.to_le_bytes());
        variant[16..24].copy_from_slice(&(params.as_ptr() as u64).to_le_bytes());
        let mut stream = 0;
        assert_eq!(
            activate_stream(spatial, variant.as_ptr(), std::ptr::null(), &mut stream),
            S_OK
        );
        let start: extern "win64" fn(usize) -> i32 =
            // SAFETY: the stream's Start, slot 5.
            unsafe { std::mem::transmute(slot(stream, 5)) };
        assert_eq!(start(stream), S_OK);
        assert_eq!(
            super::super::sync::WaitForSingleObject(event, 500),
            0,
            "the event was set"
        );

        let mut object = 0;
        assert_eq!(activate_object(stream, 2, &mut object), S_OK);
        let (mut buffer, mut len) = (std::ptr::null_mut(), 0);
        assert_eq!(
            object_buffer(object as *const _, &mut buffer, &mut len),
            S_OK
        );
        assert_eq!(len, PERIOD_FRAMES * 4);
        assert!(!buffer.is_null());
        stream_stop(stream as *const _);
    }
}
