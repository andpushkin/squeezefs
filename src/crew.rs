//! Several threads for the pieces of one file, without too many of them for all files together.

use std::cell::Cell;
use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread::{Builder, Scope, scope};
use std::time::Duration;

use rustix::time::{ClockId, clock_gettime};

thread_local! {
    /// If this thread has a place: its processor time that was counted already
    static COUNTED: Cell<Option<u64>> = const { Cell::new(None) };
}

fn thread_cpu() -> u64 {
    let time = clock_gettime(ClockId::ThreadCPUTime);
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

pub fn processors() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// Those who have work to do always get a place. Helpers only get one if there is room.
pub struct Crew {
    room: usize,
    places: AtomicUsize,
    /// Nanoseconds
    cpu: AtomicU64,
}

#[must_use]
pub struct Place<'a> {
    crew: &'a Crew,
    /// The thread had none before
    first: bool,
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        if self.first {
            self.crew.count();
            COUNTED.set(None);
            self.crew.places.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Crew {
    pub fn new(room: usize) -> Crew {
        Crew { room, places: AtomicUsize::new(0), cpu: AtomicU64::new(0) }
    }

    /// How much processor time all used while they had a place
    pub fn cpu_time(&self) -> Duration {
        Duration::from_nanos(self.cpu.load(Ordering::Relaxed))
    }

    /// Adds what this thread used since the last time. To be called now and then during long work.
    pub fn count(&self) {
        if let Some(before) = COUNTED.get() {
            let now = thread_cpu();
            COUNTED.set(Some(now));
            self.cpu.fetch_add(now - before, Ordering::Relaxed);
        }
    }

    /// Whoever has a place already keeps it.
    pub fn join(&self) -> Place<'_> {
        if COUNTED.get().is_some() {
            return Place { crew: self, first: false };
        }
        self.places.fetch_add(1, Ordering::Relaxed);
        self.take_place()
    }

    fn take_place(&self) -> Place<'_> {
        COUNTED.set(Some(thread_cpu()));
        Place { crew: self, first: true }
    }

    /// Lets another thread work, too. False if there is no room.
    pub fn hire<'scope>(
        &'scope self,
        scope: &'scope Scope<'scope, '_>,
        work: impl FnOnce() + Send + 'scope,
    ) -> bool {
        if self.places.fetch_add(1, Ordering::Relaxed) >= self.room {
            self.places.fetch_sub(1, Ordering::Relaxed);
            return false;
        }
        let work = move || {
            let _place = self.take_place();
            work();
        };
        let hired = Builder::new().name("crew".to_string()).spawn_scoped(scope, work).is_ok();
        if !hired {
            self.places.fetch_sub(1, Ordering::Relaxed);
        }
        hired
    }

    /// Calls `work` for each number below `count`, in this thread and in others while there is room.
    /// To start another thread is only worth it if it gets `share` of them.
    ///
    /// `go_on` is asked before each, one at a time and in order, and may wait: then all wait. False
    /// if `go_on` or `work` said so, then the rest is left out.
    pub fn each(
        &self,
        count: usize,
        share: usize,
        go_on: &mut (dyn FnMut() -> bool + Send),
        work: &(dyn Fn(usize) -> io::Result<bool> + Sync),
    ) -> io::Result<bool> {
        struct Turn<'a> {
            next: usize,
            go_on: &'a mut (dyn FnMut() -> bool + Send),
            result: io::Result<bool>,
        }
        let turn = Mutex::new(Turn { next: 0, go_on, result: Ok(true) });
        let left = AtomicUsize::new(count);
        // Does the next one, false if there is none
        let step = || {
            let index = {
                let mut turn = turn.lock().unwrap();
                if turn.next >= count {
                    return false;
                }
                if !(turn.go_on)() {
                    turn.next = count;
                    turn.result = Ok(false);
                    return false;
                }
                turn.next += 1;
                left.store(count - turn.next, Ordering::Relaxed);
                turn.next - 1
            };
            let result = work(index);
            self.count();
            if !matches!(result, Ok(true)) {
                let mut turn = turn.lock().unwrap();
                turn.next = count;
                // The first error counts
                if turn.result.is_ok() {
                    turn.result = result;
                }
                return false;
            }
            true
        };
        let _place = self.join();
        scope(|scope| {
            let mut threads = 1;
            loop {
                // There can be more room than before, when others have finished their files
                while left.load(Ordering::Relaxed) > threads * share && self.hire(scope, || while step() {}) {
                    threads += 1;
                }
                if !step() {
                    break;
                }
            }
        });
        turn.into_inner().unwrap().result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::thread::sleep;

    #[test]
    fn everything_is_done_once_and_in_order() {
        let crew = Crew::new(4);
        let done: Vec<_> = (0..100).map(|_| AtomicUsize::new(0)).collect();
        let mut asked = 0;
        let go_on = &mut || {
            asked += 1;
            true
        };
        let work = |i: usize| {
            done[i].fetch_add(1, Ordering::Relaxed);
            Ok(true)
        };
        assert!(crew.each(100, 1, go_on, &work).unwrap());
        assert_eq!(asked, 100);
        assert!(done.iter().all(|n| n.load(Ordering::Relaxed) == 1));
        assert!(crew.each(0, 1, &mut || panic!("nothing to ask for"), &|_| panic!("nothing to do")).unwrap());
        assert_eq!(crew.places.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn as_many_as_there_is_room_for() {
        let crew = Crew::new(3);
        let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let work = |_| {
            most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            sleep(Duration::from_millis(20));
            now.fetch_sub(1, Ordering::SeqCst);
            Ok(true)
        };
        crew.each(12, 1, &mut || true, &work).unwrap();
        assert_eq!(most.swap(0, Ordering::SeqCst), 3);
        crew.each(12, 5, &mut || true, &work).unwrap();
        assert_eq!(most.swap(0, Ordering::SeqCst), 3, "5 for each of the first two, the rest for the third");
        crew.each(5, 5, &mut || true, &work).unwrap();
        assert_eq!(most.swap(0, Ordering::SeqCst), 1);
        // Work inside of work gets no second place, and still gets done without room
        let full = Crew::new(1);
        full.each(2, 1, &mut || true, &|_| full.each(2, 1, &mut || true, &work)).unwrap();
        assert_eq!(most.load(Ordering::SeqCst), 1);
        assert_eq!(full.places.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn stops_early() {
        let crew = Crew::new(4);
        let done = AtomicUsize::new(0);
        let work = |i| {
            done.fetch_add(1, Ordering::Relaxed);
            if i == 10 { Err(io::ErrorKind::InvalidData.into()) } else { Ok(true) }
        };
        assert_eq!(crew.each(100_000, 1, &mut || true, &work).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(done.swap(0, Ordering::Relaxed) < 100_000);
        assert!(!crew.each(100_000, 1, &mut || true, &|i| Ok(i < 10)).unwrap());
        let mut left = 5;
        let go_on = &mut || {
            left -= 1;
            left >= 0
        };
        assert!(!crew.each(100, 1, go_on, &|_| work(0)).unwrap());
        assert_eq!(done.load(Ordering::Relaxed), 5);
        assert_eq!(crew.places.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn counts_the_time_of_all() {
        let crew = Crew::new(4);
        let seen_before_the_end = AtomicBool::new(false);
        let work = |_| {
            let start = thread_cpu();
            while thread_cpu() - start < 10_000_000 {}
            seen_before_the_end.fetch_or(!crew.cpu_time().is_zero(), Ordering::Relaxed);
            Ok(true)
        };
        crew.each(12, 1, &mut || true, &work).unwrap();
        assert!(crew.cpu_time() >= Duration::from_millis(120), "{:?}", crew.cpu_time());
        assert!(seen_before_the_end.load(Ordering::Relaxed));
        // Work inside of work is not counted twice
        let outer = Crew::new(1);
        outer.each(1, 1, &mut || true, &|_| outer.each(2, 1, &mut || true, &work)).unwrap();
        assert!((20..40).contains(&outer.cpu_time().as_millis()), "{:?}", outer.cpu_time());
    }
}
