//! Los recursos del kernel con dueño (ADR 0003 §1 y §2), escritos a mano encima de lo crudo que
//! genera `midland-uapi` desde el kernel fijado. Es la "frontera del diseño a mano" del doc 07:
//! el número de syscall, el número de ioctl y el layout de cada struct vienen del kernel; acá se
//! decide quién es dueño de qué y qué operación vale sobre cada tipo.
//!
//! `no_std`. Fuera de [`alloc`] (el malloc de Midland) sólo usan heap las features `fs`, `users` y `executor`; [`rt`] (feature `rt`) lo pone como
//! `#[global_allocator]` del binario final, con el `#[panic_handler]`. Los threads ([`thread`]) guardan su closure
//! en la misma región de `mmap` que su pila y su TLS.
#![no_std]
#![feature(thread_local)]

#[cfg(any(feature = "fs", feature = "users", feature = "executor"))]
extern crate alloc as heap;

pub mod alloc;
#[cfg(feature = "c-abi")]
pub mod c_abi;
pub mod dir;
pub mod dma_buf;
pub mod drm;
pub mod epoll;
pub mod event_fd;
#[cfg(feature = "executor")]
pub mod executor;
#[cfg(feature = "fs")]
pub mod fs;
pub mod inotify;
pub mod input;
pub mod mem;
#[cfg(feature = "recursive-mutex")]
pub mod recursive_mutex;
pub mod rseq;
#[cfg(feature = "rt")]
pub mod rt;
pub mod seqpacket;
pub mod sync;
pub mod sync_file;
pub mod thread;
pub mod time;
pub mod uinput;
#[cfg(feature = "users")]
pub mod users;
pub mod vdso;

pub use midland_uapi::fd::{BorrowedFd, Errno, OwnedFd};

/// `Result` con el errno del kernel.
pub type Result<T> = core::result::Result<T, Errno>;

/// El retorno crudo de una syscall, a `Result`.
#[inline]
pub(crate) fn check(r: isize) -> Result<usize> {
    midland_uapi::fd::check(r)
}

/// Termina el proceso con SIGABRT, sin pasar por la libc. `tgkill` al propio hilo, y no `kill` al proceso: la señal
/// llega antes de que la syscall vuelva y el volcado apunta al hilo que falló. Si alguien la bloqueó o la atiende
/// y vuelve, el proceso sale igual, con 134 (128 + SIGABRT).
pub(crate) fn abort() -> ! {
    use midland_uapi::{consts::SIGABRT, raw};
    unsafe {
        raw::tgkill(raw::getpid() as i32, raw::gettid() as i32, SIGABRT as i32);
        raw::exit_group(134)
    }
}

/// Un errno de `midland_uapi::consts` (u32) como [`Errno`].
#[inline]
pub const fn errno(e: u32) -> Errno {
    Errno(e as u16)
}
