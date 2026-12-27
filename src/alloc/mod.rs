//! El malloc de Midland (RFC 0004 §6, opción B).
//!
//! **Qué es:** el único heap del proceso (decidido por William el 2026-12-27; reemplaza las dos instancias del
//! RFC 0004 §0). Es el `#[global_allocator]` de los binarios de Midland y, por [`crate::c_abi`], el `malloc` de la
//! libc: el de Mesa, libc++ y Swift. La arena, su tabla y sus pilas son `mmap` propios, con páginas de guarda y
//! sellados con `mseal`.
//!
//! **Las dos puertas:** Rust libera con el `Layout` ([`MidlandAlloc`]), que se verifica contra el span. C libera
//! sólo con el puntero ([`free`]): el tamaño sale de la cabecera del span, y se verifica todo menos el tamaño.
//!
//! **Las capas, como TCMalloc** (RFC 0004 §6):
//! 1. **La pila por ranura** (`rseq.rs`): 64 bloques libres por (ranura `mm_cid`, clase), en una sección
//!    de rseq con una sola escritura de confirmación. Sin atomics.
//! 2. **Los spans del dueño:** cada span de 64 KiB es de una ranura, que lo rellena y lo vacía con el
//!    lock de la ranura (casi nunca disputado: `mm_cid` es único entre los hilos que corren a la vez).
//!    El bitmap `out` de un span dice qué bloques salieron del span (a la pila o al usuario).
//! 3. **La arena:** spans nuevos y bloques grandes, con un lock global (los caminos más raros).
//!
//! **El dueño en ejecución:** la pila de una ranura sólo guarda bloques de spans suyos. Un `free` de un
//! bloque ajeno es un mensaje a la cola MPSC del dueño, que lo aplica en orden (y ahí verifica el free
//! doble). Si la cola está llena, quien libera toma el lock del dueño y lo aplica él.
//!
//! **Lo que verifica en ejecución** (RFC 0004 §5: la instancia de Midland no verifica el free doble en el
//! camino rápido, porque el código seguro de Rust no puede hacerlo; lo que queda es el `unsafe`):
//! - **siempre, en cada `dealloc` de Rust:** el `Layout` contra el span (estado, clase, borde del bloque) y que el
//!   puntero sea de la arena. Sólo lee: no rompe la regla de rseq.
//! - **en el camino del dueño:** el bit `out` al devolver bloques al span (al vaciar la pila llena y al
//!   drenar la cola): un free doble que llega ahí se detecta.
//! - **el límite:** un free doble local desde código `unsafe`, que el dueño todavía no movió, se detecta
//!   tarde; mientras tanto el bloque podría entregarse dos veces.
//!
//! Todo error aborta con un mensaje (regla 5).

mod classes;
pub mod queue;
pub mod rseq;
pub mod runs;

use classes::{MAX_SMALL, NCLASSES, SIZES};
use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use midland_uapi::consts::*;
use midland_uapi::disponible::Mseal;
use midland_uapi::raw;
use rseq::{CAP, NSLOT, SLOT};

pub const SPAN_SHIFT: usize = 16;
pub const SPAN: usize = 1 << SPAN_SHIFT;
pub const ARENA: usize = 64 << 30;
pub const NSPANS: usize = ARENA >> SPAN_SHIFT;
const PAGE: usize = 4096;
const HUGE: usize = 2 << 20;
const NONE: u32 = runs::NONE;
/// La ranura de respaldo: la de los hilos sin rseq. Sólo se toca con su lock (no tiene pila).
pub const FALLBACK: usize = NSLOT;
const NOWNERS: usize = NSLOT + 1;
/// Bloques que se mueven de una vez entre un span y la pila: la mitad de la pila.
const BATCH: usize = CAP / 2;

// ── La cabecera de un span (`cab`): estado, clase y dueño en una palabra, para leerla con una carga ──
const ST_FREE: u32 = 0;
const ST_SMALL: u32 = 1;
const ST_LARGE: u32 = 2;
#[inline(always)]
const fn header(state: u32, class: usize, owner: usize) -> u32 {
    state | (class as u32) << 8 | (owner as u32) << 16
}

use runs::Meta;
const META: usize = core::mem::size_of::<Meta>();
/// El bitmap `out` de un span: un bit por bloque (hasta 4096), 1 = fuera del span.
type Bits = [AtomicU64; 64];
const BITS: usize = core::mem::size_of::<Bits>();

/// Una ranura: su lock, sus listas de spans parciales por clase y la cola de free remotos.
#[repr(C, align(128))]
struct Owner {
    lock: AtomicU32,
    partial: [AtomicU32; NCLASSES],
    queue: Queue,
}

const QCAP: usize = 256;
type Queue = queue::Queue<QCAP>;

// ── Las regiones (todas `mmap` propios). La base arranca en 1 << 63: ningún puntero de usuario cae en
//    la arena antes de iniciar, y el free rápido no pregunta si arrancó. ──
//
//    `BASE` se exporta con un nombre fijo: dos copias de este crate en un binario serían dos heaps. Con el nombre,
//    el enlace falla por símbolo duplicado, y si el enlazador llegara a unir las dos, `init_slow` lo ve y aborta.
#[unsafe(export_name = "midlanx_core_heap")]
static BASE: AtomicUsize = AtomicUsize::new(NO_BASE);
const NO_BASE: usize = 1 << 63;
static CAB: AtomicUsize = AtomicUsize::new(0);
static METAS: AtomicUsize = AtomicUsize::new(0);
static OUT: AtomicUsize = AtomicUsize::new(0);
static OWNERS: AtomicUsize = AtomicUsize::new(0);
static STACKS: AtomicUsize = AtomicUsize::new(0);
static INIT: AtomicU8 = AtomicU8::new(0);
/// Lo que devolvió el kernel al arrancar (0 o -errno), para las pruebas.
pub static R_GUARD: AtomicU64 = AtomicU64::new(1);
pub static R_SEAL: AtomicU64 = AtomicU64::new(1);
pub static R_HUGE: AtomicU64 = AtomicU64::new(1);

/// Los bytes de la fila de una ranura en las pilas (potencia de dos: la dirección sale de un corrimiento).
const ROW: usize = (NCLASSES * SLOT).next_power_of_two();
const ROW_SHIFT: u32 = ROW.trailing_zeros();
const STACK_BYTES: usize = NSLOT * ROW;

#[inline(always)]
fn base() -> usize {
    BASE.load(Relaxed)
}
#[inline(always)]
fn cab(s: usize) -> &'static AtomicU32 {
    unsafe { &*(CAB.load(Relaxed) as *const AtomicU32).add(s) }
}
#[inline(always)]
fn meta(s: usize) -> &'static Meta {
    unsafe { &*(METAS.load(Relaxed) as *const Meta).add(s) }
}
#[inline(always)]
fn out(s: usize) -> &'static Bits {
    unsafe { &*(OUT.load(Relaxed) as *const Bits).add(s) }
}
#[inline(always)]
fn owner(o: usize) -> &'static Owner {
    unsafe { &*(OWNERS.load(Relaxed) as *const Owner).add(o) }
}
/// La pila de la clase `c` de la ranura 0 (las demás ranuras, a ROW bytes).
#[inline(always)]
fn stack_base(c: usize) -> usize {
    STACKS.load(Relaxed) + c * SLOT
}
#[inline(always)]
fn span_addr(s: usize) -> usize {
    base() + (s << SPAN_SHIFT)
}

// ── Morir con un mensaje (regla 5) ──
#[cold]
fn die(what: &str, p: usize) -> ! {
    let mut buf = [0u8; 200];
    let mut n = 0;
    for b in "midland-alloc: ".bytes().chain(what.bytes()).chain(" (0x".bytes()) {
        if n < 170 {
            buf[n] = b;
            n += 1;
        }
    }
    for k in (0..16).rev() {
        buf[n] = b"0123456789abcdef"[(p >> (k * 4)) & 15];
        n += 1;
    }
    buf[n] = b')';
    buf[n + 1] = b'\n';
    unsafe { raw::write(2, buf.as_ptr(), (n + 2) as u64) };
    crate::abort()
}

// ── Arrancar: reservar las regiones, con guardas y selladas ──
fn map(len: usize) -> usize {
    let p = unsafe {
        raw::mmap(
            0,
            len as u64,
            (PROT_READ | PROT_WRITE) as u64,
            (MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE) as u64,
            u64::MAX,
            0,
        )
    };
    if p < 0 { 0 } else { p as usize }
}
/// Una región de `len` bytes con una página de guarda antes y otra después, sellada. Devuelve el inicio útil.
fn region(len: usize, align: usize) -> usize {
    let total = len + align + 2 * PAGE;
    let r = map(total);
    if r == 0 {
        die("el kernel no dio memoria para una región", len);
    }
    let start = (r + PAGE + align - 1) & !(align - 1);
    unsafe {
        let g1 = raw::madvise((start - PAGE) as u64, PAGE as u64, MADV_GUARD_INSTALL as i32);
        let g2 = raw::madvise((start + len) as u64, PAGE as u64, MADV_GUARD_INSTALL as i32);
        R_GUARD.store(if g1 != 0 { g1 as u64 } else { g2 as u64 }, Relaxed);
        raw::madvise(start as u64, len as u64, MADV_DONTDUMP as i32);
    }
    start
}
/// Sin `mseal` (kernel < 6.10) el malloc anda igual, con las regiones sin sellar: queda el `-ENOSYS` en [`R_SEAL`].
fn seal(mseal: Option<Mseal>, start: usize, len: usize) {
    let r = match mseal {
        Some(m) => unsafe { m.mseal(start as u64, len as u64, 0) },
        None => -(ENOSYS as isize),
    };
    R_SEAL.store(r as u64, Relaxed);
}

#[inline(always)]
fn ready() {
    if INIT.load(Acquire) != 2 {
        init_slow();
    }
}
#[cold]
fn init_slow() {
    if INIT.compare_exchange(0, 1, AcqRel, Acquire).is_ok() {
        if base() != NO_BASE {
            die("hay dos copias del malloc de Midland en este binario", base());
        }
        let cab_b = NSPANS * 4;
        let meta_b = NSPANS * META;
        let out_b = NSPANS * BITS;
        let own_b = (NOWNERS * core::mem::size_of::<Owner>()).next_multiple_of(PAGE);
        let c = region(cab_b, PAGE);
        let m = region(meta_b, PAGE);
        let o = region(out_b, PAGE);
        let w = region(own_b, PAGE);
        let st = region(STACK_BYTES, PAGE);
        let a = region(ARENA, HUGE);
        unsafe {
            R_HUGE.store(
                raw::madvise(a as u64, ARENA as u64, MADV_HUGEPAGE as i32) as u64,
                Relaxed,
            );
            // Las colas: cada casilla arranca con su número de secuencia (Vyukov).
            let ow = w as *const Owner;
            for k in 0..NOWNERS {
                (*ow.add(k)).queue.init();
                for c in 0..NCLASSES {
                    (*ow.add(k)).partial[c].store(NONE, Relaxed);
                }
            }
        }
        let mseal = Mseal::sondear();
        for (s, l) in [
            (c, cab_b),
            (m, meta_b),
            (o, out_b),
            (w, own_b),
            (st, STACK_BYTES),
            (a, ARENA),
        ] {
            seal(mseal, s - PAGE, l + 2 * PAGE);
        }
        CAB.store(c, Relaxed);
        METAS.store(m, Relaxed);
        OUT.store(o, Relaxed);
        OWNERS.store(w, Relaxed);
        STACKS.store(st, Relaxed);
        BASE.store(a, Release);
        INIT.store(2, Release);
        return;
    }
    while INIT.load(Acquire) != 2 {
        core::hint::spin_loop();
    }
}

// ── Los locks de los caminos lentos: espera activa que cede la CPU ──
fn lock(l: &AtomicU32) {
    let mut n = 0u32;
    while l.compare_exchange_weak(0, 1, Acquire, Relaxed).is_err() {
        n += 1;
        if n > 64 {
            unsafe { raw::sched_yield() };
        } else {
            core::hint::spin_loop();
        }
    }
}
fn unlock(l: &AtomicU32) {
    l.store(0, Release);
}
static ARENA_LOCK: AtomicU32 = AtomicU32::new(0);
/// Las corridas libres de la arena (`runs.rs`), con el lock de la arena.
static RUNS: runs::Runs = runs::Runs::new(NSPANS);

// ── Las cuentas, para las pruebas ──
pub struct Stats {
    pub refills: u64,
    pub flushes: u64,
    pub remote_queued: u64,
    pub remote_direct: u64,
    pub drained: u64,
    pub fallback: u64,
    pub spans: u64,
    pub large: u64,
    pub released: u64,
    pub cleaned: u64,
    pub passes: u32,
    /// Hasta dónde se usó la arena alguna vez, en spans.
    pub bump: usize,
}
static N_REFILL: AtomicU64 = AtomicU64::new(0);
static N_FLUSH: AtomicU64 = AtomicU64::new(0);
static N_RQ: AtomicU64 = AtomicU64::new(0);
static N_RD: AtomicU64 = AtomicU64::new(0);
static N_DRAIN: AtomicU64 = AtomicU64::new(0);
static N_FB: AtomicU64 = AtomicU64::new(0);
static N_SPANS: AtomicU64 = AtomicU64::new(0);
static N_LARGE: AtomicU64 = AtomicU64::new(0);
pub fn stats() -> Stats {
    Stats {
        refills: N_REFILL.load(Relaxed),
        flushes: N_FLUSH.load(Relaxed),
        remote_queued: N_RQ.load(Relaxed),
        remote_direct: N_RD.load(Relaxed),
        drained: N_DRAIN.load(Relaxed),
        fallback: N_FB.load(Relaxed),
        spans: N_SPANS.load(Relaxed),
        large: N_LARGE.load(Relaxed),
        released: N_RELEASED.load(Relaxed),
        cleaned: N_CLEANED.load(Relaxed),
        passes: PASS.load(Relaxed),
        bump: RUNS.bump(),
    }
}
/// La dirección de la arena (para que las pruebas sepan qué es de este allocator).
pub fn arena() -> (usize, usize) {
    ready();
    (base(), ARENA)
}

// ── La arena: las corridas libres (`runs.rs`), con el lock global ──

fn metas() -> &'static [Meta] {
    unsafe { core::slice::from_raw_parts(METAS.load(Relaxed) as *const Meta, NSPANS) }
}
fn take_spans(n: usize) -> Option<usize> {
    take_spans_fresh(n).map(|(s, _)| s)
}
/// Como [`take_spans`], y además si nunca se usaron: son páginas que el kernel todavía no dio, o sea ceros.
fn take_spans_fresh(n: usize) -> Option<(usize, bool)> {
    lock(&ARENA_LOCK);
    let bump = RUNS.bump();
    let r = RUNS.take(metas(), n);
    unlock(&ARENA_LOCK);
    r.map(|s| (s, s >= bump))
}
/// Devuelve `s..s+n` a la arena. `since`: desde qué pasada está sin usarse (un bloque grande recién
/// liberado, la de ahora; un span chico que el mantenimiento saca, la de cuando quedó vacío).
fn give_spans(s: usize, n: usize, since: u32) {
    cab(s).store(header(ST_FREE, 0, 0), Release);
    lock(&ARENA_LOCK);
    RUNS.give(metas(), s, n, since);
    unlock(&ARENA_LOCK);
}

// ── Devolver memoria al kernel, por antigüedad (como el release de TCMalloc y el intervalo de Scudo) ──
//
// Un span chico que queda vacío no vuelve enseguida: el dueño anota en qué pasada quedó así. Una pasada de
// mantenimiento (sola, desde los caminos lentos, cada `PERIOD_MS` como mínimo) saca de las listas de cada
// dueño los spans que llevan `AGE` pasadas vacíos y los devuelve a la arena; y en la arena, las corridas
// libres que llevan `AGE` pasadas sin usarse se marcan con MADV_FREE (el kernel las toma si le hace falta;
// si no, volver a usarlas no cuesta un fallo de página). Lo que se vuelve a usar antes no cuesta ninguna
// syscall. El trabajo de cada pasada está acotado: a lo sumo `MAX_SPANS` spans por dueño y `MAX_RUNS`
// corridas, y nunca espera el lock de un dueño (si está tomado, lo saltea hasta la próxima).

pub const PERIOD_MS: u32 = 250;
pub const AGE: u32 = 4;
const MAX_SPANS: usize = 256;
const MAX_RUNS: usize = 1024;
/// Cuántas pasadas de mantenimiento hubo.
pub static PASS: AtomicU32 = AtomicU32::new(0);
static TICKS: AtomicU32 = AtomicU32::new(0);
static NEXT_MS: AtomicU32 = AtomicU32::new(0);
static MAINTAINING: AtomicU32 = AtomicU32::new(0);
static N_RELEASED: AtomicU64 = AtomicU64::new(0);
static N_CLEANED: AtomicU64 = AtomicU64::new(0);

/// Milisegundos de CLOCK_MONOTONIC_COARSE (sólo desde los caminos lentos, 1 de cada 64), por el vDSO: sin
/// entrar al kernel. Antes era la syscall: 3302 `clock_gettime` en `malloc_midland`, ~330 ns cada una dentro
/// del kernel (bpftrace, 2026-12-01). El vDSO se busca la primera vez (openat, read y close de
/// /proc/self/auxv, sin asignar memoria); sin vDSO, `vdso::clock_gettime` cae a la syscall. No se
/// usa `crate::time`, que hace `assert!`: el malloc no puede entrar al pánico, que puede asignar.
fn now_ms() -> u32 {
    let mut ts = midland_uapi::types::__kernel_timespec { tv_sec: 0, tv_nsec: 0 };
    let _ = crate::vdso::clock_gettime(CLOCK_MONOTONIC_COARSE as i32, &mut ts);
    (ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000) as u32
}

fn maybe_maintain() {
    if !TICKS.fetch_add(1, Relaxed).is_multiple_of(64) {
        return;
    }
    let t = now_ms();
    if (t.wrapping_sub(NEXT_MS.load(Relaxed)) as i32) < 0 {
        return;
    }
    if MAINTAINING.swap(1, Acquire) != 0 {
        return;
    }
    NEXT_MS.store(t.wrapping_add(PERIOD_MS), Relaxed);
    maintain(AGE);
    MAINTAINING.store(0, Release);
}

/// Una pasada. Con `age` 0 devuelve todo lo vacío ya (`trim`). Devuelve (spans devueltos, spans limpiados).
pub fn maintain(age: u32) -> (usize, usize) {
    ready();
    let pass = PASS.fetch_add(1, Relaxed).wrapping_add(1);
    let old = |since: u32| pass.wrapping_sub(since) >= age;
    let mut released = 0;
    // 1. Los spans vacíos de cada dueño, a la arena.
    for o in 0..NOWNERS {
        let ow = owner(o);
        if ow.lock.compare_exchange(0, 1, Acquire, Relaxed).is_err() {
            continue; // lo tiene otro: en la próxima pasada
        }
        // El tope es para las pasadas automáticas; `trim` (age 0) devuelve todo lo vacío.
        let mut budget = if age == 0 { usize::MAX } else { MAX_SPANS };
        for c in 0..NCLASSES {
            let mut prev = NONE;
            let mut s = ow.partial[c].load(Relaxed);
            while s != NONE && budget > 0 {
                let m = meta(s as usize);
                let next = m.next.load(Relaxed);
                if m.count.load(Relaxed) == 0 && old(m.since.load(Relaxed)) {
                    if prev == NONE {
                        ow.partial[c].store(next, Relaxed)
                    } else {
                        meta(prev as usize).next.store(next, Relaxed)
                    }
                    m.listed.store(0, Relaxed);
                    // Ya llevaba `age` pasadas vacío: vuelve a la arena con su antigüedad.
                    give_spans(s as usize, 1, m.since.load(Relaxed));
                    released += 1;
                    budget -= 1;
                } else {
                    prev = s;
                }
                s = next;
            }
        }
        unlock(&ow.lock);
    }
    // 2. Las corridas libres sin limpiar y viejas: MADV_FREE, juntando las vecinas en un solo madvise. Con el
    //    lock de la arena tomado, para que nadie escriba en una corrida antes de que el kernel la marque.
    let mut cola = [0u64; MAX_RUNS];
    let mut cleaned = 0;
    lock(&ARENA_LOCK);
    loop {
        let mut k = 0;
        RUNS.for_each(metas(), |s| {
            let m = meta(s);
            if m.listed.load(Relaxed) == 0 && old(m.since.load(Relaxed)) {
                cola[k] = (s as u64) << 32 | m.count.load(Relaxed) as u64;
                k += 1;
            }
            k < MAX_RUNS
        });
        let lote = &mut cola[..k];
        lote.sort_unstable();
        let mut j = 0;
        while j < lote.len() {
            let start = (lote[j] >> 32) as usize;
            let mut len = 0usize;
            while j < lote.len() && (lote[j] >> 32) as usize == start + len {
                meta(start + len).listed.store(1, Relaxed);
                len += (lote[j] & 0xffff_ffff) as usize;
                j += 1;
            }
            unsafe { raw::madvise(span_addr(start) as u64, (len * SPAN) as u64, MADV_FREE as i32) };
            cleaned += len;
        }
        // Las pasadas automáticas hacen a lo sumo un lote; `trim` sigue hasta que no queda nada.
        if k < MAX_RUNS || age != 0 {
            break;
        }
    }
    unlock(&ARENA_LOCK);
    N_RELEASED.fetch_add(released as u64, Relaxed);
    N_CLEANED.fetch_add(cleaned as u64, Relaxed);
    (released, cleaned)
}

/// Devuelve al kernel todo lo que está vacío, sin esperar la antigüedad.
pub fn trim() -> (usize, usize) {
    maintain(0)
}

fn blocks(c: usize) -> usize {
    SPAN / SIZES[c] as usize
}

/// Un span nuevo para el dueño `o` y la clase `c`, ya en su lista de parciales. Con el lock de `o`.
fn new_span(o: usize, c: usize) -> Option<usize> {
    let s = take_spans(1)?;
    N_SPANS.fetch_add(1, Relaxed);
    let nb = blocks(c);
    let b = out(s);
    for (w, word) in b.iter().enumerate() {
        let lo = w * 64;
        word.store(
            if lo >= nb {
                u64::MAX
            } else if lo + 64 <= nb {
                0
            } else {
                u64::MAX << (nb - lo)
            },
            Relaxed,
        );
    }
    let m = meta(s);
    m.count.store(0, Relaxed);
    m.listed.store(1, Relaxed);
    m.next.store(owner(o).partial[c].load(Relaxed), Relaxed);
    owner(o).partial[c].store(s as u32, Relaxed);
    cab(s).store(header(ST_SMALL, c, o), Release);
    Some(s)
}

/// Saca hasta `dst.len()` bloques de los spans de `o` (clase `c`). Con el lock de `o`.
fn take_blocks(o: usize, c: usize, dst: &mut [usize]) -> usize {
    let size = SIZES[c] as usize;
    let nb = blocks(c);
    let mut k = 0;
    while k < dst.len() {
        let mut s = owner(o).partial[c].load(Relaxed);
        if s == NONE {
            match new_span(o, c) {
                Some(n) => s = n as u32,
                None => break,
            }
        }
        let s = s as usize;
        let (b, m, d) = (out(s), meta(s), span_addr(s));
        'words: for (w, word) in b.iter().enumerate() {
            let mut v = word.load(Relaxed);
            while v != u64::MAX {
                let bit = (!v).trailing_zeros() as usize;
                v |= 1 << bit;
                dst[k] = d + (w * 64 + bit) * size;
                k += 1;
                m.count.fetch_add(1, Relaxed);
                if k == dst.len() {
                    word.store(v, Relaxed);
                    break 'words;
                }
            }
            word.store(v, Relaxed);
        }
        if m.count.load(Relaxed) as usize == nb {
            // Lleno: sale de la lista (es la cabeza).
            owner(o).partial[c].store(m.next.load(Relaxed), Relaxed);
            m.listed.store(0, Relaxed);
        }
    }
    k
}

/// Devuelve un bloque a su span, verificando el free doble. Con el lock del dueño `o` del span.
fn return_block(o: usize, p: usize) {
    let s = (p - base()) >> SPAN_SHIFT;
    let h = cab(s).load(Acquire);
    if h & 0xff != ST_SMALL || (h >> 16) as usize != o {
        die("un bloque volvió a un span que no es chico o no es de su dueño", p);
    }
    let c = (h >> 8 & 0xff) as usize;
    let i = classes::block_index(p - span_addr(s), c);
    let w = &out(s)[i >> 6];
    let v = w.load(Relaxed);
    if v & (1 << (i & 63)) == 0 {
        die("free doble (detectado por el dueño)", p);
    }
    w.store(v & !(1 << (i & 63)), Relaxed);
    let m = meta(s);
    if m.count.fetch_sub(1, Relaxed) == 1 {
        m.since.store(PASS.load(Relaxed), Relaxed); // quedó vacío: desde esta pasada
    }
    if m.listed.load(Relaxed) == 0 {
        m.next.store(owner(o).partial[c].load(Relaxed), Relaxed);
        owner(o).partial[c].store(s as u32, Relaxed);
        m.listed.store(1, Relaxed);
    }
}

/// Aplica los free remotos que llegaron a la cola de `o`. Con el lock de `o`.
fn drain(o: usize) {
    let q = &owner(o).queue;
    while let Some(p) = q.pop() {
        return_block(o, p);
        N_DRAIN.fetch_add(1, Relaxed);
    }
}

// ── malloc ──
#[inline(always)]
fn alloc_class(c: usize) -> *mut u8 {
    let p = rseq::pop(stack_base(c), ROW_SHIFT, u32::MAX);
    if p != 0 {
        return p as *mut u8;
    }
    alloc_slow(c)
}

#[cold]
#[inline(never)]
fn alloc_slow(c: usize) -> *mut u8 {
    ready();
    if !rseq::register() {
        return alloc_fallback(c);
    }
    let o = rseq::current_slot() as usize;
    if o >= NSLOT {
        return alloc_fallback(c);
    }
    // Puede que otro hilo con la misma ranura la haya llenado mientras tanto.
    let p = rseq::pop(stack_base(c), ROW_SHIFT, o as u32);
    if p != 0 {
        return p as *mut u8;
    }
    let ow = owner(o);
    lock(&ow.lock);
    drain(o);
    let mut got = [0usize; BATCH];
    let k = take_blocks(o, c, &mut got);
    if k == 0 {
        unlock(&ow.lock);
        return core::ptr::null_mut();
    }
    N_REFILL.fetch_add(1, Relaxed);
    maybe_maintain();
    // Uno sale; los demás, a la pila de `o` (si el hilo sigue en `o`; si no, vuelven al span).
    let mine = got[k - 1];
    for &q in &got[..k - 1] {
        if rseq::push_expected(stack_base(c), ROW_SHIFT, o as u32, q) != rseq::OK {
            return_block(o, q);
        }
    }
    unlock(&ow.lock);
    mine as *mut u8
}

/// Los hilos sin rseq: la ranura de respaldo, siempre con su lock y sin pila.
#[cold]
fn alloc_fallback(c: usize) -> *mut u8 {
    N_FB.fetch_add(1, Relaxed);
    let ow = owner(FALLBACK);
    lock(&ow.lock);
    drain(FALLBACK);
    let mut got = [0usize; 1];
    let k = take_blocks(FALLBACK, c, &mut got);
    unlock(&ow.lock);
    if k == 0 {
        core::ptr::null_mut()
    } else {
        got[0] as *mut u8
    }
}

fn alloc_large(size: usize, align: usize) -> *mut u8 {
    alloc_large_fresh(size, align).0
}
/// Un bloque grande, y si su memoria ya está en cero (ver [`take_spans_fresh`]).
#[cold]
fn alloc_large_fresh(size: usize, align: usize) -> (*mut u8, bool) {
    ready();
    let n = size.div_ceil(SPAN).max(1);
    // Un span ya está alineado a SPAN. Para más, se piden de sobra y lo que queda a los costados vuelve a la arena.
    let extra = if align > SPAN { align / SPAN - 1 } else { 0 };
    maybe_maintain();
    let Some((r, fresh)) = take_spans_fresh(n + extra) else {
        return (core::ptr::null_mut(), false);
    };
    let s = if extra == 0 {
        r
    } else {
        (span_addr(r).next_multiple_of(align) - base()) >> SPAN_SHIFT
    };
    N_LARGE.fetch_add(1, Relaxed);
    meta(s).count.store(n as u32, Relaxed);
    cab(s).store(header(ST_LARGE, 0, 0), Release);
    if extra != 0 {
        let (before, after) = (s - r, r + n + extra - (s + n));
        if before != 0 {
            give_spans(r, before, PASS.load(Relaxed));
        }
        if after != 0 {
            give_spans(s + n, after, PASS.load(Relaxed));
        }
    }
    (span_addr(s) as *mut u8, fresh)
}

/// La clase de un `Layout` (la misma cuenta en `alloc` y en `dealloc`).
#[inline(always)]
fn class_for(size: usize, align: usize) -> Option<usize> {
    let size = size.max(1);
    if align <= 16 {
        classes::class_of(size)
    } else {
        classes::class_aligned(size, align)
    }
}

// ── free ──
#[inline(always)]
fn dealloc_checked(p: usize, l: Layout) {
    let off = p.wrapping_sub(base());
    if off >= ARENA {
        die("free de un puntero que no es de este allocator", p);
    }
    let s = off >> SPAN_SHIFT;
    let h = cab(s).load(Acquire);
    match (h & 0xff, class_for(l.size(), l.align())) {
        (ST_SMALL, Some(c)) => {
            // La verificación del Layout: sólo lee (la cabecera ya hacía falta).
            if (h >> 8 & 0xff) as usize != c {
                die(
                    "el Layout del dealloc no es el del bloque (otro tamaño o alineación)",
                    p,
                );
            }
            let bo = off & (SPAN - 1);
            if classes::block_index(bo, c) * SIZES[c] as usize != bo {
                die("free de un puntero que no es el comienzo de un bloque", p);
            }
            free_small(s, c, p);
        }
        (ST_LARGE, None) => free_large(s, p, l),
        (ST_LARGE, Some(_)) | (ST_SMALL, None) => {
            die("el Layout del dealloc no es el del bloque (chico contra grande)", p)
        }
        _ => die("free de un bloque que no está en uso (o de un span libre)", p),
    }
}

#[inline(always)]
fn free_small(s: usize, c: usize, p: usize) {
    match rseq::push_owned(stack_base(c), ROW_SHIFT, cab(s) as *const AtomicU32 as *const u32, p) {
        rseq::OK => {}
        r => free_slow(s, c, p, r),
    }
}

#[cold]
#[inline(never)]
fn free_slow(s: usize, c: usize, p: usize, mut r: u32) {
    loop {
        match r {
            rseq::FOREIGN => return free_remote((cab(s).load(Acquire) >> 16) as usize, p),
            rseq::FULL => {
                let o = rseq::current_slot() as usize;
                if o < NSLOT {
                    flush(o, c);
                }
            }
            _ => {
                // Sin ranura: registrar; si el kernel no deja, el bloque se devuelve como remoto.
                if !rseq::register() {
                    return free_remote((cab(s).load(Acquire) >> 16) as usize, p);
                }
            }
        }
        r = rseq::push_owned(stack_base(c), ROW_SHIFT, cab(s) as *const AtomicU32 as *const u32, p);
        if r == rseq::OK {
            return;
        }
    }
}

/// La pila de (`o`, `c`) está llena: la mitad vuelve a sus spans, verificando cada bloque.
fn flush(o: usize, c: usize) {
    let ow = owner(o);
    lock(&ow.lock);
    N_FLUSH.fetch_add(1, Relaxed);
    for _ in 0..BATCH {
        let q = rseq::pop(stack_base(c), ROW_SHIFT, o as u32);
        if q == 0 {
            break;
        }
        return_block(o, q);
    }
    unlock(&ow.lock);
}

/// Un bloque de otra ranura: un mensaje a su cola; si está llena, se aplica con el lock del dueño.
#[cold]
fn free_remote(o: usize, p: usize) {
    if o >= NOWNERS {
        die("un span chico sin dueño válido", p);
    }
    if owner(o).queue.try_push(p) {
        N_RQ.fetch_add(1, Relaxed);
        return;
    }
    N_RD.fetch_add(1, Relaxed);
    let ow = owner(o);
    lock(&ow.lock);
    drain(o);
    return_block(o, p);
    unlock(&ow.lock);
}

#[cold]
fn free_large(s: usize, p: usize, l: Layout) {
    if p == span_addr(s) && l.size().div_ceil(SPAN).max(1) != meta(s).count.load(Relaxed) as usize {
        die("el Layout del dealloc no es el del bloque grande (otro tamaño)", p);
    }
    free_large_ptr(s, p)
}

/// Lo mismo sin `Layout`: el largo es el que anotó `alloc_large`.
#[cold]
fn free_large_ptr(s: usize, p: usize) {
    if p != span_addr(s) {
        die("free de un puntero que no es el comienzo de un bloque grande", p);
    }
    let n = meta(s).count.load(Relaxed) as usize;
    if cab(s)
        .compare_exchange(header(ST_LARGE, 0, 0), header(ST_FREE, 0, 0), AcqRel, Relaxed)
        .is_err()
    {
        die("free doble (grande)", p);
    }
    give_spans(s, n, PASS.load(Relaxed));
    maybe_maintain();
}

// ── La puerta de C: sólo con el puntero ──

/// Qué hay en `p`: su span, su clase (`None` si es un bloque grande) y sus bytes útiles. Aborta si `p` no es el
/// comienzo de un bloque en uso.
#[inline(always)]
fn block_at(p: usize) -> (usize, Option<usize>, usize) {
    let off = p.wrapping_sub(base());
    if off >= ARENA {
        die("free de un puntero que no es de este allocator", p);
    }
    let s = off >> SPAN_SHIFT;
    let h = cab(s).load(Acquire);
    match h & 0xff {
        ST_SMALL => {
            let c = (h >> 8 & 0xff) as usize;
            let (bo, size) = (off & (SPAN - 1), SIZES[c] as usize);
            if classes::block_index(bo, c) * size != bo {
                die("free de un puntero que no es el comienzo de un bloque", p);
            }
            (s, Some(c), size)
        }
        ST_LARGE => {
            if p != span_addr(s) {
                die("free de un puntero que no es el comienzo de un bloque grande", p);
            }
            (s, None, meta(s).count.load(Relaxed) as usize * SPAN)
        }
        _ => die("free de un bloque que no está en uso (o de un span libre)", p),
    }
}

/// `size` bytes alineados a `align` (potencia de dos), o nulo si no hay lugar.
#[inline(always)]
pub fn malloc(size: usize, align: usize) -> *mut u8 {
    match class_for(size, align) {
        Some(c) => alloc_class(c),
        None => alloc_large(size, align),
    }
}

/// Como [`malloc`], en cero. Un bloque grande de memoria sin usar no se escribe: ya son ceros, y tocarlo haría que
/// el kernel diera todas sus páginas.
pub fn zalloc(size: usize, align: usize) -> *mut u8 {
    let (p, zeroed) = match class_for(size, align) {
        Some(c) => (alloc_class(c), false),
        None => alloc_large_fresh(size, align),
    };
    if !p.is_null() && !zeroed {
        unsafe { core::ptr::write_bytes(p, 0, size) };
    }
    p
}

/// Libera un bloque sabiendo sólo su puntero.
///
/// # Safety
/// `p` lo dio este allocator (a Rust o a C), no se liberó antes y nadie lo usa más.
#[inline(always)]
pub unsafe fn free(p: *mut u8) {
    let p = p as usize;
    match block_at(p) {
        (s, Some(c), _) => free_small(s, c, p),
        (s, None, _) => free_large_ptr(s, p),
    }
}

/// Los bytes que se pueden usar en el bloque `p`: los de su clase, no los que se pidieron.
///
/// # Safety
/// `p` es un bloque en uso de este allocator.
pub unsafe fn usable_size(p: *const u8) -> usize {
    block_at(p as usize).2
}

/// Cambia el tamaño del bloque `p`, moviéndolo si hace falta. Nulo si no hay lugar, y entonces `p` sigue vivo.
///
/// # Safety
/// `p` es un bloque en uso de este allocator; si el resultado no es nulo, `p` ya no se usa.
pub unsafe fn realloc(p: *mut u8, size: usize) -> *mut u8 {
    let (_, c, usable) = block_at(p as usize);
    let same = match (c, class_for(size, 16)) {
        (Some(a), Some(b)) => a == b,
        (None, None) => size.div_ceil(SPAN) == usable / SPAN,
        _ => false,
    };
    if same {
        return p;
    }
    let q = malloc(size, 16);
    if !q.is_null() {
        unsafe {
            core::ptr::copy_nonoverlapping(p, q, usable.min(size));
            free(p);
        }
    }
    q
}

// ── fork ──
//
// El hijo sólo tiene el hilo que llamó a `fork`. Si otro hilo tenía un lock, en el hijo no lo suelta nadie y el
// primer `malloc` que lo pida no vuelve. Por eso quien hace `fork` toma antes todos los locks: así el hijo copia el
// heap quieto. El orden es el de siempre, dueño y después arena; nadie toma los locks de dos dueños.

/// Antes de `fork`: deja el heap quieto. Después va [`fork_parent`] en el padre y [`fork_child`] en el hijo.
pub fn fork_prepare() {
    ready();
    for o in 0..NOWNERS {
        lock(&owner(o).lock);
    }
    lock(&ARENA_LOCK);
}

/// Después de `fork`, en el padre (también si falló).
pub fn fork_parent() {
    unlock(&ARENA_LOCK);
    for o in 0..NOWNERS {
        unlock(&owner(o).lock);
    }
}

/// Después de `fork`, en el hijo.
pub fn fork_child() {
    // Otro hilo podía estar en una pasada de mantenimiento: en el hijo no existe y nadie bajaría la marca.
    MAINTAINING.store(0, Relaxed);
    unlock(&ARENA_LOCK);
    for o in 0..NOWNERS {
        let ow = owner(o);
        ow.queue.reset_after_fork(|p| return_block(o, p));
        unlock(&ow.lock);
    }
}

/// El malloc de Midland como `#[global_allocator]`.
pub struct MidlandAlloc;

unsafe impl GlobalAlloc for MidlandAlloc {
    #[inline(always)]
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        match class_for(l.size(), l.align()) {
            Some(c) => alloc_class(c),
            None => alloc_large(l.size(), l.align()),
        }
    }
    #[inline(always)]
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        dealloc_checked(p as usize, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        // Si el tamaño nuevo cae en la misma clase, el bloque sirve tal cual.
        if let (Some(a), Some(b)) = (class_for(l.size(), l.align()), class_for(n, l.align()))
            && a == b
        {
            return p;
        }
        let nl = unsafe { Layout::from_size_align_unchecked(n, l.align()) };
        let q = unsafe { self.alloc(nl) };
        if !q.is_null() {
            unsafe {
                core::ptr::copy_nonoverlapping(p, q, l.size().min(n));
                self.dealloc(p, l);
            }
        }
        q
    }
}

const _: () = assert!(MAX_SMALL == 4096 && NCLASSES <= 255 && NOWNERS < 0xffff);
