//! BirriaSDR's C library, loaded at run time, behind the small interface the bridge needs.

use crate::log::log;
use crate::ring::Ring;
use crate::sys;
use libloading::Library;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicPtr, Ordering};

pub type Gain = [u8; 3]; // LNA, filter stage, digital: the driver's struct birriasdr_gain

#[derive(Debug, Clone, PartialEq)]
pub struct Error {
    pub text: String,
    /// The request itself is impossible, such as a frequency out of range. Anything else may be a
    /// stream that is just dying, which is worth a restart.
    pub request: bool,
}

pub fn error(text: impl Into<String>) -> Error {
    Error { text: text.into(), request: false }
}

pub fn bad_request(text: impl Into<String>) -> Error {
    Error { text: text.into(), request: true }
}
pub type Result<T> = std::result::Result<T, Error>;

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// One receiver. `stream` blocks a thread of its own; everything else comes from control threads.
pub trait Driver: Send + Sync {
    fn open(&self, center: u64, gain: Gain) -> Result<()>;
    /// Only after `stream` has returned.
    fn close(&self) -> Result<()>;
    /// Runs until `cancel` or an error, writing every sample into the ring.
    fn stream(&self, ring: &'static Ring) -> Result<()>;
    fn cancel(&self);
    /// Returns when the new frequency is set.
    fn tune(&self, hz: u64) -> Result<()>;
    fn set_gain(&self, gain: Gain) -> Result<()>;
    /// Whether a stick is plugged in; None if the driver can't tell. Sends nothing to it.
    fn present(&self) -> Option<bool> {
        None
    }
    /// Whether the stick is connected at less than USB 3 speed, which the driver refuses with the
    /// same code as a wrong chip. False if that can't be told. Sends nothing to the stick.
    fn too_slow(&self) -> bool {
        false
    }
    /// Whether the stick can step through a frequency list by itself.
    fn can_sweep(&self) -> bool;
    fn sweep_start(&self, hz: &[u64], samples: u32, settle: u32, ring: &'static Ring) -> Result<()>;
    /// No step is delivered after this returns.
    fn sweep_stop(&self) -> Result<()>;
}

type Dev = *mut c_void;
type StreamCallback = extern "C" fn(*const i16, u32, u64, *mut c_void);
type SweepCallback = extern "C" fn(*const i16, u32, u32, u32, u32, *mut c_void);
type SweepStart = unsafe extern "C" fn(Dev, *const u64, u32, u32, u32, SweepCallback, *mut c_void) -> c_int;

#[repr(C)]
#[derive(Default)]
struct StreamStats {
    samples: u64,
    packets: u64,
    usb_bytes: u64,
    firmware_state: u32,
    dma_errors: u32,
    stage: c_int,
    reset_error: c_int,
}

/// What it takes to look up the speed of a USB device in libusb.
struct UsbList {
    init: unsafe extern "system" fn(*mut *mut c_void) -> c_int,
    exit: unsafe extern "system" fn(*mut c_void),
    get_list: unsafe extern "system" fn(*mut c_void, *mut *mut *mut c_void) -> isize,
    free_list: unsafe extern "system" fn(*mut *mut c_void, c_int),
    descriptor: unsafe extern "system" fn(*mut c_void, *mut [u16; 9]) -> c_int,
    speed: unsafe extern "system" fn(*mut c_void) -> c_int,
}

impl UsbList {
    unsafe fn load(lib: &Library) -> Option<Self> {
        Some(UsbList {
            init: *lib.get(b"libusb_init\0").ok()?,
            exit: *lib.get(b"libusb_exit\0").ok()?,
            get_list: *lib.get(b"libusb_get_device_list\0").ok()?,
            free_list: *lib.get(b"libusb_free_device_list\0").ok()?,
            descriptor: *lib.get(b"libusb_get_device_descriptor\0").ok()?,
            speed: *lib.get(b"libusb_get_device_speed\0").ok()?,
        })
    }

    /// libusb's speed code of the first MT7921AU: 3 is USB 2, 4 and more USB 3, 0 unknown.
    fn stick_speed(&self) -> Option<c_int> {
        const STICK: [u16; 2] = [0x0e8d, 0x7961];
        let (mut context, mut list, mut found) = (std::ptr::null_mut(), std::ptr::null_mut(), None);
        // SAFETY: the documented order of calls, in a context of its own; the list is only read
        // while it is held, and the descriptor is the 18 bytes of the USB standard.
        unsafe {
            if (self.init)(&mut context) != 0 {
                return None;
            }
            let count = (self.get_list)(context, &mut list);
            for i in 0..count.max(0) {
                let (device, mut descriptor) = (*list.offset(i), [0u16; 9]);
                if (self.descriptor)(device, &mut descriptor) == 0 && descriptor[4..6].iter().map(|v| u16::from_le(*v)).eq(STICK) {
                    found = Some((self.speed)(device));
                    break;
                }
            }
            if count >= 0 {
                (self.free_list)(list, 1);
            }
            (self.exit)(context);
        }
        found
    }
}

/// Function pointers from the library; `_library` keeps them valid.
struct Api {
    open_ex: unsafe extern "C" fn(*mut Dev, u32, u32) -> c_int,
    close: unsafe extern "C" fn(Dev) -> c_int,
    set_center_freq: unsafe extern "C" fn(Dev, u64) -> c_int,
    set_sample_rate: unsafe extern "C" fn(Dev, u32) -> c_int,
    set_tuner_bandwidth: unsafe extern "C" fn(Dev, u32) -> c_int,
    set_tuner_gain_mode: unsafe extern "C" fn(Dev, c_int) -> c_int,
    set_gain_codes: unsafe extern "C" fn(Dev, *const Gain) -> c_int,
    read_async: unsafe extern "C" fn(Dev, StreamCallback, *mut c_void, u32, u32) -> c_int,
    cancel_async: unsafe extern "C" fn(Dev) -> c_int,
    get_stream_stats: unsafe extern "C" fn(Dev, *mut StreamStats) -> c_int,
    get_device_count: Option<unsafe extern "C" fn() -> c_int>,
    strerror: unsafe extern "C" fn(c_int) -> *const c_char,
    sweep: Option<(SweepStart, unsafe extern "C" fn(Dev) -> c_int)>,
    usb: Option<UsbList>,
    _library: Library,
    _libusb: Option<Library>,
}

/// Fast-retune options of the patched driver (driver/README.md). A value already in the
/// environment wins, and an empty value switches the option off.
const OPTIONS: [&str; 5] =
    ["BIRRIASDR_RF_SHADOW", "BIRRIASDR_RF_BURST", "BIRRIASDR_RF_NOPOLL", "BIRRIASDR_FAST_TUNE", "BIRRIASDR_FW_TUNE"];

const LIBRARY: &str = if cfg!(windows) { "birriasdr.dll" } else { "libbirriasdr.so" };

pub struct Native {
    api: Api,
    dev: AtomicPtr<c_void>,
    pub rate: u32,
    pub batch: u32,
    pub queue: u32,
    pub priority: i32,
}

impl Native {
    pub fn load(directory: &Path, rate: u32, batch: u32, queue: u32, priority: i32) -> Result<Self> {
        for name in OPTIONS {
            match std::env::var_os(name) {
                None => sys::set_env(name, "1"),
                Some(v) if v.is_empty() => std::env::remove_var(name),
                Some(v) if name == "BIRRIASDR_FAST_TUNE" && v == "2" => {
                    return Err(error("BIRRIASDR_FAST_TUNE=2 skips the PLL calibration and kills reception; use 1"))
                }
                Some(_) => {}
            }
        }
        let directory = directory.canonicalize().map_err(|e| error(format!("{}: {e}", directory.display())))?;
        // SAFETY: loading runs the libraries' initialisers; these are the user's own driver files.
        // The signatures match include/birriasdr.h.
        unsafe {
            let libusb = if cfg!(windows) { Some(load(&directory.join("libusb-1.0.dll"))?) } else { None };
            let lib = load(&directory.join(LIBRARY))?;
            macro_rules! symbol {
                ($name:literal) => {
                    *lib.get(concat!("birriasdr_", $name, "\0").as_bytes())
                        .map_err(|e| error(format!("{LIBRARY} has no birriasdr_{}: {e}", $name)))?
                };
            }
            let sweep = match (lib.get(b"birriasdr_sweep_start\0"), lib.get(b"birriasdr_sweep_stop\0")) {
                (Ok(start), Ok(stop)) => Some((*start, *stop)),
                _ => None,
            };
            // Elsewhere libusb is found through the driver library, which depends on it.
            let usb = UsbList::load(libusb.as_ref().unwrap_or(&lib));
            let api = Api {
                usb,
                open_ex: symbol!("open_ex"),
                close: symbol!("close"),
                set_center_freq: symbol!("set_center_freq"),
                set_sample_rate: symbol!("set_sample_rate"),
                set_tuner_bandwidth: symbol!("set_tuner_bandwidth"),
                set_tuner_gain_mode: symbol!("set_tuner_gain_mode"),
                set_gain_codes: symbol!("set_gain_codes"),
                read_async: symbol!("read_async"),
                cancel_async: symbol!("cancel_async"),
                get_stream_stats: symbol!("get_stream_stats"),
                get_device_count: lib.get(b"birriasdr_get_device_count\0").ok().map(|f| *f),
                strerror: symbol!("strerror"),
                sweep,
                _library: lib,
                _libusb: libusb,
            };
            Ok(Native { api, dev: AtomicPtr::new(std::ptr::null_mut()), rate, batch, queue, priority })
        }
    }

    fn dev(&self) -> Result<Dev> {
        let dev = self.dev.load(Ordering::Acquire);
        if dev.is_null() { Err(error("the stick is closed")) } else { Ok(dev) }
    }

    fn check(&self, code: c_int) -> Result<()> {
        if code >= 0 {
            return Ok(());
        }
        // SAFETY: strerror returns a static string for every code.
        let text = unsafe { CStr::from_ptr((self.api.strerror)(code)) };
        const INVALID: c_int = -1;
        const UNSUPPORTED: c_int = -8;
        Err(Error { text: format!("BirriaSDR: {}", text.to_string_lossy()), request: [INVALID, UNSUPPORTED].contains(&code) })
    }
}

unsafe fn load(path: &Path) -> Result<Library> {
    #[cfg(windows)]
    let library = {
        use libloading::os::windows::{Library, LOAD_WITH_ALTERED_SEARCH_PATH};
        // Resolves birriasdr.dll's own imports from its folder. Without the \\?\ prefix that
        // canonicalize adds, which the loader's search doesn't accept.
        let plain = path.to_string_lossy().trim_start_matches(r"\\?\").to_owned();
        Library::load_with_flags(plain, LOAD_WITH_ALTERED_SEARCH_PATH).map(Into::into)
    };
    #[cfg(unix)]
    let library = Library::new(path);
    library.map_err(|e: libloading::Error| error(format!("{}: {e}", path.display())))
}

// The callbacks run on the driver's stream thread and must not panic across the C boundary: they
// only do arithmetic, memcpy and atomics. The context is the ring, which lives for the process.
extern "C" fn on_stream(iq: *const i16, count: u32, first: u64, ring: *mut c_void) {
    // SAFETY: the driver passes `count` valid pairs and is the ring's only writer.
    unsafe { (*(ring as *const Ring)).stream(iq, count as usize, first) }
}

extern "C" fn on_step(iq: *const i16, samples: u32, step: u32, status: u32, retune_us: u32, ring: *mut c_void) {
    if status == 0 && !iq.is_null() {
        // SAFETY: as above.
        unsafe { (*(ring as *const Ring)).step(iq, samples as usize, step, retune_us) }
    }
}

impl Driver for Native {
    fn open(&self, center: u64, gain: Gain) -> Result<()> {
        const MT7961: u32 = 1;
        const TUNING: u32 = 2;
        const RATE_80: u32 = 4;
        let wide = self.rate == 80_000_000;
        let mut dev = std::ptr::null_mut();
        // SAFETY: plain calls with valid arguments; no stream is running on this handle yet.
        unsafe {
            self.check((self.api.open_ex)(&mut dev, 0, MT7961 | TUNING | if wide { RATE_80 } else { 0 }))?;
            self.dev.store(dev, Ordering::Release);
            let setup = || {
                self.check((self.api.set_sample_rate)(dev, self.rate))?;
                if wide {
                    // 60 MHz keeps strong signals outside a 45 MHz step from folding back into it as
                    // ghosts (about 26 dB down instead of 12). Older drivers only know 80 MHz.
                    if (self.api.set_tuner_bandwidth)(dev, 60_000_000) != 0 {
                        log!("this driver has no 60 MHz filter: strong signals can show a ghost 80 MHz away");
                        self.check((self.api.set_tuner_bandwidth)(dev, self.rate))?;
                    }
                }
                self.check((self.api.set_tuner_gain_mode)(dev, 1))?;
                self.check((self.api.set_gain_codes)(dev, &gain))?;
                self.check((self.api.set_center_freq)(dev, center))
            };
            setup().inspect_err(|_| {
                let _ = self.close();
            })
        }
    }

    fn close(&self) -> Result<()> {
        let dev = self.dev()?;
        // SAFETY: the caller has joined the stream thread and holds the control lock.
        let code = unsafe { (self.api.close)(dev) };
        // The library frees the handle whatever went wrong, unless a read is still running.
        const BUSY: c_int = -4;
        if code != BUSY {
            self.dev.store(std::ptr::null_mut(), Ordering::Release);
        }
        self.check(code)
    }

    fn stream(&self, ring: &'static Ring) -> Result<()> {
        let dev = self.dev()?;
        sys::raise_priority(self.priority);
        let context = ring as *const Ring as *mut c_void;
        // SAFETY: the callback and context stay valid for the life of the process.
        let code = unsafe { (self.api.read_async)(dev, on_stream, context, self.queue, self.batch) };
        self.check(code).map_err(|e| {
            let mut s = StreamStats::default();
            // SAFETY: the read has returned, so the statistics are stable.
            if unsafe { (self.api.get_stream_stats)(dev, &mut s) } != 0 {
                return e;
            }
            error(format!(
                "{e} (samples {}, packets {}, usb bytes {}, firmware state {}, dma errors {}, stage {}, reset {})",
                s.samples, s.packets, s.usb_bytes, s.firmware_state, s.dma_errors, s.stage, s.reset_error
            ))
        })
    }

    fn cancel(&self) {
        if let Ok(dev) = self.dev() {
            // SAFETY: allowed at any time on an open handle.
            unsafe { (self.api.cancel_async)(dev) };
        }
    }

    fn tune(&self, hz: u64) -> Result<()> {
        // SAFETY: allowed during a stream.
        self.check(unsafe { (self.api.set_center_freq)(self.dev()?, hz) })
    }

    fn set_gain(&self, gain: Gain) -> Result<()> {
        // SAFETY: allowed during a stream; Gain has the layout of struct birriasdr_gain.
        self.check(unsafe { (self.api.set_gain_codes)(self.dev()?, &gain) })
    }

    fn present(&self) -> Option<bool> {
        // SAFETY: only lists the USB devices, without talking to them.
        self.api.get_device_count.map(|count| unsafe { count() } != 0)
    }

    fn too_slow(&self) -> bool {
        self.api.usb.as_ref().and_then(UsbList::stick_speed).is_some_and(|speed| (1..4).contains(&speed))
    }

    fn can_sweep(&self) -> bool {
        self.api.sweep.is_some()
    }

    fn sweep_start(&self, hz: &[u64], samples: u32, settle: u32, ring: &'static Ring) -> Result<()> {
        let (start, _) = self.api.sweep.ok_or(error("this driver has no stick-timed sweep"))?;
        let context = ring as *const Ring as *mut c_void;
        // SAFETY: the callback and context outlive the sweep; the driver copies the list.
        self.check(unsafe { start(self.dev()?, hz.as_ptr(), hz.len() as u32, samples, settle, on_step, context) })
    }

    fn sweep_stop(&self) -> Result<()> {
        let (_, stop) = self.api.sweep.ok_or(error("this driver has no stick-timed sweep"))?;
        // SAFETY: allowed during a stream.
        self.check(unsafe { stop(self.dev()?) })
    }
}

/// The folder holding the BirriaSDR library, searched below `start` and its parent.
pub fn find_library(start: &Path) -> Option<PathBuf> {
    fn search(dir: &Path, depth: u32) -> Option<PathBuf> {
        if dir.join(LIBRARY).is_file() {
            return Some(dir.to_owned());
        }
        if depth == 0 {
            return None;
        }
        let mut dirs: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().collect();
        dirs.sort_by_key(|d| d.file_name());
        dirs.iter()
            .filter(|d| d.file_type().is_ok_and(|t| t.is_dir()))
            .filter(|d| !d.file_name().to_string_lossy().starts_with('.') && d.file_name() != "node_modules")
            .find_map(|d| search(&d.path(), depth - 1))
    }
    search(start, 4).or_else(|| search(start.parent()?, 4))
}
