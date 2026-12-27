//! RFC 0004, PoC: el allocator con dueño (wandres-mid, 2026-11-18).
//!
//! La pregunta: ¿se puede detectar el `free` doble y el `free` inválido sin atomics sobre el estado de
//! los bloques, repartiendo la verificación entre el compilador, el kernel y el allocator? El diseño que
//! se mide:
//!
//! - **Un dueño por grupo de bloques.** Sólo el hilo dueño cambia el bit "en uso" de sus bloques y su
//!   lista de libres: escrituras comunes, sin `lock`, en líneas de caché que sólo él toca.
//! - **El `free` desde otro hilo es un mensaje al dueño** (una cola MPSC acotada). El dueño los aplica
//!   en orden: si dos hilos liberan el mismo bloque a la vez, el segundo mensaje encuentra "en uso = 0"
//!   y se detecta. Siempre, no "casi siempre".
//! - **Una política por zona:** la zona de Rust no verifica "en uso" (el compilador ya probó que cada
//!   bloque se libera una vez); las zonas de C sí. El cruce entre zonas se verifica siempre.
//! - **El estado del allocator vive fuera de los bloques**, y se puede poner bajo una protection key
//!   (`pkey_alloc`/`pkey_mprotect`, la CPU tiene `pku` y `ospke`): un bug de C que escriba ahí recibe
//!   SIGSEGV del hardware.
//!
//! Como referencia se mide también el diseño anterior: un bitmap "en uso" compartido entre hilos con
//! RMW atómicas (`lock`), con y sin líneas de caché compartidas entre núcleos.
//!
//! Es un PoC de una sola clase de tamaño (64 B), no un allocator: mide el costo de cada política y
//! prueba sus garantías con controles.

#![no_std]
#![no_main]

extern crate alloc as alloc_crate;

mod alloc;

use alloc_crate::boxed::Box;
use alloc_crate::sync::Arc;
use alloc_crate::vec;
use alloc_crate::vec::Vec;
use core::cell::UnsafeCell;
use core::fmt::Write;
use core::hint::spin_loop;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use midland_uapi::consts::*;
use midland_uapi::disponible::{Clone3, PkeyAlloc, PkeyMprotect};
use midland_uapi::raw;
use midland_uapi::types::*;
use midlanx_core::thread;
use midlanx_core::time::{monotonic_ns, sleep_ms};

#[global_allocator]
static HEAP: alloc::MidlandAlloc = alloc::MidlandAlloc::new();

// ───────────────────────── arranque, salida y pánico, sin libc (como r1_hilos) ─────────────────────────

#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _start() -> ! {
    core::arch::naked_asm!("xor ebp, ebp", "mov rdi, rsp", "and rsp, -16", "call {m}", "ud2", m = sym start_rust);
}

extern "C" fn start_rust(_sp: *const usize) -> ! {
    if let Err(e) = thread::init_main() {
        die(format_args!("init_main: {e:?}"));
    }
    let code = main();
    unsafe { raw::exit_group(code) }
}

struct Out;
impl Write for Out {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let mut b = s.as_bytes();
        while !b.is_empty() {
            let r = unsafe { raw::write(1, b.as_ptr(), b.len() as u64) };
            if r <= 0 {
                return Err(core::fmt::Error);
            }
            b = &b[r as usize..];
        }
        Ok(())
    }
}

macro_rules! say {
    ($($t:tt)*) => {{ let _ = writeln!(Out, $($t)*); }};
}

fn die(a: core::fmt::Arguments) -> ! {
    let _ = writeln!(Out, "FALLA: {a}");
    unsafe { raw::exit_group(1) }
}

#[panic_handler]
fn panic(i: &core::panic::PanicInfo) -> ! {
    let _ = writeln!(Out, "PÁNICO: {i}");
    unsafe { raw::exit_group(101) }
}

static FAILS: AtomicU32 = AtomicU32::new(0);

fn check(ok: bool, what: core::fmt::Arguments) {
    if !ok {
        FAILS.fetch_add(1, Relaxed);
    }
    say!("{}  {what}", if ok { "ok   " } else { "FALLA" });
}

// ───────────────────────── reloj y núcleos ─────────────────────────

#[inline(always)]
fn rdtsc() -> u64 {
    unsafe { core::arch::x86_64::_rdtsc() }
}

static TSC_PER_NS_MILLI: AtomicU64 = AtomicU64::new(1000);

fn calibrate() {
    let (n0, t0) = (monotonic_ns(), rdtsc());
    sleep_ms(200);
    let (n1, t1) = (monotonic_ns(), rdtsc());
    TSC_PER_NS_MILLI.store((t1 - t0) * 1000 / (n1 - n0), Relaxed);
}

/// Ticks del TSC a ns (en milésimos de ns, para no usar flotantes en la salida).
fn tsc_to_ns_milli(t: u64) -> u64 {
    t * 1_000_000 / TSC_PER_NS_MILLI.load(Relaxed)
}

fn milli(v: u64) -> alloc_crate::string::String {
    alloc_crate::format!("{}.{:03}", v / 1000, v % 1000)
}

fn pin(cpu: usize) {
    let mut mask = [0u64; 4];
    mask[cpu / 64] = 1 << (cpu % 64);
    let r = unsafe { raw::sched_setaffinity(0, 32, mask.as_mut_ptr()) };
    if r != 0 {
        die(format_args!("sched_setaffinity(cpu {cpu}): {r}"));
    }
}

// ───────────────────────── protection keys ─────────────────────────

#[inline(always)]
fn rdpkru() -> u32 {
    let eax: u32;
    unsafe { core::arch::asm!("rdpkru", out("eax") eax, in("ecx") 0u32, out("edx") _, options(nomem, nostack)) };
    eax
}

#[inline(always)]
fn wrpkru(v: u32) {
    unsafe { core::arch::asm!("wrpkru", in("eax") v, in("ecx") 0u32, in("edx") 0u32, options(nostack)) };
}

/// Los dos valores de PKRU de un hilo para la llave `k`: abierta (lectura y escritura) y cerrada (sin
/// acceso). Se calculan una vez por hilo a partir de lo que el hilo tiene.
#[derive(Clone, Copy)]
struct Llave {
    abierta: u32,
    cerrada: u32,
}

impl Llave {
    fn de(k: i32) -> Llave {
        let base = rdpkru();
        let bits = 3u32 << (2 * k as u32);
        Llave {
            abierta: base & !bits,
            cerrada: (base & !bits) | (PKEY_DISABLE_ACCESS << (2 * k as u32)),
        }
    }
}

/// Pone `[p, p + len)` bajo la llave `k`, legible y escribible.
fn poner_llave(p: *mut u8, len: usize, k: i32) {
    let Some(m) = PkeyMprotect::sondear() else {
        die(format_args!("el kernel no tiene pkey_mprotect"));
    };
    let r = unsafe { m.pkey_mprotect(p as u64, len as u64, (PROT_READ | PROT_WRITE) as u64, k) };
    if r != 0 {
        die(format_args!("pkey_mprotect: {r}"));
    }
}

// ───────────────────────── memoria cruda ─────────────────────────

fn mapear(len: usize) -> *mut u8 {
    let r = unsafe {
        raw::mmap(
            0,
            len as u64,
            (PROT_READ | PROT_WRITE) as u64,
            (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
            u64::MAX,
            0,
        )
    };
    if r < 0 {
        die(format_args!("mmap({len}): {r}"));
    }
    r as *mut u8
}

// ───────────────────────── la cola MPSC acotada (los free remotos) ─────────────────────────

/// Cola de muchos productores y un consumidor, acotada (la de Vyukov): cada casilla tiene su número de
/// secuencia. Los productores reservan con un `fetch_add` sobre la cola; el dueño consume sin atomics
/// de escritura compartida salvo devolver la casilla.
struct Cola {
    mask: usize,
    _p0: [u64; 8],
    tail: AtomicUsize,
    _p1: [u64; 8],
    head: UnsafeCell<usize>,
    seq: Box<[AtomicUsize]>,
    val: Box<[AtomicU32]>,
}

unsafe impl Sync for Cola {}
unsafe impl Send for Cola {}

impl Cola {
    fn new(cap: usize) -> Cola {
        assert!(cap.is_power_of_two());
        let seq: Vec<AtomicUsize> = (0..cap).map(AtomicUsize::new).collect();
        let val: Vec<AtomicU32> = (0..cap).map(|_| AtomicU32::new(0)).collect();
        Cola {
            mask: cap - 1,
            _p0: [0; 8],
            tail: AtomicUsize::new(0),
            _p1: [0; 8],
            head: UnsafeCell::new(0),
            seq: seq.into_boxed_slice(),
            val: val.into_boxed_slice(),
        }
    }

    /// Cualquier hilo.
    #[inline]
    fn push(&self, v: u32) {
        let pos = self.tail.fetch_add(1, Relaxed);
        let i = pos & self.mask;
        while self.seq[i].load(Acquire) != pos {
            spin_loop(); // la cola está llena: espera a que el dueño consuma
        }
        self.val[i].store(v, Relaxed);
        self.seq[i].store(pos + 1, Release);
    }

    /// Sólo el dueño.
    #[inline]
    fn pop(&self) -> Option<u32> {
        let h = unsafe { &mut *self.head.get() };
        let i = *h & self.mask;
        if self.seq[i].load(Acquire) != *h + 1 {
            return None;
        }
        let v = self.val[i].load(Relaxed);
        self.seq[i].store(*h + self.mask + 1, Release);
        *h += 1;
        Some(v)
    }

    /// Sólo el dueño: ¿hay algo? Una carga.
    #[inline]
    fn vacia(&self) -> bool {
        let h = unsafe { *self.head.get() };
        self.seq[h & self.mask].load(Acquire) != h + 1
    }
}

// ───────────────────────── el diseño con dueño ─────────────────────────

const ZONA_RUST: u8 = 1;
const ZONA_C: u8 = 2;

/// Lo compartido: los bloques, la zona de cada dueño y las colas. Sólo lectura salvo las colas.
struct Compartido {
    nb: usize, // bloques por dueño
    bloques: *mut u8,
    zona: Vec<u8>,
    colas: Vec<Cola>,
}
unsafe impl Sync for Compartido {}
unsafe impl Send for Compartido {}

/// El estado de un dueño: sólo lo toca su hilo. Vive en su propio mapeo (páginas que no comparte con
/// nadie), opcionalmente bajo una protection key.
struct Dueno {
    id: usize,
    en_uso: *mut u64, // nb / 64 palabras
    libres: *mut u32, // pila de índices locales
    top: usize,
    detectados: u64,
    zona: u8,
}
unsafe impl Send for Dueno {}

/// Lo que detecta el allocator. En un allocator de verdad, cada uno es un abort.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Error {
    FreeDoble,
    ZonaCruzada,
    FueraDeRango,
}

impl Dueno {
    fn new(id: usize, nb: usize, zona: u8, llave: Option<i32>) -> Dueno {
        let bytes_en_uso = nb / 8;
        let bytes_libres = nb * 4;
        let len = (bytes_en_uso + bytes_libres + 4095) & !4095;
        let m = mapear(len);
        if let Some(k) = llave {
            poner_llave(m, len, k);
        }
        let mut d = Dueno {
            id,
            en_uso: m as *mut u64,
            libres: unsafe { m.add(bytes_en_uso) } as *mut u32,
            top: 0,
            detectados: 0,
            zona,
        };
        // Todos libres. (Con llave, el que llama ya la abrió.)
        for i in 0..nb {
            unsafe { *d.libres.add(i) = (nb - 1 - i) as u32 };
        }
        d.top = nb;
        d
    }

    #[inline(always)]
    fn global(&self, nb: usize, local: u32) -> u32 {
        (self.id * nb) as u32 + local
    }

    /// `malloc` del dueño. `verificar`: la política de la zona (C sí, Rust no).
    #[inline(always)]
    fn alloc(&mut self, c: &Compartido, verificar: bool) -> Option<u32> {
        if !c.colas[self.id].vacia() {
            self.drenar(c, verificar);
        }
        if self.top == 0 {
            return None;
        }
        self.top -= 1;
        let l = unsafe { *self.libres.add(self.top) };
        if verificar {
            let w = unsafe { &mut *self.en_uso.add(l as usize / 64) };
            let b = 1u64 << (l % 64);
            if *w & b != 0 {
                die(format_args!(
                    "el estado del allocator está corrupto: el bloque {l} libre figura en uso"
                ));
            }
            *w |= b;
        }
        Some(self.global(c.nb, l))
    }

    /// `free` del dueño, de un bloque suyo. Escrituras comunes: nadie más toca este estado.
    #[inline(always)]
    fn free_local(&mut self, c: &Compartido, g: u32, verificar: bool) -> Result<(), Error> {
        let l = g as usize - self.id * c.nb;
        if l >= c.nb {
            return Err(Error::FueraDeRango);
        }
        if verificar {
            let w = unsafe { &mut *self.en_uso.add(l / 64) };
            let b = 1u64 << (l % 64);
            if *w & b == 0 {
                self.detectados += 1;
                return Err(Error::FreeDoble);
            }
            *w &= !b;
        }
        unsafe { *self.libres.add(self.top) = l as u32 };
        self.top += 1;
        Ok(())
    }

    /// Aplica los free que mandaron otros hilos, en orden.
    fn drenar(&mut self, c: &Compartido, verificar: bool) -> usize {
        let mut n = 0;
        while let Some(g) = c.colas[self.id].pop() {
            let _ = self.free_local(c, g, verificar);
            n += 1;
        }
        n
    }
}

impl Compartido {
    fn new(duenos: usize, nb: usize, zonas: &[u8]) -> Compartido {
        Compartido {
            nb,
            bloques: mapear(duenos * nb * 64),
            zona: zonas.to_vec(),
            colas: (0..duenos).map(|_| Cola::new(1 << 16)).collect(),
        }
    }

    /// El `free` que entra por el ABI de C, desde cualquier hilo. `yo`: el dueño del hilo que llama.
    /// Verifica la zona (barato, siempre) y despacha: local si es suyo, mensaje si es de otro.
    #[inline(always)]
    fn free_c(&self, yo: &mut Dueno, g: u32) -> Result<(), Error> {
        let d = g as usize / self.nb;
        if d >= self.zona.len() {
            return Err(Error::FueraDeRango);
        }
        if self.zona[d] != ZONA_C {
            return Err(Error::ZonaCruzada);
        }
        if d == yo.id {
            yo.free_local(self, g, true)
        } else {
            self.colas[d].push(g);
            Ok(())
        }
    }

    fn ptr(&self, g: u32) -> *mut u8 {
        unsafe { self.bloques.add(g as usize * 64) }
    }
}

// ───────────────────────── la referencia: el bitmap "en uso" compartido, con lock ─────────────────────────

/// El diseño anterior (doc 30/31): un bitmap compartido entre hilos, cambiado con RMW atómicas.
/// `entrelazado`: los bloques de los dueños se intercalan (el bloque k del dueño t es k·T + t), así que
/// los bits de dueños distintos caen en la misma palabra y en la misma línea de caché.
struct Compartido1 {
    bits: Box<[AtomicU64]>,
    duenos: usize,
    nb: usize,
    entrelazado: bool,
}

struct DuenoAtom {
    id: usize,
    libres: Vec<u32>,
    detectados: u64,
}

impl Compartido1 {
    #[inline(always)]
    fn global(&self, d: usize, l: u32) -> usize {
        if self.entrelazado {
            l as usize * self.duenos + d
        } else {
            d * self.nb + l as usize
        }
    }
    #[inline(always)]
    fn alloc(&self, yo: &mut DuenoAtom) -> Option<u32> {
        let l = yo.libres.pop()?;
        let g = self.global(yo.id, l);
        let old = self.bits[g / 64].fetch_or(1 << (g % 64), AcqRel);
        if old & (1 << (g % 64)) != 0 {
            die(format_args!("referencia: el bloque libre {g} figura en uso"));
        }
        Some(l)
    }
    #[inline(always)]
    fn free(&self, yo: &mut DuenoAtom, l: u32) {
        let g = self.global(yo.id, l);
        let old = self.bits[g / 64].fetch_and(!(1 << (g % 64)), AcqRel);
        if old & (1 << (g % 64)) == 0 {
            yo.detectados += 1;
            return;
        }
        yo.libres.push(l);
    }
}

// ───────────────────────── mediciones ─────────────────────────

const PARES: u64 = 20_000_000;

/// Ticks por par malloc+free, el mínimo de 5 vueltas (fijado a un núcleo).
fn medir_un_hilo(nombre: &str, mut f: impl FnMut(u64)) -> u64 {
    let mut mejor = u64::MAX;
    for _ in 0..5 {
        let t0 = rdtsc();
        f(PARES);
        let t = rdtsc() - t0;
        mejor = mejor.min(t);
    }
    let ns_par = tsc_to_ns_milli(mejor) / PARES;
    say!(
        "MEDIDA un-hilo {nombre}: {} ns por par malloc+free (mínimo de 5 vueltas de {PARES})",
        milli(ns_par)
    );
    ns_par
}

fn un_hilo(llave: Option<i32>) {
    say!("== un hilo, fijado a la CPU 2 (núcleo físico 2, hermana SMT 10)");
    pin(2);
    let nb = 4096;

    // La zona de Rust: sin verificación de "en uso".
    let c = Compartido::new(1, nb, &[ZONA_RUST]);
    let mut d = Dueno::new(0, nb, ZONA_RUST, None);
    let rust = medir_un_hilo("zona Rust (sin verificar)", |n| {
        for _ in 0..n {
            let g = d.alloc(&c, false).unwrap();
            unsafe { core::ptr::write_volatile(c.ptr(g), 1) };
            d.free_local(&c, core::hint::black_box(g), false).unwrap();
        }
    });

    // La zona de C con dueño único: verificación con escrituras comunes.
    let c = Compartido::new(1, nb, &[ZONA_C]);
    let mut d = Dueno::new(0, nb, ZONA_C, None);
    let cdueno = medir_un_hilo("zona C, dueño único (verifica, sin atomics)", |n| {
        for _ in 0..n {
            let g = d.alloc(&c, true).unwrap();
            unsafe { core::ptr::write_volatile(c.ptr(g), 1) };
            c.free_c(&mut d, core::hint::black_box(g)).unwrap();
        }
    });

    // La referencia: bitmap con lock (sin compartir líneas: un solo hilo).
    let r = Compartido1 {
        bits: (0..nb / 64).map(|_| AtomicU64::new(0)).collect(),
        duenos: 1,
        nb,
        entrelazado: false,
    };
    let mut da = DuenoAtom {
        id: 0,
        libres: (0..nb as u32).rev().collect(),
        detectados: 0,
    };
    let atom = medir_un_hilo("referencia: bitmap compartido con lock", |n| {
        for _ in 0..n {
            let l = r.alloc(&mut da).unwrap();
            r.free(&mut da, core::hint::black_box(l));
        }
    });

    // Con la llave: el estado bajo una protection key, abierta y cerrada en cada operación, y en lote.
    if let Some(k) = llave {
        let ll = Llave::de(k);
        wrpkru(ll.abierta);
        let c = Compartido::new(1, nb, &[ZONA_C]);
        let mut d = Dueno::new(0, nb, ZONA_C, Some(k));
        wrpkru(ll.cerrada);
        let por_op = medir_un_hilo("zona C, dueño único, con la llave por operación", |n| {
            for _ in 0..n {
                wrpkru(ll.abierta);
                let g = d.alloc(&c, true).unwrap();
                wrpkru(ll.cerrada);
                unsafe { core::ptr::write_volatile(c.ptr(g), 1) };
                wrpkru(ll.abierta);
                c.free_c(&mut d, core::hint::black_box(g)).unwrap();
                wrpkru(ll.cerrada);
            }
        });
        let por_lote = medir_un_hilo("zona C, dueño único, con la llave por lote de 64", |n| {
            let mut i = 0;
            while i < n {
                wrpkru(ll.abierta);
                for _ in 0..64 {
                    let g = d.alloc(&c, true).unwrap();
                    unsafe { core::ptr::write_volatile(c.ptr(g), 1) };
                    c.free_c(&mut d, core::hint::black_box(g)).unwrap();
                }
                wrpkru(ll.cerrada);
                i += 64;
            }
        });
        say!(
            "RESUMEN un-hilo (ns por par): Rust {} · C dueño {} · C dueño+llave/op {} · C dueño+llave/lote {} · lock {}",
            milli(rust),
            milli(cdueno),
            milli(por_op),
            milli(por_lote),
            milli(atom)
        );
    } else {
        say!(
            "RESUMEN un-hilo (ns por par): Rust {} · C dueño {} · lock {}",
            milli(rust),
            milli(cdueno),
            milli(atom)
        );
    }
}

/// 8 hilos, cada uno con sus bloques, fijados a los 8 núcleos físicos (CPU 0..7; las hermanas SMT son
/// 8..15). Devuelve los ns por operación (un malloc o un free) de cada hilo.
fn ocho_hilos() {
    say!("== 8 hilos, cada uno con sus bloques, fijados a las CPU 0..7 (un hilo por núcleo físico)");
    const T: usize = 8;
    const N: u64 = 10_000_000;
    let nb = 4096;

    let correr = |nombre: &str, modo: u32| {
        let listo = Arc::new(AtomicUsize::new(0));
        let c = Arc::new(Compartido::new(T, nb, &[if modo == 0 { ZONA_RUST } else { ZONA_C }; T]));
        let r = Arc::new(Compartido1 {
            bits: (0..T * nb / 64).map(|_| AtomicU64::new(0)).collect(),
            duenos: T,
            nb,
            entrelazado: modo == 3,
        });
        let mut hs = Vec::new();
        for t in 0..T {
            let (listo, c, r) = (listo.clone(), c.clone(), r.clone());
            hs.push(
                thread::spawn(move || {
                    pin(t);
                    let mut d = Dueno::new(t, nb, if modo == 0 { ZONA_RUST } else { ZONA_C }, None);
                    let mut da = DuenoAtom {
                        id: t,
                        libres: (0..nb as u32).rev().collect(),
                        detectados: 0,
                    };
                    listo.fetch_add(1, AcqRel);
                    while listo.load(Acquire) < T {
                        spin_loop();
                    }
                    let t0 = rdtsc();
                    for _ in 0..N {
                        match modo {
                            0 => {
                                let g = d.alloc(&c, false).unwrap();
                                d.free_local(&c, core::hint::black_box(g), false).unwrap();
                            }
                            1 => {
                                let g = d.alloc(&c, true).unwrap();
                                c.free_c(&mut d, core::hint::black_box(g)).unwrap();
                            }
                            _ => {
                                let l = r.alloc(&mut da).unwrap();
                                r.free(&mut da, core::hint::black_box(l));
                            }
                        }
                    }
                    tsc_to_ns_milli(rdtsc() - t0) / (2 * N)
                })
                .unwrap_or_else(|e| die(format_args!("spawn: {e:?}"))),
            );
        }
        let mut v: Vec<u64> = hs.into_iter().map(|h| h.join()).collect();
        v.sort_unstable();
        say!(
            "MEDIDA 8-hilos {nombre}: {} ns por operación (mediana de 8 hilos; mín {} máx {})",
            milli(v[3]),
            milli(v[0]),
            milli(v[7])
        );
        v[3]
    };
    let a = correr("zona Rust (sin verificar)", 0);
    let b = correr("zona C, dueño único", 1);
    let cc = correr("referencia: lock, cada dueño en sus líneas", 2);
    let dd = correr("referencia: lock, líneas compartidas entre dueños", 3);
    say!(
        "RESUMEN 8-hilos (ns por op): Rust {} · C dueño {} · lock propio {} · lock compartido {}",
        milli(a),
        milli(b),
        milli(cc),
        milli(dd)
    );
}

/// Los free desde otro hilo: un productor (CPU 4) libera bloques del dueño (CPU 2) por la cola.
fn remotos() {
    say!("== free remotos: el productor en la CPU 4 libera bloques del dueño en la CPU 2, por la cola");
    let nb = 1 << 20;
    let c = Arc::new(Compartido::new(2, nb, &[ZONA_C, ZONA_C]));
    pin(2);
    let mut d = Dueno::new(0, nb, ZONA_C, None);
    let tanda = 60_000usize; // menos que la capacidad de la cola: el productor nunca espera
    let mut ns_prod = Vec::new();
    let mut ns_dren = Vec::new();
    for _ in 0..20 {
        let ids: Vec<u32> = (0..tanda).map(|_| d.alloc(&c, true).unwrap()).collect();
        let c2 = c.clone();
        let h = thread::spawn(move || {
            pin(4);
            let mut yo = Dueno::new(1, 64, ZONA_C, None); // el dueño del productor (no se usa: todo es remoto)
            let t0 = rdtsc();
            for &g in &ids {
                c2.free_c(&mut yo, g).unwrap();
            }
            tsc_to_ns_milli(rdtsc() - t0) / tanda as u64
        })
        .unwrap_or_else(|e| die(format_args!("spawn: {e:?}")));
        ns_prod.push(h.join());
        let t0 = rdtsc();
        let n = d.drenar(&c, true);
        ns_dren.push(tsc_to_ns_milli(rdtsc() - t0) / tanda as u64);
        if n != tanda {
            die(format_args!("drenó {n} de {tanda}"));
        }
    }
    check(
        d.top == nb && d.detectados == 0,
        format_args!("después de 20 tandas, el dueño recuperó todos sus bloques y ningún falso free doble"),
    );
    ns_prod.sort_unstable();
    ns_dren.sort_unstable();
    say!(
        "MEDIDA remotos: el productor paga {} ns por free remoto; el dueño, {} ns por free aplicado (medianas de 20 tandas de {tanda})",
        milli(ns_prod[10]),
        milli(ns_dren[10])
    );
}

// ───────────────────────── controles ─────────────────────────

fn controles_secuenciales() {
    say!("== controles secuenciales");
    let nb = 4096;
    let c = Compartido::new(3, nb, &[ZONA_C, ZONA_C, ZONA_RUST]);
    let mut d0 = Dueno::new(0, nb, ZONA_C, None);
    let mut d1 = Dueno::new(1, nb, ZONA_C, None);

    let g = d0.alloc(&c, true).unwrap();
    check(c.free_c(&mut d0, g).is_ok(), format_args!("el free correcto pasa"));
    check(
        c.free_c(&mut d0, g) == Err(Error::FreeDoble),
        format_args!("el free doble local se detecta"),
    );

    let g = d0.alloc(&c, true).unwrap();
    c.free_c(&mut d1, g).unwrap();
    c.free_c(&mut d1, g).unwrap(); // dos mensajes del mismo bloque
    let antes = d0.detectados;
    d0.drenar(&c, true);
    check(
        d0.detectados == antes + 1,
        format_args!(
            "el free doble remoto (dos mensajes) se detecta al drenar: {} detección",
            d0.detectados - antes
        ),
    );

    let g_rust = (2 * nb) as u32; // un bloque de la zona de Rust
    check(
        c.free_c(&mut d0, g_rust) == Err(Error::ZonaCruzada),
        format_args!("liberar desde C un bloque de la zona de Rust se detecta (zona cruzada)"),
    );
    check(
        c.free_c(&mut d0, u32::MAX) == Err(Error::FueraDeRango),
        format_args!("un puntero que no es del allocator se detecta (fuera de rango)"),
    );

    // El control de la política de Rust: la zona de Rust no verifica, a propósito (el compilador ya lo
    // probó). Un free doble ahí no se detecta: el control dice que la política es la que se pidió.
    let cr = Compartido::new(1, nb, &[ZONA_RUST]);
    let mut dr = Dueno::new(0, nb, ZONA_RUST, None);
    let g = dr.alloc(&cr, false).unwrap();
    dr.free_local(&cr, g, false).unwrap();
    check(
        dr.free_local(&cr, g, false).is_ok(),
        format_args!(
            "control de la política: la zona de Rust no verifica (el free doble pasa; ahí no puede ocurrir en código seguro)"
        ),
    );
}

/// El free doble simultáneo: dos hilos liberan el mismo bloque al mismo tiempo, `ensayos` veces.
/// Con el dueño único se tiene que detectar exactamente una vez por ensayo, y la lista de libres no
/// puede tener duplicados. El control negativo hace lo que proponía el "byte sin lock": los dos hilos
/// leen y escriben el estado ajeno sin atomics.
fn doble_simultaneo() {
    say!("== el free doble simultáneo: dos hilos (CPU 4 y 6) liberan el mismo bloque del dueño (CPU 2)");
    const ENSAYOS: u32 = 200_000;
    let nb = 1 << 18;
    let c = Arc::new(Compartido::new(3, nb, &[ZONA_C, ZONA_C, ZONA_C]));
    pin(2);
    let mut d = Dueno::new(0, nb, ZONA_C, None);

    // Para cada ensayo, el dueño publica el bloque y la generación; los dos hilos lo liberan a la vez.
    let bloque = Arc::new(AtomicU32::new(0));
    let turno = Arc::new(AtomicU32::new(0));
    let hechos = Arc::new(AtomicU32::new(0));
    let mut hs = Vec::new();
    for (k, cpu) in [(1usize, 4usize), (2, 6)] {
        let (c, bloque, turno, hechos) = (c.clone(), bloque.clone(), turno.clone(), hechos.clone());
        hs.push(
            thread::spawn(move || {
                pin(cpu);
                let mut yo = Dueno::new(k, 64, ZONA_C, None);
                let mut visto = 0;
                for _ in 0..ENSAYOS {
                    while turno.load(Acquire) == visto {
                        spin_loop();
                    }
                    visto = turno.load(Acquire);
                    let g = bloque.load(Acquire);
                    c.free_c(&mut yo, g).unwrap();
                    hechos.fetch_add(1, AcqRel);
                }
            })
            .unwrap_or_else(|e| die(format_args!("spawn: {e:?}"))),
        );
    }
    let mut detect_antes = d.detectados;
    let mut malos = 0u32;
    for e in 0..ENSAYOS {
        let g = d.alloc(&c, true).unwrap();
        hechos.store(0, Release);
        bloque.store(g, Release);
        turno.store(e + 1, Release);
        while hechos.load(Acquire) < 2 {
            spin_loop();
        }
        d.drenar(&c, true);
        if d.detectados != detect_antes + 1 {
            malos += 1;
        }
        detect_antes = d.detectados;
    }
    for h in hs {
        h.join();
    }
    // La lista de libres no puede tener duplicados ni faltantes.
    let mut visto = vec![false; nb];
    let mut dup = 0;
    for i in 0..d.top {
        let l = unsafe { *d.libres.add(i) } as usize;
        if visto[l] {
            dup += 1;
        }
        visto[l] = true;
    }
    check(
        malos == 0,
        format_args!(
            "dueño único: en {ENSAYOS} ensayos, cada free doble simultáneo se detectó exactamente una vez ({malos} ensayos mal)"
        ),
    );
    check(
        dup == 0 && d.top == nb,
        format_args!(
            "dueño único: la lista de libres quedó sin duplicados ({dup}) y completa ({} de {nb})",
            d.top
        ),
    );

    // El control negativo: el estado compartido sin atomics (el "byte sin lock"). Los dos hilos leen el
    // byte "en uso" del bloque y, si dice 1, escriben 0 y lo devuelven a una lista compartida.
    let en_uso = Arc::new(AtomicU32::new(0)); // un solo bloque; Relaxed = carga y escritura comunes
    let pasaron = Arc::new(AtomicU32::new(0));
    let turno2 = Arc::new(AtomicU32::new(0));
    let hechos2 = Arc::new(AtomicU32::new(0));
    let mut hs = Vec::new();
    for cpu in [4usize, 6] {
        let (en_uso, pasaron, turno2, hechos2) = (en_uso.clone(), pasaron.clone(), turno2.clone(), hechos2.clone());
        hs.push(
            thread::spawn(move || {
                pin(cpu);
                let mut visto = 0;
                for _ in 0..ENSAYOS {
                    while turno2.load(Acquire) == visto {
                        spin_loop();
                    }
                    visto = turno2.load(Acquire);
                    if en_uso.load(Relaxed) == 1 {
                        en_uso.store(0, Relaxed);
                        pasaron.fetch_add(1, AcqRel); // "lo devolví a la lista de libres"
                    }
                    hechos2.fetch_add(1, AcqRel);
                }
            })
            .unwrap_or_else(|e| die(format_args!("spawn: {e:?}"))),
        );
    }
    let mut ambos = 0u32;
    for e in 0..ENSAYOS {
        en_uso.store(1, Release);
        pasaron.store(0, Release);
        hechos2.store(0, Release);
        turno2.store(e + 1, Release);
        while hechos2.load(Acquire) < 2 {
            spin_loop();
        }
        if pasaron.load(Acquire) == 2 {
            ambos += 1;
        }
    }
    for h in hs {
        h.join();
    }
    check(
        ambos > 0,
        format_args!(
            "control negativo (estado compartido sin atomics): en {ambos} de {ENSAYOS} ensayos los dos free pasaron y el bloque quedó dos veces en la lista"
        ),
    );
}

/// La protection key: un proceso hijo escribe en el estado del allocator sin abrir la llave y tiene que
/// morir con SIGSEGV; con la llave abierta, y en una página sin llave, la misma escritura pasa.
fn llave_controles(k: i32) {
    say!("== la protection key {k} sobre el estado del allocator");
    let ll = Llave::de(k);
    let p = mapear(4096);
    poner_llave(p, 4096, k);
    let libre = mapear(4096);

    // modo 0: escribe sin abrir; 1: abre y escribe; 2: escribe en la página sin llave.
    let clone3 = Clone3::sondear().unwrap_or_else(|| die(format_args!("el kernel no tiene clone3")));
    let hijo = |modo: u32| -> i32 {
        let mut ca = clone_args {
            flags: 0,
            pidfd: 0,
            child_tid: 0,
            parent_tid: 0,
            exit_signal: SIGCHLD as u64,
            stack: 0,
            stack_size: 0,
            tls: 0,
            set_tid: 0,
            set_tid_size: 0,
            cgroup: 0,
        };
        let pid = unsafe { clone3.clone3(&mut ca, core::mem::size_of::<clone_args>() as u64) };
        if pid < 0 {
            die(format_args!("clone3: {pid}"));
        }
        if pid == 0 {
            wrpkru(ll.cerrada);
            match modo {
                0 => unsafe { core::ptr::write_volatile(p, 7) },
                1 => {
                    wrpkru(ll.abierta);
                    unsafe { core::ptr::write_volatile(p, 7) }
                }
                _ => unsafe { core::ptr::write_volatile(libre, 7) },
            }
            unsafe { raw::exit_group(0) }
        }
        let mut st = 0i32;
        let r = unsafe { raw::wait4(pid as i32, &mut st, 0, core::ptr::null_mut()) };
        if r < 0 {
            die(format_args!("wait4: {r}"));
        }
        st
    };
    let s0 = hijo(0);
    check(
        s0 & 0x7f == 11,
        format_args!("escribir en el estado con la llave cerrada: el hijo muere con SIGSEGV (estado {s0:#x})"),
    );
    let s1 = hijo(1);
    check(
        s1 == 0,
        format_args!("con la llave abierta, la misma escritura pasa (estado {s1:#x})"),
    );
    let s2 = hijo(2);
    check(
        s2 == 0,
        format_args!("en una página sin llave, la escritura pasa (estado {s2:#x})"),
    );

    // El costo de abrir y cerrar.
    let t0 = rdtsc();
    for _ in 0..PARES {
        wrpkru(core::hint::black_box(ll.abierta));
        wrpkru(core::hint::black_box(ll.cerrada));
    }
    say!(
        "MEDIDA llave: abrir y cerrar (dos WRPKRU) cuesta {} ns",
        milli(tsc_to_ns_milli(rdtsc() - t0) / PARES)
    );
}

fn main() -> i32 {
    calibrate();
    say!(
        "alloc_dueno: el TSC da {} ticks por ns",
        milli(TSC_PER_NS_MILLI.load(Relaxed))
    );
    let k = PkeyAlloc::sondear().map_or(-(ENOSYS as isize), |p| unsafe { p.pkey_alloc(0, 0) });
    let llave = if k > 0 {
        Some(k as i32)
    } else {
        say!("SKIP parcial: pkey_alloc dio {k}; sin protection keys no se miden las variantes con llave");
        None
    };
    if let Some(k) = llave {
        llave_controles(k); // antes de crear hilos: los hijos son forks de un proceso de un hilo
    }
    controles_secuenciales();
    un_hilo(llave);
    remotos();
    doble_simultaneo();
    ocho_hilos();
    let f = FAILS.load(Relaxed);
    say!("alloc_dueno: {}", if f == 0 { "OK" } else { "FALLA" });
    if f == 0 { 0 } else { 1 }
}
