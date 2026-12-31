//! The receiver as the rest of the bridge sees it: one continuous stream that is retuned while it
//! runs, restarted by itself after an overrun, and always closed cleanly.

use crate::driver::{error, Driver, Error, Gain, Result};
use crate::log::log;
use crate::ring::Ring;
use crate::sys::{now_ns, stopping};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

const RESTARTS_PER_MINUTE: usize = 3;
/// After that many the computer or the stick needs a break. It stays closed this many times
/// `rest_s` (20 s), then gets one new try, up to five times in a quarter of an hour.
const LONG_RESTS: [i64; 5] = [1, 1, 2, 3, 3];
const LONG_RESTS_WITHIN_NS: i64 = 900 * SECOND;
/// The library notices an overrun after 250 ms of silence and then resets the stick; with its
/// time-outs that can take a few seconds.
const DYING_NS: i64 = 6_000_000_000;
const SECOND: i64 = 1_000_000_000;
/// Every command to the stick is a series of USB control transfers that compete with the samples;
/// too many of them can hang it. Loading a sweep takes about 110 to 160, a gain change some dozens. The
/// driver limits the rate too, but by letting its caller wait.
const REST_AFTER_SWEEP_NS: i64 = SECOND / 4;
const REST_AFTER_GAIN_NS: i64 = SECOND / 10;

/// What a stick that is down needs.
#[derive(Clone, Copy, PartialEq)]
pub enum Trouble {
    /// It doesn't open or hangs: only plugging it in again helps.
    Replug,
    /// It is closed until this time and may then be opened again.
    Resting(i64),
    /// It opens every time but keeps stopping.
    KeepsStopping,
}

pub struct Stick {
    driver: Box<dyn Driver>,
    rest_s: i64,
    pub ring: &'static Ring,
    /// Serialises everything that controls the device.
    control: Mutex<Control>,
    /// Why the stream ended; set by the stream thread as its last act.
    ended: Mutex<Option<String>>,
    failed: AtomicBool,
    /// The bridge itself is ending the stream.
    closing: AtomicBool,
    /// Cleared when the driver's stick-timed sweep turned out not to work.
    pub use_sweep: AtomicBool,
    pub restarts: AtomicU64,
    /// Number of the running stick-timed sweep, 0 for none.
    sweep: AtomicU64,
    /// When the stick may get the next gain or sweep.
    rest_until: AtomicI64,
}

struct Control {
    reader: Option<JoinHandle<()>>,
    /// The stream runs but delivers nothing.
    silent: bool,
    center: u64,
    gain: Gain,
    /// Frequencies, samples per step and settling samples of the running stick-timed sweep.
    sweep: Option<(Vec<u64>, u32, u32)>,
    sweeps: u64,
    closed: bool,
    /// Times of the last restarts and of the last long rests.
    recent: Vec<i64>,
    rests: Vec<i64>,
    failed_starts: u32,
    trouble: Trouble,
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner()) // a panic elsewhere must not block the clean close
}

fn pause() {
    std::thread::sleep(Duration::from_millis(1));
}

impl Stick {
    /// Opens the device and starts the stream. Leaked on purpose: threads and C callbacks refer to
    /// it until the process ends.
    /// If that fails, the reason comes with it; the stick can still be plugged in later.
    pub fn open(driver: Box<dyn Driver>, rate: u32, rest_s: u32) -> (&'static Stick, Option<Error>) {
        let use_sweep = driver.can_sweep();
        let stick: &'static Stick = Box::leak(Box::new(Stick {
            driver,
            rest_s: rest_s as i64,
            ring: Box::leak(Box::new(Ring::new(rate))),
            control: Mutex::new(Control {
                reader: None,
                silent: false,
                center: 5_695_000_000,
                gain: [1, 4, 0],
                sweep: None,
                sweeps: 0,
                closed: false,
                recent: Vec::new(),
                rests: Vec::new(),
                failed_starts: 0,
                trouble: Trouble::Replug,
            }),
            ended: Mutex::new(None),
            failed: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            use_sweep: AtomicBool::new(use_sweep),
            restarts: AtomicU64::new(0),
            sweep: AtomicU64::new(0),
            rest_until: AtomicI64::new(0),
        }));
        let _ = std::thread::Builder::new().name("watch".into()).spawn(|| stick.ring.watch.check_punctuality());
        let mut control = lock(&stick.control);
        let mut result = stick.start(&mut control);
        if result.is_err() && control.reader.is_some() {
            result = stick.revive(&mut control); // it opened; overruns do happen in the first second
        }
        let problem = result.err();
        if let Some(e) = &problem {
            let _ = stick.stop(&mut control, 15 * SECOND);
            *lock(&stick.ended) = Some(e.text.clone());
        }
        (stick, problem)
    }

    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    fn why(&self) -> String {
        lock(&self.ended).clone().unwrap_or_else(|| "no samples".into())
    }

    /// Open the device and wait for its first samples. On an error the reader may be left for
    /// `stop` to end.
    fn start(&'static self, control: &mut Control) -> Result<()> {
        self.driver.open(control.center, control.gain)?;
        self.ring.restart();
        *lock(&self.ended) = None;
        self.failed.store(false, Ordering::Release);
        self.closing.store(false, Ordering::Release);
        control.silent = false;
        let reader = std::thread::Builder::new().name("usb-reader".into()).spawn(move || {
            let why = match self.driver.stream(self.ring) {
                Ok(()) => "stream ended".to_string(), // only after a cancel
                Err(e) => e.text,
            };
            if !self.closing.load(Ordering::Acquire) {
                log!("{why}; {}", self.ring.watch.report(now_ns()));
            }
            *lock(&self.ended) = Some(why);
            self.failed.store(true, Ordering::Release);
        });
        match reader {
            Ok(handle) => control.reader = Some(handle),
            Err(e) => {
                let _ = self.driver.close();
                return Err(error(format!("could not start the reader thread: {e}")));
            }
        }
        // Firmware boot takes a moment; a retune before samples flow would be refused.
        let (from, deadline) = (self.ring.position(), now_ns() + 5 * SECOND);
        while self.ring.position() == from {
            if self.failed() || stopping() || now_ns() > deadline {
                control.silent = true;
                return Err(error(self.why()));
            }
            pause();
        }
        Ok(())
    }

    /// End the stream and close the device. Never closes under a running read: that is what wedges
    /// the stick.
    fn stop(&self, control: &mut Control, patience_ns: i64) -> Result<()> {
        self.sweep.store(0, Ordering::Release);
        if control.sweep.take().is_some() && !self.failed() {
            let _ = self.driver.sweep_stop();
        }
        let Some(reader) = control.reader.take() else { return Ok(()) };
        let begun = now_ns();
        let mut told = begun;
        self.closing.store(true, Ordering::Release);
        while !reader.is_finished() {
            let now = now_ns();
            if now - begun > patience_ns {
                control.reader = Some(reader);
                return Err(error("the stream doesn't stop"));
            }
            if now - told > 3 * SECOND {
                told = now;
                log!("waiting for the stick to stop; please don't end the program by force");
            }
            self.driver.cancel(); // repeated, as a cancel during start-up is refused
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = reader.join();
        self.driver.close()
    }

    /// Reopen the device at the same frequency and gain if the stream has stopped. The stick
    /// sometimes overruns (firmware state 9); this brings it back, at most three times a minute;
    /// then it rests, see `LONG_RESTS`.
    fn revive(&'static self, control: &mut Control) -> Result<()> {
        loop {
            if control.closed || stopping() {
                return Err(error("the bridge is shutting down"));
            }
            if !self.failed() && !control.silent && control.reader.is_some() {
                return Ok(());
            }
            let why = self.why();
            let now = now_ns();
            if control.failed_starts >= 2 {
                control.failed_starts = 0; // for when it has been plugged in again
                control.trouble = Trouble::Replug;
                return Err(error(format!("the stick doesn't start: {why}"))); // more tries only strain a stick that hangs
            }
            if let Trouble::Resting(until) = control.trouble {
                if now < until {
                    return Err(error(format!("stream stopped: {why}")));
                }
                control.trouble = Trouble::Replug;
                control.recent = vec![now; RESTARTS_PER_MINUTE - 1]; // one try, then the next rest
            }
            control.recent.retain(|t| now - t < 60 * SECOND);
            if control.recent.len() >= RESTARTS_PER_MINUTE {
                self.begin_rest(control, now)?;
                return Err(error(format!("stream stopped: {why} (already restarted {RESTARTS_PER_MINUTE} times this minute)")));
            }
            control.trouble = Trouble::Replug; // unless the restart works
            control.recent.push(now);
            if self.failed() {
                log!("stream stopped: {why}"); // with the details above
            } else {
                log!("stream stopped: {why}; {}", self.ring.watch.report(now));
            }
            if let Err(e) = self.stop(control, 15 * SECOND) {
                if control.reader.is_some() {
                    return Err(e);
                }
                log!("closing the stick reported: {e}"); // a fresh open may still work
            }
            if self.is_unplugged() {
                control.silent = true;
                return Err(error("the stick is unplugged"));
            }
            match self.start(control) {
                Ok(()) => {
                    control.failed_starts = 0;
                    self.restarts.fetch_add(1, Ordering::Relaxed);
                    log!("stream restarted after {:.1} s", (now_ns() - now) as f64 / 1e9);
                }
                Err(e) => {
                    *lock(&self.ended) = Some(e.text);
                    control.silent = true;
                    control.failed_starts += 1;
                }
            }
        }
    }

    /// Bring the stream back if it has ended.
    pub fn keep_running(&'static self) -> Result<()> {
        self.revive(&mut lock(&self.control))
    }

    /// Close a stick that has stopped too often, and decide when it may be opened again.
    fn begin_rest(&self, control: &mut Control, now: i64) -> Result<()> {
        control.trouble = Trouble::Replug; // if the reader hangs
        let why = self.why();
        if let Err(e) = self.stop(control, 15 * SECOND) {
            if control.reader.is_some() {
                return Err(e);
            }
            log!("closing the stick reported: {e}");
        }
        *lock(&self.ended) = Some(why);
        control.rests.retain(|t| now - t < LONG_RESTS_WITHIN_NS);
        control.trouble = match LONG_RESTS.get(control.rests.len()) {
            Some(times) => {
                control.rests.push(now);
                Trouble::Resting(now_ns() + times * self.rest_s * SECOND)
            }
            None => {
                control.rests.clear(); // whoever asks next starts afresh
                control.recent.clear();
                Trouble::KeepsStopping
            }
        };
        Ok(())
    }

    pub fn trouble(&self) -> Trouble {
        lock(&self.control).trouble
    }

    /// Whether the stream has ended and couldn't be brought back.
    pub fn is_down(&self) -> bool {
        let control = lock(&self.control);
        self.down(&control)
    }

    fn down(&self, control: &Control) -> bool {
        self.failed() || control.silent || control.reader.is_none()
    }

    /// Why a stick that is down doesn't start, if it is the USB connection.
    pub fn slow_port(&self) -> Option<&'static str> {
        self.driver.too_slow().then_some(
            "The stick is running at USB 2 speed, which is too slow. Unplug it and plug it in again quickly and fully, \
             or use another USB 3 port",
        )
    }

    pub fn is_unplugged(&self) -> bool {
        self.driver.present() == Some(false)
    }

    /// A stick that is gone or hangs comes back only by plugging it in again. Close it and wait
    /// for that without sending it anything. False if `wanted` ends first.
    pub fn wait_for_replug(&self, wanted: impl Fn() -> bool) -> bool {
        let mut gone = false;
        while wanted() {
            {
                let mut control = lock(&self.control);
                if !self.down(&control) {
                    return true;
                }
                match self.stop(&mut control, 15 * SECOND) {
                    Err(e) if control.reader.is_some() => log!("{e}"),
                    _ => match self.driver.present() {
                        None => return false,
                        Some(false) if !gone => {
                            gone = true;
                            log!("the stick is unplugged; waiting for it");
                        }
                        Some(true) if gone => {
                            log!("the stick is back");
                            control.recent.clear();
                            control.rests.clear();
                            control.failed_starts = 0;
                            control.trouble = Trouble::Replug;
                            drop(control);
                            std::thread::sleep(Duration::from_secs(1)); // Windows still sets it up
                            return wanted();
                        }
                        _ => {}
                    },
                }
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        false
    }

    /// After something went wrong: find out whether the stream is dying. Returns true if it was
    /// (it runs again now) and false if it is healthy.
    pub fn check_up(&'static self) -> Result<bool> {
        let mut control = lock(&self.control);
        self.check_up_locked(&mut control)
    }

    fn check_up_locked(&'static self, control: &mut Control) -> Result<bool> {
        let (from, begun) = (self.ring.position(), now_ns());
        while !self.down(control) {
            // Buffered samples can still trickle in at first, so look twice.
            if self.ring.position() != from && now_ns() - begun > 400_000_000 {
                let again = self.ring.position();
                std::thread::sleep(Duration::from_millis(50));
                if self.ring.position() != again {
                    return Ok(false);
                }
            }
            if stopping() || now_ns() - begun > DYING_NS {
                control.silent = true;
                break;
            }
            pause();
        }
        self.revive(control)?;
        Ok(true)
    }

    /// Run a control call. If it fails because the stream is dying, restart and try once more.
    fn controlled(&'static self, control: &mut Control, call: impl Fn(&dyn Driver) -> Result<()>) -> Result<()> {
        self.revive(control)?;
        match call(&*self.driver) {
            Ok(()) => Ok(()),
            Err(e) if e.request => Err(e),
            Err(_) => {
                self.check_up_locked(control)?;
                call(&*self.driver)
            }
        }
    }

    /// Wait until the stick has rested from the last gain or sweep. False if `wanted` ends first.
    pub fn rested(&self, wanted: impl Fn() -> bool) -> bool {
        while now_ns() < self.rest_until.load(Ordering::Acquire) {
            if !wanted() {
                return false;
            }
            pause();
        }
        wanted()
    }

    /// At 80 MS/s the driver pauses the samples while it retunes or changes the gain.
    pub fn drops_samples(&self) -> bool {
        self.ring.rate() == 80_000_000
    }

    fn may_have_dropped(&self) {
        if self.drops_samples() {
            self.ring.may_have_dropped();
        }
    }

    fn rest(&self, ns: i64) {
        self.rest_until.fetch_max(now_ns() + ns, Ordering::AcqRel);
    }

    /// Retune. Returns the position in the stream from which samples have the new frequency,
    /// apart from settling: samples still under way from before the retune lie ahead of it.
    pub fn tune(&'static self, hz: u64) -> Result<u64> {
        let mut control = lock(&self.control);
        self.end_sweep(&mut control)?; // one that a replaced page left behind
        for _ in 0..2 {
            self.controlled(&mut control, |d| d.tune(hz))?;
            control.center = hz;
            self.may_have_dropped();
            let deadline = now_ns() + SECOND;
            while now_ns() < deadline && !self.failed() {
                if let Some(position) = self.ring.position_at(now_ns()) {
                    return Ok(position);
                }
                std::thread::sleep(Duration::from_micros(100));
            }
            self.check_up_locked(&mut control)?;
        }
        Err(error("no samples from the stick"))
    }

    pub fn set_gain(&'static self, gain: Gain) -> Result<()> {
        let mut control = lock(&self.control);
        if self.down(&control) {
            control.gain = [gain[0].min(3), gain[1].min(8), gain[2].min(12)]; // it starts with this one
            return Ok(());
        }
        // The driver refuses gain changes while the stick sweeps: pause it around the change.
        let sweep = control.sweep.clone().filter(|_| !self.failed());
        let paused = self.sweep.load(Ordering::Acquire);
        let ended = self.halt_sweep(&mut control);
        let result = ended.and_then(|_| self.controlled(&mut control, |d| d.set_gain(gain)));
        self.rest(REST_AFTER_GAIN_NS);
        self.may_have_dropped();
        if result.is_ok() {
            control.gain = gain;
        }
        // The number stays valid during the pause; otherwise the sweep's own thread would load the
        // sweep a second time. If the sweep can't go on, that thread has to start over.
        let resumed = sweep.is_some_and(|(hz, samples, settle)| self.begin_sweep(&mut control, &hz, samples, settle).is_ok());
        self.sweep.store(if resumed { paused } else { 0 }, Ordering::Release);
        result
    }

    fn begin_sweep(&self, control: &mut Control, hz: &[u64], samples: u32, settle: u32) -> Result<()> {
        let started = self.driver.sweep_start(hz, samples, settle, self.ring);
        self.rest(REST_AFTER_SWEEP_NS);
        started?;
        control.sweep = Some((hz.to_vec(), samples, settle));
        self.ring.reset_clock();
        Ok(())
    }

    fn end_sweep(&'static self, control: &mut Control) -> Result<()> {
        self.sweep.store(0, Ordering::Release);
        self.halt_sweep(control)
    }

    fn halt_sweep(&'static self, control: &mut Control) -> Result<()> {
        if control.sweep.take().is_none() || self.failed() {
            return Ok(()); // a stream that ended took its sweep with it
        }
        // After a failed stop the stick may still be sweeping; it can be asked again.
        let stopped = (0..3).any(|_| self.driver.sweep_stop().is_ok());
        self.ring.reset_clock();
        if stopped {
            return Ok(());
        }
        control.silent = true; // neither state is certain any more: restart the stream
        self.revive(control)
    }

    /// Let the stick step through `hz` by itself. Returns the sweep's number.
    pub fn sweep_start(&'static self, hz: &[u64], samples: u32, settle: u32) -> Result<u64> {
        let mut control = lock(&self.control);
        self.end_sweep(&mut control)?;
        self.revive(&mut control)?;
        while self.ring.next_step().is_some() {} // left over from an earlier sweep
        self.begin_sweep(&mut control, hz, samples, settle)?;
        control.sweeps += 1;
        self.sweep.store(control.sweeps, Ordering::Release);
        Ok(control.sweeps)
    }

    /// Whether sweep `number` is still the stick's current one.
    pub fn is_sweeping(&self, number: u64) -> bool {
        self.sweep.load(Ordering::Acquire) == number && !self.failed()
    }

    /// End sweep `number`, unless something else has ended or replaced it.
    pub fn sweep_stop(&'static self, number: u64) -> Result<()> {
        let mut control = lock(&self.control);
        if self.sweep.load(Ordering::Acquire) != number {
            return Ok(());
        }
        self.end_sweep(&mut control)
    }

    /// Stop the stream and close the device, once and for all.
    pub fn close(&self) -> Result<()> {
        let mut control = lock(&self.control);
        control.closed = true;
        self.stop(&mut control, 60 * SECOND)
    }
}
