//! Console messages that can't hold anything up. A closed console, a full pipe or text selected in
//! a Windows console window stops a program that prints; here only this thread stops, and lines
//! that find the queue full are dropped.

use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::OnceLock;
use std::time::Duration;

static QUEUED: AtomicU64 = AtomicU64::new(0);
static WRITTEN: AtomicU64 = AtomicU64::new(0);

pub fn line(text: String) {
    static QUEUE: OnceLock<Option<SyncSender<String>>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (sender, lines) = sync_channel::<String>(256);
        let thread = std::thread::Builder::new().name("log".into()).spawn(move || {
            for text in lines {
                let mut out = std::io::stdout();
                let _ = writeln!(out, "{text}").and_then(|()| out.flush());
                WRITTEN.fetch_add(1, Ordering::Release);
            }
        });
        thread.ok().map(|_| sender)
    });
    if queue.as_ref().is_some_and(|q| q.try_send(text).is_ok()) {
        QUEUED.fetch_add(1, Ordering::Release);
    }
}

/// Before the program ends: give the last lines half a second.
pub fn flush() {
    for _ in 0..50 {
        if WRITTEN.load(Ordering::Acquire) >= QUEUED.load(Ordering::Acquire) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

macro_rules! log {
    ($($arg:tt)*) => { $crate::log::line(format!($($arg)*)) };
}
pub(crate) use log;
