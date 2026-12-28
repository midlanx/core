//! #17, parte A: `DmaBuf` y `SyncFile` de `midlanx-core` contra el kernel real, sin GPU y sin
//! `card0`. Un dma-buf de memoria común por `/dev/udmabuf` (un memfd sellado), sus fences
//! implícitas como `sync_file`, `merge`, `epoll` y el cierre al soltar.
//!
//! Sale 0 si pasa, 77 si no hay `/dev/udmabuf` o permiso, 1 si algo falla.
#![no_std]

extern crate midlanx_core;

use core::fmt::Write;
use midland_uapi::consts::*;
use midland_uapi::ioctl::UDMABUF_CREATE;
use midland_uapi::types::udmabuf_create;
use midland_uapi::{owned, raw};
use midlanx_core::dma_buf::{Access, DmaBuf};
use midlanx_core::epoll::{Epoll, Event};
use midlanx_core::sync_file::{Status, SyncFile};
use midlanx_core::{Errno, OwnedFd, errno};

const SIZE: u64 = 64 * 1024;

struct Out;

impl Write for Out {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let mut b = s.as_bytes();
        while !b.is_empty() {
            let n = unsafe { raw::write(1, b.as_ptr(), b.len() as u64) };
            if n == -(EINTR as isize) {
                continue;
            }
            if n <= 0 {
                return Err(core::fmt::Error);
            }
            b = &b[n as usize..];
        }
        Ok(())
    }
}

macro_rules! outln {
    ($($a:tt)*) => {{ let _ = writeln!(Out, $($a)*); }};
}

macro_rules! require {
    ($c:expr, $($a:tt)*) => {
        if !($c) {
            let _ = write!(Out, "FALLA {}:{}: ", file!(), line!());
            outln!($($a)*);
            return 1;
        }
    };
}

macro_rules! tri {
    ($e:expr, $($a:tt)*) => {
        match $e {
            Ok(v) => v,
            Err(e) => {
                let _ = write!(Out, "FALLA {}:{}: ", file!(), line!());
                let _ = write!(Out, $($a)*);
                outln!(": {}", En(e));
                return 1;
            }
        }
    };
}

struct En(Errno);

impl core::fmt::Display for En {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let n = match self.0.0 as u32 {
            EPERM => "EPERM",
            ENOENT => "ENOENT",
            EBADF => "EBADF",
            EACCES => "EACCES",
            ENODEV => "ENODEV",
            EINVAL => "EINVAL",
            ENOTTY => "ENOTTY",
            _ => "?",
        };
        write!(f, "errno {} ({n})", self.0.0)
    }
}

fn s(b: &[u8]) -> &str {
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    core::str::from_utf8(&b[..n]).unwrap_or("?")
}

/// ¿Sigue abierto el fd `n` en este proceso? (`fcntl(F_GETFD)`; `EBADF` si no).
fn fd_open(n: i32) -> bool {
    (unsafe { raw::fcntl(n as u32, F_GETFD, 0) }) >= 0
}

/// Un dma-buf de memoria común: memfd sellado contra achicarse + `UDMABUF_CREATE`. `Err(None)` si
/// `/dev/udmabuf` no está o no hay permiso (SKIP); `Err(Some(e))` si falla otra cosa.
fn udmabuf(size: u64) -> core::result::Result<DmaBuf, Option<Errno>> {
    let dev = match owned::openat(AT_FDCWD, c"/dev/udmabuf", (O_RDWR | O_CLOEXEC) as i32, 0) {
        Ok(fd) => fd,
        Err(e) if e == errno(ENOENT) || e == errno(EACCES) || e == errno(EPERM) => {
            outln!("udmabuf: no se puede abrir /dev/udmabuf ({})", En(e));
            return Err(None);
        }
        Err(e) => return Err(Some(e)),
    };
    let mem = owned::memfd_create(c"midland-kms-types", MFD_CLOEXEC | MFD_ALLOW_SEALING).map_err(Some)?;
    owned::ftruncate(mem.borrow(), size as i64).map_err(Some)?;
    // udmabuf exige F_SEAL_SHRINK: que nadie achique la memoria debajo del dma-buf (udmabuf.c).
    midland_uapi::fd::check(unsafe { raw::fcntl(mem.as_raw() as u32, F_ADD_SEALS, F_SEAL_SHRINK as u64) })
        .map_err(Some)?;
    let c = udmabuf_create {
        memfd: mem.as_raw() as u32,
        flags: UDMABUF_FLAGS_CLOEXEC,
        offset: 0,
        size,
    };
    let fd = midland_uapi::fd::check(unsafe { raw::ioctl(dev.as_raw() as u32, UDMABUF_CREATE, &c as *const _ as u64) })
        .map_err(Some)?;
    // SAFETY: UDMABUF_CREATE devuelve un fd nuevo (dma_buf_fd).
    Ok(DmaBuf::from_fd(unsafe { OwnedFd::from_raw(fd as i32) }))
}

/// Parte A. 0 OK, 1 falla, 77 no pudo correr.
fn part_a() -> i32 {
    outln!("== A: DmaBuf y SyncFile (udmabuf, sin GPU) ==");
    let buf = match udmabuf(SIZE) {
        Ok(b) => b,
        Err(None) => {
            outln!("A: SKIP: sin /dev/udmabuf no hay un dma-buf sin GPU");
            return 77;
        }
        Err(Some(e)) => {
            outln!("FALLA: crear el udmabuf: {}", En(e));
            return 1;
        }
    };
    outln!("udmabuf de {} KiB: fd {}", SIZE / 1024, buf.as_fd().as_raw());

    // Sin fences: el kernel da un sync_file ya señalado (dma_buf_export_sync_file).
    let r = tri!(
        buf.export_sync_file(Access::Read),
        "DMA_BUF_IOCTL_EXPORT_SYNC_FILE (read)"
    );
    let w = tri!(
        buf.export_sync_file(Access::Write),
        "DMA_BUF_IOCTL_EXPORT_SYNC_FILE (write)"
    );
    let ri = tri!(r.info(), "SYNC_IOC_FILE_INFO");
    require!(
        ri.status == Status::Signaled,
        "sync_file de un buffer sin fences: {:?}, esperaba Signaled",
        ri.status
    );
    outln!(
        "export_sync_file: status {:?}, {} fence(s), nombre \"{}\"",
        ri.status,
        ri.num_fences,
        s(&ri.name)
    );

    let m = tri!(r.merge(&w, b"midland-merge"), "SYNC_IOC_MERGE");
    let mi = tri!(m.info(), "SYNC_IOC_FILE_INFO del merge");
    require!(mi.status == Status::Signaled, "merge de dos señalados: {:?}", mi.status);
    require!(s(&mi.name) == "midland-merge", "nombre del merge: \"{}\"", s(&mi.name));
    outln!(
        "merge: status {:?}, {} fence(s), nombre \"{}\"",
        mi.status,
        mi.num_fences,
        s(&mi.name)
    );

    // import: agrega las fences del sync_file a las implícitas del buffer; el sync_file se presta.
    tri!(
        buf.import_sync_file(&m, Access::Write),
        "DMA_BUF_IOCTL_IMPORT_SYNC_FILE"
    );
    let after = tri!(
        buf.export_sync_file(Access::Write),
        "EXPORT_SYNC_FILE después del import"
    );
    require!(
        tri!(after.is_signaled(), "info"),
        "después de importar una fence señalada, el buffer no está señalado"
    );
    require!(
        fd_open(m.as_fd().as_raw()),
        "import_sync_file cerró el sync_file prestado"
    );
    outln!("import_sync_file: ok; el sync_file prestado sigue abierto");

    // epoll: un sync_file señalado está listo para leer (sync_file_poll).
    let ep = tri!(Epoll::new(), "epoll_create1");
    tri!(ep.add(after.as_fd(), EPOLLIN, 7), "epoll_ctl(sync_file)");
    let mut ev = [Event { events: 0, data: 0 }; 1];
    let n = tri!(ep.wait(&mut ev, 0), "epoll_wait");
    require!(
        n == 1 && ev[0].data == 7 && ev[0].events & EPOLLIN != 0,
        "epoll no ve listo el sync_file señalado"
    );
    outln!("epoll: el sync_file señalado está listo (EPOLLIN)");

    // Un fd que no es sync_file: info falla con el error del kernel, no con un valor inventado.
    let bad = SyncFile::from_fd(tri!(owned::memfd_create(c"no-es-sync", MFD_CLOEXEC), "memfd_create"));
    match bad.info() {
        Err(e) => outln!("SyncFile sobre un memfd: info da {} (el tipo no inventa)", En(e)),
        Ok(i) => {
            outln!("FALLA: SyncFile sobre un memfd dio {:?}", i.status);
            return 1;
        }
    }

    // Soltar cierra exactamente su fd.
    let (nb, nr, nm) = (buf.as_fd().as_raw(), r.as_fd().as_raw(), m.as_fd().as_raw());
    drop(m);
    require!(!fd_open(nm) && fd_open(nr), "soltar el merge no cerró sólo su fd");
    drop(r);
    drop(buf);
    require!(
        !fd_open(nr) && !fd_open(nb),
        "soltar el DmaBuf o el SyncFile no cerró su fd"
    );
    outln!("Drop: cada tipo cierra su fd y sólo el suyo");
    outln!("A: OK");
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn main(_argc: i32, _argv: *const *const u8) -> i32 {
    part_a()
}
