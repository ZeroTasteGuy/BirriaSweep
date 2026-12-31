//! Evidence for the log when the stream stops: was this computer late, or did the samples just
//! end? The stick's own buffer lasts under a millisecond and the driver's USB requests for some
//! 50 ms at 80 MS/s, so a program that is held up for longer loses the stream.

use crate::sys::{self, now_ns};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};
use std::time::Duration;

const MS: i64 = 1_000_000;
const TICK: i64 = 5 * MS;
const WORTH_NOTING: i64 = 10 * MS;
/// How far before the last samples a delay still counts.
const BEFORE: i64 = 1000 * MS;

/// The latest delays: when each ended and how long it was. One writer.
#[derive(Default)]
struct Delays {
    count: AtomicU64,
    list: [(AtomicI64, AtomicI64); 32],
}

impl Delays {
    fn add(&self, end: i64, length: i64) {
        let n = self.count.fetch_add(1, Relaxed);
        let slot = &self.list[n as usize % self.list.len()];
        slot.0.store(end, Relaxed);
        slot.1.store(length, Relaxed);
    }

    /// The longest that ended in this period: (end, length).
    fn longest(&self, from: i64, to: i64) -> Option<(i64, i64)> {
        let all = self.list.iter().map(|d| (d.0.load(Relaxed), d.1.load(Relaxed)));
        all.filter(|d| d.1 > 0 && (from..=to).contains(&d.0)).max_by_key(|d| d.1)
    }
}

#[derive(Default)]
pub struct Watch {
    last: AtomicI64,
    /// Pauses between two deliveries.
    pauses: Delays,
    /// How much too late a thread with the USB reader's priority woke up.
    late: Delays,
}

impl Watch {
    /// Samples have arrived. Called for every delivery, so it must stay cheap.
    pub fn arrived(&self, now: i64) {
        let last = self.last.swap(now, Relaxed);
        if last != 0 && now - last >= WORTH_NOTING {
            self.pauses.add(now, now - last);
        }
    }

    /// The next delivery belongs to a new stream.
    pub fn restart(&self) {
        self.last.store(0, Relaxed);
    }

    /// Runs for the life of the process.
    pub fn check_punctuality(&self) {
        sys::raise_priority(1);
        loop {
            let due = now_ns() + TICK;
            std::thread::sleep(Duration::from_nanos(TICK as u64));
            let now = now_ns();
            if now - due >= WORTH_NOTING {
                self.late.add(now, now - due);
            }
        }
    }

    /// What happened around a stop that the driver reported at `ended`.
    pub fn report(&self, ended: i64) -> String {
        let last = self.last.load(Relaxed);
        if last == 0 {
            return "no samples had arrived".into();
        }
        let ms = |ns: i64| ns as f64 / MS as f64;
        let mut text = format!("last samples {:.0} ms before the driver gave up", ms(ended - last));
        if let Some((end, length)) = self.pauses.longest(last - BEFORE, last) {
            text += &format!("; before that a pause of {:.0} ms, over {:.0} ms before the last samples", ms(length), ms(last - end));
        }
        text += &match self.late.longest(last - BEFORE, ended) {
            Some((end, length)) => {
                let (when, side) = if end <= last { (last - end, "before") } else { (end - last, "after") };
                format!("; the computer held this program up for {:.0} ms until {:.0} ms {side} the last samples", ms(length), ms(when))
            }
            None => "; this program was never held up for 10 ms, which points to the stick or the USB side".into(),
        };
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_a_late_computer_from_a_silent_stick() {
        let watch = Watch::default();
        assert_eq!(watch.report(5), "no samples had arrived");
        for i in 1..3000 {
            watch.arrived(i * MS);
        }
        assert!(watch.report(3249 * MS).starts_with("last samples 250 ms before") && watch.report(3249 * MS).contains("never held up"));
        watch.late.add(1500 * MS, 80 * MS); // long before
        assert!(watch.report(3249 * MS).contains("never held up"));
        watch.late.add(3060 * MS, 70 * MS);
        watch.arrived(3061 * MS);
        let text = watch.report(3300 * MS);
        assert!(text.contains("a pause of 62 ms") && text.contains("up for 70 ms until 1 ms before the last"), "{text}");
    }
}
