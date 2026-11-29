//! XAudio2 (`xaudio2_9.dll`) where the host has none. On Windows the title
//! gets the host's own; here an engine of ours keeps the console's clock:
//! every 10 ms pass, each started source voice takes the audio of that
//! time from its queued buffers, and the voice and engine callbacks run as
//! XAudio2 runs them. Of this title's images only Bink (movies) uses it.
//!
//! shortcut: nothing is heard yet: the voices are consumed in time but not
//! mixed to a host device; mix the mastering voice's inputs to CoreAudio
//! for sound. Loops play once (no `OnLoopEnd`), and formats other than PCM
//! and float are consumed as if 16-bit PCM.
#![allow(non_snake_case)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const S_OK: i32 = 0;
const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
const XAUDIO2_E_INVALID_CALL: i32 = 0x8896_0001_u32 as i32;

/// `XAUDIO2_END_OF_STREAM`: `OnStreamEnd` after this buffer.
const END_OF_STREAM: u32 = 0x40;
/// `XAUDIO2_VOICE_NOSAMPLESPLAYED`: `GetState` skips the count.
const NO_SAMPLES_PLAYED: u32 = 0x100;
const MAX_QUEUED_BUFFERS: usize = 64;
const QUANTUM: Duration = Duration::from_millis(10);
const DEFAULT_CHANNELS: u32 = 2;
const DEFAULT_RATE: u32 = 48_000;

const IID_IUNKNOWN: [u8; 16] = guid(0x0000_0000, 0x0000, 0x0000, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
const IID_IXAUDIO2: [u8; 16] = guid(
    0x2b02_e3cf,
    0x2e0b,
    0x4ec3,
    [0xbe, 0x45, 0x1b, 0x2a, 0x3f, 0xe7, 0x21, 0x0d],
);

const fn guid(a: u32, b: u16, c: u16, d: [u8; 8]) -> [u8; 16] {
    let (a, b, c) = (a.to_le_bytes(), b.to_le_bytes(), c.to_le_bytes());
    [
        a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d[0], d[1], d[2], d[3], d[4], d[5], d[6],
        d[7],
    ]
}

#[repr(C)]
struct Table<const N: usize>([*const (); N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Table<N> {}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a voice takes in, from its `WAVEFORMATEX`.
#[derive(Clone, Copy)]
struct Format {
    channels: u32,
    rate: u32,
    /// Bytes a frame, all channels.
    frame_bytes: u32,
}

impl Format {
    /// # Safety
    /// `at` is null or a `WAVEFORMATEX`.
    unsafe fn read(at: *const u8) -> Option<Format> {
        if at.is_null() {
            return None;
        }
        // SAFETY: the fields of a WAVEFORMATEX, which may be unaligned.
        let (tag, channels, rate, align, bits) = unsafe {
            (
                at.cast::<u16>().read_unaligned(),
                u32::from(at.add(2).cast::<u16>().read_unaligned()),
                at.add(4).cast::<u32>().read_unaligned(),
                u32::from(at.add(12).cast::<u16>().read_unaligned()),
                u32::from(at.add(14).cast::<u16>().read_unaligned()),
            )
        };
        let pcm = matches!(tag, 1 | 3 | 0xfffe) && align > 0;
        let frame_bytes = if pcm {
            align
        } else {
            channels.max(1) * bits.clamp(8, 16) / 8
        };
        (channels > 0 && rate > 0).then_some(Format {
            channels,
            rate,
            frame_bytes,
        })
    }
}

/// A queued `XAUDIO2_BUFFER`; the title keeps the audio alive until
/// `OnBufferEnd`.
struct Buffer {
    flags: u32,
    frames: u64,
    context: usize,
    /// Frames already played.
    done: u64,
}

struct State {
    format: Format,
    callback: usize,
    queue: VecDeque<Buffer>,
    /// Flushed buffers whose `OnBufferEnd` the next pass gives.
    flushed: Vec<usize>,
    started: bool,
    played: u64,
    /// Fractional frames carried between passes.
    carry: f64,
    ratio: f32,
    volume: f32,
}

/// One voice of any kind; only source voices take buffers.
struct Inner {
    source: bool,
    state: Mutex<State>,
}

#[repr(C)]
struct Voice {
    vtable: *const (),
    inner: Arc<Inner>,
}

struct Engine {
    started: AtomicBool,
    callbacks: Mutex<Vec<usize>>,
    sources: Mutex<Vec<Arc<Inner>>>,
    master: Mutex<Option<Format>>,
}

static ENGINE: Engine = Engine {
    started: AtomicBool::new(false),
    callbacks: Mutex::new(Vec::new()),
    sources: Mutex::new(Vec::new()),
    master: Mutex::new(None),
};

/// Title callbacks, called as the title's own code: `this` first.
type Notify = extern "win64" fn(usize);
type NotifyWith = extern "win64" fn(usize, usize);

/// # Safety
/// `object` is a title COM-style object (vtable first) with a method of
/// this signature at `slot`.
unsafe fn method<F: Copy>(object: usize, slot: usize) -> F {
    // SAFETY: as the caller says.
    unsafe {
        let table = *(object as *const *const usize);
        std::mem::transmute_copy(&*table.add(slot))
    }
}

impl Engine {
    /// One processing pass: what XAudio2 does every quantum.
    fn pass(&self) {
        if !self.started.load(SeqCst) {
            return;
        }
        let callbacks = lock(&self.callbacks).clone();
        for &c in &callbacks {
            // SAFETY: an IXAudio2EngineCallback the title registered;
            // slot 0 is OnProcessingPassStart.
            unsafe { method::<Notify>(c, 0)(c) };
        }
        let sources = lock(&self.sources).clone();
        for voice in &sources {
            voice.pass();
        }
        for &c in &callbacks {
            // SAFETY: as above; slot 1 is OnProcessingPassEnd.
            unsafe { method::<Notify>(c, 1)(c) };
        }
    }

    fn start_clock(&'static self) {
        static STARTED: AtomicBool = AtomicBool::new(false);
        if cfg!(test) || STARTED.swap(true, SeqCst) {
            return;
        }
        // A title thread: the callbacks are title code.
        super::pool::spawn(Box::new(move || {
            let mut next = Instant::now();
            loop {
                self.pass();
                next += QUANTUM;
                let now = Instant::now();
                match next.checked_duration_since(now) {
                    Some(wait) => std::thread::sleep(wait),
                    // Far behind (a debugger, a stall): start again from now.
                    None if now - next > QUANTUM * 10 => next = now,
                    None => {}
                }
            }
        }));
    }
}

impl Inner {
    /// One quantum of this voice. The title's callbacks run without our
    /// lock held: they submit buffers from inside them.
    fn pass(&self) {
        let (callback, required, flushed) = {
            let mut s = lock(&self.state);
            if !s.started {
                let flushed = std::mem::take(&mut s.flushed);
                drop(s);
                self.ended(flushed);
                return;
            }
            let wanted = f64::from(s.format.rate) * QUANTUM.as_secs_f64() * f64::from(s.ratio);
            let queued: u64 = s.queue.iter().map(|b| b.frames - b.done).sum();
            let need = (wanted + s.carry).ceil() as u64;
            let required = need.saturating_sub(queued) * u64::from(s.format.frame_bytes);
            (
                s.callback,
                required as usize,
                std::mem::take(&mut s.flushed),
            )
        };
        self.ended(flushed);
        if callback != 0 {
            // SAFETY: the title's IXAudio2VoiceCallback; slot 0 is
            // OnVoiceProcessingPassStart(bytes required).
            unsafe { method::<NotifyWith>(callback, 0)(callback, required) };
        }
        let mut events = Vec::new();
        {
            let mut guard = lock(&self.state);
            let s = &mut *guard;
            let wanted = f64::from(s.format.rate) * QUANTUM.as_secs_f64() * f64::from(s.ratio);
            let total = wanted + s.carry;
            let mut left = total.floor() as u64;
            s.carry = total - left as f64;
            while left > 0 {
                let Some(front) = s.queue.front_mut() else {
                    break;
                };
                if front.done == 0 {
                    events.push((3, front.context)); // OnBufferStart
                }
                let take = left.min(front.frames - front.done);
                front.done += take;
                left -= take;
                s.played += take;
                if front.done >= front.frames {
                    let b = s.queue.pop_front().expect("the front buffer");
                    events.push((4, b.context)); // OnBufferEnd
                    if b.flags & END_OF_STREAM != 0 {
                        events.push((2, 0)); // OnStreamEnd
                    }
                }
            }
        }
        if callback == 0 {
            return;
        }
        for (slot, context) in events {
            // SAFETY: as above; 2 is OnStreamEnd(), 3 OnBufferStart and 4
            // OnBufferEnd (context).
            unsafe {
                if slot == 2 {
                    method::<Notify>(callback, 2)(callback)
                } else {
                    method::<NotifyWith>(callback, slot)(callback, context)
                }
            }
        }
        // SAFETY: as above; slot 1 is OnVoiceProcessingPassEnd.
        unsafe { method::<Notify>(callback, 1)(callback) };
    }

    /// `OnBufferEnd` for buffers taken off the queue by a flush.
    fn ended(&self, contexts: Vec<usize>) {
        let callback = lock(&self.state).callback;
        if callback == 0 {
            return;
        }
        for context in contexts {
            // SAFETY: the title's voice callback; slot 4 is OnBufferEnd.
            unsafe { method::<NotifyWith>(callback, 4)(callback, context) };
        }
    }
}

fn inner(this: *const Voice) -> &'static Inner {
    // SAFETY: title code calls methods on voices we made, which live until
    // DestroyVoice.
    unsafe { &*Arc::as_ptr(&(*this).inner) }
}

fn new_voice(table: &'static [*const ()], source: bool, format: Format, callback: usize) -> usize {
    let inner = Arc::new(Inner {
        source,
        state: Mutex::new(State {
            format,
            callback,
            queue: VecDeque::new(),
            flushed: Vec::new(),
            started: false,
            played: 0,
            carry: 0.0,
            ratio: 1.0,
            volume: 1.0,
        }),
    });
    if source {
        lock(&ENGINE.sources).push(inner.clone());
    }
    Box::into_raw(Box::new(Voice {
        vtable: table.as_ptr().cast(),
        inner,
    })) as usize
}

// IXAudio2.

#[repr(C)]
struct Object {
    vtable: &'static Table<13>,
}

static XAUDIO2: Object = Object {
    vtable: &XAUDIO2_METHODS,
};

extern "win64" fn query_interface(this: usize, iid: *const [u8; 16], out: *mut usize) -> i32 {
    if out.is_null() || iid.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title's IID and out pointer.
    unsafe {
        if *iid == IID_IUNKNOWN || *iid == IID_IXAUDIO2 {
            *out = this;
            return S_OK;
        }
        *out = 0;
    }
    E_NOINTERFACE
}

extern "win64" fn add_ref(_: usize) -> u32 {
    1
}

extern "win64" fn register_for_callbacks(_: usize, callback: usize) -> i32 {
    if callback == 0 {
        return E_INVALIDARG;
    }
    let mut callbacks = lock(&ENGINE.callbacks);
    if !callbacks.contains(&callback) {
        callbacks.push(callback);
    }
    S_OK
}

extern "win64" fn unregister_for_callbacks(_: usize, callback: usize) {
    lock(&ENGINE.callbacks).retain(|&c| c != callback);
}

extern "win64" fn create_source_voice(
    _: usize,
    out: *mut usize,
    format: *const u8,
    _flags: u32,
    _max_ratio: f32,
    callback: usize,
    _sends: *const c_void,
    _effects: *const c_void,
) -> i32 {
    // SAFETY: the title's WAVEFORMATEX or null.
    let Some(format) = (unsafe { Format::read(format) }) else {
        return E_INVALIDARG;
    };
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title's out pointer.
    unsafe { *out = new_voice(&SOURCE_METHODS.0, true, format, callback) };
    S_OK
}

extern "win64" fn create_submix_voice(
    _: usize,
    out: *mut usize,
    channels: u32,
    rate: u32,
    _flags: u32,
    _stage: u32,
    _sends: *const c_void,
    _effects: *const c_void,
) -> i32 {
    if out.is_null() || channels == 0 || rate == 0 {
        return E_INVALIDARG;
    }
    let format = Format {
        channels,
        rate,
        frame_bytes: channels * 4,
    };
    // SAFETY: the title's out pointer.
    unsafe { *out = new_voice(&VOICE_METHODS.0, false, format, 0) };
    S_OK
}

extern "win64" fn create_mastering_voice(
    _: usize,
    out: *mut usize,
    channels: u32,
    rate: u32,
    _flags: u32,
    _device: *const u16,
    _effects: *const c_void,
    _category: u32,
) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let mut master = lock(&ENGINE.master);
    if master.is_some() {
        return XAUDIO2_E_INVALID_CALL;
    }
    let channels = if channels == 0 {
        DEFAULT_CHANNELS
    } else {
        channels
    };
    let rate = if rate == 0 { DEFAULT_RATE } else { rate };
    let format = Format {
        channels,
        rate,
        frame_bytes: channels * 4,
    };
    *master = Some(format);
    // SAFETY: the title's out pointer.
    unsafe { *out = new_voice(&MASTER_METHODS.0, false, format, 0) };
    S_OK
}

extern "win64" fn start_engine(_: usize) -> i32 {
    ENGINE.started.store(true, SeqCst);
    S_OK
}

extern "win64" fn stop_engine(_: usize) {
    ENGINE.started.store(false, SeqCst);
}

extern "win64" fn commit_changes(_: usize, _: u32) -> i32 {
    S_OK
}

extern "win64" fn get_performance_data(_: usize, out: *mut u8) {
    if !out.is_null() {
        // SAFETY: an XAUDIO2_PERFORMANCE_DATA (64 bytes).
        unsafe { out.write_bytes(0, 64) };
    }
}

extern "win64" fn set_debug_configuration(_: usize, _: *const c_void, _: *const c_void) {}

static XAUDIO2_METHODS: Table<13> = Table([
    query_interface as *const (),
    add_ref as *const (),
    add_ref as *const (), // Release: one engine for the process
    register_for_callbacks as *const (),
    unregister_for_callbacks as *const (),
    create_source_voice as *const (),
    create_submix_voice as *const (),
    create_mastering_voice as *const (),
    start_engine as *const (),
    stop_engine as *const (),
    commit_changes as *const (),
    get_performance_data as *const (),
    set_debug_configuration as *const (),
]);

/// `XAudio2Create`: the engine, started, as XAudio2 2.9 makes it.
pub extern "win64" fn XAudio2Create(out: *mut usize, _flags: u32, _processor: u32) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    ENGINE.started.store(true, SeqCst);
    ENGINE.start_clock();
    tracing::info!("XAudio2 engine created (timed, not heard yet)");
    // SAFETY: the title's out pointer.
    unsafe { *out = &raw const XAUDIO2 as usize };
    S_OK
}

// IXAudio2Voice, shared by every kind.

extern "win64" fn get_voice_details(this: *const Voice, out: *mut u32) {
    let f = lock(&inner(this).state).format;
    if !out.is_null() {
        // SAFETY: an XAUDIO2_VOICE_DETAILS: flags, active flags, channels, rate.
        unsafe {
            [0, 0, f.channels, f.rate]
                .iter()
                .enumerate()
                .for_each(|(i, &v)| *out.add(i) = v)
        };
    }
}

extern "win64" fn accept(_: *const Voice) -> i32 {
    S_OK
}

extern "win64" fn get_effect_state(_: *const Voice, _: u32, out: *mut i32) {
    if !out.is_null() {
        // SAFETY: the title's BOOL.
        unsafe { *out = 0 };
    }
}

extern "win64" fn get_filter_parameters(_: *const Voice, out: *mut f32) {
    if !out.is_null() {
        // SAFETY: an XAUDIO2_FILTER_PARAMETERS: low pass (0), frequency and
        // 1/Q at 1, the defaults that let everything through.
        unsafe {
            out.cast::<u32>().write(0);
            *out.add(1) = 1.0;
            *out.add(2) = 1.0;
        }
    }
}

extern "win64" fn get_output_filter_parameters(_: *const Voice, _: usize, out: *mut f32) {
    get_filter_parameters(std::ptr::null(), out);
}

extern "win64" fn set_volume(this: *const Voice, volume: f32, _: u32) -> i32 {
    lock(&inner(this).state).volume = volume;
    S_OK
}

extern "win64" fn get_volume(this: *const Voice, out: *mut f32) {
    if !out.is_null() {
        // SAFETY: the title's float.
        unsafe { *out = lock(&inner(this).state).volume };
    }
}

extern "win64" fn get_channel_volumes(_: *const Voice, channels: u32, out: *mut f32) {
    for i in 0..channels as usize {
        // SAFETY: the title's array of `channels` floats.
        unsafe { *out.add(i) = 1.0 };
    }
}

extern "win64" fn get_output_matrix(
    _: *const Voice,
    _: usize,
    sources: u32,
    destinations: u32,
    out: *mut f32,
) {
    for d in 0..destinations as usize {
        for s in 0..sources as usize {
            // SAFETY: the title's sources x destinations matrix.
            unsafe { *out.add(d * sources as usize + s) = f32::from(u8::from(d == s)) };
        }
    }
}

extern "win64" fn destroy_voice(this: *mut Voice) {
    if this.is_null() {
        return;
    }
    // SAFETY: made by `new_voice`; the title destroys a voice once.
    let voice = unsafe { Box::from_raw(this) };
    if voice.inner.source {
        lock(&ENGINE.sources).retain(|v| !Arc::ptr_eq(v, &voice.inner));
    } else if voice.vtable == MASTER_METHODS.0.as_ptr().cast() {
        *lock(&ENGINE.master) = None;
    }
}

/// The 19 IXAudio2Voice methods in their order.
macro_rules! voice_methods {
    () => {
        [
            get_voice_details as *const (),
            accept as *const (), // SetOutputVoices
            accept as *const (), // SetEffectChain
            accept as *const (), // EnableEffect
            accept as *const (), // DisableEffect
            get_effect_state as *const (),
            accept as *const (), // SetEffectParameters
            accept as *const (), // GetEffectParameters
            accept as *const (), // SetFilterParameters
            get_filter_parameters as *const (),
            accept as *const (), // SetOutputFilterParameters
            get_output_filter_parameters as *const (),
            set_volume as *const (),
            get_volume as *const (),
            accept as *const (), // SetChannelVolumes
            get_channel_volumes as *const (),
            accept as *const (), // SetOutputMatrix
            get_output_matrix as *const (),
            destroy_voice as *const (),
        ]
    };
}

static VOICE_METHODS: Table<19> = Table(voice_methods!());

// IXAudio2MasteringVoice: GetChannelMask after the voice methods.

extern "win64" fn get_channel_mask(this: *const Voice, out: *mut u32) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let channels = lock(&inner(this).state).format.channels;
    // SAFETY: the title's DWORD. The speaker positions of the first
    // `channels` speakers, as the host's default layouts give them.
    unsafe {
        *out = if channels >= 32 {
            u32::MAX
        } else {
            (1 << channels) - 1
        }
    };
    S_OK
}

static MASTER_METHODS: Table<20> = {
    let v = voice_methods!();
    let mut all = [get_channel_mask as *const (); 20];
    let mut i = 0;
    while i < 19 {
        all[i] = v[i];
        i += 1;
    }
    Table(all)
};

// IXAudio2SourceVoice: ten methods after the voice methods.

extern "win64" fn start(this: *const Voice, _flags: u32, _: u32) -> i32 {
    lock(&inner(this).state).started = true;
    S_OK
}

extern "win64" fn stop(this: *const Voice, _flags: u32, _: u32) -> i32 {
    lock(&inner(this).state).started = false;
    S_OK
}

extern "win64" fn submit_source_buffer(
    this: *const Voice,
    buffer: *const u8,
    _: *const c_void,
) -> i32 {
    if buffer.is_null() {
        return E_INVALIDARG;
    }
    let mut s = lock(&inner(this).state);
    if s.queue.len() >= MAX_QUEUED_BUFFERS {
        return XAUDIO2_E_INVALID_CALL;
    }
    // SAFETY: an XAUDIO2_BUFFER: flags, bytes, data, play begin and
    // length (frames), loop fields, context at 40.
    let (flags, bytes, begin, length, context) = unsafe {
        (
            buffer.cast::<u32>().read_unaligned(),
            buffer.add(4).cast::<u32>().read_unaligned(),
            buffer.add(16).cast::<u32>().read_unaligned(),
            buffer.add(20).cast::<u32>().read_unaligned(),
            buffer.add(40).cast::<usize>().read_unaligned(),
        )
    };
    let whole = u64::from(bytes / s.format.frame_bytes.max(1));
    let frames = if length > 0 {
        u64::from(length)
    } else {
        whole.saturating_sub(u64::from(begin))
    };
    s.queue.push_back(Buffer {
        flags,
        frames,
        context,
        done: 0,
    });
    S_OK
}

extern "win64" fn flush_source_buffers(this: *const Voice) -> i32 {
    let mut s = lock(&inner(this).state);
    // The buffer being played stays, as XAudio2 keeps it.
    let keep = usize::from(s.started && s.queue.front().is_some_and(|b| b.done > 0));
    let flushed: Vec<usize> = s.queue.drain(keep..).map(|b| b.context).collect();
    s.flushed.extend(flushed);
    S_OK
}

extern "win64" fn discontinuity(this: *const Voice) -> i32 {
    if let Some(last) = lock(&inner(this).state).queue.back_mut() {
        last.flags |= END_OF_STREAM;
    }
    S_OK
}

extern "win64" fn exit_loop(_: *const Voice, _: u32) -> i32 {
    S_OK
}

extern "win64" fn get_state(this: *const Voice, out: *mut u8, flags: u32) {
    if out.is_null() {
        return;
    }
    let s = lock(&inner(this).state);
    let current = s.queue.front().map_or(0, |b| b.context);
    // SAFETY: an XAUDIO2_VOICE_STATE: current context, buffers queued at
    // 8, samples played at 16.
    unsafe {
        out.cast::<usize>().write_unaligned(current);
        out.add(8)
            .cast::<u32>()
            .write_unaligned(s.queue.len() as u32);
        if flags & NO_SAMPLES_PLAYED == 0 {
            out.add(16).cast::<u64>().write_unaligned(s.played);
        }
    }
}

extern "win64" fn set_frequency_ratio(this: *const Voice, ratio: f32, _: u32) -> i32 {
    lock(&inner(this).state).ratio = ratio.clamp(1.0 / 1024.0, 1024.0);
    S_OK
}

extern "win64" fn get_frequency_ratio(this: *const Voice, out: *mut f32) {
    if !out.is_null() {
        // SAFETY: the title's float.
        unsafe { *out = lock(&inner(this).state).ratio };
    }
}

extern "win64" fn set_source_sample_rate(this: *const Voice, rate: u32) -> i32 {
    if rate == 0 {
        return E_INVALIDARG;
    }
    lock(&inner(this).state).format.rate = rate;
    S_OK
}

static SOURCE_METHODS: Table<29> = {
    let v = voice_methods!();
    let extra = [
        start as *const (),
        stop as *const (),
        submit_source_buffer as *const (),
        flush_source_buffers as *const (),
        discontinuity as *const (),
        exit_loop as *const (),
        get_state as *const (),
        set_frequency_ratio as *const (),
        get_frequency_ratio as *const (),
        set_source_sample_rate as *const (),
    ];
    let mut all = [start as *const (); 29];
    let mut i = 0;
    while i < 29 {
        all[i] = if i < 19 { v[i] } else { extra[i - 19] };
        i += 1;
    }
    Table(all)
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    static STARTS: AtomicUsize = AtomicUsize::new(0);
    static ENDS: AtomicUsize = AtomicUsize::new(0);
    static STREAM_ENDS: AtomicUsize = AtomicUsize::new(0);
    static REQUIRED: AtomicUsize = AtomicUsize::new(0);

    extern "win64" fn pass_start(_: usize, bytes: usize) {
        REQUIRED.store(bytes, Relaxed);
    }
    extern "win64" fn nothing(_: usize) {}
    extern "win64" fn stream_end(_: usize) {
        STREAM_ENDS.fetch_add(1, Relaxed);
    }
    extern "win64" fn buffer_start(_: usize, _: usize) {
        STARTS.fetch_add(1, Relaxed);
    }
    extern "win64" fn buffer_end(_: usize, _: usize) {
        ENDS.fetch_add(1, Relaxed);
    }

    static CALLBACK_METHODS: Table<7> = Table([
        pass_start as *const (),
        nothing as *const (),
        stream_end as *const (),
        buffer_start as *const (),
        buffer_end as *const (),
        buffer_end as *const (), // OnLoopEnd
        nothing as *const (),    // OnVoiceError
    ]);
    static CALLBACK: &Table<7> = &CALLBACK_METHODS;

    /// Two buffers of 10 ms at 48 kHz, 16-bit stereo: one pass each, with
    /// the title's callbacks in XAudio2's order.
    #[test]
    fn source_voices_play_their_buffers_in_time() {
        let mut engine = 0usize;
        assert_eq!(XAudio2Create(&mut engine, 0, 0), S_OK);
        let methods = |slot: usize| -> *const () {
            // SAFETY: our object.
            unsafe { (*(engine as *const Object)).vtable.0[slot] }
        };
        assert_eq!(methods(7), create_mastering_voice as *const ());
        let mut master = 0;
        assert_eq!(
            create_mastering_voice(
                engine,
                &mut master,
                0,
                0,
                0,
                std::ptr::null(),
                std::ptr::null(),
                0
            ),
            S_OK
        );
        // WAVEFORMATEX: PCM, 2 channels, 48 kHz, 192000 bytes/s, align 4, 16 bits.
        let mut wfx = [0u8; 18];
        wfx[..2].copy_from_slice(&1u16.to_le_bytes());
        wfx[2..4].copy_from_slice(&2u16.to_le_bytes());
        wfx[4..8].copy_from_slice(&48_000u32.to_le_bytes());
        wfx[12..14].copy_from_slice(&4u16.to_le_bytes());
        wfx[14..16].copy_from_slice(&16u16.to_le_bytes());
        let callback = &raw const CALLBACK as usize;
        let mut voice = 0;
        let made = create_source_voice(
            engine,
            &mut voice,
            wfx.as_ptr(),
            0,
            2.0,
            callback,
            std::ptr::null(),
            std::ptr::null(),
        );
        assert_eq!(made, S_OK);
        let voice = voice as *mut Voice;
        let mut buffer = [0u8; 48];
        buffer[4..8].copy_from_slice(&(480u32 * 4).to_le_bytes());
        assert_eq!(
            submit_source_buffer(voice, buffer.as_ptr(), std::ptr::null()),
            S_OK
        );
        buffer[..4].copy_from_slice(&END_OF_STREAM.to_le_bytes());
        assert_eq!(
            submit_source_buffer(voice, buffer.as_ptr(), std::ptr::null()),
            S_OK
        );
        assert_eq!(start(voice, 0, 0), S_OK);

        ENGINE.pass();
        assert_eq!(REQUIRED.load(Relaxed), 0, "enough queued for this pass");
        assert_eq!((STARTS.load(Relaxed), ENDS.load(Relaxed)), (1, 1));
        let mut state = [0u8; 24];
        get_state(voice, state.as_mut_ptr(), 0);
        assert_eq!(u32::from_le_bytes(state[8..12].try_into().unwrap()), 1);
        assert_eq!(u64::from_le_bytes(state[16..].try_into().unwrap()), 480);

        ENGINE.pass();
        assert_eq!((ENDS.load(Relaxed), STREAM_ENDS.load(Relaxed)), (2, 1));
        ENGINE.pass();
        assert_eq!(
            REQUIRED.load(Relaxed),
            480 * 4,
            "an empty queue asks for a pass"
        );
        destroy_voice(voice);
        destroy_voice(master as *mut Voice);
        assert!(lock(&ENGINE.sources).is_empty());
    }
}
