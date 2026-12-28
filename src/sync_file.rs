//! `SyncFile`: dueño de un fd de `sync_file` (una o varias fences de la GPU o del kernel).
//!
//! Es lo que cruza entre la app y quien escanea la imagen: el semáforo `SYNC_FD` de Vulkan se
//! exporta como un `sync_file`, y KMS lo toma como `IN_FENCE_FD` (doc 13). Un `sync_file` sólo se
//! puede esperar o consultar: no se le agregan fences. Se vigila con `epoll` (`EPOLLIN` cuando
//! todas sus fences terminaron) y se cierra al soltarlo.

use crate::{BorrowedFd, OwnedFd, Result, check, errno};
use midland_uapi::consts::EINVAL;
use midland_uapi::ioctl::{SYNC_IOC_FILE_INFO, SYNC_IOC_MERGE};
use midland_uapi::raw;
use midland_uapi::types::{sync_file_info, sync_merge_data};

/// El estado de un `sync_file`, de `SYNC_IOC_FILE_INFO`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Alguna fence no terminó.
    Active,
    /// Todas terminaron bien.
    Signaled,
    /// Alguna terminó con error (el `-errno` del kernel).
    Error(i32),
}

#[derive(Clone, Copy, Debug)]
pub struct Info {
    pub status: Status,
    /// Cuántas fences tiene.
    pub num_fences: u32,
    /// El nombre que le dio quien lo creó (`drivers/dma-buf/sync_file.c`), con NUL.
    pub name: [u8; 32],
}

pub struct SyncFile {
    fd: OwnedFd,
}

impl SyncFile {
    /// Toma un fd que ya es un `sync_file` (lo devolvió `vkGetSemaphoreFdKHR`,
    /// `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` u otro). Si no lo es, las operaciones dan `EINVAL` o
    /// `ENOTTY`: el tipo no lo puede comprobar sin llamar al kernel ([`SyncFile::info`] lo hace).
    pub fn from_fd(fd: OwnedFd) -> SyncFile {
        SyncFile { fd }
    }

    pub fn info(&self) -> Result<Info> {
        let mut i = sync_file_info {
            name: [0; 32],
            status: 0,
            flags: 0,
            num_fences: 0,
            pad: 0,
            sync_fence_info: 0,
        };
        // num_fences = 0 y sin arreglo: el kernel sólo cuenta (sync_file.c, sync_file_ioctl_fence_info).
        check(unsafe {
            raw::ioctl(
                self.fd.as_raw() as u32,
                SYNC_IOC_FILE_INFO,
                &mut i as *mut sync_file_info as u64,
            )
        })?;
        let status = match i.status {
            0 => Status::Active,
            1 => Status::Signaled,
            e => Status::Error(e),
        };
        Ok(Info {
            status,
            num_fences: i.num_fences,
            name: i.name,
        })
    }

    pub fn is_signaled(&self) -> Result<bool> {
        Ok(self.info()?.status == Status::Signaled)
    }

    /// Un `sync_file` nuevo que termina cuando terminan los dos (`SYNC_IOC_MERGE`). Los dos se
    /// prestan: siguen siendo de quien los tenía.
    pub fn merge(&self, other: &SyncFile, name: &[u8]) -> Result<SyncFile> {
        let mut m = sync_merge_data {
            name: [0; 32],
            fd2: other.fd.as_raw(),
            fence: -1,
            flags: 0,
            pad: 0,
        };
        if name.len() >= m.name.len() {
            return Err(errno(EINVAL));
        }
        m.name[..name.len()].copy_from_slice(name);
        check(unsafe {
            raw::ioctl(
                self.fd.as_raw() as u32,
                SYNC_IOC_MERGE,
                &mut m as *mut sync_merge_data as u64,
            )
        })?;
        // SAFETY: el kernel acaba de crear `fence` para nosotros (fd_install en sync_file_merge).
        Ok(SyncFile {
            fd: unsafe { OwnedFd::from_raw(m.fence) },
        })
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.borrow()
    }

    /// Entrega el fd, por ejemplo a quien lo consume (`IN_FENCE_FD` de un commit atómico lo
    /// presta; Vulkan, al importarlo, se queda con él).
    pub fn into_fd(self) -> OwnedFd {
        self.fd
    }
}
