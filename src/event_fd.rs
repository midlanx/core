//! `EventFd`: dueño de un eventfd, un contador de 64 bits del kernel que se vigila con `epoll`.
//!
//! Es el ritmo de frames del ADR 0003 §4 (`Surface::pacing_fd`): quien marca el ritmo suma, y el
//! bucle de la app lo ve listo en su `epoll` y lo lee (lo pone en 0). Varias señales antes de leer
//! se juntan en una sola lectura: eso es lo que se quiere de un ritmo.

use crate::{BorrowedFd, OwnedFd, Result, check, errno};
use midland_uapi::consts::{EAGAIN, EFD_CLOEXEC, EFD_NONBLOCK, EIO};
use midland_uapi::{owned, raw};

pub struct EventFd {
    fd: OwnedFd,
}

impl EventFd {
    /// Un eventfd en 0, no bloqueante y close-on-exec: se espera con `epoll`, nunca con `read`.
    pub fn new() -> Result<EventFd> {
        Ok(EventFd {
            fd: owned::eventfd2(0, (EFD_CLOEXEC | EFD_NONBLOCK) as i32)?,
        })
    }

    /// Suma `n` al contador (`write` de 8 bytes). Despierta a quien lo vigile.
    pub fn signal(&self, n: u64) -> Result<()> {
        let r = check(unsafe { raw::write(self.fd.as_raw() as u32, (&n as *const u64).cast(), 8) })?;
        if r != 8 { Err(errno(EIO)) } else { Ok(()) }
    }

    /// Lee y pone en 0 el contador. `Ok(None)` si estaba en 0 (no había señal).
    pub fn take(&self) -> Result<Option<u64>> {
        let mut v = 0u64;
        match check(unsafe { raw::read(self.fd.as_raw() as u32, (&mut v as *mut u64).cast(), 8) }) {
            Ok(8) => Ok(Some(v)),
            Ok(_) => Err(errno(EIO)),
            Err(e) if e == errno(EAGAIN) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.borrow()
    }

    /// Toma un fd que ya es un eventfd (por ejemplo, el que vuelve por el ABI de C). Si no lo
    /// es, `signal`/`take` fallan con el error del kernel.
    pub fn from_fd(fd: OwnedFd) -> EventFd {
        EventFd { fd }
    }

    /// Entrega el fd: el que lo recibe pasa a ser su dueño.
    pub fn into_fd(self) -> OwnedFd {
        self.fd
    }
}
