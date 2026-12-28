//! File metadata straight from the kernel (feature `fs`): `statx`, timestamps, temporary names, extended attributes
//! ([`xattr`]) and directory trees ([`walk`]).
//!
//! `statx` needs Linux 4.11 and the `*xattrat` calls 6.13. Before that they return `ENOSYS`.

pub mod walk;
pub mod xattr;

use crate::{BorrowedFd, Result, check, errno};
use core::ffi::CStr;
use midland_uapi::consts::{
    AT_EMPTY_PATH, AT_FDCWD, AT_NO_AUTOMOUNT, AT_SYMLINK_NOFOLLOW, EEXIST, EINVAL, EIO, ENOENT, STATX_BASIC_STATS,
};
use midland_uapi::raw;

pub use midland_uapi::types::__kernel_timespec as Timespec;
pub use midland_uapi::types::statx as Stat;

/// What a call acts on: an open file, or a path. With `follow`, a final symbolic link is resolved.
#[derive(Clone, Copy)]
pub enum At<'a> {
    Fd(BorrowedFd<'a>),
    Path { path: &'a CStr, follow: bool },
}

impl At<'_> {
    /// The directory fd, path and `AT_*` flags the kernel takes.
    fn parts(&self) -> (i32, *const u8, u32) {
        match self {
            At::Fd(fd) => (fd.as_raw(), c"".as_ptr().cast(), AT_EMPTY_PATH),
            At::Path { path, follow } => (
                AT_FDCWD,
                path.as_ptr().cast(),
                if *follow { 0 } else { AT_SYMLINK_NOFOLLOW },
            ),
        }
    }
}

pub fn stat(at: At<'_>) -> Result<Stat> {
    let (dfd, path, flags) = at.parts();
    // SAFETY: all zeros is a valid `statx`.
    let mut st: Stat = unsafe { core::mem::zeroed() };
    #[allow(deprecated)] // ENOSYS reaches the caller: probing would cost one more syscall per call.
    check(unsafe { raw::statx(dfd, path, flags | AT_NO_AUTOMOUNT, STATX_BASIC_STATS, &mut st) })?;
    Ok(st)
}

/// Sets the access and modification times; `None` is now.
pub fn set_times(at: At<'_>, times: Option<&[Timespec; 2]>) -> Result<()> {
    let times = times.map_or(core::ptr::null_mut(), |t| t.as_ptr().cast_mut());
    let r = match at {
        // A null path means the fd itself, on every kernel.
        At::Fd(fd) => unsafe { raw::utimensat(fd.as_raw(), core::ptr::null(), times, 0) },
        At::Path { .. } => {
            let (dfd, path, flags) = at.parts();
            unsafe { raw::utimensat(dfd, path, times, flags as i32) }
        }
    };
    check(r).map(|_| ())
}

const SUFFIX: usize = 6;

/// Replaces the `XXXXXX` that ends `template` (before its NUL) so that no file has that name. Another process can
/// still take it: create it with `O_EXCL`. On error, `template` is left as it was.
pub fn temp_name(template: &mut [u8]) -> Result<()> {
    const CHARS: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    if !template.ends_with(b"XXXXXX\0") || CStr::from_bytes_with_nul(template).is_err() {
        return Err(errno(EINVAL));
    }
    let start = template.len() - 1 - SUFFIX;
    let mut result = Err(errno(EEXIST));
    for _ in 0..100 {
        let mut r = 0u64;
        match check(unsafe { raw::getrandom((&raw mut r).cast(), 8, 0) }) {
            Ok(8) => {}
            Ok(_) => return Err(errno(EIO)),
            Err(e) => {
                result = Err(e);
                break;
            }
        }
        for c in &mut template[start..start + SUFFIX] {
            *c = CHARS[(r % 62) as usize];
            r /= 62;
        }
        // SAFETY: checked above; the characters written are never NUL.
        let path = unsafe { CStr::from_bytes_with_nul_unchecked(template) };
        match stat(At::Path { path, follow: false }) {
            Ok(_) => {}
            Err(e) if e == errno(ENOENT) => return Ok(()),
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    template[start..start + SUFFIX].fill(b'X');
    result
}
