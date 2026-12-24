//! Lets the kernel use a plain file itself, without asking us for each piece (FUSE passthrough).
//!
//! The kernel allows that only with `CAP_SYS_ADMIN`. Root has it. For others the program file can
//! have it as a *permitted* capability. It is made effective only for the one call that needs it,
//! so nothing else that we do for a program gets more rights than the user has.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Arc;

use fuser::BackingId;
use rustix::ioctl::opcode;
use rustix::thread::{CapabilitySet, capabilities, set_capabilities};

const NEEDED: CapabilitySet = CapabilitySet::SYS_ADMIN;
/// What root has and must not have here. The kernel keeps the rights of the one who hands over a
/// file, and uses them for all that programs write to it. With this one, the filesystem below would
/// not take the set-user-ID bit away when somebody writes to a program.
const HARMFUL: CapabilitySet = CapabilitySet::FSETID;

/// Whether the kernel would let us
pub fn is_allowed() -> bool {
    capabilities(None).is_ok_and(|sets| sets.permitted.contains(NEEDED))
}

/// Runs `call` with the capability. Capabilities belong to a thread, so no other one gets it.
fn with_capability<T>(call: impl FnOnce() -> T) -> io::Result<T> {
    let before = capabilities(None)?;
    let mut during = before;
    during.effective |= NEEDED;
    during.effective -= HARMFUL;
    if during.effective == before.effective {
        return Ok(call());
    }
    set_capabilities(None, during)?;
    let result = call();
    // Going on with other rights would be worse than ending
    set_capabilities(None, before).expect("cannot set the capabilities back");
    Ok(result)
}

/// A file that the kernel uses directly. Must be kept as long as any handle is open.
pub struct DirectFile {
    device: Arc<OwnedFd>,
    id: u32,
}

impl DirectFile {
    pub fn new(device: &Arc<OwnedFd>, file: &File) -> io::Result<DirectFile> {
        let id = with_capability(|| BackingId::create_raw(device, file))??;
        Ok(DirectFile { device: device.clone(), id })
    }

    pub fn id(&self) -> u32 {
        self.id
    }
}

impl Drop for DirectFile {
    fn drop(&mut self) {
        /// `FUSE_DEV_IOC_BACKING_CLOSE`
        const CLOSE: rustix::ioctl::Opcode = opcode::write::<u32>(229, 2);
        // SAFETY: the kernel only reads a number there
        let close = || unsafe { libc::ioctl(self.device.as_raw_fd(), CLOSE as _, &self.id) };
        // Fails after unmounting, and then it is closed anyway
        let _ = with_capability(close);
    }
}
