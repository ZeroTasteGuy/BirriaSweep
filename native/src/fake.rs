//! A stick made of software, for tests and benchmarks without hardware.
//!
//! It imitates what makes the real one hard to drive fast: samples are made in real time but
//! arrive in whole USB transfers, a retune takes time, and what is captured during it is garbage.
//! The garbage is loud on purpose: a window that starts too early or ends too late shows up as a
//! raised noise floor.

use crate::driver::{bad_request, error, Driver, Gain, Result};
use crate::ring::{Iq, Ring};
use crate::sys::{now_ns, sleep_until};
use rustfft::{num_complex::Complex32, FftPlanner};
use std::f64::consts::TAU;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;

const TONES: [f64; 3] = [5_695e6, 5_806e6, 5_917e6];
const BURSTS: f64 = 5_800e6; // 50 us every 5 ms
/// Three access points at 2.4 GHz and an ExpressLRS link, whose control packets hop.
const WIFI: [f64; 3] = [2_412e6, 2_437e6, 2_462e6];
const WIFI_HALF_WIDTH_HZ: f64 = 8.5e6;
const HOP_NS: i64 = 2_000_000; // 500 packets a second
const HOP_ON_NS: i64 = 900_000;
const NOTCH_HZ: f64 = 250_000.0;
const NOISE_LEN: usize = 1 << 18;
/// After a retune is reported done, the synthesiser still needs this long.
const SETTLE_NS: i64 = 60_000;
const GARBAGE: f32 = 3000.0;

pub struct Fake {
    pub rate: u32,
    /// Duration of a retune; by default as on the real stick, 0.75 ms from the computer and 0.4 ms
    /// when it sweeps by itself.
    pub retune_us: Option<u32>,
    /// End the stream with an overrun this long after it starts.
    pub overrun_after_ms: Option<u32>,
    pub stick_sweep: bool,
    noise: Vec<Complex32>,
    /// Noise as wide as a Wi-Fi channel, at 1 rms.
    packet: Vec<Complex32>,
    /// The gain as a factor (f32 bits), 1 at the default codes.
    scale: AtomicU32,
    state: Mutex<State>,
    cancel: AtomicBool,
}

#[derive(Default)]
struct State {
    /// (start of the retune, usable from, frequency), in host nanoseconds.
    tunes: Vec<(i64, i64, f64)>,
    sweep: Option<(Vec<u64>, u32, u32)>,
}

impl Fake {
    pub fn new(rate: u32, retune_us: Option<u32>, overrun_after_ms: Option<u32>, stick_sweep: bool) -> Self {
        let noise = noise(rate);
        Fake {
            rate,
            retune_us,
            overrun_after_ms,
            stick_sweep,
            packet: band(&noise, rate, WIFI_HALF_WIDTH_HZ),
            noise,
            scale: AtomicU32::new(1f32.to_bits()),
            state: Mutex::default(),
            cancel: AtomicBool::new(false),
        }
    }

    /// Samples captured from host time `t`, tuned to `center`.
    fn signal(&self, t: i64, center: f64, out: &mut [Iq]) {
        let rate = self.rate as f64;
        let index = (t as f64 * rate / 1e9) as u64;
        let mut x = [Complex32::default(); 256];
        let x = &mut x[..out.len()];
        let at = index as usize % (NOISE_LEN - 256);
        x.copy_from_slice(&self.noise[at..at + x.len()]);
        let in_band = |f: f64| (f - center).abs() < rate / 2.0 && (f - center).abs() > NOTCH_HZ;
        let burst = (index % (rate as u64 / 200)) < rate as u64 / 20_000;
        for f in TONES.into_iter().chain([BURSTS].into_iter().filter(|_| burst)) {
            if in_band(f) {
                let step = (f - center) / rate;
                let phase = (index as f64 * step).fract() * TAU;
                let mut v = Complex32::new(phase.cos() as f32, phase.sin() as f32) * 3000.0;
                let turn = Complex32::new((step * TAU).cos() as f32, (step * TAU).sin() as f32);
                for s in x.iter_mut() {
                    *s += v;
                    v *= turn;
                }
            }
        }
        if center < 4e9 {
            self.crowd(t, center, index, x);
        }
        let scale = f32::from_bits(self.scale.load(Ordering::Relaxed));
        let clipped = |v: f32| (v * scale).clamp(-8192.0, 8191.0) as i16;
        for (o, s) in out.iter_mut().zip(x) {
            *o = [clipped(s.re), clipped(s.im)];
        }
    }

    /// The 2.4 GHz band at host time `t`: packets of very different strength, and a hopping link.
    fn crowd(&self, t: i64, center: f64, index: u64, x: &mut [Complex32]) {
        let rate = self.rate as f64;
        let mut add = |f: f64, amplitude: f32, wide: bool| {
            if (f - center).abs() > rate / 2.0 {
                return;
            }
            let step = (f - center) / rate;
            let phase = (index as f64 * step).fract() * TAU;
            let mut v = Complex32::new(phase.cos() as f32, phase.sin() as f32) * amplitude;
            let turn = Complex32::new((step * TAU).cos() as f32, (step * TAU).sin() as f32);
            let at = index as usize % (NOISE_LEN - 256);
            for (s, p) in x.iter_mut().zip(&self.packet[at..]) {
                *s += if wide { v * p } else { v };
                v *= turn;
            }
        };
        for (i, f) in WIFI.into_iter().enumerate() {
            // Busy and quiet spells of 3 s, packets in slots of 4 ms, from stations near and far.
            let (spell, slot) = (t / 3_000_000_000, t / 4_000_000);
            let busy = 0.01 + 0.5 * chance(spell, i).powi(3);
            let length = 200_000 + (3_000_000.0 * chance(slot, 10 + i)) as i64;
            if chance(slot, 20 + i) < busy && t % 4_000_000 < length {
                let db = 45.0 * chance(slot, 30 + i).powi(2);
                add(f, 25.0 * 10f64.powf(db / 20.0) as f32, true);
            }
        }
        // The link comes and goes, and changes in strength with the quad's position.
        let flight = t / 5_000_000_000;
        if t % HOP_NS < HOP_ON_NS && chance(flight, 41) < 0.6 {
            let amplitude = 100.0 * 10f64.powf(1.5 * chance(flight, 42));
            add(2_400.4e6 + 1e6 * (80.0 * chance(t / HOP_NS, 40)).floor(), amplitude as f32, false);
        }
    }

    fn garbage(&self, t: i64, out: &mut [Iq]) {
        let at = (t as usize / 25) % (NOISE_LEN - 256);
        for (o, s) in out.iter_mut().zip(&self.noise[at..]) {
            *o = [(s.re * GARBAGE / 20.0) as i16, (s.im * GARBAGE / 20.0) as i16];
        }
    }

    fn refuse_while_sweeping(&self) -> Result<()> {
        if self.state.lock().unwrap().sweep.is_some() {
            return Err(error("fake: busy sweeping"));
        }
        Ok(())
    }

    /// The stick steps through its list; only good samples are delivered.
    fn run_step(&self, ring: &'static Ring, t: &mut i64, index: &mut usize, iq: &mut Vec<Iq>) -> bool {
        let Some((list, samples, settle)) = self.state.lock().unwrap().sweep.clone() else { return false };
        let ns = |n: u32| n as i64 * 1_000_000_000 / self.rate as i64;
        *index %= list.len();
        let retune_us = self.retune_us.unwrap_or(400);
        let start = *t + retune_us as i64 * 1000 + ns(settle);
        iq.resize(samples as usize, [0; 2]);
        for (i, part) in iq.chunks_mut(256).enumerate() {
            self.signal(start + ns(i as u32 * 256), list[*index] as f64, part);
        }
        *t = start + ns(samples);
        sleep_until(*t + 60_000);
        // The sweep may have been stopped meanwhile; nothing is delivered after that.
        let state = self.state.lock().unwrap();
        if state.sweep.is_some() {
            // SAFETY: valid buffer, and this is the only thread that writes to the ring.
            unsafe { ring.step(iq.as_ptr().cast(), iq.len(), *index as u32, retune_us) };
        }
        *index += 1;
        true
    }
}

/// A random number from 0 to 1 that is always the same for the same arguments.
fn chance(slot: i64, what: usize) -> f64 {
    let mut x = (slot as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (what as u64 + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    ((x ^ (x >> 31)) >> 11) as f64 / (1u64 << 53) as f64
}

/// The part of `noise` within `half_width` of the middle, at 1 rms.
fn band(noise: &[Complex32], rate: u32, half_width: f64) -> Vec<Complex32> {
    let mut x = noise.to_vec();
    let mut planner = FftPlanner::new();
    planner.plan_fft_forward(NOISE_LEN).process(&mut x);
    let edge = (half_width / rate as f64 * NOISE_LEN as f64) as usize;
    x[edge..NOISE_LEN - edge].fill(Complex32::default());
    planner.plan_fft_inverse(NOISE_LEN).process(&mut x);
    let rms = (x.iter().map(|s| s.norm_sqr()).sum::<f32>() / NOISE_LEN as f32).sqrt();
    x.iter_mut().for_each(|s| *s /= rms);
    x
}

/// Made-up steps: nobody has published what the real codes do in dB.
fn gain_factor([lna, filter, digital]: Gain) -> f32 {
    let db = 8.0 * (lna as f32 - 1.0) + 2.5 * (filter as f32 - 4.0) + digital as f32;
    10f32.powf(db / 20.0)
}

/// Gaussian noise at 20 per component with the stick's DC notch and sagging filter edges.
fn noise(rate: u32) -> Vec<Complex32> {
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut uniform = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as f64 / (1u64 << 53) as f64
    };
    let mut x: Vec<Complex32> = (0..NOISE_LEN)
        .map(|_| {
            let (r, a) = ((-2.0 * (1.0 - uniform()).ln()).sqrt() * 20.0, uniform() * TAU);
            Complex32::new((r * a.cos()) as f32, (r * a.sin()) as f32)
        })
        .collect();
    let mut planner = FftPlanner::new();
    planner.plan_fft_forward(NOISE_LEN).process(&mut x);
    for (i, s) in x.iter_mut().enumerate() {
        let k = if i < NOISE_LEN / 2 { i as f64 } else { i as f64 - NOISE_LEN as f64 };
        let edge = k / (NOISE_LEN / 2) as f64; // -1..1 across the capture
        let gain = if k.abs() * rate as f64 / NOISE_LEN as f64 <= NOTCH_HZ { 0.0 } else { 10f64.powf(-5.0 * edge * edge / 20.0) };
        *s *= (gain / NOISE_LEN as f64) as f32;
    }
    planner.plan_fft_inverse(NOISE_LEN).process(&mut x);
    x
}

impl Driver for Fake {
    fn open(&self, center: u64, gain: Gain) -> Result<()> {
        self.scale.store(gain_factor(gain).to_bits(), Ordering::Relaxed);
        *self.state.lock().unwrap() = State { tunes: vec![(0, 0, center as f64)], sweep: None };
        self.cancel.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn close(&self) -> Result<()> {
        Ok(())
    }

    fn stream(&self, ring: &'static Ring) -> Result<()> {
        // At 80 MS/s the stick sends nothing during a retune, and nobody is told: the samples after
        // it carry on with the numbers of those before.
        let pauses = self.rate == 80_000_000;
        const CHUNK: usize = 16384;
        let transfer = if pauses { 4 * CHUNK } else { CHUNK };
        let ns = |n: usize| n as i64 * 1_000_000_000 / self.rate as i64;
        let started = now_ns();
        let (mut t, mut first, mut index) = (started, 0u64, 0);
        let (mut iq, mut step) = (vec![[0i16; 2]; CHUNK], Vec::new());
        let mut pending: Vec<Iq> = Vec::with_capacity(2 * transfer);
        while !self.cancel.load(Ordering::SeqCst) {
            if self.overrun_after_ms.is_some_and(|ms| now_ns() - started > ms as i64 * 1_000_000) {
                return Err(error("fake overrun (firmware state 9)"));
            }
            if self.run_step(ring, &mut t, &mut index, &mut step) {
                continue;
            }
            index = 0;
            sleep_until(t + ns(CHUNK) + 60_000);
            let tunes = self.state.lock().unwrap().tunes.clone();
            for (i, part) in iq.chunks_mut(256).enumerate() {
                let at = t + ns(i * 256);
                let &(_, good, center) = tunes.iter().rev().find(|x| x.0 <= at + ns(256)).unwrap_or(&tunes[0]);
                if at < good { self.garbage(at, part) } else { self.signal(at, center, part) }
            }
            for (i, packet) in iq.chunks(2048).enumerate() {
                let (from, to) = (t + ns(i * 2048), t + ns((i + 1) * 2048));
                if !(pauses && tunes.iter().any(|x| x.0 < to && x.1 - SETTLE_NS > from)) {
                    pending.extend_from_slice(packet);
                }
            }
            t += ns(CHUNK);
            if pending.len() < transfer {
                continue; // the USB transfer isn't full yet
            }
            for packet in pending[..transfer].chunks(2048) {
                // SAFETY: valid buffer, and this is the only thread that writes to the ring.
                unsafe { ring.stream(packet.as_ptr().cast(), packet.len(), first) };
                first += packet.len() as u64;
            }
            pending.drain(..transfer);
        }
        Ok(())
    }

    fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    fn tune(&self, hz: u64) -> Result<()> {
        if !(4_000_000_000..=8_000_000_000).contains(&hz) && !(2_156_000_000..=2_610_000_000).contains(&hz) {
            return Err(bad_request("fake: frequency not supported"));
        }
        self.refuse_while_sweeping()?;
        let start = now_ns();
        let done = start + self.retune_us.unwrap_or(750) as i64 * 1000;
        {
            let mut state = self.state.lock().unwrap();
            state.tunes.push((start, done + SETTLE_NS, hz as f64));
            if state.tunes.len() > 64 {
                state.tunes.drain(..32);
            }
        }
        sleep_until(done);
        Ok(())
    }

    fn set_gain(&self, gain: Gain) -> Result<()> {
        self.refuse_while_sweeping()?;
        self.scale.store(gain_factor(gain).to_bits(), Ordering::Relaxed);
        Ok(())
    }

    fn can_sweep(&self) -> bool {
        self.stick_sweep
    }

    fn sweep_start(&self, hz: &[u64], samples: u32, settle: u32, _: &'static Ring) -> Result<()> {
        if hz.is_empty() || hz.len() > 64 || samples > 32768 || !(256..=32768).contains(&settle) {
            return Err(bad_request("fake: invalid sweep"));
        }
        self.state.lock().unwrap().sweep = Some((hz.to_vec(), samples, settle));
        Ok(())
    }

    fn sweep_stop(&self) -> Result<()> {
        self.state.lock().unwrap().sweep = None;
        Ok(())
    }
}
