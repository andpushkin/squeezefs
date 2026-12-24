//! Files that wait to be compressed.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Waiting {
    order: BTreeSet<(Instant, u64)>,
    due: HashMap<u64, Instant>,
    stop: bool,
}

#[derive(Default)]
pub struct Queue {
    waiting: Mutex<Waiting>,
    changed: Condvar,
}

impl Queue {
    /// Adds a file or changes when it is due. True if it is new.
    pub fn push(&self, ino: u64, due: Instant) -> bool {
        let mut waiting = self.waiting.lock().unwrap();
        let before = waiting.due.insert(ino, due);
        if let Some(before) = before {
            waiting.order.remove(&(before, ino));
        }
        waiting.order.insert((due, ino));
        self.changed.notify_all();
        before.is_none()
    }

    /// False if the file did not wait
    pub fn remove(&self, ino: u64) -> bool {
        let mut waiting = self.waiting.lock().unwrap();
        let Some(due) = waiting.due.remove(&ino) else { return false };
        waiting.order.remove(&(due, ino))
    }

    /// Takes the next file that is due, waits for it at most this long.
    pub fn next(&self, timeout: Duration) -> Option<u64> {
        let (mut waiting, ino) = self.wait_for_due(timeout)?;
        waiting.order.pop_first();
        waiting.due.remove(&ino);
        Some(ino)
    }

    /// The same, but leaves the file here. So `next` can find another one or none afterwards.
    pub fn wait(&self, timeout: Duration) -> bool {
        self.wait_for_due(timeout).is_some()
    }

    fn wait_for_due(&self, timeout: Duration) -> Option<(MutexGuard<'_, Waiting>, u64)> {
        let end = Instant::now() + timeout;
        let mut waiting = self.waiting.lock().unwrap();
        while !waiting.stop {
            let now = Instant::now();
            let first = waiting.order.first().copied();
            if let Some((due, ino)) = first
                && due <= now
            {
                return Some((waiting, ino));
            }
            if now >= end {
                break;
            }
            let until = first.map_or(end, |(due, _)| due.min(end));
            waiting = self.changed.wait_timeout(waiting, until - now).unwrap().0;
        }
        None
    }

    /// How many `next` would return at once. Does not count further than `most`.
    pub fn due(&self, most: usize) -> usize {
        let now = Instant::now();
        self.waiting.lock().unwrap().order.iter().take(most).take_while(|(due, _)| *due <= now).count()
    }

    pub fn len(&self) -> usize {
        self.waiting.lock().unwrap().due.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn stop(&self) {
        self.waiting.lock().unwrap().stop = true;
        self.changed.notify_all();
    }

    pub fn stopped(&self) -> bool {
        self.waiting.lock().unwrap().stop
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn soon(ms: u64) -> Instant {
        Instant::now() + Duration::from_millis(ms)
    }

    #[test]
    fn gives_files_when_they_are_due() {
        let queue = Queue::default();
        assert!(queue.push(1, soon(80)));
        assert!(queue.push(2, soon(40)));
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.next(Duration::ZERO), None);
        assert_eq!(queue.due(5), 0);
        assert!(queue.wait(Duration::from_secs(5)));
        assert_eq!(queue.len(), 2, "still there");
        assert_eq!(queue.next(Duration::from_secs(5)), Some(2));
        assert_eq!(queue.next(Duration::from_secs(5)), Some(1));
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn pushing_again_postpones() {
        let queue = Queue::default();
        assert!(queue.push(1, soon(0)));
        assert!(!queue.push(1, soon(60_000)));
        assert_eq!(queue.next(Duration::from_millis(20)), None);
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn removed_files_do_not_come() {
        let queue = Queue::default();
        queue.push(1, soon(0));
        assert!(queue.remove(1));
        assert!(!queue.remove(1));
        assert_eq!(queue.next(Duration::from_millis(20)), None);
    }

    #[test]
    fn stop_wakes_the_worker() {
        let queue = std::sync::Arc::new(Queue::default());
        let other = queue.clone();
        let start = Instant::now();
        let waiting = std::thread::spawn(move || other.next(Duration::from_secs(30)));
        std::thread::sleep(Duration::from_millis(50));
        queue.stop();
        assert_eq!(waiting.join().unwrap(), None);
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(queue.stopped());
    }
}
