//! Extended attributes with `getxattrat`, `setxattrat` and `listxattrat` (Linux 6.13).

use super::At;
use crate::{Result, check};
use core::ffi::CStr;
use midland_uapi::raw;
use midland_uapi::types::xattr_args;

const ARGS: u64 = core::mem::size_of::<xattr_args>() as u64;

/// The kernel caps values at 64 KiB and rejects anything larger, so clamping never hides a cut.
fn len(n: usize) -> u32 {
    n.min(u32::MAX as usize) as u32
}

/// Reads an attribute into `value` and returns its size. An empty `value` only asks for the size.
#[allow(deprecated)]
pub fn get(at: At<'_>, name: &CStr, value: &mut [u8]) -> Result<usize> {
    let (dfd, path, flags) = at.parts();
    let mut args = xattr_args {
        value: value.as_mut_ptr() as u64,
        size: len(value.len()),
        flags: 0,
    };
    check(unsafe { raw::getxattrat(dfd, path, flags, name.as_ptr().cast(), &mut args, ARGS) })
}

/// `flags`: 0, `XATTR_CREATE` or `XATTR_REPLACE`.
#[allow(deprecated)]
pub fn set(at: At<'_>, name: &CStr, value: &[u8], flags: u32) -> Result<()> {
    let (dfd, path, at_flags) = at.parts();
    let args = xattr_args {
        value: value.as_ptr() as u64,
        size: len(value.len()),
        flags,
    };
    check(unsafe { raw::setxattrat(dfd, path, at_flags, name.as_ptr().cast(), &args, ARGS) }).map(|_| ())
}

/// Writes the names, each one ending in NUL, and returns the total size. An empty `list` only asks for the size.
#[allow(deprecated)]
pub fn list(at: At<'_>, list: &mut [u8]) -> Result<usize> {
    let (dfd, path, flags) = at.parts();
    check(unsafe { raw::listxattrat(dfd, path, flags, list.as_mut_ptr(), list.len() as u64) })
}
