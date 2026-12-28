//! `Inotify`: dueño de un fd de inotify. Lo usa la espera de dispositivos de input.

use crate::{BorrowedFd, OwnedFd, Result, check};
use core::ffi::CStr;
use midland_uapi::consts::{EAGAIN, EINTR, IN_CLOEXEC, IN_NONBLOCK};
use midland_uapi::{owned, raw};

pub struct Inotify {
    fd: OwnedFd,
}

impl Inotify {
    /// No bloqueante y close-on-exec.
    pub fn new() -> Result<Inotify> {
        Ok(Inotify {
            fd: owned::inotify_init1((IN_NONBLOCK | IN_CLOEXEC) as i32)?,
        })
    }

    /// Vigila `path` con `mask` (`IN_CREATE | IN_ATTRIB`…). Devuelve el descriptor del watch.
    pub fn add_watch(&self, path: &CStr, mask: u32) -> Result<i32> {
        Ok(owned::inotify_add_watch(self.fd.borrow(), path, mask)? as i32)
    }

    /// Vacía la cola. Devuelve si había algo. Los nombres no importan acá: quien espera
    /// dispositivos vuelve a escanear el directorio entero.
    pub fn drain(&self) -> Result<bool> {
        // Alineado como struct inotify_event (u32).
        #[repr(C, align(4))]
        struct Buf([u8; 4096]);
        let mut buf = Buf([0; 4096]);
        let mut any = false;
        loop {
            let r = unsafe { raw::read(self.fd.as_raw() as u32, buf.0.as_mut_ptr(), buf.0.len() as u64) };
            match check(r) {
                Ok(0) => return Ok(any),
                Ok(_) => any = true,
                Err(e) if e.0 as u32 == EAGAIN => return Ok(any),
                Err(e) if e.0 as u32 == EINTR => continue,
                Err(e) => return Err(e),
            }
        }
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.borrow()
    }
}
