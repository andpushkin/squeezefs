//! Waits for the next request without sleeping while requests follow each other quickly.
//!
//! Falling asleep and waking up takes longer than answering most requests, and a thread that
//! sleeps half of the time gets a slow processor at a low clock. fuser asks the kernel again
//! at once when there is no request yet, if the device is set not to block.

use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread::Thread;
use std::time::{Duration, Instant};

use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

/// So many requests must have come quickly
const SERIES: u32 = 4;
/// How long the next request may take
const WINDOW: Duration = Duration::from_micros(200);
/// And for each byte of the last one, because a program has to do something with it
const WINDOW_PER_BYTE: Duration = Duration::from_nanos(4);
/// How often to look whether the series is over
const LOOK: Duration = Duration::from_millis(1);

/// Finds out whether requests follow each other quickly.
#[derive(Default)]
struct Rhythm {
    series: u32,
    next_until: Option<Instant>,
}

impl Rhythm {
    /// Returns whether it pays to stay awake for the next one.
    fn arrived(&mut self, now: Instant) -> bool {
        self.series = if self.over(now) { 0 } else { self.series.saturating_add(1) };
        self.series >= SERIES
    }

    fn answered(&mut self, now: Instant, bytes: usize) {
        self.next_until = Some(now + WINDOW + WINDOW_PER_BYTE * bytes as u32);
    }

    fn over(&self, now: Instant) -> bool {
        self.next_until.is_none_or(|until| now > until)
    }
}

struct Shared {
    device: OwnedFd,
    flags: OFlags,
    /// And whether the device is set not to block
    rhythm: Mutex<(Rhythm, bool)>,
    watcher: OnceLock<Thread>,
}

/// Does nothing unless started with a device
#[derive(Default)]
pub struct Pace {
    shared: OnceLock<Arc<Shared>>,
}

impl Pace {
    pub fn start(&self, device: OwnedFd) -> std::io::Result<()> {
        let flags = fcntl_getfl(&device)? - OFlags::NONBLOCK;
        let _ = self.shared.set(Arc::new(Shared {
            device,
            flags,
            rhythm: Mutex::default(),
            watcher: OnceLock::new(),
        }));
        Ok(())
    }

    pub fn arrived(&self) {
        let Some(shared) = self.shared.get() else { return };
        let mut rhythm = shared.rhythm.lock().unwrap();
        if rhythm.0.arrived(Instant::now()) && !rhythm.1 {
            // Without the watcher nothing would end it
            let watcher = shared.watcher.get().cloned().or_else(|| {
                let weak = Arc::downgrade(shared);
                let thread = std::thread::Builder::new().name("pace".to_string()).spawn(move || watch(&weak)).ok()?;
                Some(shared.watcher.get_or_init(|| thread.thread().clone()).clone())
            });
            if let Some(watcher) = watcher
                && fcntl_setfl(&shared.device, shared.flags | OFlags::NONBLOCK).is_ok()
            {
                rhythm.1 = true;
                watcher.unpark();
            }
        }
    }

    pub fn answered(&self, bytes: usize) {
        if let Some(shared) = self.shared.get() {
            shared.rhythm.lock().unwrap().0.answered(Instant::now(), bytes);
        }
    }
}

impl Drop for Pace {
    fn drop(&mut self) {
        if let Some(watcher) = self.shared.take().and_then(|shared| shared.watcher.get().cloned()) {
            watcher.unpark();
        }
    }
}

fn watch(shared: &Weak<Shared>) {
    while let Some(shared) = shared.upgrade() {
        let awake = {
            let mut rhythm = shared.rhythm.lock().unwrap();
            if rhythm.1 && rhythm.0.over(Instant::now()) {
                rhythm.1 = fcntl_setfl(&shared.device, shared.flags).is_err();
            }
            rhythm.1
        };
        drop(shared);
        if awake { std::thread::sleep(LOOK) } else { std::thread::park() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const US: Duration = Duration::from_micros(1);

    #[test]
    fn stays_awake_only_in_a_quick_series() {
        let (mut rhythm, mut now) = (Rhythm::default(), Instant::now());
        let mut request = |pause: Duration, bytes| {
            now += pause;
            let awake = rhythm.arrived(now);
            now += 10 * US;
            rhythm.answered(now, bytes);
            awake
        };
        let series: Vec<_> = (0..6).map(|_| request(100 * US, 0)).collect();
        assert_eq!(series, [false, false, false, false, true, true]);
        assert!(!request(300 * US, 0), "too late, a new series begins");
        for _ in 0..20 {
            assert!(!request(1000 * US, 0), "steady but slow");
        }
    }

    #[test]
    fn large_requests_give_more_time() {
        let mib = 1 << 20;
        let (mut rhythm, mut now) = (Rhythm::default(), Instant::now());
        let mut awake = false;
        for _ in 0..6 {
            now += 3000 * US;
            awake = rhythm.arrived(now);
            rhythm.answered(now, mib);
        }
        assert!(awake);
        assert!(!rhythm.over(now + 4000 * US));
        assert!(rhythm.over(now + 5000 * US));
    }

    #[test]
    fn device_blocks_again_after_a_series() {
        let (device, _other) = rustix::pipe::pipe().unwrap();
        let blocks = |fd: &OwnedFd| !fcntl_getfl(fd).unwrap().contains(OFlags::NONBLOCK);
        let pace = Pace::default();
        pace.arrived();
        pace.start(device.try_clone().unwrap()).unwrap();
        for _ in 0..2 {
            let end = Instant::now() + Duration::from_secs(5);
            while blocks(&device) {
                pace.arrived();
                pace.answered(1 << 20);
                assert!(Instant::now() < end);
            }
            while !blocks(&device) {
                std::thread::sleep(LOOK);
                assert!(Instant::now() < end);
            }
        }
        let weak = Arc::downgrade(pace.shared.get().unwrap());
        drop(pace);
        let end = Instant::now() + Duration::from_secs(5);
        while weak.strong_count() > 0 {
            assert!(Instant::now() < end, "the watcher ends too");
        }
    }
}
