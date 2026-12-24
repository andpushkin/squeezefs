use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use fuser::MountOption;
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use rustix::stdio::{dup2_stderr, dup2_stdin, dup2_stdout};
use squeezefs::engine::{Engine, Options};
use squeezefs::fs::{Wishes, mount as mount_engine};
use squeezefs::lower::Lower;
use squeezefs::worker::Worker;
use squeezefs::{crew, logging, tools};

/// Compresses the files of a directory after they were closed, while the processor is idle.
///
/// SOURCE is mounted over itself, or at MOUNTPOINT. Unmount with `fusermount3 -u`.
#[derive(Parser)]
#[command(version, args_conflicts_with_subcommands = true, arg_required_else_help = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    mount: Mount,
}

#[derive(Subcommand)]
enum Command {
    /// Show how much space is saved in a mounted directory
    Status { path: PathBuf },
    /// Compress files in a mounted directory now, without waiting
    Compress { path: PathBuf },
    /// Turn an unmounted source directory back into plain files
    Decompress { source: PathBuf },
}

#[derive(Args)]
struct Mount {
    /// Directory with the files, on any filesystem
    source: Option<PathBuf>,
    /// Where to show them. Without it they are shown in SOURCE itself.
    mountpoint: Option<PathBuf>,
    /// zstd level: higher saves more space and takes longer, reading is as fast
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(i32).range(1..=22))]
    level: i32,
    /// Seconds that a file must stay closed before it is compressed
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(..=86400))]
    delay: u64,
    /// Compress only while other programs use less than this percentage of all processors
    #[arg(long, default_value_t = 25, value_parser = clap::value_parser!(u8).range(..=100))]
    idle_threshold: u8,
    /// Percentage of its size that a file must become smaller
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u8).range(..=99))]
    min_saving: u8,
    /// Let other users in too. Needs root, or `user_allow_other` in /etc/fuse.conf
    #[arg(long)]
    allow_other: bool,
    /// Write into memory first. Fast without any rights, but programs learn of a full disk
    /// only if they look at the result of closing the file, and many do not
    #[arg(long)]
    write_cache: bool,
    /// Sleep between requests, also when they come quickly. Saves a little energy, much slower
    #[arg(long)]
    no_busy_wait: bool,
    /// Look into every file once instead of relying on the lists. Needed after compressed files
    /// were moved or restored in SOURCE while it was not mounted
    #[arg(long)]
    recheck: bool,
    /// Options as in /etc/fstab: those above with `_` for `-` and without `--`, and ro, noatime,
    /// nosuid, nodev, noexec
    #[arg(short = 'o', value_name = "OPTIONS", value_delimiter = ',')]
    options: Vec<String>,
    /// Stay in the foreground
    #[arg(short, long)]
    foreground: bool,
    /// Say what happens to each file
    #[arg(short, long)]
    verbose: bool,
}

/// Sorts what `mount` gives us from /etc/fstab: arguments for ourselves, and what is up to the kernel.
fn sort_options(options: &[String]) -> (Vec<String>, Vec<MountOption>) {
    let (mut ours, mut flags) = (Vec::new(), Vec::new());
    for option in options {
        flags.push(match option.as_str() {
            "ro" => MountOption::RO,
            "rw" => MountOption::RW,
            "noatime" => MountOption::NoAtime,
            "atime" => MountOption::Atime,
            "nosuid" => MountOption::NoSuid,
            "suid" => MountOption::Suid,
            "nodev" => MountOption::NoDev,
            "dev" => MountOption::Dev,
            "noexec" => MountOption::NoExec,
            "exec" => MountOption::Exec,
            // For `mount` and systemd, which mostly keep them to themselves
            "" | "defaults" | "auto" | "noauto" | "nofail" | "_netdev" | "user" | "nouser" | "users"
            | "relatime" => continue,
            other if other.starts_with("x-") || other.starts_with("user=") => continue,
            other => {
                let (name, value) = other.split_once('=').map_or((other, None), |(name, value)| (name, Some(value)));
                let value = value.map(|value| format!("={value}")).unwrap_or_default();
                ours.push(format!("--{}{value}", name.replace('_', "-")));
                continue;
            }
        });
    }
    (ours, flags)
}

/// The arguments, without what only `mount` means when it calls us as `mount.squeezefs`.
/// `None` if it only wants to know what would happen.
fn arguments() -> Option<Vec<OsString>> {
    let mut arguments = std::env::args_os();
    let name = std::env::args_os().next().map(PathBuf::from).unwrap_or_default();
    if name.file_name().is_none_or(|name| name != "mount.squeezefs") {
        return Some(arguments.collect());
    }
    let mut kept = Vec::new();
    while let Some(argument) = arguments.next() {
        match argument.to_str() {
            Some("-f") => return None,
            Some("-n" | "-s") => {}
            // With a value: the namespace and the type
            Some("-N" | "-t") => drop(arguments.next()),
            Some("-o") => kept.extend([argument].into_iter().chain(arguments.next())),
            _ => kept.push(argument),
        }
    }
    Some(kept)
}

fn main() -> ExitCode {
    let Some(mut arguments) = arguments() else { return ExitCode::SUCCESS };
    let mut cli = Cli::parse_from(&arguments);
    let (ours, flags) = sort_options(&cli.mount.options);
    if !ours.is_empty() {
        // Checked in the same way as if they had been given like that
        arguments.extend(ours.into_iter().map(OsString::from));
        cli = Cli::parse_from(&arguments);
    }
    logging::start(cli.mount.verbose);
    let (path, result) = match (&cli.command, &cli.mount.source) {
        (Some(Command::Status { path }), _) => (path, tools::status(path).map(|()| true)),
        (Some(Command::Compress { path }), _) => (path, tools::compress(path)),
        (Some(Command::Decompress { source }), _) => (source, tools::decompress(source)),
        (None, Some(source)) => (source, mount(source, &cli.mount, flags).map(|()| true)),
        (None, None) => {
            eprintln!("squeezefs: which directory? See squeezefs --help");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("squeezefs: {}: {error}", path.display());
            ExitCode::FAILURE
        }
    }
}

fn mount(source: &Path, args: &Mount, flags: Vec<MountOption>) -> io::Result<()> {
    let source = source.canonicalize()?;
    let mountpoint = match &args.mountpoint {
        Some(mountpoint) => mountpoint.canonicalize()?,
        None => source.clone(),
    };
    if tools::is_mounted(&source) {
        return Err(io::Error::other("is already mounted"));
    }
    if mountpoint != source && (mountpoint.starts_with(&source) || source.starts_with(&mountpoint)) {
        return Err(io::Error::other("source and mountpoint must be the same or apart from each other"));
    }
    // New files get exactly the permissions that the kernel tells us
    rustix::process::umask(rustix::fs::Mode::empty());
    // Every open file needs a descriptor here too
    let limit = getrlimit(Resource::Nofile);
    let _ = setrlimit(Resource::Nofile, Rlimit { current: limit.maximum, ..limit });

    let options = Options {
        level: args.level,
        min_saving: f64::from(args.min_saving) / 100.0,
        delay: Duration::from_secs(args.delay),
        recheck: args.recheck,
        threads: crew::processors(),
    };
    let engine = Arc::new(Engine::new(Lower::open(&source)?, options));
    let read_only = flags.contains(&MountOption::RO);
    let wishes = Wishes {
        allow_other: args.allow_other,
        write_cache: args.write_cache,
        busy_wait: !args.no_busy_wait,
        flags,
    };
    // One that comes right after mounting must unmount too
    let signals = hold_signals();
    let mut session = mount_engine(engine.clone(), &source, &mountpoint, &wishes)?;

    if !args.foreground {
        // From here on the mount answers, so the command can return
        go_to_background()?;
    }
    unmount_on_signals(signals, session.unmount_callable())?;
    if read_only {
        // Then nothing changes below either
        return session.run();
    }
    let worker = Worker::start(engine.clone(), f64::from(args.idle_threshold) / 100.0)?;
    let result = session.run();
    drop(worker);
    engine.save_all_lists();
    result
}

/// Must be called before there are threads.
fn go_to_background() -> io::Result<()> {
    // SAFETY: there is only this thread, so the child can go on as usual
    match unsafe { libc::fork() } {
        -1 => return Err(io::Error::last_os_error()),
        0 => {}
        // SAFETY: ends the process without unmounting, which is up to the child now
        _ => unsafe { libc::_exit(0) },
    }
    rustix::process::setsid()?;
    std::env::set_current_dir("/")?;
    let null = std::fs::File::options().read(true).write(true).open("/dev/null")?;
    dup2_stdin(&null)?;
    dup2_stdout(&null)?;
    dup2_stderr(&null)?;
    logging::to_system_log();
    Ok(())
}

/// These signals wait from now on, in all threads that start later, until `unmount_on_signals` takes them.
fn hold_signals() -> libc::sigset_t {
    // SAFETY: the set is initialized by sigemptyset before it is used
    unsafe {
        let mut signals = std::mem::zeroed();
        libc::sigemptyset(&mut signals);
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut signals, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut());
        signals
    }
}

fn unmount_on_signals(signals: libc::sigset_t, mut unmounter: fuser::SessionUnmounter) -> io::Result<()> {
    let wait = move || {
        loop {
            let mut signal = 0;
            // SAFETY: both point to valid values
            unsafe { libc::sigwait(&signals, &mut signal) };
            match unmounter.unmount() {
                Ok(()) => return,
                Err(error) => log::error!("cannot unmount: {error}"),
            }
        }
    };
    std::thread::Builder::new().name("signals".to_string()).spawn(wait).map(drop)
}
