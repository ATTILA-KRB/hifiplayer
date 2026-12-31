//! CoreAudio exclusive output for macOS: takes the device in hog mode (no
//! other app can play on it), switches the DAC to the track's own sample rate
//! and bit depth, and feeds it from a HAL IOProc, so the system mixer and its
//! resampler are never involved.
//!
//! CoreAudio hands samples to the driver as 32-bit float, which carries 24-bit
//! audio (and so DoP) without changing a bit. For 32-bit sources an integer
//! stream is used when the device offers one; otherwise 24 valid bits are
//! reported, so the signal path doesn't claim to be bit-perfect.

use std::ffi::{CStr, c_char, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rtrb::Consumer;

use super::{Backend, BufferSize, Control, DeviceInfo, OpenInfo, StreamFormat, wait_for_prefill};
use crate::source::khz;

// ---- CoreAudio HAL bindings --------------------------------------------------

const fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

const SYSTEM: u32 = 1;
const SCOPE_GLOBAL: u32 = fourcc(b"glob");
const SCOPE_OUTPUT: u32 = fourcc(b"outp");

const DEVICES: u32 = fourcc(b"dev#");
const DEFAULT_OUTPUT: u32 = fourcc(b"dOut");
const NAME: u32 = fourcc(b"lnam");
const STREAMS: u32 = fourcc(b"stm#");
const HOG_MODE: u32 = fourcc(b"oink");
const IS_ALIVE: u32 = fourcc(b"livn");
const NOMINAL_RATE: u32 = fourcc(b"nsrt");
const BUFFER_FRAMES: u32 = fourcc(b"fsiz");
const BUFFER_FRAMES_RANGE: u32 = fourcc(b"fsz#");
const LATENCY: u32 = fourcc(b"ltnc");
const SAFETY_OFFSET: u32 = fourcc(b"saft");
const VOLUME_DB: u32 = fourcc(b"vold");
const TRANSPORT: u32 = fourcc(b"tran");
const DATA_SOURCE: u32 = fourcc(b"ssrc");
const PHYSICAL_FORMAT: u32 = fourcc(b"pft ");
const PHYSICAL_FORMATS: u32 = fourcc(b"pfta");
const VIRTUAL_FORMAT: u32 = fourcc(b"sfmt");
const VIRTUAL_FORMATS: u32 = fourcc(b"sfma");

const LPCM: u32 = fourcc(b"lpcm");
const FLAG_FLOAT: u32 = 1;
const FLAG_BIG_ENDIAN: u32 = 1 << 1;
const FLAG_ALIGNED_HIGH: u32 = 1 << 4;
const FLAG_NON_INTERLEAVED: u32 = 1 << 5;
const FLAG_NON_MIXABLE: u32 = 1 << 6;

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

/// AudioStreamBasicDescription
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Format {
    rate: f64,
    id: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}

/// AudioStreamRangedDescription
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct RangedFormat {
    format: Format,
    min_rate: f64,
    max_rate: f64,
}

#[repr(C)]
struct AudioBuffer {
    channels: u32,
    bytes: u32,
    data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList {
    count: u32,
    buffers: [AudioBuffer; 1],
}

type IoProc = extern "C" fn(
    device: u32,
    now: *const c_void,
    input: *const AudioBufferList,
    input_time: *const c_void,
    output: *mut AudioBufferList,
    output_time: *const c_void,
    client: *mut c_void,
) -> i32;

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyDataSize(obj: u32, addr: *const Address, qsize: u32, q: *const c_void, size: *mut u32) -> i32;
    fn AudioObjectGetPropertyData(obj: u32, addr: *const Address, qsize: u32, q: *const c_void, size: *mut u32, data: *mut c_void) -> i32;
    fn AudioObjectSetPropertyData(obj: u32, addr: *const Address, qsize: u32, q: *const c_void, size: u32, data: *const c_void) -> i32;
    fn AudioDeviceCreateIOProcID(device: u32, proc_: IoProc, client: *mut c_void, id: *mut *mut c_void) -> i32;
    fn AudioDeviceDestroyIOProcID(device: u32, id: *mut c_void) -> i32;
    fn AudioDeviceStart(device: u32, id: *mut c_void) -> i32;
    fn AudioDeviceStop(device: u32, id: *mut c_void) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringGetCString(s: *const c_void, buf: *mut c_char, size: isize, encoding: u32) -> u8;
    fn CFRelease(obj: *const c_void);
}

const UTF8: u32 = 0x0800_0100;

/// Types that may be filled with raw bytes from a CoreAudio property.
trait Plain: Copy + Default {}
impl Plain for u32 {}
impl Plain for i32 {}
impl Plain for f32 {}
impl Plain for f64 {}
impl Plain for usize {}
impl Plain for [f64; 2] {}
impl Plain for Format {}
impl Plain for RangedFormat {}

/// Readable form of an OSStatus: usually a four-character code.
fn status_text(status: i32) -> String {
    let b = status.to_be_bytes();
    if b.iter().all(|c| c.is_ascii_graphic() || *c == b' ') {
        format!("'{}'", String::from_utf8_lossy(&b))
    } else {
        status.to_string()
    }
}

fn read_all<T: Plain>(obj: u32, selector: u32, scope: u32, element: u32) -> Vec<T> {
    let addr = Address { selector, scope, element };
    let mut size = 0u32;
    unsafe {
        if AudioObjectGetPropertyDataSize(obj, &addr, 0, ptr::null(), &mut size) != 0 {
            return Vec::new();
        }
        let mut v = vec![T::default(); size as usize / size_of::<T>()];
        size = (v.len() * size_of::<T>()) as u32;
        if v.is_empty() || AudioObjectGetPropertyData(obj, &addr, 0, ptr::null(), &mut size, v.as_mut_ptr().cast()) != 0 {
            return Vec::new();
        }
        v.truncate(size as usize / size_of::<T>());
        v
    }
}

fn read<T: Plain>(obj: u32, selector: u32, scope: u32) -> Option<T> {
    read_all(obj, selector, scope, 0).into_iter().next()
}

fn write<T: Plain>(obj: u32, selector: u32, scope: u32, value: T) -> Result<()> {
    let addr = Address { selector, scope, element: 0 };
    let status =
        unsafe { AudioObjectSetPropertyData(obj, &addr, 0, ptr::null(), size_of::<T>() as u32, (&raw const value).cast()) };
    if status != 0 {
        bail!("CoreAudio refused {} ({})", status_text(selector as i32), status_text(status));
    }
    Ok(())
}

// ---- Devices -------------------------------------------------------------------

fn device_name(device: u32) -> String {
    let s = read::<usize>(device, NAME, SCOPE_GLOBAL).unwrap_or(0) as *const c_void;
    if s.is_null() {
        return "Unknown device".into();
    }
    let mut buf = [0 as c_char; 512];
    unsafe {
        let ok = CFStringGetCString(s, buf.as_mut_ptr(), buf.len() as isize, UTF8) != 0;
        CFRelease(s);
        if ok { CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned() } else { "Unknown device".into() }
    }
}

fn default_device() -> Option<u32> {
    read::<u32>(SYSTEM, DEFAULT_OUTPUT, SCOPE_GLOBAL).filter(|d| *d != 0)
}

fn streams(device: u32) -> Vec<u32> {
    read_all(device, STREAMS, SCOPE_OUTPUT, 0)
}

/// Devices with at least one output stream.
fn output_devices() -> Vec<u32> {
    read_all::<u32>(SYSTEM, DEVICES, SCOPE_GLOBAL, 0).into_iter().filter(|d| !streams(*d).is_empty()).collect()
}

pub fn list() -> Result<Vec<DeviceInfo>> {
    let default = default_device();
    let mut out = Vec::new();
    for device in output_devices() {
        let formats: Vec<RangedFormat> =
            streams(device).into_iter().flat_map(|s| read_all::<RangedFormat>(s, PHYSICAL_FORMATS, SCOPE_GLOBAL, 0)).collect();
        let mut rates: Vec<u32> = formats.iter().filter(|f| f.format.id == LPCM).map(|f| f.max_rate.max(f.format.rate) as u32).collect();
        rates.sort_unstable();
        rates.dedup();
        let mut details = String::from("Exclusive mode");
        let bits = formats.iter().map(|f| valid_bits(&f.format)).max().unwrap_or(0);
        if !rates.is_empty() && bits > 0 {
            let list: Vec<String> = rates.iter().map(|r| khz(*r)).collect();
            details += &format!(", PCM up to {bits}-bit at {} kHz", list.join("/"));
        }
        if Some(device) == default {
            details += " (Mac default)";
        }
        out.push(DeviceInfo { backend: Backend::CoreAudio, name: device_name(device), details });
    }
    Ok(out)
}

fn find_device(name: Option<&str>) -> Result<u32> {
    let Some(want) = name else {
        return default_device().context("no default output device");
    };
    let all: Vec<(u32, String)> = output_devices().into_iter().map(|d| (d, device_name(d))).collect();
    // The app stores full names; part of a name is enough on the command line.
    let lower = want.to_lowercase();
    all.iter()
        .find(|(_, n)| n == want)
        .or_else(|| all.iter().find(|(_, n)| n.to_lowercase().contains(&lower)))
        .map(|(d, _)| *d)
        .with_context(|| {
            let names: Vec<&str> = all.iter().map(|(_, n)| n.as_str()).collect();
            format!("no output device matching \"{want}\". Available: {}", names.join(", "))
        })
}

// ---- Choosing a format -----------------------------------------------------------

/// Bits per sample that survive in this format (float32 holds 24).
fn valid_bits(f: &Format) -> u32 {
    if f.flags & FLAG_FLOAT != 0 { f.bits.min(24) } else { f.bits }
}

/// Best physical format for the stream: the exact rate, enough channels, and
/// the smallest sample size that holds every source bit. A 32-bit source
/// settles for 24 bits if the device has nothing better (reported as such).
fn choose_physical(formats: &[RangedFormat], rate: u32, channels: usize, min_valid_bits: u32) -> Option<Format> {
    let rate = rate as f64;
    let need = min_valid_bits.min(24);
    formats
        .iter()
        .filter(|f| f.format.id == LPCM && f.format.channels as usize >= channels && valid_bits(&f.format) >= need)
        .filter(|f| f.format.rate == rate || (f.min_rate <= rate && rate <= f.max_rate))
        .map(|f| Format { rate, ..f.format })
        .min_by_key(|f| {
            let bits = valid_bits(f);
            let missing = min_valid_bits.saturating_sub(bits);
            // Integer streams (non-mixable) are only worth it for 32-bit audio.
            let integer_stream = f.flags & FLAG_NON_MIXABLE != 0;
            (f.channels as usize - channels, missing, integer_stream != (min_valid_bits > 24), bits)
        })
}

/// How samples are written into the buffers CoreAudio hands us.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Layout {
    Float32,
    /// Little-endian integers of `bytes` bytes, after shifting the 32-bit
    /// left-justified sample right by `shift`.
    Int { bytes: usize, shift: u32 },
}

fn layout(f: &Format) -> Option<Layout> {
    if f.id != LPCM || f.channels == 0 || f.flags & (FLAG_BIG_ENDIAN | FLAG_NON_INTERLEAVED) != 0 {
        return None;
    }
    let bytes = (f.bytes_per_frame / f.channels) as usize;
    if f.flags & FLAG_FLOAT != 0 {
        return (f.bits == 32 && bytes == 4).then_some(Layout::Float32);
    }
    let container = bytes as u32 * 8;
    if !(2..=4).contains(&bytes) || f.bits > container || f.bits < 16 {
        return None;
    }
    let shift = if f.flags & FLAG_ALIGNED_HIGH != 0 { 32 - container } else { 32 - f.bits };
    Some(Layout::Int { bytes, shift })
}

/// Write one left-justified 32-bit sample.
#[inline]
fn put(layout: Layout, out: &mut [u8], s: i32) {
    match layout {
        // Exact for up to 24 significant bits, which is all that is claimed.
        Layout::Float32 => out.copy_from_slice(&(s as f32 / 2_147_483_648.0).to_ne_bytes()),
        Layout::Int { bytes, shift } => out.copy_from_slice(&(s >> shift).to_le_bytes()[..bytes]),
    }
}

impl Layout {
    fn bytes(self) -> usize {
        match self {
            Layout::Float32 => 4,
            Layout::Int { bytes, .. } => bytes,
        }
    }

    fn valid_bits(self, physical: &Format) -> u32 {
        match self {
            Layout::Float32 => valid_bits(physical).min(24),
            Layout::Int { .. } => valid_bits(physical),
        }
    }
}

// ---- Taking the device ------------------------------------------------------------

/// Only one output at a time per process: hog mode belongs to the process, so
/// a second stream would silently share (or release) the first one's device.
static ACTIVE: Mutex<()> = Mutex::new(());

fn claim() -> Result<MutexGuard<'static, ()>> {
    let start = Instant::now();
    loop {
        match ACTIVE.try_lock() {
            Ok(g) => return Ok(g),
            Err(TryLockError::Poisoned(p)) => return Ok(p.into_inner()),
            Err(TryLockError::WouldBlock) if start.elapsed() > Duration::from_secs(3) => {
                bail!("the previous stream has not released the device yet")
            }
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(5)),
        }
    }
}

fn wait_until(timeout: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while !ready() {
        if start.elapsed() > timeout {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
    true
}

/// The device while we own it. Dropping it puts back the format, gives up
/// exclusive access, and makes it the Mac's default output again if it was.
struct Exclusive {
    device: u32,
    stream: u32,
    original: Option<Format>,
    was_default: bool,
    /// What macOS switched the default output to when we took the device.
    moved_default: Option<u32>,
}

impl Exclusive {
    fn take(device: u32, stream: u32) -> Result<Self> {
        let me = std::process::id() as i32;
        let owner = read::<i32>(device, HOG_MODE, SCOPE_GLOBAL).context("the device has no exclusive mode")?;
        if owner != -1 && owner != me {
            bail!("the device is in use by another application in exclusive mode");
        }
        let was_default = default_device() == Some(device);
        let original = read::<Format>(stream, PHYSICAL_FORMAT, SCOPE_GLOBAL);
        if owner != me {
            write(device, HOG_MODE, SCOPE_GLOBAL, me).context("the device does not allow exclusive access")?;
        }
        let this = Self { device, stream, original, was_default, moved_default: None };
        if read::<i32>(device, HOG_MODE, SCOPE_GLOBAL) != Some(me) {
            bail!("the device did not grant exclusive access");
        }
        Ok(this)
    }

    /// Switch the DAC and wait until it reports the new format and rate.
    fn set_physical(&self, want: Format) -> Result<()> {
        let locked = || {
            read::<Format>(self.stream, PHYSICAL_FORMAT, SCOPE_GLOBAL)
                .is_some_and(|f| f.rate == want.rate && f.bits == want.bits && f.channels == want.channels)
                && read::<f64>(self.device, NOMINAL_RATE, SCOPE_GLOBAL) == Some(want.rate)
        };
        if !locked() {
            write(self.stream, PHYSICAL_FORMAT, SCOPE_GLOBAL, want)?;
        }
        if !wait_until(Duration::from_secs(3), locked) {
            bail!("the device did not switch to {} kHz", khz(want.rate as u32));
        }
        Ok(())
    }

    fn note_moved_default(&mut self) {
        if self.was_default && self.moved_default.is_none() {
            self.moved_default = default_device().filter(|d| *d != self.device);
        }
    }
}

impl Drop for Exclusive {
    fn drop(&mut self) {
        let me = std::process::id() as i32;
        if let Some(f) = self.original
            && read::<Format>(self.stream, PHYSICAL_FORMAT, SCOPE_GLOBAL).is_some_and(|now| now != f)
        {
            let _ = write(self.stream, PHYSICAL_FORMAT, SCOPE_GLOBAL, f);
        }
        if read::<i32>(self.device, HOG_MODE, SCOPE_GLOBAL) == Some(me) {
            let _ = write(self.device, HOG_MODE, SCOPE_GLOBAL, -1i32);
        }
        // Leave the default alone if the user picked another device meanwhile.
        if let Some(moved) = self.moved_default
            && default_device() == Some(moved)
            && write(SYSTEM, DEFAULT_OUTPUT, SCOPE_GLOBAL, self.device).is_ok()
        {
            wait_until(Duration::from_millis(500), || default_device() == Some(self.device));
        }
    }
}

/// The Mac's volume for this device in dB, when it has one and it is not at
/// full level: the samples are then scaled before (or inside) the DAC.
fn attenuation(device: u32) -> Option<f32> {
    // Element 0 is the main control; some devices only have one per channel.
    (0..=2)
        .flat_map(|e| read_all::<f32>(device, VOLUME_DB, SCOPE_OUTPUT, e))
        .filter(|db| *db < -0.01)
        .min_by(f32::total_cmp)
}

/// What this kind of output does to the samples, if it is known to change them.
/// A USB Bluetooth transmitter looks like any USB DAC, so it can't be told apart.
fn alteration(transport: u32, source: Option<u32>) -> Option<&'static str> {
    match &transport.to_be_bytes() {
        // macOS tunes the built-in speakers; the headphone jack is left alone.
        b"bltn" if source == Some(fourcc(b"ispk")) => Some("speaker processing"),
        b"blue" | b"blea" => Some("Bluetooth compression"),
        b"airp" => Some("AirPlay"),
        _ => None,
    }
}

fn set_buffer_frames(device: u32, rate: u32, buffer: BufferSize) -> u32 {
    let ms = match buffer {
        BufferSize::Small => 10,
        BufferSize::Normal => 40,
        BufferSize::Large => 120,
    };
    let mut want = rate * ms / 1000;
    if let Some([min, max]) = read::<[f64; 2]>(device, BUFFER_FRAMES_RANGE, SCOPE_GLOBAL)
        && min <= max
    {
        want = want.clamp(min as u32, max as u32);
    }
    // Only a preference: the device keeps its own size if it refuses.
    let _ = write(device, BUFFER_FRAMES, SCOPE_GLOBAL, want);
    read(device, BUFFER_FRAMES, SCOPE_GLOBAL).unwrap_or(want)
}

struct Opened {
    exclusive: Exclusive,
    stream_index: usize,
    physical: Format,
    device_channels: usize,
    layout: Layout,
    volume_db: Option<f32>,
}

fn open(device: u32, rate: u32, channels: usize, min_valid_bits: u32) -> Result<Opened> {
    let (stream_index, stream, physical) = streams(device)
        .into_iter()
        .enumerate()
        .find_map(|(i, s)| {
            let formats = read_all::<RangedFormat>(s, PHYSICAL_FORMATS, SCOPE_GLOBAL, 0);
            choose_physical(&formats, rate, channels, min_valid_bits).map(|f| (i, s, f))
        })
        .with_context(|| {
            format!("device does not accept {}-bit / {} kHz, {channels} ch in exclusive mode", min_valid_bits.max(16), khz(rate))
        })?;

    let exclusive = Exclusive::take(device, stream)?;
    exclusive.set_physical(physical)?;

    // 32-bit audio needs an integer stream; the default float one keeps 24 bits.
    if min_valid_bits > 24 && physical.flags & FLAG_NON_MIXABLE != 0 {
        let integer = read_all::<RangedFormat>(stream, VIRTUAL_FORMATS, SCOPE_GLOBAL, 0).into_iter().map(|f| f.format).find(|f| {
            f.flags & FLAG_FLOAT == 0 && f.rate == physical.rate && f.channels == physical.channels && f.bits >= 32 && layout(f).is_some()
        });
        if let Some(f) = integer {
            let _ = write(stream, VIRTUAL_FORMAT, SCOPE_GLOBAL, f);
        }
    }
    let virtual_format: Format = read(stream, VIRTUAL_FORMAT, SCOPE_GLOBAL).context("cannot read the stream format")?;
    let Some(layout) = layout(&virtual_format).filter(|_| virtual_format.channels as usize >= channels) else {
        bail!("the device uses an unsupported stream format");
    };
    Ok(Opened {
        exclusive,
        stream_index,
        physical,
        device_channels: virtual_format.channels as usize,
        layout,
        volume_db: attenuation(device),
    })
}

// ---- Playing -----------------------------------------------------------------------

/// Owned by the audio callback while the device runs.
struct Callback {
    consumer: Consumer<i32>,
    ctrl: Arc<Control>,
    stream_index: usize,
    channels: usize,
    device_channels: usize,
    layout: Layout,
    status: Arc<Status>,
}

#[derive(Default)]
struct Status {
    /// Everything was handed to the device.
    drained: AtomicBool,
    /// Callback count, to notice a device that stopped asking for audio.
    calls: AtomicU64,
}

extern "C" fn io_proc(
    _device: u32,
    _now: *const c_void,
    _input: *const AudioBufferList,
    _input_time: *const c_void,
    output: *mut AudioBufferList,
    _output_time: *const c_void,
    client: *mut c_void,
) -> i32 {
    // SAFETY: `client` is the boxed Callback, which outlives the IOProc and is
    // only touched here while it runs; CoreAudio owns the buffers.
    let (cb, buffers) = unsafe {
        let count = (*output).count as usize;
        let first = (&raw mut (*output).buffers).cast::<AudioBuffer>();
        (&mut *client.cast::<Callback>(), std::slice::from_raw_parts_mut(first, count))
    };
    for (i, b) in buffers.iter_mut().enumerate() {
        if b.data.is_null() {
            continue;
        }
        let out = unsafe { std::slice::from_raw_parts_mut(b.data.cast::<u8>(), b.bytes as usize) };
        out.fill(0);
        if i == cb.stream_index {
            cb.fill(out);
        }
    }
    cb.status.calls.fetch_add(1, Ordering::Relaxed);
    0
}

impl Callback {
    /// Fill `out` (already silent) from the ring. Real-time: no locks, no allocation.
    fn fill(&mut self, out: &mut [u8]) {
        if self.ctrl.is_paused() {
            return;
        }
        let bytes = self.layout.bytes();
        let frame_bytes = bytes * self.device_channels;
        let wanted = out.len() / frame_bytes;
        // Read "abandoned" first: samples pushed before it are then visible.
        let ended = self.consumer.is_abandoned();
        let frames = (self.consumer.slots() / self.channels).min(wanted);
        if let Ok(chunk) = self.consumer.read_chunk(frames * self.channels) {
            let mut samples = chunk.into_iter();
            for frame in out.chunks_exact_mut(frame_bytes).take(frames) {
                for slot in frame.chunks_exact_mut(bytes).take(self.channels) {
                    put(self.layout, slot, samples.next().unwrap_or(0));
                }
            }
        }
        self.ctrl.frames_played.fetch_add(frames as u64, Ordering::Relaxed);
        if frames < wanted {
            if ended {
                self.status.drained.store(true, Ordering::Relaxed);
            } else {
                self.ctrl.underruns.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// USB devices sometimes answer "try again" (EAGAIN) right after they were
/// taken over or switched to another rate, so one refusal is not final.
fn start_with_retry(timeout: Duration, stopped: impl Fn() -> bool, mut start: impl FnMut() -> i32) -> i32 {
    let mut status = start();
    wait_until(timeout, || {
        if status != 0 && !stopped() {
            status = start();
        }
        status == 0 || stopped()
    });
    status
}

/// A started IOProc; dropping it stops the device before the callback's data goes away.
struct Running {
    device: u32,
    id: *mut c_void,
    callback: *mut Callback,
}

impl Running {
    fn start(device: u32, callback: Callback) -> Result<Self> {
        let mut this = Self { device, id: ptr::null_mut(), callback: Box::into_raw(Box::new(callback)) };
        let status = unsafe { AudioDeviceCreateIOProcID(device, io_proc, this.callback.cast(), &mut this.id) };
        if status != 0 || this.id.is_null() {
            bail!("cannot open the audio stream ({})", status_text(status));
        }
        let stopped = || unsafe { (*this.callback).ctrl.stopped() };
        let status = start_with_retry(Duration::from_secs(2), stopped, || unsafe { AudioDeviceStart(device, this.id) });
        if status != 0 {
            bail!("cannot start the device ({})", status_text(status));
        }
        Ok(this)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        unsafe {
            if !self.id.is_null() {
                AudioDeviceStop(self.device, self.id);
                AudioDeviceDestroyIOProcID(self.device, self.id);
            }
            drop(Box::from_raw(self.callback));
        }
    }
}

pub fn run(
    device: Option<String>,
    format: StreamFormat,
    consumer: Consumer<i32>,
    ctrl: Arc<Control>,
    ready: Sender<Result<OpenInfo>>,
) -> Result<()> {
    let opened = (|| -> Result<_> {
        let StreamFormat::Pcm { rate, channels, min_valid_bits } = format else {
            bail!("CoreAudio cannot carry native DSD (use DoP)");
        };
        let claim = claim()?;
        let dev = find_device(device.as_deref())?;
        let opened = open(dev, rate, channels, min_valid_bits)?;
        Ok((opened, claim, device_name(dev), rate))
    })();
    // `_claim` is declared before `opened`, so the device is released first.
    let (_claim, mut opened, name, rate) = match opened {
        Ok((o, c, n, r)) => (c, o, n, r),
        Err(e) => {
            let _ = ready.send(Err(e));
            return Ok(());
        }
    };
    let dev = opened.exclusive.device;
    let buffer_frames = set_buffer_frames(dev, rate, ctrl.buffer);

    let mut description = format!(
        "CoreAudio Exclusive · {name} · {}-bit{} / {} kHz",
        opened.physical.bits,
        if opened.physical.flags & FLAG_FLOAT != 0 { " float" } else { "" },
        khz(rate)
    );
    if let Some(db) = opened.volume_db {
        description += &format!(" · Mac volume {db:.1} dB");
    }
    let altered_by = alteration(read(dev, TRANSPORT, SCOPE_GLOBAL).unwrap_or(0), read(dev, DATA_SOURCE, SCOPE_OUTPUT));
    if let Some(what) = altered_by {
        description += &format!(" · {what}");
    }
    let _ = ready.send(Ok(OpenInfo {
        description,
        valid_bits: opened.layout.valid_bits(&opened.physical),
        locked_rate: read::<f64>(dev, NOMINAL_RATE, SCOPE_GLOBAL).map(|r| r.round() as u32),
        altered: opened.volume_db.is_some() || altered_by.is_some(),
    }));

    wait_for_prefill(&consumer, consumer.buffer().capacity() / 2, &ctrl);
    if ctrl.stopped() {
        return Ok(());
    }

    let status = Arc::new(Status::default());
    let running = Running::start(
        dev,
        Callback {
            consumer,
            ctrl: ctrl.clone(),
            stream_index: opened.stream_index,
            channels: format.channels(),
            device_channels: opened.device_channels,
            layout: opened.layout,
            status: status.clone(),
        },
    )?;

    // A device that disappears just stops calling back, so watch it from here.
    // (Instant stands still while the Mac sleeps, so waking up is not a stall.)
    let mut last_calls = (0, Instant::now());
    let mut last_check = Instant::now();
    while !ctrl.stopped() && !status.drained.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(5));
        if last_check.elapsed() < Duration::from_millis(250) {
            continue;
        }
        last_check = Instant::now();
        opened.exclusive.note_moved_default();
        if read::<u32>(dev, IS_ALIVE, SCOPE_GLOBAL).unwrap_or(0) == 0 {
            bail!("{name} was disconnected");
        }
        if read::<f64>(dev, NOMINAL_RATE, SCOPE_GLOBAL).is_some_and(|r| r.round() as u32 != rate) {
            bail!("{name} was switched to another sample rate");
        }
        let calls = status.calls.load(Ordering::Relaxed);
        if calls != last_calls.0 {
            last_calls = (calls, Instant::now());
        } else if last_calls.1.elapsed() > Duration::from_secs(5) {
            bail!("{name} stopped responding");
        }
    }
    opened.exclusive.note_moved_default();
    if !ctrl.stopped() {
        // Let the device play out what it already has.
        let extra = read::<u32>(dev, LATENCY, SCOPE_OUTPUT).unwrap_or(0) + read::<u32>(dev, SAFETY_OFFSET, SCOPE_OUTPUT).unwrap_or(0);
        let frames = (buffer_frames * 2).saturating_add(extra).min(rate);
        thread::sleep(Duration::from_secs_f64(frames as f64 / rate as f64));
    }
    drop(running);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(rate: f64, channels: u32, bits: u32, bytes: u32, flags: u32) -> RangedFormat {
        let format = Format {
            rate,
            id: LPCM,
            flags: 4 | flags,
            bytes_per_packet: bytes * channels,
            frames_per_packet: 1,
            bytes_per_frame: bytes * channels,
            channels,
            bits,
            reserved: 0,
        };
        RangedFormat { format, min_rate: rate, max_rate: rate }
    }

    #[test]
    fn picks_the_smallest_lossless_format() {
        let f = [int(44100.0, 2, 24, 4, 0), int(44100.0, 2, 16, 2, 0), int(96000.0, 2, 24, 4, 0), int(44100.0, 8, 16, 2, 0)];
        let pick = |rate, ch, bits| choose_physical(&f, rate, ch, bits).map(|f| (f.rate as u32, f.channels, f.bits));
        assert_eq!(pick(44100, 2, 16), Some((44100, 2, 16)));
        assert_eq!(pick(44100, 2, 24), Some((44100, 2, 24)));
        assert_eq!(pick(96000, 2, 16), Some((96000, 2, 24)));
        assert_eq!(pick(44100, 6, 16), Some((44100, 8, 16)));
        // Never resample, never drop bits of a 24-bit source.
        assert_eq!(pick(48000, 2, 16), None);
        assert_eq!(pick(44100, 6, 24), None);
        // 32-bit sources settle for 24 bits; valid_bits then says so.
        assert_eq!(pick(44100, 2, 32), Some((44100, 2, 24)));
    }

    #[test]
    fn integer_streams_only_for_32_bit_audio() {
        let f = [int(44100.0, 2, 32, 4, 0), int(44100.0, 2, 32, 4, FLAG_NON_MIXABLE)];
        let non_mixable = |bits| choose_physical(&f, 44100, 2, bits).unwrap().flags & FLAG_NON_MIXABLE != 0;
        assert!(non_mixable(32));
        assert!(!non_mixable(24));
    }

    #[test]
    fn accepts_rate_ranges() {
        let any = RangedFormat { min_rate: 8000.0, max_rate: 192000.0, ..int(0.0, 2, 24, 4, 0) };
        assert_eq!(choose_physical(&[any], 88200, 2, 24).unwrap().rate, 88200.0);
        assert!(choose_physical(&[any], 352800, 2, 24).is_none());
    }

    #[test]
    fn float_keeps_every_24_bit_sample() {
        let mut b = [0u8; 4];
        for v in (-8_388_608i32..=8_388_607).step_by(7).chain([-8_388_608, -1, 0, 1, 8_388_607]) {
            put(Layout::Float32, &mut b, v << 8);
            // What the driver does to reach a 24-bit DAC.
            assert_eq!((f32::from_ne_bytes(b) * 8_388_608.0) as i32, v);
        }
        // Both DoP markers survive in the top byte.
        for marker in [0x05u32, 0xFA] {
            let v = ((marker << 24) | 0x0069_9600) as i32;
            put(Layout::Float32, &mut b, v);
            assert_eq!(((f32::from_ne_bytes(b) * 8_388_608.0) as i32) << 8, v);
        }
    }

    #[test]
    fn retries_a_device_that_is_not_ready() {
        let ms = Duration::from_millis;
        let mut calls = 0;
        let status = start_with_retry(ms(500), || false, || {
            calls += 1;
            if calls < 3 { 35 } else { 0 }
        });
        assert_eq!((status, calls), (0, 3));
        assert_eq!(start_with_retry(ms(20), || false, || 35), 35);
        // Stop pressed meanwhile: give up at once.
        let mut calls = 0;
        assert_eq!(start_with_retry(ms(500), || true, || { calls += 1; 35 }), 35);
        assert_eq!(calls, 1);
    }

    #[test]
    fn knows_outputs_that_change_the_samples() {
        let of = |t: &[u8; 4], s: Option<&[u8; 4]>| alteration(fourcc(t), s.map(fourcc)).is_some();
        assert!(of(b"bltn", Some(b"ispk")));
        assert!(of(b"blue", None));
        assert!(of(b"airp", None));
        assert!(!of(b"bltn", Some(b"hdpn")));
        assert!(!of(b"usb ", None));
        assert!(!of(b"dprt", None));
    }

    #[test]
    fn integer_layouts() {
        let l = |bits, bytes, flags| layout(&int(44100.0, 2, bits, bytes, flags).format);
        assert_eq!(l(16, 2, 0), Some(Layout::Int { bytes: 2, shift: 16 }));
        assert_eq!(l(24, 3, 0), Some(Layout::Int { bytes: 3, shift: 8 }));
        assert_eq!(l(24, 4, 0), Some(Layout::Int { bytes: 4, shift: 8 }));
        assert_eq!(l(24, 4, FLAG_ALIGNED_HIGH), Some(Layout::Int { bytes: 4, shift: 0 }));
        assert_eq!(l(32, 4, 0), Some(Layout::Int { bytes: 4, shift: 0 }));
        assert_eq!(l(24, 4, FLAG_BIG_ENDIAN), None);
        let mut b = [0u8; 3];
        put(Layout::Int { bytes: 3, shift: 8 }, &mut b, 0x1234_5600);
        assert_eq!(b, [0x56, 0x34, 0x12]);
    }

    fn callback(channels: usize, device_channels: usize) -> (rtrb::Producer<i32>, Callback) {
        let (p, consumer) = rtrb::RingBuffer::new(64);
        let cb = Callback {
            consumer,
            ctrl: Arc::default(),
            stream_index: 0,
            channels,
            device_channels,
            layout: Layout::Int { bytes: 4, shift: 0 },
            status: Arc::default(),
        };
        (p, cb)
    }

    fn filled(cb: &mut Callback, frames: usize) -> Vec<i32> {
        let mut out = vec![0u8; frames * cb.device_channels * 4];
        cb.fill(&mut out);
        out.chunks_exact(4).map(|b| i32::from_le_bytes(b.try_into().unwrap())).collect()
    }

    #[test]
    fn stereo_goes_to_the_first_pair_of_a_wider_device() {
        let (mut p, mut cb) = callback(2, 4);
        for v in 1..=4 {
            p.push(v).unwrap();
        }
        assert_eq!(filled(&mut cb, 2), [1, 2, 0, 0, 3, 4, 0, 0]);
    }

    #[test]
    fn counts_underruns_but_not_the_end_of_the_stream() {
        let (mut p, mut cb) = callback(2, 2);
        p.push(1).unwrap();
        p.push(2).unwrap();
        assert_eq!(filled(&mut cb, 2), [1, 2, 0, 0]);
        assert_eq!((cb.ctrl.underruns.load(Ordering::Relaxed), cb.ctrl.frames_played.load(Ordering::Relaxed)), (1, 1));
        cb.ctrl.paused.store(true, Ordering::Relaxed);
        p.push(3).unwrap();
        p.push(4).unwrap();
        assert_eq!(filled(&mut cb, 1), [0, 0]);
        cb.ctrl.paused.store(false, Ordering::Relaxed);
        drop(p);
        assert_eq!(filled(&mut cb, 2), [3, 4, 0, 0]);
        assert!(cb.status.drained.load(Ordering::Relaxed));
        assert_eq!(cb.ctrl.underruns.load(Ordering::Relaxed), 1);
    }
}
