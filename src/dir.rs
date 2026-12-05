//! Leer un directorio con `getdents64`, sin libc y sin heap.

use crate::{check, Result};
use core::ffi::CStr;
use midland_uapi::consts::{AT_FDCWD, O_CLOEXEC, O_DIRECTORY, O_RDONLY};
use midland_uapi::types::linux_dirent64;
use midland_uapi::{owned, raw};

/// Llama a `f` con el nombre de cada entrada de `path` (sin `.` ni `..`). Si `f` devuelve
/// `false`, corta.
pub fn for_each(path: &CStr, mut f: impl FnMut(&[u8]) -> bool) -> Result<()> {
    let fd = owned::openat(AT_FDCWD, path, (O_RDONLY | O_DIRECTORY | O_CLOEXEC) as i32, 0)?;
    #[repr(C, align(8))]
    struct Buf([u8; 4096]);
    let mut buf = Buf([0; 4096]);
    loop {
        let n = check(unsafe {
            raw::getdents64(fd.as_raw() as u32, buf.0.as_mut_ptr().cast(), buf.0.len() as u32)
        })?;
        if n == 0 {
            return Ok(());
        }
        let mut off = 0;
        while off < n {
            // SAFETY: el kernel escribe registros linux_dirent64 enteros, alineados a 8, dentro
            // de los n bytes que devolvió; d_reclen es el largo de cada uno.
            let d = unsafe { &*(buf.0.as_ptr().add(off) as *const linux_dirent64) };
            let name_off = core::mem::offset_of!(linux_dirent64, d_name);
            let rec = &buf.0[off + name_off..off + d.d_reclen as usize];
            let name = &rec[..rec.iter().position(|&b| b == 0).unwrap_or(rec.len())];
            off += d.d_reclen as usize;
            if name == b"." || name == b".." {
                continue;
            }
            if !f(name) {
                return Ok(());
            }
        }
    }
}
