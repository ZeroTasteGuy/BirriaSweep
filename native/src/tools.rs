//! Measurements that need no page: `--bench` and `--probe-settle`, and the hidden `--dsp` used by
//! tests/compare_with_python.py.

use crate::driver::{error, Result};
use crate::log::log;
use crate::dsp::{Detector, Dsp, Plan};
use crate::ring::{Iq, Wait};
use crate::session::{Config, Session, Sink};
use crate::stick::{lock, Stick};
use crate::sys::{now_ns, stopping};
use rustfft::{num_complex::Complex32, FftPlanner};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct Rows {
    count: u64,
    sweeps: u64,
    last_hz: u64,
    /// Per step: how many rows, and the sum of their powers per bin.
    sums: BTreeMap<u64, (u64, Vec<f64>)>,
    error: Option<String>,
}

#[derive(Default)]
struct BenchSink {
    rows: Mutex<Rows>,
    closed: AtomicBool,
}

impl Sink for BenchSink {
    fn binary(&self, data: &[u8]) -> io::Result<()> {
        let hz = u64::from_le_bytes(data[..8].try_into().unwrap());
        let mut rows = lock(&self.rows);
        rows.count += 1;
        rows.sweeps += (hz <= rows.last_hz) as u64;
        rows.last_hz = hz;
        let bins = data[8..].chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap()));
        let entry = rows.sums.entry(hz).or_insert_with(|| (0, vec![0.0; data.len() / 4 - 2]));
        entry.0 += 1;
        for (sum, db) in entry.1.iter_mut().zip(bins) {
            *sum += 10f32.powf(db / 10.0) as f64;
        }
        Ok(())
    }

    fn text(&self, text: &str) -> io::Result<()> {
        if !text.contains("\"error\"") {
            return Ok(()); // the rate report
        }
        lock(&self.rows).error = Some(text.to_owned());
        self.closed.store(true, Ordering::Release);
        Ok(())
    }

    fn is_open(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }
}

/// Sweep without a page for `seconds`, then print one JSON line with the result.
pub fn bench(stick: &'static Stick, config: &Config, range: (i64, i64), fft: i64, seconds: f64, csv: Option<&Path>) -> Result<()> {
    let sink = Arc::new(BenchSink::default());
    let config = Config { max_sweeps: 0.0, ..config.clone() }; // count every sweep
    let session = Session::new(stick, config, sink.clone());
    session.sweep(range.0, range.1, fft)?;
    let thread = {
        let session = session.clone();
        std::thread::spawn(move || session.run())
    };
    let begun = now_ns();
    while now_ns() - begun < (seconds * 1e9) as i64 && !stopping() && sink.is_open() {
        std::thread::sleep(Duration::from_millis(20));
    }
    let elapsed = (now_ns() - begun) as f64 / 1e9;
    sink.closed.store(true, Ordering::Release);
    let _ = thread.join();
    let rows = lock(&sink.rows);
    if let Some(e) = &rows.error {
        return Err(error(e.clone()));
    }
    // Noise floor: the median bin of the averaged spectrum.
    let mut levels: Vec<f64> = rows.sums.values().flat_map(|(n, s)| s.iter().map(|p| 10.0 * (p / *n as f64).log10())).collect();
    levels.sort_by(f64::total_cmp);
    log!(
        "{}",
        serde_json::json!({
            "range_mhz": [range.0, range.1], "seconds": (elapsed * 10.0).round() / 10.0,
            "sweeps_per_s": (rows.sweeps as f64 / elapsed * 100.0).round() / 100.0,
            "ms_per_step": (elapsed * 1e6 / rows.count.max(1) as f64).round() / 1e3,
            "rows": rows.count, "steps_per_sweep": rows.sums.len(),
            "restarts": stick.restarts.load(Ordering::Relaxed),
            "median_db": levels.get(levels.len() / 2), "max_db": levels.last(),
        })
    );
    if let Some(path) = csv {
        let bin_hz = 20e6 / fft.clamp(16, 4096) as f64;
        let mut text = String::from("hz,mean_db\n");
        for (hz, (n, sums)) in &rows.sums {
            for (i, p) in sums.iter().enumerate() {
                text += &format!("{:.0},{:.2}\n", *hz as f64 + i as f64 * bin_hz, 10.0 * (p / *n as f64).log10());
            }
        }
        std::fs::write(path, text).map_err(|e| error(format!("{}: {e}", path.display())))?;
    }
    Ok(())
}

/// How long after a retune the samples are usable: hop between two frequencies many times and
/// compare the spectrum of each 12.8 us slice with that of a late, settled part. Time 0 is where
/// the bridge puts the retune in the sample stream; --settle-us must reach past the last bad slice.
pub fn probe_settle(stick: &'static Stick, rate: u32, a: u64, b: u64, hops: u32) -> Result<()> {
    const SLICE: usize = 512;
    const GROUP: usize = SLICE / 8; // spectra are compared in 8 bands
    let (before, after) = (rate as usize / 5000, rate as usize / 1000); // 0.2 ms, 1 ms
    let slices = (before + after) / SLICE;
    let mut iq: Vec<Iq> = vec![[0; 2]; slices * SLICE];
    let fft = FftPlanner::<f32>::new().plan_fft_forward(SLICE);
    let mut power = vec![[0f64; 8]; slices];
    let mut used = 0;
    for hop in 0..hops * 2 {
        if stopping() {
            return Ok(());
        }
        let target = if hop % 2 == 0 { a } else { b };
        let start = stick.tune(target)?.saturating_sub(before as u64);
        let ready = stick.ring.wait(start, iq.len(), 1000, stopping);
        if ready != Wait::Ready || !stick.ring.copy(start, &mut iq) {
            continue;
        }
        if hop % 2 == 0 {
            continue; // look at arrivals on b only
        }
        used += 1;
        for (sum, slice) in power.iter_mut().zip(iq.chunks_exact(SLICE)) {
            let mut x: Vec<_> = slice.iter().map(|s| Complex32::new(s[0] as f32, s[1] as f32)).collect();
            fft.process(&mut x);
            for (band, part) in sum.iter_mut().zip(x.chunks(GROUP)) {
                *band += part.iter().map(|v| v.norm_sqr() as f64).sum::<f64>();
            }
        }
    }
    if used == 0 {
        return Err(error("no usable hops"));
    }
    let settled = &power[slices * 2 / 3..];
    let reference: Vec<f64> = (0..8).map(|i| settled.iter().map(|p| p[i]).sum::<f64>() / settled.len() as f64).collect();
    let slice_us = SLICE as f64 / rate as f64 * 1e6;
    let mut last_bad = None;
    log!("{used} hops from {:.1} to {:.1} MHz; worst band against the settled spectrum:", a as f64 / 1e6, b as f64 / 1e6);
    for (i, p) in power.iter().enumerate() {
        let at = (i * SLICE) as f64 / rate as f64 * 1e6 - before as f64 / rate as f64 * 1e6;
        let worst = p.iter().zip(&reference).map(|(p, r)| 10.0 * (p / r).log10()).fold(0f64, |w, d| if d.abs() > w.abs() { d } else { w });
        if worst.abs() > 1.0 {
            last_bad = Some(at + slice_us);
        }
        if at < 400.0 {
            log!("{at:8.1} us  {worst:+6.1} dB");
        }
    }
    match last_bad {
        Some(us) => log!("last slice off by more than 1 dB ends {us:.0} us after the retune"),
        None => log!("no slice was off by more than 1 dB"),
    }
    Ok(())
}

/// Rows for given samples, without a stick: a JSON header line on stdin, then int16 I/Q per step.
/// Prints each message with its length in front.
pub fn dsp() -> io::Result<()> {
    let mut input = Vec::new();
    io::stdin().read_to_end(&mut input)?;
    let line = input.iter().position(|b| *b == b'\n').ok_or(io::ErrorKind::InvalidData)?;
    let header: serde_json::Value = serde_json::from_slice(&input[..line])?;
    let get = |v: &serde_json::Value, k: &str| v[k].as_f64().unwrap_or(0.0);
    let rate = get(&header, "rate") as u32;
    let mut plan = Plan::new(get(&header, "fft") as usize, rate, get(&header, "span") as u32, get(&header, "dc_offset"));
    let mut dsp = Dsp::new(get(&header, "flat_steps") as usize);
    if header["like_python"] == true {
        plan.hop = plan.fft_size;
        dsp.live_join = 0.0;
    }
    let samples: Vec<Iq> = input[line + 1..].chunks_exact(4).map(|b| [i16::from_le_bytes([b[0], b[1]]), i16::from_le_bytes([b[2], b[3]])]).collect();
    let mut rest = &samples[..];
    let mut out = io::stdout().lock();
    for step in header["steps"].as_array().ok_or(io::ErrorKind::InvalidData)? {
        let (iq, next) = rest.split_at(get(step, "samples") as usize);
        rest = next;
        let (centre, side) = (get(step, "centre"), get(step, "side") as i64);
        let detector = if step["detector"] == "peak" { Detector::Peak } else { Detector::Mean };
        let message = match step["kind"].as_str() {
            Some("live") => {
                let offset = (get(&header, "dc_offset") * iq.len() as f64 / rate as f64).round_ties_even() as i64;
                dsp.live(iq, rate, centre as i64, side, offset)
            }
            Some("watch") => {
                if step["turn"] == true {
                    dsp.new_turn(side * plan.shift);
                }
                dsp.watch_row(&plan, iq, centre, side * plan.shift, detector)
            }
            _ => dsp.sweep_row(&plan, iq, centre, side * plan.shift, header["learn"] != false, step["hold"] != true).unwrap_or(&[]),
        };
        out.write_all(&(message.len() as u32).to_le_bytes())?;
        out.write_all(message)?;
    }
    Ok(())
}
