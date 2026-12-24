//! Threads for work that may have to wait, so that the one that takes requests need not.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::thread::Thread;
use std::time::{Duration, Instant};

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct State {
    jobs: VecDeque<Job>,
    /// The one that became idle last is at the end and works next, so that few stay busy
    idle: Vec<Thread>,
    threads: usize,
    running: usize,
    stop: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    finished: Condvar,
}

/// Threads are started when they are needed first. They end some time after this is dropped.
pub struct Helpers {
    shared: Arc<Shared>,
    limit: usize,
}

impl Helpers {
    pub fn new(limit: usize) -> Helpers {
        Helpers { shared: Arc::default(), limit }
    }

    pub fn run(&self, job: impl FnOnce() + Send + 'static) {
        let mut state = self.shared.state.lock().unwrap();
        state.jobs.push_back(Box::new(job));
        if let Some(thread) = state.idle.pop() {
            drop(state);
            thread.unpark();
        } else if state.threads < self.limit {
            let shared = self.shared.clone();
            let started = std::thread::Builder::new().name("helper".to_string()).spawn(move || work(&shared));
            match started {
                Ok(_) => state.threads += 1,
                Err(error) if state.threads == 0 => {
                    log::warn!("cannot start a thread: {error}");
                    let job = state.jobs.pop_back();
                    drop(state);
                    job.into_iter().for_each(|job| job());
                }
                // Those that there are will do it
                Err(_) => {}
            }
        }
    }

    /// Waits until everything is done.
    pub fn finish(&self) {
        let state = self.shared.state.lock().unwrap();
        let busy = |state: &mut State| !state.jobs.is_empty() || state.running > 0;
        drop(self.shared.finished.wait_while(state, busy).unwrap());
    }
}

impl Drop for Helpers {
    fn drop(&mut self) {
        let mut state = self.shared.state.lock().unwrap();
        state.stop = true;
        state.idle.drain(..).for_each(|thread| thread.unpark());
    }
}

fn work(shared: &Shared) {
    let mut state = shared.state.lock().unwrap();
    loop {
        if let Some(job) = state.jobs.pop_front() {
            state.running += 1;
            drop(state);
            if catch_unwind(AssertUnwindSafe(job)).is_err() {
                log::error!("something went wrong while answering a request");
            }
            state = shared.state.lock().unwrap();
            state.running -= 1;
            if state.running == 0 && state.jobs.is_empty() {
                shared.finished.notify_all();
            }
        } else if state.stop {
            return;
        } else {
            let me = std::thread::current();
            state.idle.push(me.clone());
            drop(state);
            std::thread::park();
            state = shared.state.lock().unwrap();
            // Still there if nobody woke us
            state.idle.retain(|thread| thread.id() != me.id());
        }
    }
}

/// How long work goes to the helpers after some of its kind was slow
const STAYS_SLOW: Duration = Duration::from_millis(50);

/// Remembers whether a kind of work was slow a short while ago
#[derive(Default)]
pub struct Slow {
    /// Microseconds since the first use of any
    until: AtomicU64,
    last: AtomicU64,
}

fn now() -> u64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    // Never 0, which means never
    START.elapsed().as_micros() as u64 + STAYS_SLOW.as_micros() as u64
}

impl Slow {
    pub fn is_slow(&self) -> bool {
        let until = self.until.load(Ordering::Relaxed);
        until != 0 && now() < until
    }

    pub fn took(&self, time: Duration, expected: Duration) {
        if time > expected {
            self.was_slow(now());
        }
    }

    fn was_slow(&self, now: u64) {
        let stays = STAYS_SLOW.as_micros() as u64;
        // Once can be a coincidence, like another program that got the processor
        let last = self.last.swap(now, Ordering::Relaxed);
        // Another thread may have looked at the clock later and still have been here first
        if now.saturating_sub(last) < stays {
            self.until.store(now + stays, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::channel;

    #[test]
    fn jobs_run_side_by_side_up_to_the_limit() {
        let helpers = Helpers::new(3);
        let (running, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        for _ in 0..12 {
            let (running, most) = (running.clone(), most.clone());
            helpers.run(move || {
                most.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(20));
                running.fetch_sub(1, Ordering::SeqCst);
            });
        }
        helpers.finish();
        assert_eq!(running.load(Ordering::SeqCst), 0, "finish waits for all");
        assert_eq!(most.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn the_same_helper_works_again() {
        let helpers = Helpers::new(8);
        let (tx, rx) = channel();
        // Three threads exist and are idle
        let gate = Arc::new(std::sync::Barrier::new(3));
        for _ in 0..3 {
            let gate = gate.clone();
            helpers.run(move || {
                gate.wait();
            });
        }
        let all_idle = || {
            while helpers.shared.state.lock().unwrap().idle.len() < 3 {
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        all_idle();
        for _ in 0..20 {
            let tx = tx.clone();
            helpers.run(move || tx.send(std::thread::current().id()).unwrap());
            helpers.finish();
            all_idle();
        }
        let ids: Vec<_> = rx.try_iter().collect();
        assert_eq!(ids.len(), 20);
        assert!(ids.iter().all(|id| *id == ids[0]));
    }

    #[test]
    fn survives_a_panic() {
        let helpers = Helpers::new(1);
        helpers.run(|| panic!("a test"));
        let (tx, rx) = channel();
        helpers.run(move || tx.send(()).unwrap());
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        helpers.finish();
    }

    #[test]
    fn helpers_can_report_in_any_order() {
        let slow = Slow::default();
        let now = now() + 1000;
        slow.was_slow(now);
        slow.was_slow(now - 5);
        assert!(slow.is_slow());
    }

    #[test]
    fn slow_for_a_while() {
        let slow = Slow::default();
        let expected = Duration::from_millis(1);
        slow.took(expected, expected);
        slow.took(expected * 2, expected);
        assert!(!slow.is_slow(), "can be a coincidence");
        slow.took(expected, expected);
        slow.took(expected * 2, expected);
        assert!(slow.is_slow());
        slow.took(expected, expected);
        assert!(slow.is_slow());
        std::thread::sleep(STAYS_SLOW * 2);
        assert!(!slow.is_slow());
        slow.took(expected * 2, expected);
        assert!(!slow.is_slow(), "long ago");
    }
}
