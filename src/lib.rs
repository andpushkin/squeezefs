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
