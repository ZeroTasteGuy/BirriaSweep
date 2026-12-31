//! The hand-over between the USB reader and everything else.
//!
//! The reader copies samples into a large ring and publishes how far it got: one memcpy and a few
//! atomic stores. It takes no lock, makes no system call and never looks at who is reading. A
//! consumer that falls a whole ring behind finds its window overwritten and drops it.
//!
//! Samples are numbered by a position that only ever grows. A gap in the stream (restart, overrun
//! recovery) moves the position ahead by more than a ring, so every window that was pending across
//! the gap turns out "overwritten" and is dropped too: no window can mix samples from both sides.

use crate::sys::now_ns;
use crate::watch::Watch;
use std::cell::UnsafeCell;
use std::sync::atomic::{fence, AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};

/// Complex samples in the ring: 105 ms at 40 MS/s, 16 MiB.
pub const CAPACITY: u64 = 1 << 22;
/// Step marks waiting for the FFT thread in stick-timed sweeps.
const MARKS: u64 = 256;
/// Clock drift between stick and computer allowed for by the sample clock.
const DRIFT_PPM: i64 = 60;

pub type Iq = [i16; 2];

pub struct Ring {
    data: Box<[UnsafeCell<Iq>]>,
    /// Everything before this position has been written.
    committed: AtomicU64,
    /// Position that a write in progress may reach; readers check it after copying.
    claimed: AtomicU64,
    /// Next `first_sample` expected from the driver, to notice gaps.
    expected: AtomicU64,
    pub gaps: AtomicU64,
    clock: Clock,
    marks: Box<[Mark]>,
    marks_in: AtomicU64,
    marks_out: AtomicU64,
    pub marks_lost: AtomicU64,
    /// Notes delays, for the log.
    pub watch: Watch,
}

#[derive(Default)]
struct Mark {
    position: AtomicU64,
    step: AtomicU32,
    retune_us: AtomicU32,
}

// SAFETY: `data` is written only by the one driver thread. Readers copy out of it and then check
// `claimed`; a copy that could have raced with the writer is thrown away.
unsafe impl Sync for Ring {}
unsafe impl Send for Ring {}

/// Maps host time to stream position.
///
/// Samples reach the host in USB transfers of up to 0.8 ms, so "samples received so far" lags
/// behind what the stick has captured. The offset kept here is the smallest (arrival time - sample
/// time) seen: the delivery with the least delay. It may rise only as fast as the two crystals can
/// drift apart, so a busy period can't pull it off.
struct Clock {
    rate: i64,
    /// Written only by the stream thread. UNSET until deliveries have been watched for a while.
    offset: AtomicI64,
    updated: AtomicI64,
    /// Smallest offset seen in the trial that is running (UNSET if none), and when it began.
    trial: AtomicI64,
    trial_since: AtomicI64,
    /// Asks the stream thread to start over; readers see no time meanwhile.
    stale: AtomicBool,
    /// Samples may have been dropped unnoticed: find the offset anew in a trial. Until that ends
    /// the old one stays in use.
    shifted: AtomicBool,
}

const UNSET: i64 = i64::MAX;
/// Deliveries are watched this long before the clock is used: the first ones may be late.
const TRIAL_NS: i64 = 5_000_000;

impl Clock {
    fn sample_ns(&self, position: u64) -> i64 {
        let (p, r) = (position as i64, self.rate);
        p / r * 1_000_000_000 + p % r * 1_000_000_000 / r
    }

    fn reset(&self) {
        self.stale.store(true, Ordering::Release);
    }

    fn get(&self) -> Option<i64> {
        if self.stale.load(Ordering::Acquire) {
            return None;
        }
        Some(self.offset.load(Ordering::Acquire)).filter(|o| *o != UNSET)
    }

    fn arrived(&self, position: u64, now: i64) {
        let seen = now - self.sample_ns(position);
        if self.stale.load(Ordering::Relaxed) {
            self.offset.store(UNSET, Ordering::Relaxed);
            self.trial.store(UNSET, Ordering::Relaxed);
            self.stale.store(false, Ordering::Release);
        }
        let old = self.offset.load(Ordering::Relaxed);
        if self.trial.load(Ordering::Relaxed) == UNSET && (old == UNSET || self.shifted.swap(false, Ordering::AcqRel)) {
            self.trial.store(seen, Ordering::Relaxed);
            self.trial_since.store(now, Ordering::Relaxed);
        }
        let trial = self.trial.load(Ordering::Relaxed);
        if trial != UNSET {
            let best = seen.min(trial);
            if now - self.trial_since.load(Ordering::Relaxed) >= TRIAL_NS {
                self.trial.store(UNSET, Ordering::Relaxed);
                self.updated.store(now, Ordering::Relaxed);
                self.offset.store(best, Ordering::Release);
                return;
            }
            self.trial.store(best, Ordering::Relaxed);
            if old == UNSET {
                return;
            }
        }
        // Advance in whole milliseconds so that the rounding doesn't lose the drift.
        let ms = (now - self.updated.load(Ordering::Relaxed)) / 1_000_000;
        if ms > 0 {
            self.updated.store(now, Ordering::Relaxed);
            self.offset.store(seen.min(old + ms * DRIFT_PPM), Ordering::Release);
        } else if seen < old {
            self.offset.store(seen, Ordering::Release);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Wait {
    Ready,
    /// The window was overwritten, or a gap in the stream fell into it.
    Lost,
    Timeout,
}

impl Ring {
    pub fn new(rate: u32) -> Self {
        Ring {
            // Written once here, so no page fault happens on the USB thread later.
            data: (0..CAPACITY).map(|i| UnsafeCell::new([(i & 1) as i16; 2])).collect(),
            committed: AtomicU64::new(0),
            claimed: AtomicU64::new(0),
            expected: AtomicU64::new(0),
            gaps: AtomicU64::new(0),
            clock: Clock {
                rate: rate as i64,
                offset: AtomicI64::new(UNSET),
                updated: AtomicI64::new(0),
                trial: AtomicI64::new(UNSET),
                trial_since: AtomicI64::new(0),
                stale: AtomicBool::new(true),
                shifted: AtomicBool::new(false),
            },
            marks: (0..MARKS).map(|_| Mark::default()).collect(),
            marks_in: AtomicU64::new(0),
            marks_out: AtomicU64::new(0),
            marks_lost: AtomicU64::new(0),
            watch: Watch::default(),
        }
    }

    // ---- writer side: only the driver's stream thread, or another thread while it is not running

    /// Copy `count` samples in and return the position of the first. Never waits.
    ///
    /// # Safety
    /// `iq` must point to `count` I/Q pairs, and there must be only one writer at a time.
    unsafe fn write(&self, iq: *const i16, count: usize) -> u64 {
        let count = count.min(CAPACITY as usize / 4);
        let start = self.committed.load(Ordering::Relaxed);
        self.claimed.store(start + count as u64, Ordering::Relaxed);
        fence(Ordering::Release); // a reader that sees any new sample also sees the claim
        let at = (start % CAPACITY) as usize;
        let head = count.min(CAPACITY as usize - at);
        let base = self.data.as_ptr() as *mut Iq;
        std::ptr::copy_nonoverlapping(iq as *const Iq, base.add(at), head);
        std::ptr::copy_nonoverlapping((iq as *const Iq).add(head), base, count - head);
        self.committed.store(start + count as u64, Ordering::Release);
        start
    }

    /// Continuous stream delivery. `first` is the driver's own sample number.
    ///
    /// # Safety
    /// As for `write`.
    pub unsafe fn stream(&self, iq: *const i16, count: usize, first: u64) {
        let now = now_ns();
        self.watch.arrived(now);
        if first != self.expected.load(Ordering::Relaxed) {
            self.gap();
        }
        self.expected.store(first + count as u64, Ordering::Relaxed);
        let start = self.write(iq, count);
        self.clock.arrived(start + count as u64, now);
    }

    /// One complete step of a sweep that the stick times itself.
    ///
    /// # Safety
    /// As for `write`.
    pub unsafe fn step(&self, iq: *const i16, count: usize, step: u32, retune_us: u32) {
        self.watch.arrived(now_ns());
        let n = self.marks_in.load(Ordering::Relaxed);
        if n - self.marks_out.load(Ordering::Acquire) >= MARKS {
            self.marks_lost.fetch_add(1, Ordering::Relaxed); // the FFT thread is far behind
            return;
        }
        let position = self.write(iq, count);
        let mark = &self.marks[(n % MARKS) as usize];
        mark.position.store(position, Ordering::Relaxed);
        mark.step.store(step, Ordering::Relaxed);
        mark.retune_us.store(retune_us, Ordering::Relaxed);
        self.marks_in.store(n + 1, Ordering::Release);
    }

    /// The samples that follow don't continue the ones before: invalidate every open window.
    pub fn gap(&self) {
        let next = self.committed.load(Ordering::Relaxed) + 2 * CAPACITY;
        self.claimed.store(next, Ordering::Release);
        self.committed.store(next, Ordering::Release);
        self.clock.reset();
        self.gaps.fetch_add(1, Ordering::Relaxed);
    }

    /// A new stream numbers its samples from 0 again. Call while no stream is running.
    pub fn restart(&self) {
        self.gap();
        self.watch.restart();
        self.expected.store(0, Ordering::Relaxed);
    }

    // ---- reader side

    pub fn rate(&self) -> i64 {
        self.clock.rate
    }

    pub fn position(&self) -> u64 {
        self.committed.load(Ordering::Acquire)
    }

    /// Position the stick is capturing at host time `ns`; None before the first samples.
    pub fn position_at(&self, ns: i64) -> Option<u64> {
        let offset = self.clock.get()?;
        let (t, r) = ((ns - offset).max(0), self.clock.rate);
        let p = t / 1_000_000_000 * r + t % 1_000_000_000 * r / 1_000_000_000;
        Some((p as u64).max(self.position()))
    }

    /// Host time by which the stick has captured everything before `position`.
    pub fn time_of(&self, position: u64) -> Option<i64> {
        Some(self.clock.get()? + self.clock.sample_ns(position))
    }

    /// Call after a retune or gain change that may have paused the stick's samples (80 MS/s). The
    /// driver doesn't count what it dropped, so a position now stands for a later time. The clock
    /// follows within milliseconds. Meanwhile `position_at` is too high, by what was dropped, so a
    /// window that starts there is still clean, and `time_of` too early.
    pub fn may_have_dropped(&self) {
        self.clock.shifted.store(true, Ordering::Release);
    }

    /// While the stick times a sweep the positions don't follow its clock. Call after starting
    /// and after stopping one.
    pub fn reset_clock(&self) {
        self.clock.reset();
    }

    /// Wait until the window [start, start + count) has arrived. Polls with short sleeps instead
    /// of being woken, so the USB thread never spends a system call on its readers.
    pub fn wait(&self, start: u64, count: usize, timeout_ms: i64, cancelled: impl Fn() -> bool) -> Wait {
        let end = start + count as u64;
        let deadline = now_ns() + timeout_ms * 1_000_000;
        while self.position() < end {
            if now_ns() > deadline || cancelled() {
                return Wait::Timeout;
            }
            std::thread::sleep(std::time::Duration::from_micros(100));
        }
        if self.intact(start) { Wait::Ready } else { Wait::Lost }
    }

    fn intact(&self, start: u64) -> bool {
        self.claimed.load(Ordering::Relaxed) <= start + CAPACITY
    }

    /// Copy a window out; false if it is no longer (or was never fully) there.
    #[must_use]
    pub fn copy(&self, start: u64, out: &mut [Iq]) -> bool {
        if start + out.len() as u64 > self.position() || !self.intact(start) {
            return false;
        }
        let at = (start % CAPACITY) as usize;
        let head = out.len().min(CAPACITY as usize - at);
        // SAFETY: in bounds (out is far smaller than the ring). A racing write is detected below
        // and the copy discarded, as in a sequence lock.
        unsafe {
            let base = self.data.as_ptr() as *const Iq;
            std::ptr::copy_nonoverlapping(base.add(at), out.as_mut_ptr(), head);
            std::ptr::copy_nonoverlapping(base, out.as_mut_ptr().add(head), out.len() - head);
        }
        fence(Ordering::Acquire);
        self.intact(start)
    }

    /// Next step of a stick-timed sweep: (position, step index, retune time in microseconds).
    /// One consumer at a time.
    pub fn next_step(&self) -> Option<(u64, u32, u32)> {
        let mut n = self.marks_out.load(Ordering::Relaxed);
        let newest = self.marks_in.load(Ordering::Acquire);
        if n == newest {
            return None;
        }
        // A computer that is too slow has to skip steps. Falling further and further behind would
        // end where every step is overwritten just before its turn, and nothing gets through.
        if newest - n > MARKS / 4 {
            self.marks_lost.fetch_add(newest - 1 - n, Ordering::Relaxed);
            n = newest - 1;
        }
        let mark = &self.marks[(n % MARKS) as usize];
        let found = (
            mark.position.load(Ordering::Relaxed),
            mark.step.load(Ordering::Relaxed),
            mark.retune_us.load(Ordering::Relaxed),
        );
        self.marks_out.store(n + 1, Ordering::Release);
        Some(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn feed(ring: &Ring, first: u64, n: usize) {
        let block: Vec<Iq> = (0..n as u64).map(|i| [((first + i) % 8191) as i16, 7]).collect();
        unsafe { ring.stream(block.as_ptr().cast(), n, first) };
    }

    #[test]
    fn windows_survive_the_wrap() {
        let ring = Ring::new(40_000_000);
        let mut n = 0;
        while n < CAPACITY + 10_000 {
            feed(&ring, n, 2048);
            n += 2048;
        }
        let start = CAPACITY - 1000;
        let mut out = vec![[0; 2]; 4096];
        assert!(ring.copy(start, &mut out));
        assert!(out.iter().enumerate().all(|(i, s)| s[0] as u64 == (start + i as u64) % 8191));
        assert!(!ring.copy(0, &mut out), "overwritten");
        assert!(!ring.copy(n - 10, &mut out), "not there yet");
    }

    #[test]
    fn a_slow_reader_skips_ahead() {
        let ring = Ring::new(80_000_000);
        let block = vec![[1i16; 2]; 32768];
        let mut out = block.clone();
        let mut good = 0;
        for i in 0..2000u32 {
            unsafe { ring.step(block.as_ptr().cast(), block.len(), i % 9, 0) };
            if i % 2 == 0 {
                let (position, ..) = ring.next_step().unwrap(); // half as fast as the stick
                good += ring.copy(position, &mut out) as u32;
            }
        }
        assert_eq!(good, 1000);
    }

    #[test]
    fn a_gap_drops_open_windows() {
        let ring = Ring::new(40_000_000);
        feed(&ring, 0, 4096);
        assert_eq!(ring.wait(0, 4096, 10, || false), Wait::Ready);
        feed(&ring, 9000, 4096); // the driver skipped samples
        assert_eq!(ring.wait(2048, 4096, 10, || false), Wait::Lost);
        assert_eq!(ring.gaps.load(Ordering::Relaxed), 1);
        let p = ring.position();
        let mut out = vec![[0; 2]; 4096];
        assert!(ring.copy(p - 4096, &mut out));
        assert_eq!(out[0][0], (9000 % 8191) as i16);
    }

    #[test]
    fn the_clock_ignores_late_deliveries() {
        let ring = Ring::new(40_000_000);
        let c = &ring.clock;
        for i in 1..1000i64 {
            let late = if i % 10 == 0 { 20_000 } else { 300_000 };
            c.arrived(i as u64 * 16384, i * 409_600 + late);
        }
        let error = ring.time_of(40_000_000).unwrap() - 1_000_000_000 - 20_000;
        assert!((0..1000).contains(&error), "{error}");
    }

    #[test]
    fn the_clock_follows_dropped_samples() {
        let ring = Ring::new(80_000_000);
        let (mut position, mut now) = (0u64, 0i64);
        for i in 1..5000 {
            position += 65536;
            now += 819_200;
            if i % 20 == 0 {
                now += 1_000_000; // a pause that nobody reports
                ring.may_have_dropped();
            }
            ring.clock.arrived(position, now + 50_000 * (i % 3));
        }
        let lag = now - ring.time_of(position).unwrap();
        assert!((-10_000..60_000).contains(&lag), "{lag}");
    }

    #[test]
    fn a_reader_never_sees_a_torn_window() {
        let ring = Arc::new(Ring::new(40_000_000));
        let writer = ring.clone();
        let t = std::thread::spawn(move || {
            let mut n = 0u64;
            while n < 20 * CAPACITY {
                feed(&writer, n, 16384);
                n += 16384;
            }
        });
        let (mut good, mut out) = (0, vec![[0i16; 2]; 16384]);
        while !t.is_finished() {
            // Oldest edge of the ring, where the writer is about to overwrite.
            let start = (ring.position() + 16384).saturating_sub(CAPACITY);
            if ring.copy(start, &mut out) {
                good += 1;
                assert!(out.iter().enumerate().all(|(i, s)| s[0] as u64 == (start + i as u64) % 8191));
            }
        }
        t.join().unwrap();
        assert!(good > 0);
    }
}
