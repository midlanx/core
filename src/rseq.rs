//! `rseq`: secuencias reiniciables, datos por CPU sin locks (RFC 0001 §10).
//!
//! Cada thread registra un área de 32 bytes (en su [`crate::thread::Tcb`]) donde el kernel escribe
//! en qué CPU está corriendo. Una sección crítica de rseq lee esa CPU y hace un solo store de
//! confirmación; si el thread es desalojado, migrado o recibe una señal en el medio, el kernel lo
//! manda al código de abort antes de que confirme. Así un contador por CPU se incrementa con un
//! `add` sin `lock`.

use crate::{Result, check, errno};
use core::arch::asm;
use midland_uapi::consts::ENOSYS;
use midland_uapi::disponible::Rseq;

/// La firma que precede al código de abort (la de los selftests del kernel y glibc en x86).
pub const RSEQ_SIG: u32 = 0x5305_3053;
/// El tamaño original de `struct rseq`, el que acepta cualquier kernel con rseq (≥ 4.18).
const ORIG_RSEQ_SIZE: u32 = 32;

/// Los primeros 32 bytes de `struct rseq` (include/uapi/linux/rseq.h).
#[repr(C, align(32))]
pub struct RseqArea {
    pub cpu_id_start: u32,
    pub cpu_id: u32,
    pub rseq_cs: u64,
    pub flags: u32,
    pub node_id: u32,
    pub mm_cid: u32,
    _pad: u32,
}

const _: () = assert!(core::mem::size_of::<RseqArea>() == 32);
const _: () = assert!(core::mem::offset_of!(midland_uapi::types::rseq, cpu_id) == 4);
const _: () = assert!(core::mem::offset_of!(midland_uapi::types::rseq, rseq_cs) == 8);

impl RseqArea {
    pub(crate) const fn new() -> RseqArea {
        // cpu_id = RSEQ_CPU_ID_UNINITIALIZED (-1) hasta que el kernel lo llene.
        RseqArea {
            cpu_id_start: 0,
            cpu_id: u32::MAX,
            rseq_cs: 0,
            flags: 0,
            node_id: 0,
            mm_cid: 0,
            _pad: 0,
        }
    }
}

fn area() -> *mut RseqArea {
    unsafe { &raw mut (*crate::thread::current()).rseq }
}

/// Registra el área de rseq del thread actual. Una vez por thread, después de que `%fs` esté
/// puesto. El kernel la deja de usar sola cuando el thread termina. `ENOSYS` si el kernel no tiene rseq (< 4.18).
pub fn register() -> Result<()> {
    let rseq = Rseq::sondear().ok_or(errno(ENOSYS))?;
    check(unsafe { rseq.rseq(area() as *mut midland_uapi::types::rseq, ORIG_RSEQ_SIZE, 0, RSEQ_SIG) })?;
    Ok(())
}

/// Le saca al kernel el área de este thread, si la registró. Ver [`crate::alloc::rseq::unregister`].
pub(crate) fn unregister() {
    if cpu_id() != u32::MAX
        && let Some(rseq) = Rseq::sondear()
    {
        unsafe {
            rseq.rseq(
                area() as *mut midland_uapi::types::rseq,
                ORIG_RSEQ_SIZE,
                midland_uapi::consts::RSEQ_FLAG_UNREGISTER as i32,
                RSEQ_SIG,
            )
        };
    }
}

/// La CPU actual según el área de rseq (sin syscall). `u32::MAX` si no está registrada.
#[inline]
pub fn cpu_id() -> u32 {
    unsafe { core::ptr::read_volatile(&raw const (*area()).cpu_id) }
}

/// Suma `v` al contador de la CPU actual: `base + cpu * 64` (una línea de cache por CPU), con un
/// `add` sin `lock` como confirmación dentro de una sección de rseq. Devuelve la CPU y si hubo
/// abort (en ese caso no sumó nada y quien llama reintenta).
///
/// # Safety
/// El área del thread tiene que estar registrada ([`register`]) y `base` apuntar a 64 bytes escribibles por cada CPU
/// posible.
#[inline]
pub unsafe fn percpu_add(base: *mut u64, v: u64) -> (u32, bool) {
    let rs = area();
    let cpu: u32;
    let aborted: u32;
    unsafe {
        asm!(
            // El descriptor de la sección crítica: inicio, largo hasta la confirmación, abort.
            ".pushsection __rseq_cs, \"aw\"",
            ".balign 32",
            "3:",
            ".long 0, 0",
            ".quad 4f, (5f - 4f), 6f",
            ".popsection",
            "xor {ab:e}, {ab:e}",
            "lea {tmp}, [rip + 3b]",
            "mov qword ptr [{rs} + 8], {tmp}",
            // Sección crítica: leer la CPU y confirmar con un solo add.
            "4:",
            "mov {cpu:e}, dword ptr [{rs} + 4]",
            "mov {tmp:e}, {cpu:e}",
            "shl {tmp}, 6",
            "add qword ptr [{base} + {tmp}], {v}",
            "5:",
            // El abort: la firma justo antes (ud1, como en los selftests), marca y sale.
            ".pushsection __rseq_failure, \"ax\"",
            ".byte 0x0f, 0xb9, 0x3d",
            ".long 0x53053053",
            "6:",
            "mov {ab:e}, 1",
            "jmp 5b",
            ".popsection",
            rs = in(reg) rs,
            base = in(reg) base,
            v = in(reg) v,
            cpu = out(reg) cpu,
            ab = out(reg) aborted,
            tmp = out(reg) _,
            options(nostack)
        );
    }
    (cpu, aborted != 0)
}
