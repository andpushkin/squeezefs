//! Compresses files while nobody needs the processor.

use std::io;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::crew;
use crate::engine::Engine;
use crate::idle::Gate;

/// How often changed lists are saved
const SAVE_LISTS: Duration = Duration::from_secs(5);
/// How often to look whether there are any, while there is nothing else to do
const LOOK: Duration = Duration::from_secs(30);

/// Works until it is dropped. What is in the queue then stays as it is.
pub struct Worker {
    engine: Arc<Engine>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// `idle_threshold` is the share of all processors that other programs may use meanwhile.
    pub fn start(engine: Arc<Engine>, idle_threshold: f64) -> io::Result<Worker> {
        let ours = engine.clone();
        let thread = std::thread::Builder::new()
            .name("compress".to_string())
            .spawn(move || run(&ours, idle_threshold))?;
        Ok(Worker { engine, thread: Some(thread) })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.engine.queue().stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(engine: &Engine, idle_threshold: f64) {
    // Threads that are started here get it as well
    lower_priority();
    let queue = engine.queue();
    let stop = || queue.stopped();
    let gate = Mutex::new(Gate::new(engine.crew(), idle_threshold));
    // While one waits here because others need the processor, all do
    let go_on = || gate.lock().unwrap().pass(&stop);
    let work = |ino| match engine.work_on(ino, &mut { go_on }) {
        Ok(outcome) => log::debug!("inode {ino}: {outcome:?}"),
        // It stays as it was, and is tried again after its next use
        Err(error) => log::info!("cannot compress inode {ino}: {error}"),
    };
    let help = || {
        while !engine.crew().is_crowded()
            && go_on()
            && let Some(ino) = queue.next(Duration::ZERO)
        {
            work(ino);
        }
    };
    let mut saved = Instant::now();
    std::thread::scope(|scope| {
        while !stop() {
            if saved.elapsed() >= SAVE_LISTS {
                engine.save_lists();
                saved = Instant::now();
            }
            let wait = if engine.has_unsaved_lists() || engine.has_unsure_folders() { SAVE_LISTS } else { LOOK };
            if !queue.wait(wait) {
                let _place = engine.crew().join();
                engine.check_folders(&mut { go_on });
                continue;
            }
            // Until then it stays in the queue: somebody may use it, or compress it without waiting
            if !go_on() {
                continue;
            }
            let Some(ino) = queue.next(Duration::ZERO) else { continue };
            let _ = (0..queue.due(crew::processors())).all(|_| engine.crew().hire(scope, help));
            work(ino);
        }
    });
}

/// Other programs go first. Not `SCHED_IDLE`: this thread shares locks with those that answer
/// requests, and must not be kept from giving them back.
fn lower_priority() {
    const BEST_EFFORT_LOWEST: libc::c_int = 2 << 13 | 7;
    const WHO_PROCESS: libc::c_int = 1;
    // On Linux both change only the calling thread
    if let Err(error) = rustix::process::setpriority_process(None, 19) {
        log::warn!("cannot lower the priority: {error}");
    }
    // SAFETY: takes three numbers
    unsafe { libc::syscall(libc::SYS_ioprio_set, WHO_PROCESS, 0, BEST_EFFORT_LOWEST) };
}
