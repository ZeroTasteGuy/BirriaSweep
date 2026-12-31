//! How far the raw samples fill the stick's range. The page's automatic gain works from this: a
//! spectrum doesn't show clipping, only its consequences.

use crate::ring::Iq;
use serde_json::json;

const FULL_SCALE: f64 = 8192.0; // 14-bit samples
/// Samples at least this large count as clipped: the largest is 8191.
const CLIPPED: u16 = 8190;
/// Of every `EVERY` samples `LOOK` are looked at. That finds any burst longer than 3 us and costs
/// a Raspberry Pi next to nothing.
const EVERY: usize = 256;
const LOOK: usize = 64;
/// One message covers this long, so the 100 video frames a second of HDZero are always in it.
const REPORT_NS: i64 = 200_000_000;

#[derive(Default)]
pub struct Meter {
    /// Time of the first samples since the last message; 0 = none yet.
    since: i64,
    samples: u64,
    clipped: u64,
    peak: u16,
    power: u64,
}

impl Meter {
    /// Take in the samples of one step or row. Returns a message for the page when one is due.
    pub fn add(&mut self, iq: &[Iq], now: i64) -> Option<String> {
        if self.since == 0 {
            self.since = now;
        }
        for part in iq.chunks(EVERY) {
            let part = &part[..part.len().min(LOOK)];
            let (mut peak, mut power, mut clipped) = (0u16, 0u64, 0u32);
            for s in part {
                let (i, q) = (s[0].unsigned_abs(), s[1].unsigned_abs());
                let largest = i.max(q);
                peak = peak.max(largest);
                clipped += (largest >= CLIPPED) as u32;
                power += (i as u64).pow(2) + (q as u64).pow(2);
            }
            self.samples += part.len() as u64;
            self.peak = self.peak.max(peak);
            self.power += power;
            self.clipped += clipped as u64;
        }
        if now - self.since < REPORT_NS || self.samples == 0 {
            return None;
        }
        let done = std::mem::take(self);
        let db = |ratio: f64| (200.0 * ratio.max(1e-10).log10()).round() / 10.0;
        let rms = (done.power as f64 / (2 * done.samples) as f64).sqrt(); // per component, like the peak
        Some(
            json!({
                "type": "level",
                "peakDbfs": db(done.peak as f64 / FULL_SCALE),
                "rmsDbfs": db(rms / FULL_SCALE),
                "clippedFraction": done.clipped as f64 / done.samples as f64,
                "samples": done.samples,
                "ms": (now - done.since) / 1_000_000,
            })
            .to_string(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn level(iq: &[Iq]) -> Value {
        let mut meter = Meter::default();
        assert!(meter.add(iq, 1).is_none());
        serde_json::from_str(&meter.add(iq, 1 + REPORT_NS).expect("due")).unwrap()
    }

    #[test]
    fn reports_peak_rms_and_clipping() {
        let half = level(&vec![[4096, -4096]; 16384]);
        assert_eq!((half["peakDbfs"].as_f64(), half["rmsDbfs"].as_f64()), (Some(-6.0), Some(-6.0)));
        assert_eq!(half["clippedFraction"], 0.0);
        let full = level(&vec![[-8192, 0]; 16384]);
        assert_eq!((full["peakDbfs"].as_f64(), full["clippedFraction"].as_f64()), (Some(0.0), Some(1.0)));
    }

    #[test]
    fn finds_a_short_burst_and_starts_afresh() {
        let mut iq = vec![[8, 8]; 16384];
        iq[5000..5400].fill([8191, 0]); // 5 us at 80 MS/s
        let mut meter = Meter::default();
        meter.add(&iq, 1);
        assert!(meter.add(&iq, 1 + REPORT_NS).unwrap().contains("\"peakDbfs\":-0.0"));
        meter.add(&[[8, 8]; 2048], 2 * REPORT_NS);
        assert!(meter.add(&[[8, 8]; 2048], 3 * REPORT_NS).unwrap().contains("\"peakDbfs\":-60.2"));
    }
}
