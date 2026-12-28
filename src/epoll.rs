//! `Epoll`: dueño de un fd de epoll.

use crate::{BorrowedFd, OwnedFd, Result, check};
use midland_uapi::consts::{ENOSYS, EPOLL_CLOEXEC, EPOLL_CTL_ADD, EPOLL_CTL_DEL, EPOLL_CTL_MOD};
use midland_uapi::disponible::EpollPwait2;
use midland_uapi::types::epoll_event;
use midland_uapi::{owned, raw};

pub use midland_uapi::types::epoll_event as Event;

pub struct Epoll {
    fd: OwnedFd,
    /// La prueba de que el kernel tiene `epoll_pwait2`: se sondea una vez, al crear, y no en cada espera.
    pwait2: Option<EpollPwait2>,
}

impl Epoll {
    pub fn new() -> Result<Epoll> {
        Ok(Epoll {
            fd: owned::epoll_create1(EPOLL_CLOEXEC as i32)?,
            pwait2: EpollPwait2::sondear(),
        })
    }

    /// Vigila `fd` con `events` (`EPOLLIN`…). `token` vuelve en cada evento. El fd vigilado se
    /// presta: el préstamo dura sólo la llamada, y si el dueño lo cierra el kernel lo saca solo.
    pub fn add(&self, fd: BorrowedFd<'_>, events: u32, token: u64) -> Result<()> {
        let mut ev = epoll_event { events, data: token };
        check(unsafe { raw::epoll_ctl(self.fd.as_raw(), EPOLL_CTL_ADD as i32, fd.as_raw(), &mut ev) })?;
        Ok(())
    }

    /// Changes the events and the token of an `fd` that is already watched. It also rearms an `EPOLLONESHOT` one.
    pub fn modify(&self, fd: BorrowedFd<'_>, events: u32, token: u64) -> Result<()> {
        let mut ev = epoll_event { events, data: token };
        check(unsafe { raw::epoll_ctl(self.fd.as_raw(), EPOLL_CTL_MOD as i32, fd.as_raw(), &mut ev) })?;
        Ok(())
    }

    pub fn remove(&self, fd: BorrowedFd<'_>) -> Result<()> {
        let mut ev = epoll_event { events: 0, data: 0 };
        check(unsafe { raw::epoll_ctl(self.fd.as_raw(), EPOLL_CTL_DEL as i32, fd.as_raw(), &mut ev) })?;
        Ok(())
    }

    /// Espera hasta `timeout_ms` (-1: sin plazo). Devuelve cuántos de `out` llenó; 0 si venció.
    /// `EINTR` cuenta como 0: quien llama vuelve a esperar con su propio plazo.
    pub fn wait(&self, out: &mut [epoll_event], timeout_ms: i32) -> Result<usize> {
        let n = out.len().min(i32::MAX as usize) as i32;
        match check(unsafe { raw::epoll_wait(self.fd.as_raw(), out.as_mut_ptr(), n, timeout_ms) }) {
            Err(e) if e == crate::errno(midland_uapi::consts::EINTR) => Ok(0),
            r => r,
        }
    }

    /// Como [`Epoll::wait`], con el plazo en ns (`epoll_pwait2`, `fs/eventpoll.c`): un plazo en ms
    /// redondeado hacia abajo vuelve antes de tiempo (y quien espera un instante gira en vacío), y hacia
    /// arriba se pasa hasta 1 ms. `None`: sin plazo. `ENOSYS` si el kernel no la tiene (< 5.11).
    pub fn wait_ns(&self, out: &mut [epoll_event], timeout_ns: Option<u64>) -> Result<usize> {
        let pwait2 = self.pwait2.ok_or(crate::errno(ENOSYS))?;
        let n = out.len().min(i32::MAX as usize) as i32;
        let ts = timeout_ns.map(|t| midland_uapi::types::__kernel_timespec {
            tv_sec: (t / 1_000_000_000) as i64,
            tv_nsec: (t % 1_000_000_000) as i64,
        });
        let p = ts.as_ref().map_or(core::ptr::null(), |t| t as *const _);
        match check(unsafe { pwait2.epoll_pwait2(self.fd.as_raw(), out.as_mut_ptr(), n, p, core::ptr::null(), 0) }) {
            Err(e) if e == crate::errno(midland_uapi::consts::EINTR) => Ok(0),
            r => r,
        }
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.borrow()
    }
}
