//! `DmaBuf`: dueño de un fd de dma-buf, la memoria que se comparte entre la GPU de la app, KMS y
//! otros procesos sin copiar.
//!
//! El fd mantiene viva la memoria: mientras alguien tenga uno (o un handle GEM importado, o un
//! framebuffer hecho con él), el buffer existe. Soltar el `DmaBuf` cierra este fd y nada más.

use crate::sync_file::SyncFile;
use crate::{BorrowedFd, OwnedFd, Result, check};
use midland_uapi::consts::{DMA_BUF_SYNC_READ, DMA_BUF_SYNC_WRITE};
use midland_uapi::ioctl::{DMA_BUF_IOCTL_EXPORT_SYNC_FILE, DMA_BUF_IOCTL_IMPORT_SYNC_FILE};
use midland_uapi::raw;
use midland_uapi::types::{dma_buf_export_sync_file, dma_buf_import_sync_file};

/// Para qué acceso se piden o se agregan fences implícitas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Las fences de quienes escriben: lo que hay que esperar antes de leer.
    Read,
    /// Las de todos: lo que hay que esperar antes de escribir.
    Write,
    ReadWrite,
}

impl Access {
    fn flags(self) -> u32 {
        match self {
            Access::Read => DMA_BUF_SYNC_READ,
            Access::Write => DMA_BUF_SYNC_WRITE,
            Access::ReadWrite => DMA_BUF_SYNC_READ | DMA_BUF_SYNC_WRITE,
        }
    }
}

pub struct DmaBuf {
    fd: OwnedFd,
}

impl DmaBuf {
    /// Toma un fd que ya es un dma-buf (de `vkGetMemoryFdKHR`, `PRIME_HANDLE_TO_FD`,
    /// `UDMABUF_CREATE`…). Si no lo es, las operaciones fallan con el error del kernel.
    pub fn from_fd(fd: OwnedFd) -> DmaBuf {
        DmaBuf { fd }
    }

    /// Las fences implícitas que tiene ahora el buffer, como un `sync_file`
    /// (`DMA_BUF_IOCTL_EXPORT_SYNC_FILE`). Si no hay ninguna, el kernel da uno ya señalado.
    ///
    /// Medido en el doc 13: la fence implícita de radv está, pero no ordena entre colas; la
    /// sincronización de MidlandUI es explícita (`SYNC_FD`). Esto sirve para hablar con quien sólo
    /// sabe de implícita.
    pub fn export_sync_file(&self, access: Access) -> Result<SyncFile> {
        let mut a = dma_buf_export_sync_file {
            flags: access.flags(),
            fd: -1,
        };
        check(unsafe {
            raw::ioctl(
                self.fd.as_raw() as u32,
                DMA_BUF_IOCTL_EXPORT_SYNC_FILE,
                &mut a as *mut _ as u64,
            )
        })?;
        // SAFETY: el kernel creó `fd` para nosotros (dma_buf_export_sync_file, fd_install).
        Ok(SyncFile::from_fd(unsafe { OwnedFd::from_raw(a.fd) }))
    }

    /// Agrega las fences de `sync` a las implícitas del buffer (`DMA_BUF_IOCTL_IMPORT_SYNC_FILE`).
    /// El `sync_file` se presta: el kernel toma una referencia a sus fences, no el fd.
    pub fn import_sync_file(&self, sync: &SyncFile, access: Access) -> Result<()> {
        let a = dma_buf_import_sync_file {
            flags: access.flags(),
            fd: sync.as_fd().as_raw(),
        };
        check(unsafe {
            raw::ioctl(
                self.fd.as_raw() as u32,
                DMA_BUF_IOCTL_IMPORT_SYNC_FILE,
                &a as *const _ as u64,
            )
        })?;
        Ok(())
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.borrow()
    }

    pub fn into_fd(self) -> OwnedFd {
        self.fd
    }
}
