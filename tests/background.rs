//! Files are compressed by themselves after they were closed.

mod common;

use std::fs::{self, File};
use std::time::{Duration, Instant};

use common::*;
use squeezefs::worker::Worker;

/// Compresses even if the machine is busy with other tests
const ALWAYS: f64 = 1.0;
const NEVER: f64 = 0.0;

fn mount() -> Mount {
    Mount::with_delay(Duration::from_millis(200))
}

#[test]
fn closed_files_are_compressed() {
    let m = mount();
    let _worker = Worker::start(m.engine.clone(), ALWAYS).unwrap();
    let content = text(500_000);
    let noise = random(500_000);
    for i in 0..20 {
        fs::write(m.at(&format!("file{i}")), &content).unwrap();
    }
    fs::write(m.at("noise"), &noise).unwrap();
    wait_until("all compressed", || (0..20).all(|i| m.is_compressed(&format!("file{i}"))));
    wait_until("nothing left", || m.engine.waiting() == 0);
    for i in 0..20 {
        assert!(fs::read(m.at(&format!("file{i}"))).unwrap() == content);
    }
    assert!(!m.is_compressed("noise"));
    assert!(fs::read(m.at("noise")).unwrap() == noise);
}

#[test]
fn old_files_are_compressed_after_reading() {
    let m = mount();
    let _worker = Worker::start(m.engine.clone(), ALWAYS).unwrap();
    fs::write(m.below("old"), text(500_000)).unwrap();
    assert!(fs::read(m.at("old")).unwrap() == text(500_000));
    wait_until("compressed", || m.is_compressed("old"));
}

#[test]
fn open_file_is_left_alone() {
    let m = mount();
    let _worker = Worker::start(m.engine.clone(), ALWAYS).unwrap();
    fs::write(m.at("file"), text(500_000)).unwrap();
    let open = File::open(m.at("file")).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert!(!m.is_compressed("file"));
    drop(open);
    wait_until("compressed", || m.is_compressed("file"));
}

#[test]
fn busy_processor_postpones() {
    let m = mount();
    let worker = Worker::start(m.engine.clone(), NEVER).unwrap();
    for i in 0..20 {
        fs::write(m.at(&format!("file{i}")), text(500_000)).unwrap();
    }
    std::thread::sleep(Duration::from_millis(2500));
    assert!((0..20).all(|i| !m.is_compressed(&format!("file{i}"))));
    // Nor does stopping wait for them
    let start = Instant::now();
    drop(worker);
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn lists_are_saved_while_mounted() {
    let m = mount();
    let _worker = Worker::start(m.engine.clone(), ALWAYS).unwrap();
    fs::write(m.at("file"), text(500_000)).unwrap();
    fs::write(m.at("noise"), random(500_000)).unwrap();
    let list = |name: &str| fs::read_to_string(m.below(".squzefs").join(name)).unwrap_or_default();
    wait_until("lists", || list("compressed").contains("\tfile\n") && list("checked").contains("\tnoise\n"));
}
