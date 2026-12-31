//! The few things that differ between Windows and Linux: clock, short sleeps, thread priority,
//! Ctrl+C / window close, and the environment the driver library reads.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Set by Ctrl+C, a closing console window, SIGTERM or POST /quit. Everything winds down from it.
pub static SHUTDOWN: AtomicBool = AtomicBool::new(false);
/// Set once the stick is closed; the Windows close handler waits for it.
pub static CLOSED: AtomicBool = AtomicBool::new(false);

pub fn stopping() -> bool {
    SHUTDOWN.load(Ordering::Relaxed)
}

/// Monotonic nanoseconds since the first call.
pub fn now_ns() -> i64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as i64
}

/// Sleep until `deadline`, accurate to a few microseconds: the OS timer covers the coarse part and
/// the rest is spun, because a late wake-up here is dead time in every sweep step.
pub fn sleep_until(deadline: i64) {
    const SPIN_NS: i64 = if cfg!(windows) { 1_000_000 } else { 120_000 };
    loop {
        let left = deadline - now_ns();
        if left <= 0 {
            return;
        }
        if left > SPIN_NS {
            std::thread::sleep(Duration::from_nanos((left - SPIN_NS) as u64));
        } else {
            std::hint::spin_loop();
        }
    }
}

#[cfg(windows)]
mod os {
    use super::*;
    use std::ffi::{c_char, c_void, CString};

    extern "system" {
        fn GetCurrentThread() -> *mut c_void;
        fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32;
        fn GetCurrentProcess() -> *mut c_void;
        fn SetPriorityClass(process: *mut c_void, class: u32) -> i32;
        fn SetProcessInformation(process: *mut c_void, class: i32, information: *const c_void, size: u32) -> i32;
        fn SetConsoleCtrlHandler(handler: extern "system" fn(u32) -> i32, add: i32) -> i32;
        fn GetModuleHandleA(name: *const c_char) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    }

    pub fn raise_priority(level: i32) {
        // SAFETY: the pseudo handle of the calling thread is always valid.
        unsafe { SetThreadPriority(GetCurrentThread(), level) };
    }

    /// Programs that start must not hold up the USB threads, the driver's own included: the stick
    /// overruns when no request waits for its samples. Also ask Windows not to slow this program
    /// down to save power, as it does with programs whose windows are hidden.
    pub fn prefer_this_process() {
        const ABOVE_NORMAL_PRIORITY_CLASS: u32 = 0x8000;
        const PROCESS_POWER_THROTTLING: i32 = 4;
        const EXECUTION_SPEED: u32 = 1;
        const IGNORE_TIMER_RESOLUTION: u32 = 4; // newer; refused by older Windows, hence two calls
        // SAFETY: the pseudo handle is always valid and the structure (version, control mask, state
        // mask) is only read. Failure leaves everything as it was.
        unsafe {
            SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS);
            for mask in [EXECUTION_SPEED, EXECUTION_SPEED | IGNORE_TIMER_RESOLUTION] {
                let state = [1u32, mask, 0];
                SetProcessInformation(GetCurrentProcess(), PROCESS_POWER_THROTTLING, state.as_ptr().cast(), 12);
            }
        }
    }

    extern "system" fn on_console_event(event: u32) -> i32 {
        SHUTDOWN.store(true, Ordering::SeqCst);
        // 0/1 are Ctrl+C and Ctrl+Break. For a closing window, logoff or shutdown Windows ends the
        // process as soon as this returns, which would wedge the stick, so wait for the close.
        if event >= 2 {
            for _ in 0..450 {
                if CLOSED.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        1
    }

    pub fn install_stop_handler() {
        // SAFETY: the handler is a plain function that lives as long as the process.
        unsafe { SetConsoleCtrlHandler(on_console_event, 1) };
    }

    /// The C runtime keeps its own copy of the environment, so a driver DLL that uses the shared
    /// runtime would not see std::env::set_var. Set it there as well.
    pub fn set_env(name: &str, value: &str) {
        std::env::set_var(name, value);
        let (Ok(name), Ok(value)) = (CString::new(name), CString::new(value)) else { return };
        for runtime in [c"ucrtbase.dll", c"msvcrt.dll"] {
            // SAFETY: _putenv_s has this signature in both runtimes and copies its arguments.
            unsafe {
                let module = GetModuleHandleA(runtime.as_ptr());
                if module.is_null() {
                    continue;
                }
                let f = GetProcAddress(module, c"_putenv_s".as_ptr());
                if !f.is_null() {
                    let f: extern "C" fn(*const c_char, *const c_char) -> i32 = std::mem::transmute(f);
                    f(name.as_ptr(), value.as_ptr());
                }
            }
        }
    }

    pub fn open_browser(url: &str) {
        let _ = std::process::Command::new("cmd").args(["/C", "start", "", url]).spawn();
    }
}

#[cfg(unix)]
mod os {
    use super::*;

    /// Real-time round-robin for the USB reader if the user may (root or an rtprio limit); the
    /// driver's own USB event thread inherits it. Without the right it silently stays normal.
    pub fn raise_priority(level: i32) {
        if level > 0 {
            // SAFETY: a zeroed sched_param is valid and only the calling thread is changed.
            unsafe {
                let mut p: libc::sched_param = std::mem::zeroed();
                p.sched_priority = 10;
                libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_RR, &p);
            }
        }
    }

    pub fn prefer_this_process() {}

    extern "C" fn on_signal(_: libc::c_int) {
        SHUTDOWN.store(true, Ordering::SeqCst);
    }

    pub fn install_stop_handler() {
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
            unsafe { libc::signal(signal, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t) };
        }
    }

    pub fn set_env(name: &str, value: &str) {
        std::env::set_var(name, value);
    }

    pub fn open_browser(url: &str) {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

pub use os::*;
