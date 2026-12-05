//! Los recursos del kernel con dueño (ADR 0003 §1 y §2), escritos a mano encima de lo crudo que
//! genera `midland-uapi` desde el kernel fijado. Es la "frontera del diseño a mano" del doc 07:
//! el número de syscall, el número de ioctl y el layout de cada struct vienen del kernel; acá se
//! decide quién es dueño de qué y qué operación vale sobre cada tipo.
//!
//! `no_std`. Fuera de [`alloc`] (el malloc de Midland) nada usa heap; [`rt`] (feature `rt`) lo pone como
//! `#[global_allocator]` del binario final, con el `#[panic_handler]`. Los threads ([`thread`]) guardan su closure
//! en la misma región de `mmap` que su pila y su TLS.
#![no_std]
#![feature(thread_local)]

pub mod alloc;
pub mod dir;
pub mod dma_buf;
pub mod drm;
pub mod epoll;
pub mod event_fd;
pub mod input;
pub mod inotify;
pub mod mem;
pub mod rseq;
#[cfg(feature = "rt")]
pub mod rt;
pub mod seqpacket;
pub mod sync;
pub mod thread;
pub mod sync_file;
pub mod time;
pub mod uinput;
pub mod vdso;

pub use midland_uapi::fd::{BorrowedFd, Errno, OwnedFd};

/// `Result` con el errno del kernel.
pub type Result<T> = core::result::Result<T, Errno>;

/// El retorno crudo de una syscall, a `Result`.
#[inline]
pub(crate) fn check(r: isize) -> Result<usize> {
    midland_uapi::fd::check(r)
}

/// Un errno de `midland_uapi::consts` (u32) como [`Errno`].
#[inline]
pub const fn errno(e: u32) -> Errno {
    Errno(e as u16)
}
