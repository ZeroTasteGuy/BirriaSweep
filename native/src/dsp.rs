//! Samples to spectrum rows. Everything reused between steps (FFT plans, buffers, the learned
//! filter shape) lives in `Dsp`, so a step allocates nothing once it is warmed up.
//!
//! The arithmetic follows bridge/birria_bridge.py; tests/compare_with_python.py checks it.

use crate::ring::Iq;
use crate::stick::lock;
use crate::sys::now_ns;
use rustfft::{num_complex::Complex32, Fft, FftPlanner};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

const FULL_SCALE: f64 = 8192.0; // 14-bit samples
const LEVEL_REFERENCE_FFT: f64 = 65536.0; // BrowSDR's level reference: dB values match its own FFT at this size
pub const LIVE_RATE: u32 = 40_000_000; // the page's live view always gets this rate
pub const DC_GUARD_HZ: f64 = 400_000.0; // half-width of the stick's DC notch around its tuned frequency

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Detector {
    Peak,
    Mean,
}

/// Everything fixed for one sweep range and bin width.
pub struct Plan {
    pub fft_size: usize,
    pub bin_hz: f64,
    /// Bins sent per step.
    pub keep: usize,
    /// Tuning offset in bins that moves the DC notch between passes.
    pub shift: i64,
    /// Distance between the starts of two FFTs. Half their length: the Hann window fades out at
    /// both ends, so without overlap a burst that falls between two FFTs almost disappears.
    pub hop: usize,
    /// Hann window with the level scaling folded in.
    window: Vec<f32>,
}

impl Plan {
    pub fn new(requested: usize, rate: u32, span_hz: u32, dc_offset_hz: f64) -> Self {
        let n = (requested as u64 * rate as u64 / 20_000_000) as usize; // same bin width as BrowSDR at 20 MS/s
        let bin_hz = rate as f64 / n as f64;
        let keep = (span_hz as f64 / bin_hz) as usize / 2 * 2;
        // Half the live offset keeps step edges off the filter roll-off; never past the spare bins.
        let spare = ((n - keep) / 2) as i64 - 1;
        let shift = spare.min((dc_offset_hz / 2.0 / bin_hz).round_ties_even() as i64).max(0);
        let level = (requested as f64 / LEVEL_REFERENCE_FFT).sqrt();
        let window = (0..n)
            .map(|i| {
                let hann = 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / (n - 1) as f64).cos();
                (hann * level / FULL_SCALE / n as f64) as f32
            })
            .collect();
        Plan { fft_size: n, bin_hz, keep, shift, hop: n / 2, window }
    }

    fn guard(&self) -> i64 {
        (DC_GUARD_HZ / self.bin_hz) as i64
    }
}

/// Limits of a believable filter shape within the part of a step that is used; the real stick sags
/// by 5-6 dB at the edges.
const MOST_SAG_DB: f32 = 12.0;
const MOST_RISE_DB: f32 = 3.0;

/// The learned shape of the stick's receive filter; see `Flatness::learn`.
struct Flatness {
    /// Steps per update; 0 switches the correction off.
    steps: usize,
    /// Correction in dB per FFT size, and how many updates it has seen. Shared by all sessions:
    /// it belongs to the stick, so a reloaded page doesn't start without it.
    profiles: &'static Mutex<HashMap<usize, (Vec<f32>, u32)>>,
    /// The one for the FFT size in use.
    profile: Vec<f32>,
    updates: u32,
    recent: Vec<f32>,
    size: usize,
    /// Time of the last update.
    updated: i64,
}

/// After this many updates the shape is settled, and following it once a second is enough.
pub const SETTLED: u32 = 8;
/// With fewer different steps a steady signal can't be told from the filter.
pub const FEWEST_STEPS: usize = 5;

/// Steps held back for a page that can't draw them all, and what fills the DC notch.
#[derive(Default)]
struct StepMemory {
    /// Only the bins in the two notch places count: their values from the last pass that could
    /// see them, and from the one before that.
    last: Vec<f32>,
    before: Vec<f32>,
    /// Peaks held back since the last message (empty if none).
    held: Vec<f32>,
}

pub struct Dsp {
    planner: FftPlanner<f32>,
    plans: HashMap<(usize, bool), Arc<dyn Fft<f32>>>,
    frame: Vec<Complex32>,
    scratch: Vec<Complex32>,
    power: Vec<f32>,
    db: Vec<f32>,
    flat: Flatness,
    previous: HashMap<i64, StepMemory>,
    /// Narrow view with the notch inside the range: what each of the two tunings (below, above)
    /// saw, row by row during its last turn, where the other one has its notch.
    turns: [Vec<Glimpse>; 2],
    /// Where the search for the next one to show begins.
    next_glimpse: usize,
    /// (centre, side, spectrum) of the previous live capture.
    live_last: Option<(i64, i64, Vec<Complex32>)>,
    live: Vec<Complex32>,
    /// Where the two captures of the live view are joined, as a fraction of the tuning offset.
    pub live_join: f64,
    message: Vec<u8>,
}

impl Dsp {
    pub fn new(flat_steps: usize) -> Self {
        Dsp {
            planner: FftPlanner::new(),
            plans: HashMap::new(),
            frame: Vec::new(),
            scratch: Vec::new(),
            power: Vec::new(),
            db: Vec::new(),
            flat: Flatness::new(flat_steps),
            previous: HashMap::new(),
            turns: Default::default(),
            next_glimpse: 0,
            live_last: None,
            live: Vec::new(),
            live_join: 0.5,
            message: Vec::new(),
        }
    }

    /// Forget what belongs to one sweep range. The filter shape stays: it is the stick's.
    pub fn new_sweep(&mut self) {
        self.previous.clear();
        self.turns = Default::default();
        self.flat.recent.clear();
    }

    pub fn new_live(&mut self) {
        self.live_last = None;
    }

    fn fft(&mut self, n: usize, inverse: bool) -> Arc<dyn Fft<f32>> {
        let planner = &mut self.planner;
        let fft = self.plans.entry((n, inverse)).or_insert_with(|| {
            if inverse { planner.plan_fft_inverse(n) } else { planner.plan_fft_forward(n) }
        });
        let need = fft.get_inplace_scratch_len();
        if self.scratch.len() < need {
            self.scratch.resize(need, Complex32::default());
        }
        fft.clone()
    }

    /// Spectrum in dB of the whole capture, lowest frequency first, into `self.db`.
    fn spectrum(&mut self, plan: &Plan, iq: &[Iq], detector: Detector) {
        let n = plan.fft_size;
        let fft = self.fft(n, false);
        self.frame.resize(n, Complex32::default());
        self.power.clear();
        self.power.resize(n, 0.0);
        let mut frames = 0;
        // Frame by frame, so that all the work stays in the first-level cache.
        for samples in iq.windows(n).step_by(plan.hop) {
            for ((x, s), w) in self.frame.iter_mut().zip(samples).zip(&plan.window) {
                *x = Complex32::new(s[0] as f32 * w, s[1] as f32 * w);
            }
            fft.process_with_scratch(&mut self.frame, &mut self.scratch);
            match detector {
                Detector::Mean => {
                    for (p, x) in self.power.iter_mut().zip(&self.frame) {
                        *p += x.re * x.re + x.im * x.im;
                    }
                }
                Detector::Peak => {
                    for (p, x) in self.power.iter_mut().zip(&self.frame) {
                        let v = x.re * x.re + x.im * x.im;
                        *p = if v > *p { v } else { *p };
                    }
                }
            }
            frames += 1;
        }
        let scale = if detector == Detector::Mean { 1.0 / frames.max(1) as f32 } else { 1.0 };
        let half = n.div_ceil(2);
        self.db.clear();
        self.db.extend(self.power[half..].iter().chain(&self.power[..half]).map(|p| decibels(p * scale + 1e-20)));
    }

    fn start_message(&mut self, first_hz: i64) {
        self.message.clear();
        self.message.extend_from_slice(&(first_hz as u64).to_le_bytes());
    }

    fn push_row(message: &mut Vec<u8>, row: &[f32]) {
        message.extend(row.iter().flat_map(|v| v.to_le_bytes()));
    }

    /// One sweep step: uint64 LE frequency (Hz) of the first bin, then float32 dB bins at the
    /// plan's bin width, levelled like BrowSDR's own FFT. The stick was tuned `shift` bins above
    /// `centre`; the same RF slice is sent whatever the shift. With `send` false the row is held
    /// back and the next message for this step carries the peaks of both.
    ///
    /// `learn`: whether the sweep has enough different steps to learn the filter shape from.
    pub fn sweep_row(&mut self, plan: &Plan, iq: &[Iq], centre: f64, shift: i64, learn: bool, send: bool) -> Option<&[u8]> {
        self.spectrum(plan, iq, Detector::Mean);
        self.flat.select(plan.fft_size);
        if learn {
            self.flat.learn(&self.db, plan.keep, plan.guard() as usize, iq.len() / plan.fft_size);
        }
        self.flat.apply(&mut self.db);
        let (n, keep) = (plan.fft_size as i64, plan.keep as i64);
        let lo = n / 2 - keep / 2 - shift;
        let first_hz = (centre + (lo + shift - n / 2) as f64 * plan.bin_hz).round_ties_even() as i64;
        let row = &mut self.db[lo as usize..(lo + keep) as usize];
        let StepMemory { last, before, held } = self.previous.entry(first_hz).or_default();
        if plan.shift > 0 {
            // Bins inside the notch (around the tuned frequency) come from an earlier pass, which
            // was tuned to the other side; interpolate only until there is one.
            let notch = |shift: i64| {
                let from = (keep / 2 + shift - plan.guard()).max(0) as usize;
                from..(keep / 2 + shift + plan.guard() + 1).min(keep) as usize
            };
            let (hidden, other) = (notch(shift), notch(-shift));
            if last.len() == row.len() {
                // Peaks held back already contain the last pass. Taking the one before gives these
                // bins as many different values to peak over as the rest; otherwise the noise
                // floor shows a 1 dB dent at every notch.
                let source = if held.is_empty() { &*last } else { &*before };
                row[hidden.clone()].copy_from_slice(&source[hidden]);
                before[other.clone()].copy_from_slice(&last[other.clone()]);
                last[other.clone()].copy_from_slice(&row[other]);
            } else {
                interpolate(row, hidden.start.saturating_sub(1), hidden.end.min(row.len() - 1));
                *last = row.to_vec();
                *before = row.to_vec();
            }
        }
        if held.len() == row.len() {
            row.iter_mut().zip(held.iter()).for_each(|(r, h)| *r = r.max(*h));
        }
        held.clear();
        if !send {
            held.extend_from_slice(row);
            return None;
        }
        self.start_message(first_hz);
        Self::push_row(&mut self.message, &self.db[lo as usize..(lo + keep) as usize]);
        Some(&self.message)
    }

    /// The narrow view begins a turn, tuned `shift` bins above its centre.
    pub fn new_turn(&mut self, shift: i64) {
        self.turns[(shift > 0) as usize].clear();
        self.next_glimpse = 0;
    }

    /// One row of a range that fits in a single tuning. The filter shape is not learned here (a
    /// steady signal would never move out of its bins), only the one a wide sweep learned is used.
    ///
    /// The stick is tuned `shift` bins above `centre`. With a shift, two tunings take turns, and
    /// the notch shows what the other one received there in the turn before: a row that was as loud
    /// right beside the notch as this one, so that packets go on and off there with the rest.
    pub fn watch_row(&mut self, plan: &Plan, iq: &[Iq], centre: f64, shift: i64, detector: Detector) -> &[u8] {
        self.spectrum(plan, iq, detector);
        self.flat.select(plan.fft_size);
        self.flat.apply(&mut self.db);
        let (n, keep, guard) = (plan.fft_size, plan.keep, plan.guard() as usize);
        let lo = (n as i64 / 2 - keep as i64 / 2 - shift) as usize;
        let row = &mut self.db[lo..lo + keep];
        let notch = |shift: i64| {
            let middle = (keep as i64 / 2 + shift) as usize;
            middle.saturating_sub(guard)..(middle + guard + 1).min(keep)
        };
        let (hidden, side) = (notch(shift), (shift > 0) as usize);
        // The bins on both sides of a notch, as far as the middle between the two notches.
        let beside = |row: &[f32], notch: &std::ops::Range<usize>| {
            let width = (plan.shift as usize).saturating_sub(guard + 1).max(1);
            let (below, above) = (&row[notch.start.saturating_sub(width)..notch.start], &row[notch.end..(notch.end + width).min(keep)]);
            below.iter().chain(above).sum::<f32>() / (below.len() + above.len()).max(1) as f32
        };
        let seen = &self.turns[1 - side];
        if shift != 0 && !seen.is_empty() {
            let i = best_fit(seen, beside(row, &hidden), self.next_glimpse);
            self.next_glimpse = i + 1;
            row[hidden].copy_from_slice(&seen[i].bins);
        } else {
            interpolate(row, hidden.start.saturating_sub(1), hidden.end.min(keep - 1));
        }
        if shift != 0 {
            let other = notch(-shift);
            self.turns[side].push(Glimpse { beside: beside(row, &other), bins: row[other].to_vec() });
        }
        self.start_message((centre - (keep / 2) as f64 * plan.bin_hz).round_ties_even() as i64);
        Self::push_row(&mut self.message, &self.db[lo..lo + keep]);
        &self.message
    }

    /// One live-view snapshot centred on `centre`, as int16 I/Q at the page's rate, without the
    /// stick's DC notch: the stick is tuned `offset` bins below and above the centre on alternate
    /// snapshots (`side` -1 or 1), and every bin is taken from the capture that has it farther
    /// from its own notch and band edge.
    pub fn live(&mut self, iq: &[Iq], rate: u32, centre: i64, side: i64, offset: i64) -> &[u8] {
        let n = iq.len();
        let bin_hz = rate as f64 / n as f64;
        self.frame.clear();
        self.frame.extend(iq.iter().map(|s| Complex32::new(s[0] as f32, s[1] as f32)));
        let fft = self.fft(n, false);
        fft.process_with_scratch(&mut self.frame, &mut self.scratch);
        // Centred order, moved so that index n / 2 is `centre`: tuned above it, bins move up.
        self.frame.rotate_right((n as i64 / 2 + side * offset).rem_euclid(n as i64) as usize);
        let spectrum = std::mem::take(&mut self.frame);
        let edge = rate as f64 / 2.0 * 0.95;
        // Between the two notches either capture is good. They have unrelated phases, so a steady
        // signal right at the join would flicker: put it off the centre, where people look.
        let join = n as i64 / 2 + (offset as f64 * self.live_join) as i64;
        let between = n as i64 / 2 - offset..n as i64 / 2 + offset;
        let score = |i: usize, side: i64| {
            let d = ((i as i64 - n as i64 / 2 - side * offset) as f64 * bin_hz).abs();
            (d - DC_GUARD_HZ).min(edge - d)
        };
        let m = (n as u64 * LIVE_RATE as u64 / rate as u64) as usize; // at 80 MS/s the flat middle 40 MHz
        let lo = (n - m) / 2;
        let last = self.live_last.take().filter(|l| l.0 == centre && l.2.len() == n);
        self.live.clear();
        self.live.extend((lo..lo + m).map(|i| match &last {
            _ if offset == 0 => spectrum[i],
            // Tuned below the centre, the notch is below it: that capture serves the upper part.
            Some((_, _, s)) if between.contains(&(i as i64)) => if (i as i64 >= join) == (side < 0) { spectrum[i] } else { s[i] },
            Some((_, other, s)) => if score(i, side) >= score(i, *other) { spectrum[i] } else { s[i] },
            // First capture at this centre: its notch shows once, without the bins that wrapped around.
            None => if score(i, side) > -edge { spectrum[i] } else { Complex32::default() },
        }));
        self.frame = last.map_or_else(Vec::new, |l| l.2); // recycle the buffer
        self.live_last = Some((centre, side, spectrum));
        self.live.rotate_left(m / 2);
        let inverse = self.fft(m, true);
        inverse.process_with_scratch(&mut self.live, &mut self.scratch);
        let scale = 1.0 / n as f32;
        let int = |v: f32| ((v * scale).round_ties_even().clamp(-8192.0, 8191.0) as i16).to_le_bytes();
        self.message.clear();
        for x in &self.live {
            self.message.extend_from_slice(&int(x.re));
            self.message.extend_from_slice(&int(x.im));
        }
        &self.message
    }

    /// How often the filter shape for this FFT size has been updated.
    pub fn learned(&mut self, fft_size: usize) -> u32 {
        self.flat.select(fft_size);
        self.flat.updates
    }

    /// Lowest and highest correction for this FFT size, for the log.
    pub fn flat_range(&self, fft_size: usize) -> Option<(f32, f32)> {
        let p = Some(&self.flat.profile).filter(|p| p.len() == fft_size)?;
        Some((p.iter().copied().fold(f32::MAX, f32::min), p.iter().copied().fold(f32::MIN, f32::max)))
    }
}

/// Straight line between bins a and b, which stay as they are.
/// What one row showed where the other tuning has its notch.
struct Glimpse {
    /// Mean level right beside it, in dB.
    beside: f32,
    bins: Vec<f32>,
}

/// The first one from `from` on, going round, whose surroundings were as loud as `level`; if none
/// was, the closest. Taking them in turn keeps the noise from repeating.
fn best_fit(seen: &[Glimpse], level: f32, from: usize) -> usize {
    const SAME_DB: f32 = 1.0;
    let mut best = (f32::INFINITY, 0);
    for i in (0..seen.len()).map(|k| (from + k) % seen.len()) {
        let off = (seen[i].beside - level).abs();
        if off < SAME_DB {
            return i;
        }
        if off < best.0 {
            best = (off, i);
        }
    }
    best.1
}

fn interpolate(row: &mut [f32], a: usize, b: usize) {
    let (from, to) = (row[a], row[b]);
    for i in a + 1..b {
        row[i] = from + (to - from) * (i - a) as f32 / (b - a) as f32;
    }
}

impl Flatness {
    fn new(steps: usize) -> Self {
        static PROFILES: OnceLock<Mutex<HashMap<usize, (Vec<f32>, u32)>>> = OnceLock::new();
        let profiles = PROFILES.get_or_init(Mutex::default);
        Flatness { steps, profiles, profile: Vec::new(), updates: 0, recent: Vec::new(), size: 0, updated: 0 }
    }

    /// Use the profile for this FFT size.
    fn select(&mut self, n: usize) {
        if self.size != n {
            self.size = n;
            self.recent.clear();
            (self.profile, self.updates) = lock(self.profiles).get(&n).cloned().unwrap_or_default();
        }
    }

    /// The stick's receive filter makes the noise floor sag toward the edges of every capture, the
    /// same shape at every tuning. Learn it from the steps themselves: every `steps` steps, take
    /// the noise level per bin over them, smooth it across ~1% of the capture, and follow it
    /// slowly. The correction is zero at the capture's middle, so the overall level stays put.
    ///
    /// Signals must not be mistaken for the filter. They only ever add power and sit at different
    /// bins in each step, so `noise_level` finds the noise as long as a bin is free in a fifth
    /// of the steps. (The Python bridge takes the median; with few steps, or several video
    /// transmitters on the air, that learned the signals and then subtracted them.) A shape that
    /// no filter has means the band is fuller than that: it is thrown away.
    fn learn(&mut self, db: &[f32], keep: usize, guard: usize, averages: usize) {
        let n = db.len();
        if self.steps == 0 || (self.updates >= SETTLED && self.recent.is_empty() && now_ns() - self.updated < 1_000_000_000) {
            return;
        }
        self.recent.extend_from_slice(db);
        if self.recent.len() < self.steps * n {
            return;
        }
        let mut column = vec![0.0; self.steps];
        let mut shape: Vec<f32> = (0..n)
            .map(|bin| {
                for (c, step) in column.iter_mut().zip(self.recent.chunks_exact(n)) {
                    *c = step[bin];
                }
                noise_level(&mut column, averages)
            })
            .collect();
        self.recent.clear();
        interpolate(&mut shape, n / 2 - guard - 1, n / 2 + guard + 1); // the DC notch is not filter shape
        let width = (n / 200).max(1) as i64;
        let at = |i: i64| shape[i.clamp(0, n as i64 - 1) as usize] as f64;
        let mut sum: f64 = (-width..=width).map(at).sum();
        let mut smooth = Vec::with_capacity(n);
        for i in 0..n as i64 {
            smooth.push((sum / (2 * width + 1) as f64) as f32);
            sum += at(i + width + 1) - at(i - width);
        }
        let middle = median(&mut smooth[n / 2 - n / 8..n / 2 + n / 8].to_vec());
        smooth.iter_mut().for_each(|s| *s -= middle);
        self.updated = now_ns();
        if smooth[(n - keep) / 2..(n + keep) / 2].iter().any(|s| *s > MOST_RISE_DB || *s < -MOST_SAG_DB) {
            return;
        }
        if self.profile.is_empty() {
            self.profile = smooth;
        } else {
            self.profile.iter_mut().zip(&smooth).for_each(|(p, s)| *p = 0.8 * *p + 0.2 * s);
        }
        self.updates += 1;
        lock(self.profiles).insert(n, (self.profile.clone(), self.updates));
    }

    fn apply(&self, db: &mut [f32]) {
        db.iter_mut().zip(&self.profile).for_each(|(d, p)| *d -= p);
    }
}

/// Mean of the values that belong to the noise, when some of them are signals above it: start from
/// a low quantile and take in what lies within the noise's own scatter, which shrinks with the
/// number of averaged spectra. The quantile alone would read higher the more signals there are.
fn noise_level(v: &mut [f32], averages: usize) -> f32 {
    let scatter = 5.0 * (2.0 / (averages.max(1) as f32).sqrt()).max(1.0);
    let low = *v.select_nth_unstable_by(v.len() / 5, f32::total_cmp).1;
    (0..3).fold(low + scatter / 5.0, |centre, _| {
        let (sum, count) = v.iter().filter(|x| (**x - centre).abs() < scatter).fold((0.0, 0u32), |(s, n), x| (s + x, n + 1));
        if count == 0 { centre } else { sum / count as f32 }
    })
}

/// 10 log10(p) for positive normal numbers, within 0.0001 dB. The compiler turns it into vector
/// code on every CPU; the library's log10 took 40% of a step.
#[inline]
fn decibels(p: f32) -> f32 {
    const C: [f32; 6] = [1.442_700_3, -0.721_248_7, 0.479_950_96, -0.365_385_98, 0.316_324_17, -0.209_711_49];
    // Split into 2^e * m with m between sqrt(1/2) and sqrt(2).
    let shifted = p.to_bits().wrapping_sub(0x3F35_04F3);
    let e = (shifted as i32 >> 23) as f32;
    let x = f32::from_bits((shifted & 0x007F_FFFF) + 0x3F35_04F3) - 1.0;
    let series = ((((C[5] * x + C[4]) * x + C[3]) * x + C[2]) * x + C[1]) * x + C[0];
    std::f32::consts::LOG10_2 * 10.0 * (e + x * series)
}

fn median(v: &mut [f32]) -> f32 {
    let (half, odd) = (v.len() / 2, v.len() % 2 == 1);
    let (below, &mut upper, _) = v.select_nth_unstable_by(half, f32::total_cmp);
    if odd {
        return upper;
    }
    let lower = below.iter().copied().fold(f32::MIN, f32::max);
    (lower + upper) / 2.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_match_the_page() {
        let p = Plan::new(1024, 40_000_000, 35_000_000, 2e6);
        assert_eq!((p.fft_size, p.bin_hz, p.keep, p.shift), (2048, 19531.25, 1792, 51));
        let p = Plan::new(1024, 80_000_000, 45_000_000, 2e6);
        assert_eq!((p.fft_size, p.bin_hz, p.keep), (4096, 19531.25, 2304));
        for fft in 16..=4096 {
            for (rate, span) in [(40_000_000, 35_000_000), (80_000_000, 45_000_000)] {
                let p = Plan::new(fft, rate, span, 2e6);
                assert!(p.keep > 0 && p.shift >= 0 && p.keep / 2 + (p.shift as usize) < p.fft_size / 2);
                // The two passes' notches must not overlap, or one would be filled from the other.
                assert!(p.shift > p.guard(), "{fft}");
            }
        }
    }

    #[test]
    fn fast_decibels() {
        let mut p = 1e-20f32;
        while p < 1e6 {
            assert!((decibels(p) as f64 - 10.0 * (p as f64).log10()).abs() < 1.5e-4, "{p}");
            p *= 1.0007;
        }
    }

    #[test]
    fn medians() {
        assert_eq!(median(&mut [3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(&mut [4.0, 1.0, 2.0, 3.0]), 2.5);
    }

    #[test]
    fn a_tone_keeps_its_level_and_place() {
        let plan = Plan::new(1024, 40_000_000, 35_000_000, 2e6);
        let tone: Vec<Iq> = (0..16384)
            .map(|i| {
                let a = std::f64::consts::TAU * 0.125 * i as f64; // 5 MHz above the tuned frequency
                [(4096.0 * a.cos()) as i16, (4096.0 * a.sin()) as i16]
            })
            .collect();
        let mut dsp = Dsp::new(0);
        for shift in [plan.shift, -plan.shift] {
            let message = dsp.sweep_row(&plan, &tone, 5.8e9, shift, true, true).unwrap().to_vec();
            let first = u64::from_le_bytes(message[..8].try_into().unwrap()) as f64;
            let row: Vec<f32> = message[8..].chunks(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect();
            let peak = (0..row.len()).max_by(|&a, &b| row[a].total_cmp(&row[b])).unwrap();
            let hz = first + peak as f64 * plan.bin_hz;
            assert!((hz - (5.805e9 + shift as f64 * plan.bin_hz)).abs() < plan.bin_hz, "{hz}");
            // -6 dBFS, -6 dB for the Hann window, and BrowSDR's reference-size offset.
            let expected = -12.04 + 10.0 * (1024f32 / 65536.0).log10();
            assert!((row[peak] - expected).abs() < 0.1, "{}", row[peak]);
        }
    }
}
