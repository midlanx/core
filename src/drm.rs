//! KMS con dueño: el fd de `card0` ([`Card`]), los handles GEM ([`GemHandle`]), los dumb buffers
//! ([`DumbBuffer`]) y los framebuffers ([`Framebuffer`]).
//!
//! Lo que dice el kernel fijado y estos tipos respetan (leído en el fuente):
//! - **`ADDFB2` no pide master** (`drivers/gpu/drm/drm_ioctl.c:703`, sin banderas): cualquier fd de
//!   `card0` crea sus framebuffers.
//! - **Los framebuffers son del fd que los creó.** Al cerrarse ese fd, los que están en pantalla se
//!   sacan y su plano se apaga (`drm_fb_release`, `drm_framebuffer.c:790-820`). Por eso
//!   [`Framebuffer`] toma prestado el [`Card`]: no puede vivir más que su fd.
//! - **Los handles GEM también son del fd** (`drm_gem_release`): [`GemHandle`] y [`DumbBuffer`]
//!   toman prestado el [`Card`].
//! - **Un framebuffer tiene su propia referencia a la memoria:** después de `ADDFB2` el handle GEM
//!   se puede soltar y el framebuffer sigue (`drm_framebuffer_init` toma las referencias).
//!
//! **Lo que este módulo no decide:** quién es el master DRM (RFC 0001 §5). No hay `SET_MASTER` ni
//! `DROP_MASTER`, ni commits. Ojo con lo que sí hace el kernel solo: si nadie es master, el primero
//! que abre `card0` pasa a serlo (`drm_master_open`, `drm_auth.c:317-335`). [`Card::open`] no lo
//! puede evitar; [`Card::is_master`] dice si pasó.

use crate::dma_buf::DmaBuf;
use crate::{BorrowedFd, OwnedFd, Result, check, errno};
use core::ffi::CStr;
use midland_uapi::consts::{AT_FDCWD, DRM_CLOEXEC, DRM_MODE_FB_MODIFIERS, DRM_RDWR, EINVAL, O_CLOEXEC, O_RDWR};
use midland_uapi::ioctl::{
    DRM_IOCTL_GEM_CLOSE, DRM_IOCTL_GET_CAP, DRM_IOCTL_MODE_ADDFB2, DRM_IOCTL_MODE_CLOSEFB, DRM_IOCTL_MODE_CREATE_DUMB,
    DRM_IOCTL_MODE_DESTROY_DUMB, DRM_IOCTL_MODE_RMFB, DRM_IOCTL_PRIME_FD_TO_HANDLE, DRM_IOCTL_PRIME_HANDLE_TO_FD,
    DRM_IOCTL_SET_CLIENT_CAP,
};
use midland_uapi::types::{
    drm_gem_close, drm_get_cap, drm_mode_closefb, drm_mode_create_dumb, drm_mode_destroy_dumb, drm_mode_fb_cmd2,
    drm_prime_handle, drm_set_client_cap,
};
use midland_uapi::{owned, raw};

fn ioctl<T>(fd: &OwnedFd, cmd: u32, arg: &mut T) -> Result<usize> {
    check(unsafe { raw::ioctl(fd.as_raw() as u32, cmd, arg as *mut T as u64) })
}

/// La ruta del nodo de KMS de la máquina: `/dev/dri/cardN`, con su `\0`.
///
/// **Por qué no `card0` fijo:** el minor de un nodo depende del orden en que cargan los drivers. En la
/// 8700G, desde que `amdxdna` (la NPU) carga antes que amdgpu, el minor 0 es del acelerador y la GPU es
/// `card1` (medido el 2026-11-20: `[drm] Initialized amdgpu ... on minor 1`).
#[derive(Copy, Clone)]
pub struct KmsPath {
    buf: [u8; 18],
}

impl KmsPath {
    pub fn as_cstr(&self) -> &CStr {
        CStr::from_bytes_until_nul(&self.buf).unwrap()
    }
    /// La ruta sin el `\0`, para los mensajes.
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(self.as_cstr().to_bytes()).unwrap()
    }
}

/// Busca el nodo de KMS: el primer `/dev/dri/cardN` (N de 0 a 15) que tiene conectores
/// (`DRM_IOCTL_MODE_GETRESOURCES`, que no pide master: `drm_ioctl.c`, `DRM_IOCTL_DEF(... 0)`).
///
/// Abre cada candidato y lo cierra enseguida. Si nadie es master, ese fd lo es mientras está abierto
/// (`drm_master_open`); al cerrarse se suelta. Si ninguno sirve, devuelve el primer error que no
/// sea `ENOENT` (por ejemplo `EACCES`, sin permiso), o `ENODEV` si no hay ninguno.
pub fn kms_path() -> Result<KmsPath> {
    let mut first_err = None;
    for n in 0u8..16 {
        let mut buf = [0u8; 18];
        let base = b"/dev/dri/card";
        buf[..base.len()].copy_from_slice(base);
        let mut i = base.len();
        if n >= 10 {
            buf[i] = b'1';
            i += 1;
        }
        buf[i] = b'0' + n % 10;
        let path = KmsPath { buf };
        let card = match Card::open(path.as_cstr()) {
            Ok(c) => c,
            Err(e) if e == errno(midland_uapi::consts::ENOENT) => continue,
            Err(e) => {
                first_err.get_or_insert(e);
                continue;
            }
        };
        let mut r: midland_uapi::types::drm_mode_card_res = unsafe { core::mem::zeroed() };
        match ioctl(&card.fd, midland_uapi::ioctl::DRM_IOCTL_MODE_GETRESOURCES, &mut r) {
            Ok(_) if r.count_connectors > 0 => return Ok(path),
            Ok(_) => {}
            Err(e) => {
                first_err.get_or_insert(e);
            }
        }
    }
    Err(first_err.unwrap_or(errno(midland_uapi::consts::ENODEV)))
}

/// Un nodo de KMS abierto (`/dev/dri/cardN`). Dueño del fd: al soltarlo se cierra, y el kernel
/// suelta con él sus handles y framebuffers (que por eso no pueden vivir más que el `Card`).
pub struct Card {
    fd: OwnedFd,
}

impl Card {
    /// Abre `path` (lectura y escritura, close-on-exec). Si nadie es master, este fd pasa a serlo:
    /// ver el comentario del módulo.
    pub fn open(path: &CStr) -> Result<Card> {
        Ok(Card {
            fd: owned::openat(AT_FDCWD, path, (O_RDWR | O_CLOEXEC) as i32, 0)?,
        })
    }

    /// Abre el nodo de KMS de la máquina ([`kms_path`]), sea `card0` o no.
    pub fn open_kms() -> Result<Card> {
        Card::open(kms_path()?.as_cstr())
    }

    /// Adopta un fd que ya es un `card0` (el fd 4 que deja la plataforma, sin master). No hace
    /// ningún ioctl: si no lo es, las operaciones fallan con el error del kernel.
    pub fn from_fd(fd: OwnedFd) -> Card {
        Card { fd }
    }

    /// `DRM_IOCTL_GET_CAP` (`DRM_CAP_*`). No pide master.
    pub fn get_cap(&self, cap: u32) -> Result<u64> {
        let mut c = drm_get_cap {
            capability: cap as u64,
            value: 0,
        };
        ioctl(&self.fd, DRM_IOCTL_GET_CAP, &mut c)?;
        Ok(c.value)
    }

    /// `DRM_IOCTL_SET_CLIENT_CAP` (`DRM_CLIENT_CAP_*`): vale para este fd.
    pub fn set_client_cap(&self, cap: u32, value: u64) -> Result<()> {
        let mut c = drm_set_client_cap {
            capability: cap as u64,
            value,
        };
        ioctl(&self.fd, DRM_IOCTL_SET_CLIENT_CAP, &mut c).map(|_| ())
    }

    /// Si este fd es el master ahora, sin cambiar nada. El kernel no tiene un "¿soy master?":
    /// se pide `DRM_IOCTL_AUTH_MAGIC` con magic 0, que exige master (`drm_ioctl.c:658`). Sin master
    /// el permiso da `EACCES` (`drm_ioctl_permit`); con master llega a `drm_authmagic`, que busca
    /// el 0 en un idr que empieza en 1 y da `EINVAL` sin tocar nada (`drm_auth.c:113-129`).
    pub fn is_master(&self) -> Result<bool> {
        let mut a = midland_uapi::types::drm_auth { magic: 0 };
        match ioctl(&self.fd, midland_uapi::ioctl::DRM_IOCTL_AUTH_MAGIC, &mut a) {
            Err(e) if e == errno(midland_uapi::consts::EACCES) => Ok(false),
            Err(e) if e == errno(EINVAL) => Ok(true),
            Err(e) => Err(e),
            Ok(_) => Ok(true),
        }
    }

    /// Importa un dma-buf (`DRM_IOCTL_PRIME_FD_TO_HANDLE`, permitido en render nodes y sin master).
    ///
    /// **Cuidado, del kernel (`drm_gem_prime_fd_to_handle`, `drm_prime.c:306`):** importar dos
    /// veces el mismo dma-buf en el mismo fd devuelve el mismo handle, sin una referencia más. Dos
    /// [`GemHandle`] del mismo buffer comparten el handle, y el primero que se suelta lo cierra
    /// para los dos. Quien importe tiene que importar cada buffer una sola vez por `Card`.
    pub fn import(&self, buf: &DmaBuf) -> Result<GemHandle<'_>> {
        let mut p = drm_prime_handle {
            handle: 0,
            flags: 0,
            fd: buf.as_fd().as_raw(),
        };
        ioctl(&self.fd, DRM_IOCTL_PRIME_FD_TO_HANDLE, &mut p)?;
        Ok(GemHandle {
            card: self,
            handle: p.handle,
        })
    }

    /// Un dumb buffer: memoria lineal que KMS puede escanear y la CPU escribir, sin GPU
    /// (`DRM_IOCTL_MODE_CREATE_DUMB`, sin master). Para pruebas y para lo que no dibuja radv.
    pub fn create_dumb(&self, width: u32, height: u32, bpp: u32) -> Result<DumbBuffer<'_>> {
        let mut c = drm_mode_create_dumb {
            height,
            width,
            bpp,
            flags: 0,
            handle: 0,
            pitch: 0,
            size: 0,
        };
        ioctl(&self.fd, DRM_IOCTL_MODE_CREATE_DUMB, &mut c)?;
        Ok(DumbBuffer {
            card: self,
            handle: c.handle,
            pitch: c.pitch,
            size: c.size,
        })
    }

    /// Crea un framebuffer (`DRM_IOCTL_MODE_ADDFB2`, sin master). `modifier`: `None` es el layout
    /// implícito del driver; `Some(m)` pasa `DRM_MODE_FB_MODIFIERS` con `m` en cada plano.
    pub fn add_fb2(
        &self,
        width: u32,
        height: u32,
        fourcc: u32,
        planes: &[FbPlane<'_>],
        modifier: Option<u64>,
    ) -> Result<Framebuffer<'_>> {
        if planes.is_empty() || planes.len() > 4 {
            return Err(errno(EINVAL));
        }
        let mut f = drm_mode_fb_cmd2 {
            fb_id: 0,
            width,
            height,
            pixel_format: fourcc,
            flags: if modifier.is_some() { DRM_MODE_FB_MODIFIERS } else { 0 },
            handles: [0; 4],
            pitches: [0; 4],
            offsets: [0; 4],
            modifier: [0; 4],
        };
        for (i, p) in planes.iter().enumerate() {
            f.handles[i] = p.handle.0;
            f.pitches[i] = p.pitch;
            f.offsets[i] = p.offset;
            f.modifier[i] = modifier.unwrap_or(0);
        }
        ioctl(&self.fd, DRM_IOCTL_MODE_ADDFB2, &mut f)?;
        Ok(Framebuffer {
            card: self,
            id: f.fb_id,
        })
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.borrow()
    }
}

/// Un handle GEM prestado para armar un framebuffer. Se saca de [`GemHandle::raw`] o
/// [`DumbBuffer::raw`]: el préstamo asegura que el handle exista durante `ADDFB2`.
#[derive(Clone, Copy)]
pub struct RawHandle<'h>(u32, core::marker::PhantomData<&'h ()>);

/// Un plano de un framebuffer: el handle, el pitch y el offset en bytes.
pub struct FbPlane<'h> {
    pub handle: RawHandle<'h>,
    pub pitch: u32,
    pub offset: u32,
}

/// Un handle GEM de un dma-buf importado. Al soltarlo: `DRM_IOCTL_GEM_CLOSE`.
pub struct GemHandle<'c> {
    card: &'c Card,
    handle: u32,
}

impl GemHandle<'_> {
    pub fn raw(&self) -> RawHandle<'_> {
        RawHandle(self.handle, core::marker::PhantomData)
    }
    pub fn id(&self) -> u32 {
        self.handle
    }
}

impl Drop for GemHandle<'_> {
    fn drop(&mut self) {
        let mut c = drm_gem_close {
            handle: self.handle,
            pad: 0,
        };
        // Un EINVAL es que el handle ya no existía: otro GemHandle del mismo buffer lo cerró
        // (ver Card::import). Fallar ruidoso, como OwnedFd con EBADF.
        if let Err(e) = ioctl(&self.card.fd, DRM_IOCTL_GEM_CLOSE, &mut c) {
            panic!(
                "GemHandle {}: GEM_CLOSE dio errno {}; ¿se importó dos veces el mismo dma-buf?",
                self.handle, e.0
            );
        }
    }
}

/// Un dumb buffer. Al soltarlo: `DRM_IOCTL_MODE_DESTROY_DUMB` (si un framebuffer lo usa, la
/// memoria sigue hasta que se suelte el framebuffer).
pub struct DumbBuffer<'c> {
    card: &'c Card,
    handle: u32,
    pitch: u32,
    size: u64,
}

impl DumbBuffer<'_> {
    pub fn raw(&self) -> RawHandle<'_> {
        RawHandle(self.handle, core::marker::PhantomData)
    }
    pub fn pitch(&self) -> u32 {
        self.pitch
    }
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Lo exporta como dma-buf (`DRM_IOCTL_PRIME_HANDLE_TO_FD`). El dma-buf mantiene viva la
    /// memoria aunque se suelte el `DumbBuffer`.
    pub fn export(&self) -> Result<DmaBuf> {
        let mut p = drm_prime_handle {
            handle: self.handle,
            flags: DRM_CLOEXEC | DRM_RDWR,
            fd: -1,
        };
        ioctl(&self.card.fd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut p)?;
        // SAFETY: el kernel creó `fd` para nosotros (drm_gem_prime_handle_to_fd, fd_install).
        Ok(DmaBuf::from_fd(unsafe { OwnedFd::from_raw(p.fd) }))
    }
}

impl Drop for DumbBuffer<'_> {
    fn drop(&mut self) {
        let mut d = drm_mode_destroy_dumb { handle: self.handle };
        if let Err(e) = ioctl(&self.card.fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d) {
            panic!("DumbBuffer {}: DESTROY_DUMB dio errno {}", self.handle, e.0);
        }
    }
}

/// Un framebuffer de KMS. Al soltarlo: `DRM_IOCTL_MODE_RMFB`, que además apaga los planos que lo
/// estén mostrando. Para soltarlo sin apagar nada, [`Framebuffer::close`].
pub struct Framebuffer<'c> {
    card: &'c Card,
    id: u32,
}

impl Framebuffer<'_> {
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Suelta el framebuffer sin sacarlo de la pantalla (`DRM_IOCTL_MODE_CLOSEFB`,
    /// `drm_framebuffer.c:486`): el plano lo sigue mostrando hasta el próximo commit. Es lo que
    /// permite pasar la pantalla de un dueño a otro sin parpadeo (RFC 0001 §8).
    pub fn close(self) -> Result<()> {
        let mut c = drm_mode_closefb { fb_id: self.id, pad: 0 };
        let r = ioctl(&self.card.fd, DRM_IOCTL_MODE_CLOSEFB, &mut c).map(|_| ());
        core::mem::forget(self);
        r
    }
}

impl Drop for Framebuffer<'_> {
    fn drop(&mut self) {
        let mut id = self.id;
        if let Err(e) = ioctl(&self.card.fd, DRM_IOCTL_MODE_RMFB, &mut id) {
            panic!("Framebuffer {}: RMFB dio errno {}", self.id, e.0);
        }
    }
}
