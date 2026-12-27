//! Las secciones críticas de rseq del malloc de Midland (RFC 0004 §6).
//!
//! El kernel le da a cada hilo un `mm_cid`: una ranura densa, única entre los hilos que corren a la vez
//! (`kernel/sched/core.c`, "Concurrency IDentifier management"). La ranura NO es fija por hilo: en el modo
//! "por CPU" (más hilos que `max_cids`) un hilo que migra cambia de ranura. Por eso el dueño de un span es
//! la ranura, y todo lo que escribe el dueño en su pila va dentro de una sección de rseq: si el kernel
//! interrumpe, migra o entrega una señal dentro de la sección, salta al abort y se reintenta.
//!
//! **La regla de rseq: una sola escritura cuenta, la de confirmación** (el largo de la pila). Lo anterior
//! tiene que poder repetirse sin daño. Por eso el `free` rápido no escribe el bit de "en uso": si lo
//! escribiera, un reintento después de que otro hilo usó la misma ranura vería un free doble falso
//! (RFC 0004 §6, "la falla del bit"). El bit lo lleva el dueño en sus caminos lentos, con el lock de la
//! ranura (`lib.rs`).
//!
//! Los hilos se registran solos, la primera vez que llegan a un camino lento. Si el kernel no deja
//! registrar (el hilo ya tiene otra área de rseq), el hilo usa la ranura de respaldo, con lock.

use core::arch::asm;
use midland_uapi::disponible::Rseq;
use midland_uapi::types::rseq;

/// Cuántas ranuras de rseq: `mm_cid` va de 0 a `max_cids - 1`, y `max_cids ≤ CPUs posibles` (core.c).
pub const NSLOT: usize = 64;
/// Bloques por pila (ranura, clase).
pub const CAP: usize = 64;
/// Una pila: el largo (u32), 4 bytes de relleno y CAP punteros.
pub const SLOT: usize = 8 + CAP * 8;
const RSEQ_SIG: u32 = 0x5305_3053;
const OFF_CID: usize = core::mem::offset_of!(rseq, mm_cid);

/// El área de rseq del hilo, y si ya se intentó registrar. `mm_cid` arranca en `u32::MAX`: un hilo sin
/// registrar lee una ranura ≥ NSLOT y el camino rápido se va al lento, que registra. Así el camino rápido no
/// pregunta nada más.
#[repr(C, align(64))]
struct Area {
    r: rseq,
    /// 0: sin intentar; 1: registrado; 2: el kernel no lo dejó (el hilo usa la ranura de respaldo).
    reg: u8,
}

#[thread_local]
static mut AREA: Area = Area {
    r: rseq {
        cpu_id_start: 0,
        cpu_id: u32::MAX,
        rseq_cs: 0,
        flags: 0,
        node_id: 0,
        mm_cid: u32::MAX,
        slice_ctrl: unsafe { core::mem::zeroed() },
        __reserved: 0,
        end: [],
    },
    reg: 0,
};

/// La dirección de `AREA` en el hilo actual, con el modelo de TLS local-exec: `%fs:0` (el puntero a sí
/// mismo que fija la ABI de TLS de x86_64, en un hilo de Midland y en uno de la libc) más el desplazamiento
/// que resuelve el enlazador. Sin esto, el target (PIC) usa el modelo general y deja `__tls_get_addr`
/// como símbolo indefinido; el binario es estático y el modelo local-exec es el que corresponde.
#[inline(always)]
fn area_ptr() -> *mut Area {
    let p: *mut Area;
    unsafe {
        asm!("mov {p}, qword ptr fs:[0]", "lea {p}, [{p} + {s}@tpoff]", p = out(reg) p, s = sym AREA,
             options(nostack, readonly, preserves_flags));
    }
    p
}

#[inline(always)]
fn area() -> *mut rseq {
    unsafe { &raw mut (*area_ptr()).r }
}

/// Registra rseq en este hilo si no se intentó (camino lento). `true` si quedó registrado.
#[cold]
pub fn register() -> bool {
    unsafe {
        let a = area_ptr();
        match (*a).reg {
            1 => true,
            2 => false,
            _ => {
                // Una vez por hilo: la prueba cuesta una syscall más acá, nunca en el camino rápido.
                let ok = Rseq::sondear()
                    .is_some_and(|s| s.rseq(area(), core::mem::size_of::<rseq>() as u32, 0, RSEQ_SIG) == 0);
                (*a).reg = if ok { 1 } else { 2 };
                ok
            }
        }
    }
}

/// Le saca al kernel el área de este hilo. Es lo último que hace con el malloc un hilo que va a desmapear su propio
/// TLS: el kernel escribe en el área cada vez que lo vuelve a correr, y ahí ya no habría memoria.
pub(crate) fn unregister() {
    unsafe {
        let a = area_ptr();
        if (*a).reg == 1
            && let Some(s) = Rseq::sondear()
        {
            s.rseq(
                area(),
                core::mem::size_of::<rseq>() as u32,
                midland_uapi::consts::RSEQ_FLAG_UNREGISTER as i32,
                RSEQ_SIG,
            );
            (*a).reg = 2;
        }
    }
}

/// La ranura actual (puede cambiar en cualquier momento fuera de una sección); `u32::MAX` sin rseq.
#[inline(always)]
pub fn current_slot() -> u32 {
    unsafe { core::ptr::read_volatile((area() as *const u8).add(OFF_CID) as *const u32) }
}

/// Saca un bloque de la pila (ranura actual, clase): `base` es la pila de la ranura 0 de esa clase, las
/// demás están a `fila` bytes. 0 si está vacía o el hilo no tiene ranura. Con `esperada < NSLOT`, sólo si
/// la ranura actual es ésa (los caminos lentos del dueño). El camino rápido del `malloc`.
#[inline(always)]
pub fn pop(base: usize, row_shift: u32, expected: u32) -> usize {
    let rs = area();
    let out: usize;
    unsafe {
        asm!(
            "7:",
            "lea {t}, [rip + 3f]",
            "mov qword ptr [{rs} + 8], {t}",
            "2:",
            "mov {i:e}, dword ptr [{rs} + {off}]",
            "cmp {i:e}, {nslot}",
            "jae 5f",
            "cmp {esp:e}, {nslot}",
            "jae 9f",
            "cmp {i:e}, {esp:e}",
            "jne 5f",
            "9:",
            "shlx {i}, {i}, {fs}",
            "add {i}, {b}",
            "mov {n:e}, dword ptr [{i}]",
            "test {n:e}, {n:e}",
            "jz 5f",
            "dec {n:e}",
            "mov {o}, qword ptr [{i} + 8 + {n} * 8]",
            "mov dword ptr [{i}], {n:e}",
            "6:",
            "jmp 8f",
            ".pushsection __rseq_cs, \"aw\"",
            ".balign 32",
            "3:",
            ".long 0, 0",
            ".quad 2b, 6b - 2b, 4f",
            ".popsection",
            ".byte 0x0f, 0xb9, 0x3d",
            ".long 0x53053053",
            "4:",
            "jmp 7b",
            "5:",
            "xor {o:e}, {o:e}",
            "8:",
            rs = in(reg) rs,
            b = in(reg) base,
            fs = in(reg) row_shift as u64,
            esp = in(reg) expected,
            o = out(reg) out,
            i = out(reg) _,
            n = out(reg) _,
            t = out(reg) _,
            off = const OFF_CID,
            nslot = const NSLOT,
            options(nostack),
        );
    }
    out
}

/// Lo que devuelve [`push_owned`] y [`push_expected`].
pub const OK: u32 = 0;
/// El hilo no tiene ranura (sin rseq), o no es la esperada.
pub const NO_SLOT: u32 = 1;
/// El span del bloque es de otra ranura: va como mensaje al dueño.
pub const FOREIGN: u32 = 2;
/// La pila está llena.
pub const FULL: u32 = 3;

/// El `free` rápido: mete `p` en la pila (ranura actual, clase) **sólo si la ranura actual es la dueña
/// del span de `p`**. `cab` apunta a la cabecera del span (el dueño está en los bits 16..32), y se lee
/// dentro de la sección: si el hilo migra entre la lectura y la confirmación, el kernel reinicia.
#[inline(always)]
pub fn push_owned(base: usize, row_shift: u32, cab: *const u32, p: usize) -> u32 {
    let rs = area();
    let r: u32;
    unsafe {
        asm!(
            "7:",
            "lea {t}, [rip + 3f]",
            "mov qword ptr [{rs} + 8], {t}",
            "2:",
            "mov {i:e}, dword ptr [{rs} + {off}]",
            "mov {r:e}, {sin}",
            "cmp {i:e}, {nslot}",
            "jae 8f",
            "mov {n:e}, dword ptr [{cab}]",
            "shr {n:e}, 16",
            "mov {r:e}, {ajeno}",
            "cmp {n:e}, {i:e}",
            "jne 8f",
            "shlx {i}, {i}, {fs}",
            "add {i}, {b}",
            "mov {n:e}, dword ptr [{i}]",
            "mov {r:e}, {llena}",
            "cmp {n:e}, {cap}",
            "jae 8f",
            "mov qword ptr [{i} + 8 + {n} * 8], {p}",
            "inc {n:e}",
            "mov dword ptr [{i}], {n:e}",
            "6:",
            "xor {r:e}, {r:e}",
            "jmp 8f",
            ".pushsection __rseq_cs, \"aw\"",
            ".balign 32",
            "3:",
            ".long 0, 0",
            ".quad 2b, 6b - 2b, 4f",
            ".popsection",
            ".byte 0x0f, 0xb9, 0x3d",
            ".long 0x53053053",
            "4:",
            "jmp 7b",
            "8:",
            rs = in(reg) rs,
            b = in(reg) base,
            fs = in(reg) row_shift as u64,
            cab = in(reg) cab,
            p = in(reg) p,
            r = out(reg) r,
            i = out(reg) _,
            n = out(reg) _,
            t = out(reg) _,
            off = const OFF_CID,
            nslot = const NSLOT,
            cap = const CAP,
            sin = const NO_SLOT,
            ajeno = const FOREIGN,
            llena = const FULL,
            options(nostack),
        );
    }
    r
}

/// Mete `p` en la pila de la ranura `esperada` (y clase), sólo si el hilo sigue en esa ranura: lo usa el
/// dueño en su camino lento (con el lock de la ranura) al rellenar la pila desde un span suyo.
#[inline(always)]
pub fn push_expected(base: usize, row_shift: u32, expected: u32, p: usize) -> u32 {
    let rs = area();
    let r: u32;
    unsafe {
        asm!(
            "7:",
            "lea {t}, [rip + 3f]",
            "mov qword ptr [{rs} + 8], {t}",
            "2:",
            "mov {i:e}, dword ptr [{rs} + {off}]",
            "mov {r:e}, {sin}",
            "cmp {i:e}, {esp:e}",
            "jne 8f",
            "shlx {i}, {i}, {fs}",
            "add {i}, {b}",
            "mov {n:e}, dword ptr [{i}]",
            "mov {r:e}, {llena}",
            "cmp {n:e}, {cap}",
            "jae 8f",
            "mov qword ptr [{i} + 8 + {n} * 8], {p}",
            "inc {n:e}",
            "mov dword ptr [{i}], {n:e}",
            "6:",
            "xor {r:e}, {r:e}",
            "jmp 8f",
            ".pushsection __rseq_cs, \"aw\"",
            ".balign 32",
            "3:",
            ".long 0, 0",
            ".quad 2b, 6b - 2b, 4f",
            ".popsection",
            ".byte 0x0f, 0xb9, 0x3d",
            ".long 0x53053053",
            "4:",
            "jmp 7b",
            "8:",
            rs = in(reg) rs,
            b = in(reg) base,
            fs = in(reg) row_shift as u64,
            esp = in(reg) expected,
            p = in(reg) p,
            r = out(reg) r,
            i = out(reg) _,
            n = out(reg) _,
            t = out(reg) _,
            off = const OFF_CID,
            cap = const CAP,
            sin = const NO_SLOT,
            llena = const FULL,
            options(nostack),
        );
    }
    r
}
