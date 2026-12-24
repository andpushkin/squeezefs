//! Finds out whether other programs leave the CPU idle.

use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::crew::{Crew, processors};

/// How long the load is measured
const PERIOD: Duration = Duration::from_secs(1);
/// How often to look whether others need a processor, while all are used
const GLANCE: Duration = Duration::from_millis(200);
/// `/proc/stat` counts in hundredths of a second on every architecture
const TICKS_PER_SECOND: f64 = 100.0;

/// CPU time of all processors since boot
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuTimes {
    pub busy: u64,
    pub total: u64,
}

impl CpuTimes {
    /// Reads the text of `/proc/stat`.
    pub fn parse(stat: &str) -> Option<CpuTimes> {
        let line = stat.lines().find_map(|line| line.strip_prefix("cpu "))?;
        // user nice system idle iowait irq softirq steal; guest time is part of user
        let fields: Vec<u64> =
            line.split_whitespace().take(8).map(|n| n.parse().ok()).collect::<Option<_>>()?;
        let total = fields.iter().sum();
        let idle: u64 = fields.iter().skip(3).take(2).sum();
        Some(CpuTimes { busy: total - idle, total })
    }

    pub fn now() -> Option<CpuTimes> {
        CpuTimes::parse(&std::fs::read_to_string("/proc/stat").ok()?)
    }
}

/// The share of all processors that others used between two moments, from 0 to 1
pub fn load(before: CpuTimes, after: CpuTimes, own_ticks: f64) -> f64 {
    let total = after.total.saturating_sub(before.total) as f64;
    if total == 0.0 {
        return 1.0;
    }
    let busy = after.busy.saturating_sub(before.busy) as f64;
    ((busy - own_ticks) / total).clamp(0.0, 1.0)
}

#[derive(Clone, Copy)]
struct Sample {
    at: Instant,
    cpu: Option<CpuTimes>,
    own_ticks: f64,
}

impl Sample {
    fn now(crew: &Crew) -> Sample {
        crew.count();
        let own_ticks = crew.cpu_time().as_secs_f64() * TICKS_PER_SECOND;
        Sample { at: Instant::now(), cpu: CpuTimes::now(), own_ticks }
    }

    fn load_since(self, before: Sample) -> f64 {
        match (before.cpu, self.cpu) {
            (Some(a), Some(b)) => load(a, b, self.own_ticks - before.own_ticks),
            // Without /proc/stat only the low priority of the worker protects others
            _ => 0.0,
        }
    }
}

/// Lets a crew work only while the rest of the machine is idle.
///
/// It gets all processors only if nobody else needs any. The scheduler may otherwise leave another
/// program on a slow one, even though we have the lowest priority: with 4 of 8 processors in use,
/// one took three times as long. With 2 it took as long as with 1.
pub struct Gate<'a> {
    crew: &'a Crew,
    /// The room that the crew has when nothing else runs
    all: usize,
    threshold: f64,
    idle: bool,
    last: Sample,
    glance: Sample,
}

impl Gate<'_> {
    /// `threshold` is the share of all processors that others may use. 1 and more never waits.
    pub fn new(crew: &Crew, threshold: f64) -> Gate<'_> {
        let now = Sample::now(crew);
        Gate { crew, all: crew.room(), threshold, idle: false, last: now, glance: now }
    }

    /// To be called before each short piece of work. Waits while the machine is busy.
    /// False if `stop` says so.
    pub fn pass(&mut self, stop: &dyn Fn() -> bool) -> bool {
        if self.threshold >= 1.0 {
            return !stop();
        }
        // While working, the time since the last look tells the load. What it was long ago
        // does not matter.
        let age = self.last.at.elapsed();
        if self.idle && (age < PERIOD || age < PERIOD * 3 && self.look()) {
            if self.glance.at.elapsed() >= GLANCE {
                let now = Sample::now(self.crew);
                self.make_room(now.load_since(self.glance));
                self.glance = now;
            }
            return !stop();
        }
        loop {
            self.last = Sample::now(self.crew);
            while self.last.at.elapsed() < PERIOD {
                if stop() {
                    return false;
                }
                sleep(PERIOD / 10);
            }
            if self.look() {
                return !stop();
            }
        }
    }

    /// Whether the machine was idle since the last look
    fn look(&mut self) -> bool {
        let now = Sample::now(self.crew);
        let load = now.load_since(self.last);
        self.idle = load < self.threshold;
        self.last = now;
        if now.at - self.glance.at >= PERIOD {
            self.make_room(load);
            self.glance = now;
        }
        self.idle
    }

    fn make_room(&self, load: f64) {
        let nobody_else = load * (processors() as f64) < 0.5;
        self.crew.set_room(if nobody_else { self.all } else { (self.all / 4).max(1) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BEFORE: &str = "cpu  1000 10 200 5000 300 5 5 80 0 0\ncpu0 1 2 3 4 5 6 7 8 9 10\n";
    //  +100 user, +20 system, +60 idle, +20 iowait
    const AFTER: &str = "cpu  1100 10 220 5060 320 5 5 80 0 0\ncpu0 1 2 3 4 5 6 7 8 9 10\n";

    fn times(text: &str) -> CpuTimes {
        CpuTimes::parse(text).unwrap()
    }

    #[test]
    fn parses_proc_stat() {
        assert_eq!(times(BEFORE), CpuTimes { busy: 1300, total: 6600 });
        assert_eq!(CpuTimes::parse("intr 5\n"), None);
        assert_eq!(CpuTimes::parse("cpu  1 2 x\n"), None);
    }

    #[test]
    fn reads_this_machine() {
        assert!(CpuTimes::now().unwrap().total > 0);
    }

    #[test]
    fn waiting_for_disk_is_idle() {
        assert_eq!(load(times(BEFORE), times(AFTER), 0.0), 0.6);
    }

    #[test]
    fn own_use_is_not_load() {
        assert_eq!(load(times(BEFORE), times(AFTER), 100.0), 0.1);
        // Clocks tick differently, it must not go below zero
        assert_eq!(load(times(BEFORE), times(AFTER), 130.0), 0.0);
    }

    #[test]
    fn no_time_passed_is_busy() {
        assert_eq!(load(times(BEFORE), times(BEFORE), 0.0), 1.0);
    }

    #[test]
    fn full_threshold_never_waits() {
        let start = Instant::now();
        let crew = Crew::new(1);
        let mut gate = Gate::new(&crew, 1.0);
        assert!(gate.pass(&|| false));
        assert!(gate.pass(&|| false));
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn waiting_can_be_stopped() {
        let start = Instant::now();
        // Load is never below 0
        let crew = Crew::new(1);
        let mut gate = Gate::new(&crew, 0.0);
        assert!(!gate.pass(&|| start.elapsed() > Duration::from_millis(300)));
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn less_room_when_others_work() {
        let crew = Crew::new(8);
        let gate = Gate::new(&crew, 0.5);
        gate.make_room(1.0 / processors() as f64);
        assert_eq!(crew.room(), 2);
        gate.make_room(0.1 / processors() as f64);
        assert_eq!(crew.room(), 8);
        let crew = Crew::new(3);
        Gate::new(&crew, 0.5).make_room(1.0);
        assert_eq!(crew.room(), 1);
    }

    #[test]
    fn many_small_files_do_not_wait_each() {
        let crew = Crew::new(1);
        let mut gate = Gate::new(&crew, 0.5);
        gate.idle = true; // As after a first look at an idle machine
        gate.last = Sample::now(&crew);
        let start = Instant::now();
        for _ in 0..1000 {
            assert!(gate.pass(&|| false));
        }
        assert!(start.elapsed() < Duration::from_millis(500));
    }
}
