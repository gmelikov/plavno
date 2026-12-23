// Keep stderr quiet while the terminal is in raw mode.
use std::{
    collections::VecDeque,
    sync::{LazyLock, Mutex},
    time::Instant,
};

struct Timeline {
    start: Instant,
    events: VecDeque<String>,
}

static TIMELINE: LazyLock<Option<Mutex<Timeline>>> = LazyLock::new(|| {
    (std::env::var("PLAVNO_TIMINGS").as_deref() == Ok("1")).then(|| {
        Mutex::new(Timeline {
            start: Instant::now(),
            events: VecDeque::new(),
        })
    })
});

pub fn mark(serial: u64, stage: &'static str) {
    record(serial, stage, None);
}

pub fn record(serial: u64, stage: &'static str, wait_ms: Option<u128>) {
    if let Some(log) = &*TIMELINE {
        let mut log = log.lock().unwrap();
        if log.events.len() >= 64 {
            log.events.pop_front();
        }
        let ms = log.start.elapsed().as_millis();
        let wait = wait_ms.map_or_else(String::new, |n| format!(" (wait {n} ms)"));
        log.events
            .push_back(format!("{ms:>8} ms  #{serial}  {stage}{wait}"));
    }
}

pub fn report() {
    if let Some(log) = &*TIMELINE {
        for line in &log.lock().unwrap().events {
            eprintln!("{line}");
        }
    }
}
