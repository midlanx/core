//! #17, parte B: `Card`, `DumbBuffer`, `GemHandle` y `Framebuffer` de `midlanx-core` contra el
//! kernel real, con `card0`, sin presentar: ni commits, ni `SETCRTC`, ni `SET_MASTER`.
//!
//! Sólo corre con `--card0`. Abrir `card0` sin master lo vuelve master (`drm_auth.c:317-335`), y
//! `card0` tiene un solo dueño: correrla pide el OK de William (como el #4).
//!
//! Uso: `kms_types_card0 [--card0]`. Sale 0 si pasa, 77 sin `--card0` o sin `card0`, 1 si falla.
#![no_std]

extern crate midlanx_core;

use core::ffi::CStr;
use core::fmt::Write;
use midland_uapi::consts::*;
use midland_uapi::ioctl::DRM_IOCTL_MODE_GETFB2;
use midland_uapi::raw;
use midland_uapi::types::drm_mode_fb_cmd2;
use midlanx_core::drm::{Card, FbPlane};
use midlanx_core::{Errno, errno};

/// `DRM_FORMAT_XRGB8888` ('XR24', `drm_fourcc.h`, que no está en el manifiesto).
const XR24: u32 = u32::from_le_bytes(*b"XR24");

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

/// `DRM_IOCTL_MODE_GETFB2` de `id` desde `card`: `Ok` si existe, `ENOENT` si no.
fn fb_exists(card: &Card, id: u32) -> core::result::Result<bool, Errno> {
    let mut f = drm_mode_fb_cmd2 {
        fb_id: id,
        width: 0,
        height: 0,
        pixel_format: 0,
        flags: 0,
        handles: [0; 4],
        pitches: [0; 4],
        offsets: [0; 4],
        modifier: [0; 4],
    };
    match midland_uapi::fd::check(unsafe {
        raw::ioctl(
            card.as_fd().as_raw() as u32,
            DRM_IOCTL_MODE_GETFB2,
            &mut f as *mut _ as u64,
        )
    }) {
        Ok(_) => Ok(true),
        Err(e) if e == errno(ENOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Parte B. 0 OK, 1 falla, 77 no pudo correr.
fn part_b() -> i32 {
    outln!("== B: Card, DumbBuffer, GemHandle y Framebuffer (card0, sin presentar) ==");
    let card = match Card::open_kms() {
        Ok(c) => c,
        Err(e) if e == errno(ENOENT) || e == errno(EACCES) || e == errno(EPERM) => {
            outln!("B: SKIP: no se puede abrir el nodo de KMS ({})", En(e));
            return 77;
        }
        Err(e) => {
            outln!("FALLA: abrir card0: {}", En(e));
            return 1;
        }
    };
    let master = tri!(card.is_master(), "is_master");
    outln!("card0 abierto; ¿master?: {master} (si nadie lo era, el kernel lo dio al abrir)");
    require!(
        tri!(card.get_cap(DRM_CAP_DUMB_BUFFER), "GET_CAP(DUMB_BUFFER)") == 1,
        "sin dumb buffers"
    );
    let mods = tri!(card.get_cap(DRM_CAP_ADDFB2_MODIFIERS), "GET_CAP(ADDFB2_MODIFIERS)");
    outln!("DRM_CAP_ADDFB2_MODIFIERS = {mods}");

    // ADDFB2 sin master, con un dumb buffer (memoria lineal, sin GPU).
    let dumb = tri!(card.create_dumb(64, 64, 32), "CREATE_DUMB 64x64");
    let fb = tri!(
        card.add_fb2(
            64,
            64,
            XR24,
            &[FbPlane {
                handle: dumb.raw(),
                pitch: dumb.pitch(),
                offset: 0
            }],
            None
        ),
        "ADDFB2 64x64 XR24"
    );
    let id = fb.id();
    require!(
        tri!(fb_exists(&card, id), "GETFB2"),
        "el framebuffer {id} no existe recién creado"
    );
    drop(fb);
    require!(
        !tri!(fb_exists(&card, id), "GETFB2"),
        "RMFB no sacó el framebuffer {id}"
    );
    outln!("ADDFB2 sin presentar (master: {master}): fb {id}; Drop = RMFB: ya no existe");

    // CLOSEFB: suelta el framebuffer sin apagar el plano; si nadie lo muestra, se libera.
    let fb = tri!(
        card.add_fb2(
            64,
            64,
            XR24,
            &[FbPlane {
                handle: dumb.raw(),
                pitch: dumb.pitch(),
                offset: 0
            }],
            None
        ),
        "ADDFB2 para CLOSEFB"
    );
    let id = fb.id();
    tri!(fb.close(), "CLOSEFB");
    require!(
        !tri!(fb_exists(&card, id), "GETFB2"),
        "CLOSEFB de un fb que nadie muestra lo dejó vivo"
    );
    outln!("Framebuffer::close = CLOSEFB: fb {id} liberado (nadie lo mostraba)");

    // Los framebuffers mueren con su fd (drm_fb_release, drm_framebuffer.c:790-820). En Rust el
    // préstamo no deja soltar el Card antes que el Framebuffer; acá se fuerza con forget para ver
    // qué hace el kernel cuando el fd se cierra igual.
    {
        let card2 = tri!(Card::open_kms(), "abrir card0 por segunda vez");
        let d2 = tri!(card2.create_dumb(64, 64, 32), "CREATE_DUMB en el segundo fd");
        let fb2 = tri!(
            card2.add_fb2(
                64,
                64,
                XR24,
                &[FbPlane {
                    handle: d2.raw(),
                    pitch: d2.pitch(),
                    offset: 0
                }],
                None
            ),
            "ADDFB2 en el segundo fd"
        );
        let id2 = fb2.id();
        require!(
            tri!(fb_exists(&card, id2), "GETFB2 desde el primer fd"),
            "el primer fd no ve el fb {id2} del segundo"
        );
        core::mem::forget(fb2);
        core::mem::forget(d2);
        drop(card2);
        require!(
            !tri!(fb_exists(&card, id2), "GETFB2 desde el primer fd"),
            "el fb {id2} sobrevivió a su fd"
        );
        outln!("fb {id2} del segundo fd: visible desde el primero mientras vive su fd; al cerrarlo, ENOENT");
    }

    // PRIME: exportar el dumb como dma-buf e importarlo en otro fd.
    let dmabuf = tri!(dumb.export(), "PRIME_HANDLE_TO_FD");
    let card3 = tri!(Card::open_kms(), "abrir card0 por tercera vez");
    let h = tri!(card3.import(&dmabuf), "PRIME_FD_TO_HANDLE");
    let h_again = tri!(card3.import(&dmabuf), "PRIME_FD_TO_HANDLE (otra vez)");
    let same = h.id() == h_again.id();
    outln!(
        "import dos veces del mismo dma-buf en el mismo fd: handles {} y {} (mismo: {same})",
        h.id(),
        h_again.id()
    );
    require!(same, "esperaba el mismo handle (drm_prime.c:306)");
    core::mem::forget(h_again); // compartido: si se soltaran los dos, el segundo GEM_CLOSE fallaría
    let fb3 = tri!(
        card3.add_fb2(
            64,
            64,
            XR24,
            &[FbPlane {
                handle: h.raw(),
                pitch: dumb.pitch(),
                offset: 0
            }],
            None
        ),
        "ADDFB2 con el handle importado"
    );
    // El framebuffer tiene su propia referencia: soltar el handle y el dma-buf no lo rompe.
    let id3 = fb3.id();
    drop(h);
    drop(dmabuf);
    require!(
        tri!(fb_exists(&card3, id3), "GETFB2"),
        "soltar el handle importado se llevó el fb {id3}"
    );
    drop(fb3);
    outln!("fb {id3} sobre un dma-buf importado: sigue vivo después de soltar el handle y el dma-buf");
    drop(card3);
    drop(dumb);
    outln!("B: OK");
    0
}

/// # Safety
/// Sólo la llama la libc, con el `argc` y el `argv` del proceso.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn main(argc: i32, argv: *const *const u8) -> i32 {
    let mut card0 = false;
    for i in 1..argc.max(0) as usize {
        // SAFETY: crt1 pasa argc punteros a strings C válidos.
        let a = unsafe { CStr::from_ptr((*argv.add(i)).cast()) }.to_bytes();
        if a == b"--card0" {
            card0 = true;
        } else {
            outln!("uso: kms_types_card0 [--card0]");
            return 2;
        }
    }
    if !card0 {
        outln!(
            "SKIP: sin --card0. Abrir card0 sin master lo vuelve master (drm_auth.c:317-335) y card0 tiene un solo dueño: pide el OK de William."
        );
        return 77;
    }
    part_b()
}
