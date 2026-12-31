//! One connected page: what it asked for, and the thread that feeds it.
//!
//! Scheduling (who retunes when) is separate from processing (samples to rows). Two schedulers
//! can feed the same processing:
//!
//! * `sweep_by_host`: this program retunes. It knows from the sample clock when the stick has
//!   captured a step, and starts the next retune at that moment, before the samples have even
//!   arrived over USB. A second thread turns them into rows meanwhile.
//! * `sweep_by_stick`: the stick steps through the list itself (birriasdr_sweep_start) and
//!   delivers finished steps; this only processes them.

use crate::driver::{bad_request, Error, Gain, Result};
use crate::level::Meter;
use crate::log::log;
use crate::dsp::{Detector, Dsp, Plan, DC_GUARD_HZ, FEWEST_STEPS, SETTLED};
use crate::ring::{Iq, Wait};
use crate::stick::{lock, Stick, Trouble};
use crate::sys::{now_ns, sleep_until, stopping};
use serde_json::{json, Value};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone)]
pub struct Config {
    pub rate: u32,
    /// Used per sweep step: the flat middle of the receive filter.
    pub span_hz: u32,
    /// Samples per sweep step and per live snapshot, a multiple of 2048.
    pub capture: usize,
    /// Discarded after each retune; None = the default of the scheduler in use.
    pub settle_us: Option<u32>,
    /// Tuning offset that moves the DC notch (0 = leave the notch).
    pub dc_offset_hz: f64,
    pub flat_steps: usize,
    /// Faster sweeps are combined, keeping the peaks, down to about this many per second (0 = all).
    pub max_sweeps: f64,
    /// Samples per row when a sweep range fits in one tuning.
    pub watch_samples: usize,
    pub watch_detector: Detector,
}

impl Config {
    fn settle(&self, default_us: u32) -> u64 {
        self.settle_us.unwrap_or(default_us) as u64 * self.rate as u64 / 1_000_000
    }
}

/// When this computer retunes, the sample clock can't see the delay that every delivery has, so
/// the margin covers that as well as the settling (measure both with --probe-settle). Transfers are
/// four times as large at 80 MS/s, where the last disturbed samples on the real stick came 850 us after
/// the retune.
fn host_settle_us(rate: u32) -> u32 {
    if rate == 80_000_000 { 950 } else { 250 }
}
/// When the stick retunes, it knows the sample: 400 samples were enough on the real one. The
/// driver takes 256 to 32768.
const STICK_SETTLE: u32 = 400;
/// Longest list the stick can hold.
const STICK_STEPS: usize = 64;

/// Where rows go: a WebSocket, or the benchmark.
pub trait Sink: Send + Sync {
    fn binary(&self, data: &[u8]) -> io::Result<()>;
    fn text(&self, text: &str) -> io::Result<()>;
    fn is_open(&self) -> bool;
}

struct Sweep {
    start_hz: f64,
    stop_hz: f64,
    plan: Plan,
    capture: usize,
    /// Different tunings in one pass.
    count: usize,
    /// Only to learn the filter shape: nothing is sent.
    calibration: bool,
}

/// Learned from here when the page's own range has too few steps for it.
const CALIBRATION_MHZ: (i64, i64) = (5080, 6185);
const CALIBRATION_NS: i64 = 1_500_000_000;

#[derive(Clone)]
enum Mode {
    Idle,
    Live,
    Sweep(Arc<Sweep>),
}

/// One captured step on its way to the processing thread.
struct Job {
    generation: u64,
    sweep: Arc<Sweep>,
    start: u64,
    index: usize,
    centre: f64,
    shift: i64,
}

/// Decides which sweeps are sent when the stick is faster than a page can draw. Always a whole
/// number of sweeps per message: a changing number would make the noise floor flicker.
struct Pacer {
    /// Steps processed and sent since the page was last told.
    swept: u32,
    sent: u32,
    told: i64,
    max: f64,
    every: u32,
    pass: u32,
    last_index: usize,
    since: i64,
    passes: u32,
}

impl Pacer {
    fn new(max: f64) -> Self {
        let now = now_ns();
        Pacer { swept: 0, sent: 0, told: now, max, every: 1, pass: 0, last_index: usize::MAX, since: now, passes: 0 }
    }

    /// Whether to send step `index` of a sweep.
    fn send(&mut self, index: usize, now: i64) -> bool {
        if index <= self.last_index {
            // The first step of the first pass comes here too, which does no harm.
            self.pass = self.pass.wrapping_add(1);
            self.passes += 1;
            let elapsed = now - self.since;
            if elapsed > 500_000_000 {
                let ratio = self.passes as f64 * 1e9 / elapsed as f64 / self.max; // infinite for 0
                if ratio.is_finite() && (ratio - self.every as f64).abs() > 0.6 {
                    self.every = ratio.round().max(1.0) as u32;
                }
                (self.since, self.passes) = (now, 0);
            }
        }
        self.last_index = index;
        let send = self.pass % self.every == 0;
        self.swept += 1;
        self.sent += send as u32;
        send
    }

    /// Once a second: sweeps and rows per second, for the page.
    fn rate(&mut self, now: i64, steps: usize) -> Option<String> {
        let elapsed = (now - self.told) as f64 / 1e9;
        if elapsed < 1.0 {
            return None;
        }
        let per_second = |n: u32| (n as f64 / steps as f64 / elapsed * 10.0).round() / 10.0;
        let message = json!({"type": "rate", "sweepsPerSecond": per_second(self.swept), "rowsPerSecond": per_second(self.sent)});
        (self.swept, self.sent, self.told) = (0, 0, now);
        Some(message.to_string())
    }
}

#[derive(Default)]
struct Stats {
    begun: i64,
    since: i64,
    steps: u32,
    tune_ns: i64,
    rows: u32,
    work_ns: i64,
    worst_work_ns: i64,
    lost: u32,
}

/// Pause before tuning again after lost samples: a computer that is too slow must not flood the stick.
const LOST_PAUSE: Duration = Duration::from_millis(20);

/// How long the narrow view stays on one of its two tunings. Changing takes 1 to 3 ms, in which
/// nothing is received, and what the notch shows is this old.
const TURN_NS: i64 = 500_000_000;

/// Steps on their way through USB and processing. Far less than the ring holds.
const JOBS: usize = 16;

pub struct Session {
    stick: &'static Stick,
    config: Config,
    sink: Arc<dyn Sink>,
    mode: Mutex<Mode>,
    /// Counts mode changes; work begun under an older number is dropped.
    generation: AtomicU64,
    centre: AtomicI64,
    dsp: Mutex<Dsp>,
    pacer: Mutex<Pacer>,
    /// The processing thread waited in vain for samples.
    fault: Mutex<bool>,
    stats: Mutex<Stats>,
    meter: Mutex<Meter>,
    /// Our stick-timed sweep (see Stick::sweep_start).
    sweep_number: AtomicU64,
    ended: AtomicBool,
    /// The newest gain from the page that the stick doesn't have yet.
    gain: Mutex<Option<Gain>>,
}

impl Session {
    pub fn new(stick: &'static Stick, config: Config, sink: Arc<dyn Sink>) -> Arc<Session> {
        let (dsp, pacer) = (Dsp::new(config.flat_steps), Pacer::new(config.max_sweeps));
        Arc::new(Session {
            stick,
            config,
            sink,
            mode: Mutex::new(Mode::Idle),
            generation: AtomicU64::new(0),
            centre: AtomicI64::new(5_695_000_000),
            dsp: Mutex::new(dsp),
            pacer: Mutex::new(pacer),
            fault: Mutex::new(false),
            stats: Mutex::default(),
            meter: Mutex::default(),
            sweep_number: AtomicU64::new(0),
            ended: AtomicBool::new(false),
            gain: Mutex::new(None),
        })
    }

    // ---- commands from the page ------------------------------------------------------------

    pub fn command(&self, text: &str) -> Result<()> {
        let message: Value = serde_json::from_str(text).map_err(|e| bad_request(format!("bad command: {e}")))?;
        let number = |key: &str| -> Result<i64> {
            message.get(key).and_then(Value::as_f64).map(|v| v as i64).ok_or_else(|| bad_request(format!("command needs a number '{key}'")))
        };
        match message.get("cmd").and_then(Value::as_str) {
            Some("info") => {
                let info = json!({"type": "info", "name": "BirriaSDR MT7921AU", "rate": self.config.rate});
                let _ = self.sink.text(&info.to_string());
            }
            Some("gain") => {
                let code = |key: &str| Ok(number(key)?.clamp(0, 255) as u8);
                *lock(&self.gain) = Some([code("lna")?, code("lpf")?, code("digital")?]); // see set_gains
            }
            Some("freq") => self.centre.store(number("hz")?, Ordering::Relaxed),
            Some("rx") => self.set_mode(Mode::Live),
            Some("sweep") => {
                let (start, stop) = (number("startMHz")?, number("stopMHz")?);
                let fft = if message.get("fftSize").is_some() { number("fftSize")? } else { 1024 };
                self.sweep(start, stop, fft)?;
            }
            Some("stop") => self.set_mode(Mode::Idle),
            _ => {}
        }
        Ok(())
    }

    pub fn sweep(&self, start_mhz: i64, stop_mhz: i64, fft_size: i64) -> Result<()> {
        if !(0..stop_mhz).contains(&start_mhz) || stop_mhz > 100_000 {
            return Err(bad_request(format!("invalid sweep range {start_mhz}-{stop_mhz} MHz")));
        }
        let sweep = self.plan(start_mhz, stop_mhz, fft_size.clamp(16, 4096) as usize, false);
        self.set_mode(Mode::Sweep(Arc::new(sweep)));
        Ok(())
    }

    fn plan(&self, start_mhz: i64, stop_mhz: i64, fft: usize, calibration: bool) -> Sweep {
        let c = &self.config;
        let plan = Plan::new(fft, c.rate, c.span_hz, c.dc_offset_hz);
        let capture = c.capture.max(plan.fft_size).next_multiple_of(2048);
        let (start_hz, stop_hz) = (start_mhz as f64 * 1e6, stop_mhz as f64 * 1e6);
        let count = ((stop_hz - start_hz) / (plan.keep as f64 * plan.bin_hz)).ceil() as usize;
        Sweep { start_hz, stop_hz, plan, capture, count, calibration }
    }

    fn set_mode(&self, mode: Mode) {
        let mut current = lock(&self.mode);
        *current = mode;
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// Whether work begun under `generation` is still wanted.
    fn wanted(&self, generation: u64) -> bool {
        self.generation.load(Ordering::Relaxed) == generation && self.sink.is_open() && !stopping()
    }

    pub fn has_ended(&self) -> bool {
        self.ended.load(Ordering::Acquire)
    }

    // ---- the feeding thread ----------------------------------------------------------------

    pub fn run(self: &Arc<Self>) {
        /// However the thread ends, a panic included: let go of the stick and say so.
        struct Leave<'a>(&'a Session);
        impl Drop for Leave<'_> {
            fn drop(&mut self) {
                let _ = self.0.stick.sweep_stop(self.0.sweep_number.load(Ordering::Acquire));
                self.0.ended.store(true, Ordering::Release);
            }
        }
        let _leave = Leave(self);
        let (jobs, inbox) = sync_channel::<Job>(JOBS);
        let session = self.clone();
        let worker = std::thread::Builder::new().name("fft".into()).spawn(move || session.process(inbox));
        let Ok(worker) = worker else { return };
        let session = self.clone();
        let gains = std::thread::Builder::new().name("gain".into()).spawn(move || session.set_gains());
        while self.sink.is_open() && !stopping() {
            let (generation, mode) = {
                let mode = lock(&self.mode);
                (self.generation.load(Ordering::SeqCst), mode.clone())
            };
            let result = match mode {
                Mode::Idle => {
                    std::thread::sleep(Duration::from_millis(10));
                    Ok(())
                }
                Mode::Live => self.live(generation),
                Mode::Sweep(sweep) => self.sweep_or_watch(generation, &sweep, &|job| {
                    let _ = jobs.send(job); // waits only if JOBS steps behind
                }),
            };
            if let Err(error) = result {
                if self.wanted(generation) {
                    if !self.stick.is_down() {
                        log!("{error}");
                        self.send_error(&error);
                        self.set_mode(Mode::Idle);
                        continue;
                    }
                    let trouble = if self.stick.is_unplugged() { Trouble::Replug } else { self.stick.trouble() };
                    if let Trouble::Resting(until) = trouble {
                        let seconds = ((until - now_ns()) as f64 / 1e9).ceil().max(1.0);
                        let error = Error { text: format!("{error}. The stick is opened again in {seconds} s; this goes on by itself."), ..error };
                        log!("{error}");
                        self.send_error(&error);
                        while now_ns() < until && self.wanted(generation) && !self.stick.is_unplugged() {
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        continue;
                    }
                    if trouble == Trouble::KeepsStopping {
                        let error = Error { text: format!("{error}. It opens but keeps stopping, maybe because the computer is too busy. Start the reception again to retry."), ..error };
                        log!("{error}");
                        self.send_error(&error);
                        self.set_mode(Mode::Idle);
                        continue;
                    }
                    let advice = match self.stick.slow_port() {
                        _ if self.stick.is_unplugged() => format!("{error}. Plug it in again"),
                        Some(advice) => {
                            log!("{error}");
                            advice.into()
                        }
                        None => format!("{error}. Unplug the stick and plug it in again"),
                    };
                    let error = Error { text: format!("{advice}; then this goes on by itself."), ..error };
                    log!("{error}");
                    self.send_error(&error);
                    if !self.stick.wait_for_replug(|| self.wanted(generation)) && self.wanted(generation) {
                        self.set_mode(Mode::Idle);
                    }
                }
            }
        }
        drop(jobs);
        let _ = worker.join();
        let _ = gains.map(|g| g.join());
    }

    /// A dragged slider sends gains faster than the stick should get them: only the newest one
    /// counts, and the stick rests in between.
    fn set_gains(&self) {
        let open = || self.sink.is_open() && !stopping();
        while open() {
            if lock(&self.gain).is_none() {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            if !self.stick.rested(open) {
                return;
            }
            let Some(gain) = lock(&self.gain).take() else { continue };
            if let Err(error) = self.stick.set_gain(gain) {
                self.send_error(&error);
            }
        }
    }

    fn sweep_or_watch(&self, generation: u64, sweep: &Arc<Sweep>, submit: &dyn Fn(Job)) -> Result<()> {
        let plan = &sweep.plan;
        // Too few steps to learn the filter shape from: do a second of the whole band first.
        if sweep.count < FEWEST_STEPS && self.config.flat_steps > 0 && lock(&self.dsp).learned(plan.fft_size) < SETTLED {
            let fft = (plan.fft_size as u64 * 20_000_000 / self.config.rate as u64) as usize;
            let whole = Arc::new(self.plan(CALIBRATION_MHZ.0, CALIBRATION_MHZ.1, fft, true));
            self.start_over();
            self.sweep_all(generation, &whole, submit)?;
        }
        self.start_over();
        if sweep.count == 1 { self.watch(generation, sweep) } else { self.sweep_all(generation, sweep, submit) }
    }

    fn start_over(&self) {
        lock(&self.dsp).new_sweep();
        *lock(&self.pacer) = Pacer::new(self.config.max_sweeps);
        *lock(&self.meter) = Meter::default();
        *lock(&self.stats) = Stats { begun: now_ns(), since: now_ns(), ..Default::default() };
        *lock(&self.fault) = false;
    }

    fn sweep_all(&self, generation: u64, sweep: &Arc<Sweep>, submit: &dyn Fn(Job)) -> Result<()> {
        if self.sweep_by_stick(generation, sweep)? {
            return Ok(());
        }
        self.sweep_by_host(generation, sweep, submit)
    }

    /// Whether to go on with this sweep.
    fn goes_on(&self, generation: u64, sweep: &Sweep) -> bool {
        self.wanted(generation)
            && !(sweep.calibration
                && (now_ns() - lock(&self.stats).begun > CALIBRATION_NS || lock(&self.dsp).learned(sweep.plan.fft_size) >= SETTLED))
    }

    pub fn send_error(&self, error: &Error) {
        let _ = self.sink.text(&json!({"type": "error", "message": error.text}).to_string());
    }

    /// Centres of a pass and the frequency tuned for each.
    fn steps<'a>(&self, sweep: &'a Sweep, parity: i64) -> impl Iterator<Item = (f64, u64)> + 'a {
        let plan = &sweep.plan;
        let width = plan.keep as f64 * plan.bin_hz;
        (0..sweep.count).map(move |i| {
            let centre = sweep.start_hz + i as f64 * width + (plan.keep / 2) as f64 * plan.bin_hz;
            (centre, (centre + (parity * plan.shift) as f64 * plan.bin_hz) as u64)
        })
    }

    /// Alternate passes tune each step `shift` bins below/above its centre, so the DC notch never
    /// sits on the same frequency twice in a row and can be filled from the previous pass.
    fn sweep_by_host(&self, generation: u64, sweep: &Arc<Sweep>, submit: &dyn Fn(Job)) -> Result<()> {
        let mut parity = -1;
        loop {
            for (index, (centre, tuned)) in self.steps(sweep, parity).enumerate() {
                if !self.goes_on(generation, sweep) {
                    return Ok(());
                }
                if std::mem::take(&mut *lock(&self.fault)) {
                    self.stick.check_up()?; // no samples: restarts the stream if it has died
                }
                let begun = now_ns();
                let start = self.stick.tune(tuned)? + self.config.settle(host_settle_us(self.config.rate));
                let tuned_at = now_ns();
                submit(Job { generation, sweep: sweep.clone(), start, index, centre, shift: parity * sweep.plan.shift });
                // The next retune may start once the stick has captured this step. The bound
                // covers a gap in the stream, which makes positions jump.
                if self.stick.drops_samples() {
                    // The clock lags after every retune, so only the arrival itself is certain.
                    let _ = self.stick.ring.wait(start, sweep.capture, 50, || self.stick.failed() || !self.wanted(generation));
                } else if let Some(captured) = self.stick.ring.time_of(start + sweep.capture as u64) {
                    sleep_until(captured.min(tuned_at + 50_000_000));
                }
                let mut stats = lock(&self.stats);
                stats.steps += 1;
                stats.tune_ns += tuned_at - begun;
            }
            self.report(sweep, "PC-timed");
            parity = -parity;
        }
    }

    /// Processing thread for `sweep_by_host`: one step after the other, in order.
    fn process(&self, inbox: Receiver<Job>) {
        let mut iq: Vec<Iq> = Vec::new();
        for job in inbox {
            let cancelled = || self.stick.failed() || !self.wanted(job.generation);
            let arrived = self.stick.ring.wait(job.start, job.sweep.capture, 1000, cancelled);
            if cancelled() {
                continue;
            }
            if arrived == Wait::Timeout {
                *lock(&self.fault) = true;
                continue;
            }
            iq.resize(job.sweep.capture, [0; 2]);
            if arrived == Wait::Lost || !self.stick.ring.copy(job.start, &mut iq) {
                lock(&self.stats).lost += 1; // a gap in the stream fell into this step
                continue;
            }
            self.sweep_row(&job.sweep, &iq, job.index, job.centre, job.shift);
        }
    }

    fn sweep_row(&self, sweep: &Sweep, iq: &[Iq], index: usize, centre: f64, shift: i64) {
        let begun = now_ns();
        let (send, rate) = {
            let mut pacer = lock(&self.pacer);
            let send = pacer.send(index, begun);
            (send && !sweep.calibration, pacer.rate(begun, sweep.count))
        };
        if let Some(rate) = rate.filter(|_| !sweep.calibration) {
            let _ = self.sink.text(&rate);
        }
        if !sweep.calibration {
            self.measure_level(iq);
        }
        let learn = sweep.count >= FEWEST_STEPS;
        let mut dsp = lock(&self.dsp);
        if let Some(row) = dsp.sweep_row(&sweep.plan, iq, centre, shift, learn, send) {
            let _ = self.sink.binary(row); // an error closes the sink, which ends the session
        }
        drop(dsp);
        self.worked(begun);
    }

    /// Tell the page a few times a second how far the samples fill the stick's range.
    fn measure_level(&self, iq: &[Iq]) {
        let message = lock(&self.meter).add(iq, now_ns());
        if let Some(message) = message {
            let _ = self.sink.text(&message);
        }
    }

    fn worked(&self, begun: i64) {
        let took = now_ns() - begun;
        let mut stats = lock(&self.stats);
        stats.rows += 1;
        stats.work_ns += took;
        stats.worst_work_ns = stats.worst_work_ns.max(took);
    }

    /// The stick repeats the list by itself: one pass with the notch below each centre, one above.
    /// False if this computer has to do the retuning instead.
    fn sweep_by_stick(&self, generation: u64, sweep: &Arc<Sweep>) -> Result<bool> {
        if !self.stick.use_sweep.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let list: Vec<(f64, u64, i64)> = [-1, 1]
            .into_iter()
            .flat_map(|parity| self.steps(sweep, parity).map(move |(centre, hz)| (centre, hz, parity * sweep.plan.shift)))
            .collect();
        let hz: Vec<u64> = list.iter().map(|s| s.1).collect();
        let refused = |why: &str| {
            log!("stick-timed sweep not usable ({why}); retuning from this computer instead");
            Ok(false)
        };
        if hz.len() > STICK_STEPS {
            return refused("the range has too many steps");
        }
        let settle = self.config.settle_us.map_or(STICK_SETTLE, |_| self.config.settle(0) as u32).clamp(256, 32768);
        // What goes wrong is usually an overrun: the stream dies, is revived, and the sweep starts
        // again. Only a stick that refuses or stays silent with a healthy stream is given up on.
        for _ in 0..3 {
            // A dragged range starts sweeps quickly too; run() then comes back with the newest.
            if !self.stick.rested(|| self.goes_on(generation, sweep)) {
                return Ok(true);
            }
            self.stick.keep_running()?; // if this fails, no second try right away
            let number = match self.stick.sweep_start(&hz, sweep.capture as u32, settle) {
                Ok(number) => number,
                Err(e) if e.request => return refused(&e.text),
                Err(_) if self.stick.check_up()? => return Ok(true),
                Err(_) => continue,
            };
            self.sweep_number.store(number, Ordering::Release);
            let silent = self.receive_steps(generation, sweep, &list, number);
            self.stick.sweep_stop(number)?;
            if !silent || self.stick.check_up()? {
                return Ok(true); // if it is still wanted, run() comes straight back
            }
        }
        self.stick.use_sweep.store(false, Ordering::Relaxed);
        refused("no steps from the stick")
    }

    /// Returns true if the steps stopped coming.
    fn receive_steps(&self, generation: u64, sweep: &Sweep, list: &[(f64, u64, i64)], number: u64) -> bool {
        let mut iq: Vec<Iq> = vec![[0; 2]; sweep.capture];
        let mut last_step = now_ns();
        while self.goes_on(generation, sweep) && self.stick.is_sweeping(number) {
            let Some((position, step, retune_us)) = self.stick.ring.next_step() else {
                if now_ns() - last_step > 1_000_000_000 {
                    return true;
                }
                std::thread::sleep(Duration::from_micros(100));
                continue;
            };
            last_step = now_ns();
            let Some(&(centre, _, shift)) = list.get(step as usize) else { continue };
            {
                let mut stats = lock(&self.stats);
                stats.steps += 1;
                stats.tune_ns += retune_us as i64 * 1000;
            }
            if self.stick.ring.copy(position, &mut iq) {
                self.sweep_row(sweep, &iq, step as usize % (list.len() / 2), centre, shift);
            } else {
                lock(&self.stats).lost += 1;
            }
            self.report(sweep, "stick-timed");
        }
        false
    }

    /// How to show a range that fits in one tuning: the centre of the rows, and by how many bins
    /// above it to tune. Up to about half the span, the DC notch goes just above the range.
    /// Otherwise two tunings take turns and show each other's notch.
    fn single_tunings(&self, sweep: &Sweep) -> (f64, Vec<i64>) {
        let plan = &sweep.plan;
        let above = sweep.stop_hz + DC_GUARD_HZ + 2.0 * plan.bin_hz;
        let tuned = (above / plan.bin_hz).ceil() * plan.bin_hz;
        if tuned - (plan.keep / 2) as f64 * plan.bin_hz <= sweep.start_hz {
            return (tuned, vec![0]);
        }
        // In the middle, where the filter takes least, and on the page's grid of bins.
        let middle = sweep.start_hz + ((sweep.stop_hz - sweep.start_hz) / 2.0 / plan.bin_hz).round() * plan.bin_hz;
        (middle, if plan.shift > 0 { vec![-plan.shift, plan.shift] } else { vec![0] })
    }

    /// A sweep range that fits in one tuning: tune once and analyse the stream window after
    /// window, so short bursts (video, telemetry, Wi-Fi packets) show up. A wide sweep sees each
    /// frequency for 0.4 ms per pass; this sees all of the signal unless the computer is too slow.
    fn watch(&self, generation: u64, sweep: &Sweep) -> Result<()> {
        let plan = &sweep.plan;
        let ring = self.stick.ring;
        let size = (self.config.watch_samples / plan.fft_size * plan.fft_size).max(plan.fft_size);
        let mut iq: Vec<Iq> = vec![[0; 2]; size];
        let (centre, shifts) = self.single_tunings(sweep);
        let mut turns = shifts.iter().cycle();
        let (mut since, mut rows, mut worked) = (now_ns(), 0u32, 0);
        let (mut told, mut since_told) = (since, 0u32);
        'tune: while self.wanted(generation) {
            let shift = *turns.next().expect("never empty");
            lock(&self.dsp).new_turn(shift);
            let mut start = self.stick.tune((centre + shift as f64 * plan.bin_hz) as u64)? + self.config.settle(host_settle_us(self.config.rate));
            let turned = now_ns();
            while self.wanted(generation) {
                let cancelled = || self.stick.failed() || !self.wanted(generation);
                match ring.wait(start, size, 1000, cancelled) {
                    Wait::Timeout if cancelled() => continue 'tune, // tune() revives the stream
                    Wait::Timeout => {
                        self.stick.check_up()?;
                        continue 'tune;
                    }
                    Wait::Lost => {
                        std::thread::sleep(LOST_PAUSE);
                        continue 'tune;
                    }
                    Wait::Ready => {}
                }
                if !ring.copy(start, &mut iq) {
                    std::thread::sleep(LOST_PAUSE);
                    continue 'tune;
                }
                let begun = now_ns();
                let mut dsp = lock(&self.dsp);
                let _ = self.sink.binary(dsp.watch_row(plan, &iq, centre, shift, self.config.watch_detector));
                drop(dsp);
                self.measure_level(&iq);
                worked += now_ns() - begun;
                rows += 1;
                since_told += 1;
                if now_ns() - told >= 1_000_000_000 {
                    let rate = (since_told as f64 * 1e10 / (now_ns() - told) as f64).round() / 10.0;
                    let _ = self.sink.text(&json!({"type": "rate", "sweepsPerSecond": rate, "rowsPerSecond": rate}).to_string());
                    (told, since_told) = (now_ns(), 0);
                }
                start += size as u64;
                if shifts.len() > 1 && now_ns() - turned > TURN_NS {
                    continue 'tune;
                }
                if ring.position() > start + crate::ring::CAPACITY / 4 {
                    start = ring.position(); // too slow for everything: skip to the present
                }
                let elapsed = now_ns() - since;
                if elapsed >= 2_000_000_000 {
                    let rate = rows as f64 * 1e9 / elapsed as f64;
                    log!(
                        "single tuning: {rate:.0} rows/s, {:.0}% of the signal analysed ({:?} of {:.1} ms per row), FFT+send {:.2} ms",
                        100.0 * rate * size as f64 / self.config.rate as f64,
                        self.config.watch_detector,
                        size as f64 / self.config.rate as f64 * 1e3,
                        worked as f64 / rows as f64 / 1e6
                    );
                    (since, rows, worked) = (now_ns(), 0, 0);
                }
            }
        }
        Ok(())
    }

    /// Display snapshots, not a continuous stream. See Dsp::live for the offset tuning.
    fn live(&self, generation: u64) -> Result<()> {
        let (n, rate) = (self.config.capture, self.config.rate);
        let bin_hz = rate as f64 / n as f64;
        let offset = (self.config.dc_offset_hz / bin_hz).round_ties_even() as i64;
        let mut iq: Vec<Iq> = vec![[0; 2]; n];
        let mut side = -1;
        lock(&self.dsp).new_live();
        while self.wanted(generation) {
            let centre = self.centre.load(Ordering::Relaxed);
            let start = self.stick.tune((centre as f64 + (side * offset) as f64 * bin_hz) as u64)? + self.config.settle(host_settle_us(self.config.rate));
            let cancelled = || self.stick.failed() || !self.wanted(generation);
            match self.stick.ring.wait(start, n, 1000, cancelled) {
                Wait::Timeout if !cancelled() => {
                    self.stick.check_up()?;
                    continue;
                }
                Wait::Ready if self.stick.ring.copy(start, &mut iq) => {}
                _ => continue,
            }
            let _ = self.sink.binary(lock(&self.dsp).live(&iq, rate, centre, side, offset));
            self.measure_level(&iq);
            side = -side;
            std::thread::sleep(Duration::from_micros(16_667));
        }
        Ok(())
    }

    /// Every 2 s: where a sweep step's time goes.
    fn report(&self, sweep: &Sweep, how: &str) {
        let now = now_ns();
        let mut stats = lock(&self.stats);
        let (begun, elapsed) = (stats.begun, now - stats.since);
        if elapsed < 2_000_000_000 || stats.steps == 0 {
            return;
        }
        let s = std::mem::replace(&mut *stats, Stats { begun, since: now, ..Default::default() });
        drop(stats);
        let ms = |ns: i64, n: u32| ns as f64 / n.max(1) as f64 / 1e6;
        let shape = lock(&self.dsp).flat_range(sweep.plan.fft_size);
        log!(
            "{:.1} sweeps/s ({how}), per step {:.2} ms: retune {:.2} ms, FFT+send {:.3} ms alongside (worst {:.2}); lost {}, behind {}, restarts {}{}",
            s.steps as f64 / sweep.count as f64 * 1e9 / elapsed as f64,
            ms(elapsed, s.steps),
            ms(s.tune_ns, s.steps),
            ms(s.work_ns, s.rows),
            s.worst_work_ns as f64 / 1e6,
            s.lost,
            self.stick.ring.marks_lost.load(Ordering::Relaxed),
            self.stick.restarts.load(Ordering::Relaxed),
            shape.map_or(String::new(), |(a, b)| format!("; filter shape removed {a:.1}..{b:.1} dB"))
        );
    }
}
