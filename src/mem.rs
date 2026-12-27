//! `Mapping`: dueño de una región de memoria anónima (`mmap`). Al soltarlo, `munmap`.
//!
//! Es la memoria de Midland sin la libc (RFC 0001 §10): pilas y TLS de los threads, y lo que use
//! un asignador propio. Nada de `malloc`.

use crate::{Result, check, errno};
use midland_uapi::consts::{EINVAL, MAP_ANONYMOUS, MAP_PRIVATE, PROT_READ, PROT_WRITE};
use midland_uapi::raw;

pub const PAGE: usize = 4096;

pub struct Mapping {
    ptr: *mut u8,
    len: usize,
}

// La región es memoria propia: se puede mover a otro thread y compartir por referencia (quien
// escribe adentro coordina con sus propios tipos).
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Mapping {
    /// `len` bytes (redondeados a página) de memoria anónima, privada, leíble y escribible, en
    /// cero. `extra_flags`: por ejemplo `MAP_STACK`.
    pub fn anon(len: usize, extra_flags: u32) -> Result<Mapping> {
        if len == 0 {
            return Err(errno(EINVAL));
        }
        let len = len.div_ceil(PAGE) * PAGE;
        let r = check(unsafe {
            raw::mmap(
                0,
                len as u64,
                (PROT_READ | PROT_WRITE) as u64,
                (MAP_PRIVATE | MAP_ANONYMOUS | extra_flags) as u64,
                u64::MAX,
                0,
            )
        })?;
        Ok(Mapping { ptr: r as *mut u8, len })
    }

    /// Cambia la protección de `[offset, offset + len)` (por ejemplo `PROT_NONE` para una página de
    /// guarda). Los dos tienen que ser múltiplos de página.
    pub fn protect(&self, offset: usize, len: usize, prot: u32) -> Result<()> {
        if !offset.is_multiple_of(PAGE) || !len.is_multiple_of(PAGE) || offset + len > self.len {
            return Err(errno(EINVAL));
        }
        check(unsafe { raw::mprotect(self.ptr.add(offset) as u64, len as u64, prot as u64) })?;
        Ok(())
    }

    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr
    }

    #[allow(clippy::len_without_is_empty)] // no hay mapeos vacíos: el kernel rechaza un mmap de 0 bytes
    pub fn len(&self) -> usize {
        self.len
    }

    /// Entrega la región sin desmapearla: queda viva hasta el fin del proceso (para el TLS del
    /// thread principal, por ejemplo).
    pub fn leak(self) -> *mut u8 {
        let p = self.ptr;
        core::mem::forget(self);
        p
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        let r = unsafe { raw::munmap(self.ptr as u64, self.len as u64) };
        // Un munmap que falla en una región propia es un error de lógica: fallar ruidoso.
        if r < 0 {
            panic!("Mapping: munmap dio errno {}", -r);
        }
    }
}
