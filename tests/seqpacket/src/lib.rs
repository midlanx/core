//! `SeqPacket` contra el kernel real: un fd por `SCM_RIGHTS`, límites de datagrama, `EBADF` al
//! mandar un fd cerrado y `EMSGSIZE` si el buffer es chico. Sale 0 si pasa, 1 si falla.
#![no_std]

extern crate midlanx_core;

use core::fmt::Write;
use midland_uapi::consts::{EAGAIN, EBADF, EMSGSIZE};
use midland_uapi::raw;
use midlanx_core::errno;
use midlanx_core::event_fd::EventFd;
use midlanx_core::seqpacket::SeqPacket;

struct Out;

impl Write for Out {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let mut b = s.as_bytes();
        while !b.is_empty() {
            let n = unsafe { raw::write(1, b.as_ptr(), b.len() as u64) };
            if n <= 0 {
                return Err(core::fmt::Error);
            }
            b = &b[n as usize..];
        }
        Ok(())
    }
}

macro_rules! require {
    ($c:expr, $($a:tt)*) => {
        if !($c) {
            let _ = write!(Out, "FALLA {}:{}: ", file!(), line!());
            let _ = writeln!(Out, $($a)*);
            return 1;
        }
    };
}

macro_rules! tri {
    ($e:expr, $what:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => {
                let _ = writeln!(Out, "FALLA {}:{}: {}: errno {}", file!(), line!(), $what, e.0);
                return 1;
            }
        }
    };
}

fn run() -> i32 {
    let (a, b) = tri!(SeqPacket::pair(), "pair");
    let mut buf = [0u8; 64];

    // 1. Un eventfd viaja por SCM_RIGHTS: el recibido y el original son el mismo objeto.
    let ev = tri!(EventFd::new(), "eventfd");
    tri!(a.send(b"toma", Some(ev.as_fd())), "send con fd");
    let (n, fd) = tri!(b.recv(&mut buf), "recv con fd");
    require!(&buf[..n] == b"toma", "contenido: {:?}", &buf[..n]);
    let Some(fd) = fd else {
        let _ = writeln!(Out, "FALLA: no llegó el fd");
        return 1;
    };
    require!(
        fd.as_raw() != ev.as_fd().as_raw(),
        "el fd recibido es el mismo número (no se duplicó)"
    );
    let ev2 = EventFd::from_fd(fd);
    tri!(ev2.signal(42), "signal por el recibido");
    let v = tri!(ev.take(), "take por el original");
    require!(v == Some(42), "valor: {:?}", v);
    // Un mensaje sin fd no trae fd.
    tri!(a.send(b"solo", None), "send sin fd");
    let (n, fd) = tri!(b.recv(&mut buf), "recv sin fd");
    require!(
        &buf[..n] == b"solo" && fd.is_none(),
        "sin fd: n={n}, fd={}",
        fd.is_some()
    );
    let _ = writeln!(Out, "1. eventfd por SCM_RIGHTS: OK");

    // 2. Límites de datagrama: dos send, dos recv, cada uno con lo suyo.
    tri!(a.send(b"uno", None), "send 1");
    tri!(a.send(b"dos dos", None), "send 2");
    let (n1, _) = tri!(b.recv(&mut buf), "recv 1");
    require!(&buf[..n1] == b"uno", "datagrama 1: {:?}", &buf[..n1]);
    let (n2, _) = tri!(b.recv(&mut buf), "recv 2");
    require!(&buf[..n2] == b"dos dos", "datagrama 2: {:?}", &buf[..n2]);
    let _ = writeln!(Out, "2. límites del datagrama: OK");

    // 3. Control: un fd ya cerrado no se manda como éxito.
    let dead = tri!(EventFd::new(), "eventfd").into_fd();
    let raw_dead = dead.as_raw();
    tri!(dead.close(), "close");
    let bad = unsafe { midlanx_core::BorrowedFd::borrow_raw(raw_dead) };
    let r = a.send(b"x", Some(bad));
    require!(r == Err(errno(EBADF)), "esperaba EBADF, vino {:?}", r.map_err(|e| e.0));
    let _ = writeln!(Out, "3. fd cerrado: EBADF: OK");

    // 4. Buffer chico: EMSGSIZE, no un mensaje cortado en silencio.
    tri!(a.send(b"0123456789", None), "send largo");
    let mut small = [0u8; 4];
    let r = b.recv(&mut small);
    require!(
        r.as_ref().err() == Some(&errno(EMSGSIZE)),
        "esperaba EMSGSIZE, vino {:?}",
        r.map(|x| x.0).map_err(|e| e.0)
    );
    let _ = writeln!(Out, "4. truncado: EMSGSIZE: OK");

    // 5. Sin bloquear: con el par sin leer, send_sin_esperar llena la cola y da EAGAIN (no se traba),
    //    y después de leer uno vuelve a entrar. Control: el mismo send bloqueante se trabaría (no se
    //    prueba: colgaría el test); lo que se mide es que el no bloqueante NO se traba.
    let (c, d) = tri!(SeqPacket::pair(), "pair");
    let mut n = 0u32;
    let fin = loop {
        match c.send_sin_esperar(&[0u8; 16], None) {
            Ok(()) => n += 1,
            Err(e) => break e,
        }
        require!(n < 1_000_000, "un millón de datagramas sin EAGAIN");
    };
    require!(fin == errno(EAGAIN), "la cola llena dio errno {}, no EAGAIN", fin.0);
    require!(n > 0, "ni un datagrama entró");
    let (m, _) = tri!(d.recv(&mut buf), "recv uno");
    require!(m == 16, "recv {m}");
    tri!(c.send_sin_esperar(&[0u8; 16], None), "send después de leer uno");
    let _ = writeln!(
        Out,
        "5. sin bloquear: {n} datagramas de 16 B y después EAGAIN; al leer uno, entra otro: OK"
    );

    let _ = writeln!(Out, "seqpacket: OK");
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn main(_argc: i32, _argv: *const *const u8) -> i32 {
    run()
}
