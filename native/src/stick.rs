//! The receiver as the rest of the bridge sees it: one continuous stream that is retuned while it
//! runs, restarted by itself after an overrun, and always closed cleanly.

use crate::driver::{Driver, Error, Gain, Result};
use crate::ring::Ring;
use crate::sys::now_ns;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

const RESTARTS_PER_MINUTE: usize = 3;

pub struct Stick {
    driver: Box<dyn Driver>,
    pub ring: &'static Ring,
    /// Serialises everything that controls the device.
    control: Mutex<Control>,
    /// Why the stream ended; set by the stream thread as its last act.
    error: Mutex<Option<String>>,
    failed: AtomicBool,
    /// Cleared when the driver's stick-timed sweep turned out not to work.
    pub use_sweep: AtomicBool,
    pub restarts: AtomicU64,
}

struct Control {
    reader: Option<JoinHandle<()>>,
    center: u64,
    gain: Gain,
    /// The running stick-timed sweep: frequencies, samples per step, settling samples.
    sweep: Option<(Vec<u64>, u32, u32)>,
    closed: bool,
    recent: Vec<i64>,
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner()) // a panic elsewhere must not block the clean close
}

impl Stick {
    /// Opens the device and starts the stream. Leaked on purpose: threads and C callbacks refer to
    /// it until the process ends.
    pub fn open(driver: Box<dyn Driver>, rate: u32) -> Result<&'static Stick> {
        let use_sweep = driver.can_sweep();
        let stick: &'static Stick = Box::leak(Box::new(Stick {
            driver,
            ring: Box::leak(Box::new(Ring::new(rate))),
            control: Mutex::new(Control {
                reader: None,
                center: 5_695_000_000,
                gain: [1, 4, 0],
                sweep: None,
                closed: false,
                recent: Vec::new(),
            }),
            error: Mutex::new(None),
            failed: AtomicBool::new(false),
            use_sweep: AtomicBool::new(use_sweep),
            restarts: AtomicU64::new(0),
        }));
        stick.start(&mut lock(&stick.control))?;
        Ok(stick)
    }

    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    fn start(&'static self, control: &mut Control) -> Result<()> {
        self.driver.open(control.center, control.gain)?;
        self.ring.restart();
        *lock(&self.error) = None;
        self.failed.store(false, Ordering::Release);
        let reader = std::thread::Builder::new().name("usb-reader".into()).spawn(move || {
            let error = match self.driver.stream(self.ring) {
                Ok(()) => "stream ended".to_string(), // only after a cancel
                Err(e) => e.0,
            };
            *lock(&self.error) = Some(error);
            self.failed.store(true, Ordering::Release);
        });
        match reader {
            Ok(handle) => control.reader = Some(handle),
            Err(e) => {
                let _ = self.driver.close();
                return Err(Error(format!("could not start the reader thread: {e}")));
            }
        }
        // Firmware boot takes a moment; a retune before samples flow would be refused.
        let (from, deadline) = (self.ring.position(), now_ns() + 5_000_000_000);
        while self.ring.position() == from && !self.failed() && now_ns() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    fn stop(&self, control: &mut Control) -> Result<()> {
        if control.sweep.take().is_some() && !self.failed() {
            let _ = self.driver.sweep_stop();
        }
        if let Some(reader) = control.reader.take() {
            let deadline = now_ns() + 10_000_000_000;
            while !reader.is_finished() {
                if now_ns() > deadline {
                    // Closing under a running read is what wedges the stick.
                    control.reader = Some(reader);
                    return Err(Error("the stream doesn't stop; leaving the device open".into()));
                }
                self.driver.cancel(); // repeated, as a cancel during start-up is refused
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = reader.join();
            self.driver.close()?;
        }
        Ok(())
    }

    /// Reopen the device at the same frequency and gain if the stream has stopped. The stick
    /// sometimes overruns (firmware state 9); this brings it back, at most three times a minute.
    fn revive(&'static self, control: &mut Control) -> Result<()> {
        if control.closed {
            return Err(Error("the bridge is shutting down".into()));
        }
        if !self.failed() && control.reader.is_some() {
            return Ok(());
        }
        let reason = lock(&self.error).clone().unwrap_or_else(|| "the device could not be reopened".into());
        let now = now_ns();
        control.recent.retain(|t| now - t < 60_000_000_000);
        if control.recent.len() >= RESTARTS_PER_MINUTE {
            return Err(Error(format!("stream stopped: {reason} (already restarted {RESTARTS_PER_MINUTE} times this minute)")));
        }
        control.recent.push(now);
        println!("stream stopped: {reason}");
        self.stop(control)?;
        self.start(control)?;
        self.restarts.fetch_add(1, Ordering::Relaxed);
        println!("stream restarted after {:.1} s", (now_ns() - now) as f64 / 1e9);
        Ok(())
    }

    pub fn ensure_stream(&'static self) -> Result<()> {
        self.revive(&mut lock(&self.control))
    }

    /// Run a control call. If it fails because the stream just died, restart and try once more.
    fn controlled(&'static self, control: &mut Control, call: impl Fn(&dyn Driver) -> Result<()>) -> Result<()> {
        self.revive(control)?;
        let Err(error) = call(&*self.driver) else { return Ok(()) };
        // The reader needs a moment to notice and to reset the stick.
        let deadline = now_ns() + 500_000_000;
        while !self.failed() {
            if now_ns() > deadline {
                return Err(error);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        self.revive(control)?;
        call(&*self.driver)
    }

    /// Retune. Returns the position in the stream from which samples have the new frequency,
    /// apart from settling: samples still under way from before the retune lie ahead of it.
    pub fn tune(&'static self, hz: u64) -> Result<u64> {
        let mut control = lock(&self.control);
        self.controlled(&mut control, |d| d.tune(hz))?;
        control.center = hz;
        let deadline = now_ns() + 1_000_000_000;
        loop {
            if let Some(position) = self.ring.position_at(now_ns()) {
                return Ok(position);
            }
            if self.failed() || now_ns() > deadline {
                return Err(Error("no samples from the stick".into()));
            }
            std::thread::sleep(Duration::from_micros(100));
        }
    }

    pub fn set_gain(&'static self, gain: Gain) -> Result<()> {
        let mut control = lock(&self.control);
        // The driver refuses gain changes while the stick sweeps: pause it around the change.
        let sweep = control.sweep.clone().filter(|_| !self.failed());
        if sweep.is_some() {
            self.end_sweep(&mut control)?;
        }
        let result = self.controlled(&mut control, |d| d.set_gain(gain));
        if result.is_ok() {
            control.gain = gain;
        }
        if let Some((hz, samples, settle)) = sweep {
            self.begin_sweep(&mut control, &hz, samples, settle)?;
        }
        result
    }

    fn begin_sweep(&self, control: &mut Control, hz: &[u64], samples: u32, settle: u32) -> Result<()> {
        self.driver.sweep_start(hz, samples, settle, self.ring)?;
        control.sweep = Some((hz.to_vec(), samples, settle));
        self.ring.reset_clock();
        Ok(())
    }

    fn end_sweep(&'static self, control: &mut Control) -> Result<()> {
        if control.sweep.take().is_none() || self.failed() {
            return Ok(()); // a stream that ended took its sweep with it
        }
        // After a failed stop the stick may still be sweeping; it can be asked again.
        let stopped = (0..3).any(|_| self.driver.sweep_stop().is_ok());
        self.ring.reset_clock();
        if stopped || self.failed() {
            return Ok(());
        }
        println!("the stick doesn't end its sweep; restarting the stream");
        self.stop(control)?;
        self.revive(control)
    }

    pub fn sweep_start(&'static self, hz: &[u64], samples: u32, settle: u32) -> Result<()> {
        let mut control = lock(&self.control);
        self.revive(&mut control)?;
        while self.ring.next_step().is_some() {} // left over from an earlier sweep
        self.begin_sweep(&mut control, hz, samples, settle)
    }

    pub fn sweep_stop(&'static self) -> Result<()> {
        self.end_sweep(&mut lock(&self.control))
    }

    /// Stop the stream and close the device, once and for all.
    pub fn close(&self) -> Result<()> {
        let mut control = lock(&self.control);
        control.closed = true;
        self.stop(&mut control)
    }
}
