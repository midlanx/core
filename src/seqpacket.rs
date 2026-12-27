//! `SeqPacket`: dueño de un socket `AF_UNIX` / `SOCK_SEQPACKET`, el canal entre la plataforma y
//! una app. Una app lo recibe ya armado en el fd 3 ([`SeqPacket::from_fd`]).
//!
//! `SEQPACKET` es orientado a mensajes y confiable: un `send` es un datagrama, un `recv` trae
//! exactamente un datagrama (nunca dos pegados, nunca la mitad de uno). Cada mensaje puede llevar
//! un fd por `SCM_RIGHTS`: el kernel lo duplica en el proceso que recibe.
//!
//! Lo que este módulo no deja pasar en silencio:
//! - un mensaje más grande que el buffer de `recv` (`MSG_TRUNC`) es `EMSGSIZE`: el resto se perdió;
//! - más de un fd, o el espacio de control truncado (`MSG_CTRUNC`), es `EPROTO`. Los fds que sí
//!   llegaron se cierran (son `OwnedFd`): nada se filtra.
//!
//! `user_msghdr` sale generado por `just uapi-ui`; `cmsghdr` y las constantes de socket, a mano
//! con asserts de layout (ver el comentario de abajo: se verificaron contra el header del kernel).

use crate::{BorrowedFd, OwnedFd, Result, check, errno};
use core::mem::size_of;
use midland_uapi::consts::{EINTR, EMSGSIZE, EPROTO, O_CLOEXEC, SOL_SOCKET};
use midland_uapi::raw;
use midland_uapi::types::{iovec, user_msghdr};

// Lo que el kernel define en `include/linux/socket.h` y `include/linux/net.h` (no son UAPI: no
// están en `include/uapi`, así que el oráculo de `uapi-ui` no los acepta y van a mano). Cada valor
// y cada offset de abajo se verificó contra el header del kernel fijado, en el contexto de Kbuild
// de `net/socket.c` (clang `-fsyntax-only` con `_Static_assert` sobre esos mismos números, contra
// `linux/socket.h` y `linux/net.h`). `user_msghdr` sí sale generado (la usa la firma de `sendmsg`).
/// `linux/include/linux/socket.h:205`. La cubre `tests/seqpacket` (sin ella, `socketpair` falla).
const AF_UNIX: u32 = 1;
/// `enum sock_type`, `linux/include/linux/net.h:89` (no es un `#define`). La cubre `tests/seqpacket`,
/// caso 2 (los límites del datagrama sólo se respetan con SEQPACKET).
const SOCK_SEQPACKET: u32 = 5;
/// `SOCK_CLOEXEC` es `O_CLOEXEC`, `linux/include/linux/net.h:101`; el assert de abajo fija el valor.
const SOCK_CLOEXEC: u32 = O_CLOEXEC;
/// `linux/include/linux/socket.h:192`. La cubre `tests/seqpacket`, caso 1 (el fd llega y se usa).
const SCM_RIGHTS: u32 = 1;
/// `linux/include/linux/socket.h:324`. La cubre `tests/seqpacket`, caso 4 (EMSGSIZE).
const MSG_TRUNC: u32 = 0x20;
/// `linux/include/linux/socket.h:322`. Sin test propio: se ve sólo si el kernel recorta el control.
const MSG_CTRUNC: u32 = 8;
/// `linux/include/linux/socket.h:348`. La cubre `tests/seqpacket`, caso 1 (el fd recibido es close-on-exec).
const MSG_CMSG_CLOEXEC: u32 = 0x4000_0000;
/// `linux/include/linux/socket.h:325`. La cubre `tests/seqpacket`, caso 5 (la cola llena da EAGAIN
/// en vez de bloquear).
const MSG_DONTWAIT: u32 = 0x40;

/// `struct cmsghdr`, `linux/include/linux/socket.h:119`. La cubre `tests/seqpacket`, caso 1.
#[repr(C, align(8))]
struct cmsghdr {
    cmsg_len: u64,
    cmsg_level: i32,
    cmsg_type: i32,
}
const _: () = assert!(size_of::<cmsghdr>() == 16);
const _: () = assert!(core::mem::offset_of!(cmsghdr, cmsg_len) == 0);
const _: () = assert!(core::mem::offset_of!(cmsghdr, cmsg_level) == 8);
const _: () = assert!(core::mem::offset_of!(cmsghdr, cmsg_type) == 12);
const _: () = assert!(SOCK_CLOEXEC == 0o2000000);

/// `CMSG_ALIGN` de x86_64: múltiplo de `sizeof(long)`.
const fn align(n: usize) -> usize {
    (n + 7) & !7
}
const HDR: usize = align(size_of::<cmsghdr>());
const FD: usize = size_of::<i32>();
/// `CMSG_SPACE(sizeof(int))`: lo que ocupa un mensaje de control con un fd.
const SPACE_ONE: usize = HDR + align(FD);
/// Espacio de control al recibir: hasta 4 fds. Más de uno ya es un error, y se ven antes de cerrar.
const RECV_CTL: usize = HDR + align(4 * FD);

#[repr(C, align(8))]
struct Ctl<const N: usize>([u8; N]);

pub struct SeqPacket {
    fd: OwnedFd,
}

impl SeqPacket {
    /// Un par conectado (`socketpair`), close-on-exec en los dos extremos.
    pub fn pair() -> Result<(SeqPacket, SeqPacket)> {
        let mut sv = [-1i32; 2];
        check(unsafe {
            raw::socketpair(
                AF_UNIX as i32,
                (SOCK_SEQPACKET | SOCK_CLOEXEC) as i32,
                0,
                sv.as_mut_ptr(),
            )
        })?;
        let (a, b) = unsafe { (OwnedFd::from_raw(sv[0]), OwnedFd::from_raw(sv[1])) };
        Ok((SeqPacket { fd: a }, SeqPacket { fd: b }))
    }

    /// Adopta un fd que ya es un socket `SEQPACKET` (el fd 3 que deja la plataforma). Si no lo es,
    /// `send`/`recv` fallan con el error del kernel.
    pub fn from_fd(fd: OwnedFd) -> SeqPacket {
        SeqPacket { fd }
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.borrow()
    }

    /// Entrega el fd: quien lo recibe pasa a ser su dueño.
    pub fn into_fd(self) -> OwnedFd {
        self.fd
    }

    /// Manda `data` como un solo datagrama, con `fd` (si hay) por `SCM_RIGHTS`. Bloquea si la cola
    /// del par está llena. El fd sigue siendo de quien lo prestó: el kernel manda un duplicado.
    pub fn send(&self, data: &[u8], fd: Option<BorrowedFd<'_>>) -> Result<()> {
        self.send_flags(data, fd, 0)
    }

    /// Como [`SeqPacket::send`], pero sin bloquear (`MSG_DONTWAIT`): con la cola del par llena da
    /// `EAGAIN` y no manda nada. Para quien no puede quedar trabado por un par que dejó de leer (la
    /// plataforma, con una app colgada).
    pub fn send_sin_esperar(&self, data: &[u8], fd: Option<BorrowedFd<'_>>) -> Result<()> {
        self.send_flags(data, fd, MSG_DONTWAIT)
    }

    fn send_flags(&self, data: &[u8], fd: Option<BorrowedFd<'_>>, flags: u32) -> Result<()> {
        let mut iov = iovec {
            iov_base: data.as_ptr() as *mut _,
            iov_len: data.len() as u64,
        };
        let mut ctl = Ctl::<SPACE_ONE>([0; SPACE_ONE]);
        let mut msg = user_msghdr {
            msg_name: core::ptr::null_mut(),
            msg_namelen: 0,
            msg_iov: &mut iov,
            msg_iovlen: 1,
            msg_control: core::ptr::null_mut(),
            msg_controllen: 0,
            msg_flags: 0,
        };
        if let Some(f) = fd {
            let h = cmsghdr {
                cmsg_len: (HDR + FD) as u64,
                cmsg_level: SOL_SOCKET as i32,
                cmsg_type: SCM_RIGHTS as i32,
            };
            unsafe {
                (ctl.0.as_mut_ptr() as *mut cmsghdr).write(h);
                (ctl.0.as_mut_ptr().add(HDR) as *mut i32).write(f.as_raw());
            }
            msg.msg_control = ctl.0.as_mut_ptr().cast();
            msg.msg_controllen = SPACE_ONE as u64;
        }
        loop {
            match check(unsafe { raw::sendmsg(self.fd.as_raw(), &mut msg, flags) }) {
                Ok(n) if n == data.len() => return Ok(()),
                // SEQPACKET no parte un datagrama: o va entero o es error.
                Ok(_) => return Err(errno(EPROTO)),
                Err(e) if e == errno(EINTR) => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Recibe un datagrama en `buf`: devuelve cuántos bytes y el fd que traía (si traía uno).
    /// Bloquea hasta que haya un mensaje. `Ok((0, None))` es un datagrama vacío o el par cerrado.
    pub fn recv(&self, buf: &mut [u8]) -> Result<(usize, Option<OwnedFd>)> {
        let mut iov = iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len() as u64,
        };
        let mut ctl = Ctl::<RECV_CTL>([0; RECV_CTL]);
        let mut msg = user_msghdr {
            msg_name: core::ptr::null_mut(),
            msg_namelen: 0,
            msg_iov: &mut iov,
            msg_iovlen: 1,
            msg_control: ctl.0.as_mut_ptr().cast(),
            msg_controllen: RECV_CTL as u64,
            msg_flags: 0,
        };
        let n = loop {
            msg.msg_controllen = RECV_CTL as u64;
            match check(unsafe { raw::recvmsg(self.fd.as_raw(), &mut msg, MSG_CMSG_CLOEXEC) }) {
                Ok(n) => break n,
                Err(e) if e == errno(EINTR) => {}
                Err(e) => return Err(e),
            }
        };
        // Primero adoptar todos los fds que llegaron: si hay un error, el Drop los cierra.
        let mut got: Option<OwnedFd> = None;
        let mut extra = false;
        let ctl_len = (msg.msg_controllen as usize).min(RECV_CTL);
        let mut off = 0;
        while off + HDR <= ctl_len {
            let h = unsafe { (ctl.0.as_ptr().add(off) as *const cmsghdr).read() };
            let len = h.cmsg_len as usize;
            if len < HDR || off + len > ctl_len {
                return Err(errno(EPROTO));
            }
            if h.cmsg_level == SOL_SOCKET as i32 && h.cmsg_type == SCM_RIGHTS as i32 {
                let cnt = (len - HDR) / FD;
                for i in 0..cnt {
                    let raw_fd = unsafe { (ctl.0.as_ptr().add(off + HDR + i * FD) as *const i32).read() };
                    let fd = unsafe { OwnedFd::from_raw(raw_fd) };
                    if got.is_none() {
                        got = Some(fd);
                    } else {
                        extra = true; // `fd` se cierra al salir del scope
                    }
                }
            }
            off += align(len);
        }
        if msg.msg_flags & MSG_TRUNC != 0 {
            return Err(errno(EMSGSIZE));
        }
        if msg.msg_flags & MSG_CTRUNC != 0 || extra {
            return Err(errno(EPROTO));
        }
        Ok((n, got))
    }
}
