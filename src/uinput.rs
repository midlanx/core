//! Dispositivos de input virtuales (`/dev/uinput`). Los usan las pruebas contra el kernel real:
//! un dispositivo creado acá es, para evdev, igual a uno de hardware.
//!
//! El dispositivo vive mientras viva el fd de `/dev/uinput`: cerrarlo lo destruye (lo hace el
//! kernel, `uinput_release`). Por eso [`VirtualDevice`] no necesita `Drop` propio.

use crate::{OwnedFd, Result, check, errno};
use midland_uapi::consts::{AT_FDCWD, EINVAL, O_CLOEXEC, O_NONBLOCK, O_WRONLY, UINPUT_MAX_NAME_SIZE};
use midland_uapi::ioctl::{
    UI_DEV_CREATE, UI_DEV_DESTROY, UI_DEV_SETUP, UI_GET_SYSNAME, UI_SET_EVBIT, UI_SET_KEYBIT, UI_SET_RELBIT,
};
use midland_uapi::types::{input_event, input_id, uinput_setup};
use midland_uapi::{owned, raw};

fn ioctl(fd: &OwnedFd, cmd: u32, arg: usize) -> Result<usize> {
    check(unsafe { raw::ioctl(fd.as_raw() as u32, cmd, arg as u64) })
}

/// Un `/dev/uinput` abierto, todavía sin dispositivo: se le declaran las capacidades.
pub struct Builder {
    fd: OwnedFd,
}

impl Builder {
    pub fn open() -> Result<Builder> {
        let fd = owned::openat(AT_FDCWD, c"/dev/uinput", (O_WRONLY | O_NONBLOCK | O_CLOEXEC) as i32, 0)?;
        Ok(Builder { fd })
    }
    pub fn event(&self, ev: u32) -> Result<&Self> {
        ioctl(&self.fd, UI_SET_EVBIT, ev as usize).map(|_| self)
    }
    pub fn key(&self, k: u32) -> Result<&Self> {
        ioctl(&self.fd, UI_SET_KEYBIT, k as usize).map(|_| self)
    }
    pub fn rel(&self, r: u32) -> Result<&Self> {
        ioctl(&self.fd, UI_SET_RELBIT, r as usize).map(|_| self)
    }
    /// Crea el dispositivo (`UI_DEV_SETUP` + `UI_DEV_CREATE`). Consume el builder: después de
    /// crear, las capacidades ya no se pueden cambiar.
    pub fn create(self, name: &[u8], id: input_id) -> Result<VirtualDevice> {
        let mut s = uinput_setup {
            id,
            name: [0; UINPUT_MAX_NAME_SIZE as usize],
            ff_effects_max: 0,
        };
        if name.len() >= s.name.len() {
            return Err(errno(EINVAL));
        }
        s.name[..name.len()].copy_from_slice(name);
        ioctl(&self.fd, UI_DEV_SETUP, &s as *const uinput_setup as usize)?;
        ioctl(&self.fd, UI_DEV_CREATE, 0)?;
        Ok(VirtualDevice { fd: self.fd })
    }
}

/// Un dispositivo virtual vivo.
pub struct VirtualDevice {
    fd: OwnedFd,
}

impl VirtualDevice {
    /// Inyecta un evento. El timestamp lo pone el kernel.
    pub fn emit(&self, ty: u32, code: u32, value: i32) -> Result<()> {
        let e = input_event {
            __sec: 0,
            __usec: 0,
            r#type: ty as u16,
            code: code as u16,
            value,
        };
        let n = core::mem::size_of::<input_event>();
        let r = check(unsafe { raw::write(self.fd.as_raw() as u32, (&e as *const input_event).cast(), n as u64) })?;
        if r != n {
            Err(errno(midland_uapi::consts::EIO))
        } else {
            Ok(())
        }
    }

    /// El nombre en sysfs (`inputN`): el nodo es `/sys/devices/virtual/input/inputN/eventM`.
    pub fn sysname<'b>(&self, buf: &'b mut [u8; 64]) -> Result<&'b [u8]> {
        ioctl(&self.fd, UI_GET_SYSNAME(buf.len() as u32), buf.as_mut_ptr() as usize)?;
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Ok(&buf[..n])
    }

    /// `/dev/input/eventM` de este dispositivo, en `out` con NUL al final.
    pub fn event_node<'b>(&self, out: &'b mut [u8; 64]) -> Result<&'b core::ffi::CStr> {
        let mut sb = [0u8; 64];
        let sys = self.sysname(&mut sb)?;
        let mut dir = [0u8; 128];
        let pre = b"/sys/devices/virtual/input/";
        let len = pre.len() + sys.len();
        if len >= dir.len() {
            return Err(errno(EINVAL));
        }
        dir[..pre.len()].copy_from_slice(pre);
        dir[pre.len()..len].copy_from_slice(sys);
        let dir = core::ffi::CStr::from_bytes_until_nul(&dir).map_err(|_| errno(EINVAL))?;
        let mut found = false;
        *out = [0; 64];
        crate::dir::for_each(dir, |name| {
            if name.starts_with(b"event") && name.len() < 40 {
                let pre = b"/dev/input/";
                out[..pre.len()].copy_from_slice(pre);
                out[pre.len()..pre.len() + name.len()].copy_from_slice(name);
                found = true;
                return false;
            }
            true
        })?;
        if !found {
            return Err(errno(midland_uapi::consts::ENOENT));
        }
        core::ffi::CStr::from_bytes_until_nul(out).map_err(|_| errno(EINVAL))
    }

    /// Destruye el dispositivo sin cerrar el fd (`UI_DEV_DESTROY`): para probar qué ve un lector
    /// cuando el dispositivo se desenchufa con el fd abierto.
    pub fn destroy(self) -> Result<()> {
        ioctl(&self.fd, UI_DEV_DESTROY, 0).map(|_| ())
    }
}
