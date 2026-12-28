//! `InputDevice` y `Grab`: los dos recursos de input del ADR 0003 §1 y §2.

use super::decode::{Caps, Decoder, InputState, Kinds};
use crate::epoll::{Epoll, Event};
use crate::inotify::Inotify;
use crate::{BorrowedFd, Errno, OwnedFd, Result, check, errno, time};
use core::ffi::CStr;
use core::ops::{Deref, DerefMut};
use midland_uapi::consts::{
    AT_FDCWD, CLOCK_MONOTONIC, EACCES, EAGAIN, EINTR, EIO, ENODEV, EPERM, EPOLLIN, EV_KEY, EV_REL, IN_ATTRIB,
    IN_CREATE, O_CLOEXEC, O_NONBLOCK, O_RDONLY,
};
use midland_uapi::ioctl::{EVIOCGBIT, EVIOCGID, EVIOCGKEY, EVIOCGNAME, EVIOCGRAB, EVIOCSCLOCKID};
use midland_uapi::types::{input_event, input_id};
use midland_uapi::{owned, raw};

fn ioctl(fd: BorrowedFd<'_>, cmd: u32, arg: usize) -> Result<usize> {
    check(unsafe { raw::ioctl(fd.as_raw() as u32, cmd, arg as u64) })
}

const NAME_MAX: usize = 128;
const PATH_MAX: usize = 64;

/// Un `/dev/input/eventN` abierto. Dueño del fd: al soltarlo se cierra, y con eso el kernel
/// suelta el grab si lo había.
///
/// `Send` (se puede mover a otro thread) y no `Sync`: leer pide `&mut`.
pub struct InputDevice {
    fd: OwnedFd,
    kinds: Kinds,
    caps: Caps,
    id: input_id,
    name: [u8; NAME_MAX],
    name_len: usize,
    path: [u8; PATH_MAX],
    path_len: usize,
    dec: Decoder,
}

impl InputDevice {
    /// Abre `path` (sólo lectura, no bloqueante, close-on-exec), pide timestamps
    /// `CLOCK_MONOTONIC`, lee nombre, id y capacidades, y clasifica. `EACCES` si no hay permiso.
    pub fn open(path: &CStr) -> Result<InputDevice> {
        let fd = owned::openat(AT_FDCWD, path, (O_RDONLY | O_NONBLOCK | O_CLOEXEC) as i32, 0)?;
        let b = fd.borrow();
        let clk: i32 = CLOCK_MONOTONIC as i32;
        ioctl(b, EVIOCSCLOCKID, &clk as *const i32 as usize)?;
        let mut id = input_id {
            bustype: 0,
            vendor: 0,
            product: 0,
            version: 0,
        };
        ioctl(b, EVIOCGID, &mut id as *mut input_id as usize)?;
        let mut name = [0u8; NAME_MAX];
        ioctl(b, EVIOCGNAME(NAME_MAX as u32 - 1), name.as_mut_ptr() as usize)?;
        let mut caps = Caps::default();
        let bytes = |a: &[u64]| core::mem::size_of_val(a) as u32;
        ioctl(b, EVIOCGBIT(0, bytes(&caps.ev)), caps.ev.as_mut_ptr() as usize)?;
        // Los bits de EV_KEY y EV_REL sólo existen si el dispositivo tiene ese tipo de evento.
        if super::decode::bit(&caps.ev, EV_KEY) {
            ioctl(b, EVIOCGBIT(EV_KEY, bytes(&caps.key)), caps.key.as_mut_ptr() as usize)?;
        }
        if super::decode::bit(&caps.ev, EV_REL) {
            ioctl(b, EVIOCGBIT(EV_REL, bytes(&caps.rel)), caps.rel.as_mut_ptr() as usize)?;
        }
        let p = path.to_bytes();
        let mut pb = [0u8; PATH_MAX];
        let path_len = p.len().min(PATH_MAX);
        pb[..path_len].copy_from_slice(&p[..path_len]);
        Ok(InputDevice {
            kinds: super::decode::classify(&caps),
            fd,
            caps,
            id,
            name_len: name.iter().position(|&c| c == 0).unwrap_or(NAME_MAX),
            name,
            path: pb,
            path_len,
            dec: Decoder::default(),
        })
    }

    pub fn kinds(&self) -> Kinds {
        self.kinds
    }
    pub fn caps(&self) -> &Caps {
        &self.caps
    }
    pub fn id(&self) -> input_id {
        self.id
    }
    /// El nombre que da el driver (`EVIOCGNAME`). Bytes: el kernel no garantiza UTF-8.
    pub fn name(&self) -> &[u8] {
        &self.name[..self.name_len]
    }
    pub fn path(&self) -> &[u8] {
        &self.path[..self.path_len]
    }
    /// Transiciones de un reporte que no entraron en el decoder (falla visible).
    pub fn overflow(&self) -> u64 {
        self.dec.overflow
    }
    /// Para vigilarlo con epoll. El préstamo no puede sobrevivir al dispositivo.
    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.borrow()
    }

    /// `EVIOCGRAB`: los eventos pasan a ser sólo de este fd; ni la consola ni otros lectores los
    /// ven. El grab es un préstamo exclusivo del dispositivo: mientras viva el [`Grab`], se usa a
    /// través de él, y al soltarlo se suelta el grab. Si el proceso muere, lo suelta el kernel.
    ///
    /// Si falla (`EBUSY`: otro lo tiene tomado), el error devuelve el préstamo del dispositivo
    /// ([`GrabError::dev`]), para seguir usándolo sin grab. Con `Result<Grab, Errno>` el borrow
    /// checker no deja usar el dispositivo en la rama del error (el préstamo del `Ok` la cubre).
    pub fn grab(&mut self) -> core::result::Result<Grab<'_>, GrabError<'_>> {
        match ioctl(self.fd.borrow(), EVIOCGRAB, 1) {
            Ok(_) => Ok(Grab { dev: self }),
            Err(errno) => Err(GrabError { errno, dev: self }),
        }
    }

    /// Lee hasta `EAGAIN` y decodifica sobre `st`. Devuelve cuántos eventos leyó. `ENODEV` si
    /// el dispositivo se desenchufó: el fd sigue siendo nuestro hasta soltar el `InputDevice`.
    /// Si hubo `SYN_DROPPED`, relee las teclas con `EVIOCGKEY` sola.
    pub fn pump(&mut self, st: &mut InputState) -> Result<usize> {
        let mut buf = [input_event {
            __sec: 0,
            __usec: 0,
            r#type: 0,
            code: 0,
            value: 0,
        }; 64];
        let size = core::mem::size_of::<input_event>();
        let mut total = 0;
        loop {
            let r = unsafe {
                raw::read(
                    self.fd.as_raw() as u32,
                    buf.as_mut_ptr().cast(),
                    (buf.len() * size) as u64,
                )
            };
            let n = match check(r) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e == errno(EAGAIN) => break,
                Err(e) if e == errno(EINTR) => continue,
                Err(e) => return Err(e),
            };
            // El kernel entrega siempre eventos enteros (evdev_read); otra cosa es un error de ABI.
            if n % size != 0 {
                return Err(errno(EIO));
            }
            self.dec.decode(st, &buf[..n / size]);
            total += n / size;
            if self.dec.needs_resync {
                self.resync(st)?;
            }
        }
        Ok(total)
    }

    /// Después de `SYN_DROPPED`: relee con `EVIOCGKEY` qué teclas de este dispositivo están
    /// apretadas y encola las que cambiaron mientras se perdían eventos.
    pub fn resync(&mut self, st: &mut InputState) -> Result<()> {
        let mut now = [0u64; super::decode::KEY_LONGS];
        ioctl(
            self.fd.borrow(),
            EVIOCGKEY(core::mem::size_of_val(&now) as u32),
            now.as_mut_ptr() as usize,
        )?;
        st.resync_keys(&self.caps.key, &now, time::monotonic_us());
        self.dec.needs_resync = false;
        Ok(())
    }
}

/// Un `grab` que falló: el errno, y el dispositivo de vuelta.
pub struct GrabError<'a> {
    pub errno: Errno,
    pub dev: &'a mut InputDevice,
}

impl From<GrabError<'_>> for Errno {
    fn from(e: GrabError<'_>) -> Errno {
        e.errno
    }
}

impl core::fmt::Debug for GrabError<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "GrabError(errno {})", self.errno.0)
    }
}

/// El dispositivo, tomado en exclusiva (`EVIOCGRAB`). Se usa como el dispositivo (`Deref`).
/// Al soltarlo, `EVIOCGRAB 0`.
pub struct Grab<'a> {
    dev: &'a mut InputDevice,
}

impl Grab<'_> {
    /// Suelta el grab y devuelve el error, para quien quiera saberlo.
    pub fn release(self) -> Result<()> {
        let r = ioctl(self.dev.fd.borrow(), EVIOCGRAB, 0).map(|_| ());
        core::mem::forget(self);
        r
    }
}

impl Deref for Grab<'_> {
    type Target = InputDevice;
    fn deref(&self) -> &InputDevice {
        self.dev
    }
}

impl DerefMut for Grab<'_> {
    fn deref_mut(&mut self) -> &mut InputDevice {
        self.dev
    }
}

impl Drop for Grab<'_> {
    fn drop(&mut self) {
        match ioctl(self.dev.fd.borrow(), EVIOCGRAB, 0) {
            // Desenchufado: el grab murió con el dispositivo.
            Ok(_) | Err(midland_uapi::fd::Errno(19)) => {}
            // EINVAL: alguien soltó el grab por otro camino. Es un bug: fallar ruidoso.
            Err(e) => panic!("EVIOCGRAB 0 falló: errno {}", e.0),
        }
        const _: () = assert!(ENODEV == 19);
    }
}

/// Qué vio un escaneo. Si hay dispositivos pero todos dieron `EACCES`, el problema es de
/// permisos, no de hardware.
#[derive(Clone, Copy, Default, Debug)]
pub struct ScanStats {
    pub seen: usize,
    pub denied: usize,
    pub taken: usize,
}

/// Recorre `/dev/input/event*` y le entrega a `take`, por valor, cada dispositivo que tenga
/// alguno de `want` y cuyo nombre empiece con `prefix` (si hay). Los demás se cierran. Si `take`
/// devuelve `false`, corta.
pub fn scan(want: Kinds, prefix: Option<&[u8]>, mut take: impl FnMut(InputDevice) -> bool) -> Result<ScanStats> {
    let mut st = ScanStats::default();
    let mut go = true;
    crate::dir::for_each(c"/dev/input", |name| {
        if !name.starts_with(b"event") || name.len() > 32 {
            return true;
        }
        let mut path = [0u8; PATH_MAX];
        let pre = b"/dev/input/";
        path[..pre.len()].copy_from_slice(pre);
        path[pre.len()..pre.len() + name.len()].copy_from_slice(name);
        let Ok(path) = CStr::from_bytes_until_nul(&path) else {
            return true;
        };
        st.seen += 1;
        match InputDevice::open(path) {
            Err(e) if e == errno(EACCES) || e == errno(EPERM) => st.denied += 1,
            Err(_) => {}
            Ok(dev) => {
                let name_ok = prefix.is_none_or(|p| dev.name().starts_with(p));
                if dev.kinds().intersects(want) && name_ok {
                    st.taken += 1;
                    go = take(dev);
                }
            }
        }
        go
    })?;
    Ok(st)
}

/// Como [`scan`], pero si no hay ninguno espera a que aparezca, hasta `timeout_ms` (-1: sin
/// plazo). Devuelve cuántos entregó; 0 si venció el plazo.
///
/// Vigila `/dev/input` con inotify (`IN_CREATE | IN_ATTRIB`). El nodo nuevo nace `root:input
/// 0660` y el ACL llega un instante después: un `EACCES` en ese momento no es definitivo, por eso
/// se reescanea en cada `IN_ATTRIB`, y cada 250 ms por las dudas. El watch se pone antes del
/// primer escaneo: un dispositivo que aparece justo en el medio no se pierde.
pub fn wait(
    want: Kinds,
    prefix: Option<&[u8]>,
    timeout_ms: i64,
    mut take: impl FnMut(InputDevice) -> bool,
) -> Result<usize> {
    let ino = Inotify::new()?;
    ino.add_watch(c"/dev/input", IN_CREATE | IN_ATTRIB)?;
    let ep = Epoll::new()?;
    ep.add(ino.as_fd(), EPOLLIN, 0)?;
    let end = if timeout_ms < 0 {
        u64::MAX
    } else {
        time::monotonic_us() / 1000 + timeout_ms as u64
    };
    loop {
        let st = scan(want, prefix, &mut take)?;
        if st.taken > 0 {
            return Ok(st.taken);
        }
        let now = time::monotonic_us() / 1000;
        if now >= end {
            return Ok(0);
        }
        let mut evs = [Event { events: 0, data: 0 }; 1];
        ep.wait(&mut evs, (end - now).min(250) as i32)?;
        ino.drain()?;
    }
}
