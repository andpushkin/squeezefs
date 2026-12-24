pub mod crew;
pub mod direct;
pub mod engine;
pub mod format;
pub mod fs;
pub mod helpers;
pub mod idle;
pub mod index;
pub mod logging;
pub mod lower;
pub mod pace;
pub mod policy;
pub mod queue;
pub mod tools;
pub mod tree;
pub mod worker;

/// A temporary directory on the filesystem that `SQUEEZEFS_TEST_DIR` chooses
#[cfg(test)]
fn test_dir() -> tempfile::TempDir {
    match std::env::var_os("SQUEEZEFS_TEST_DIR") {
        Some(base) => tempfile::tempdir_in(base).unwrap(),
        None => tempfile::tempdir().unwrap(),
    }
}

/// Opens a directory that was just closed. Another test that starts a program right now holds a
/// copy of our lock until exec.
#[cfg(test)]
fn open_again(dir: &std::path::Path) -> lower::Lower {
    let start = std::time::Instant::now();
    loop {
        match lower::Lower::open(dir) {
            Err(error) if error.kind() == std::io::ErrorKind::ResourceBusy && start.elapsed().as_secs() < 5 => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            result => return result.unwrap(),
        }
    }
}
