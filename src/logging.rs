//! Messages go to the terminal, or to the system log once we are in the background.

use std::ffi::CString;
use std::sync::atomic::{AtomicBool, Ordering};

use log::{Level, LevelFilter, Log, Metadata, Record};

struct Logger {
    background: AtomicBool,
}

static LOGGER: Logger = Logger { background: AtomicBool::new(false) };

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.target().starts_with("squeezefs") || metadata.level() == Level::Error
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        if !self.background.load(Ordering::Relaxed) {
            eprintln!("squeezefs: {}", record.args());
            return;
        }
        let level = match record.level() {
            Level::Error => libc::LOG_ERR,
            Level::Warn => libc::LOG_WARNING,
            Level::Info => libc::LOG_INFO,
            _ => libc::LOG_DEBUG,
        };
        if let Ok(text) = CString::new(format!("squeezefs: {}", record.args())) {
            // SAFETY: both are valid C strings, and the first takes exactly one string
            unsafe { libc::syslog(libc::LOG_DAEMON | level, c"%s".as_ptr(), text.as_ptr()) };
        }
    }

    fn flush(&self) {}
}

pub fn start(verbose: bool) {
    log::set_max_level(if verbose { LevelFilter::Debug } else { LevelFilter::Warn });
    let _ = log::set_logger(&LOGGER);
}

pub fn to_system_log() {
    LOGGER.background.store(true, Ordering::Relaxed);
}
