//! RFC 0004 §6: las pruebas del malloc de Midland (el módulo `alloc` de `midlanx-core`) como `#[global_allocator]` de un
//! binario sin libc. Cada garantía con su control: lo que tiene que abortar se corre en un proceso hijo
//! (`clone3` sin `CLONE_VM`) y se mira que muera con SIGABRT; el mismo camino sin el error tiene que salir 0.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::fmt::Write;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering::*};
use midland_uapi::consts::*;
use midland_uapi::disponible::Clone3;
use midland_uapi::raw;
use midland_uapi::types::*;
use midlanx_core::alloc::MidlandAlloc;
use midlanx_core::thread;

#[global_allocator]
static HEAP: MidlandAlloc = MidlandAlloc;

/// # Safety
/// La entrada del proceso: sólo la llama el kernel, con la pila de `execve`.
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _start() -> ! {
    core::arch::naked_asm!("xor ebp, ebp", "mov rdi, rsp", "and rsp, -16", "call {m}", "ud2", m = sym start_rust);
}

extern "C" fn start_rust(sp: *const usize) -> ! {
    // argc en sp[0], argv desde sp[1]: --medir en argv[1].
    unsafe {
        if *sp >= 2 {
            let a = *(sp.add(2)) as *const u8;
            let m = b"--medir\0";
            if (0..m.len()).all(|k| *a.add(k) == m[k]) {
                MEDIR.store(1, Relaxed);
            }
        }
    }
    if let Err(e) = thread::init_main() {
        let _ = writeln!(Out, "FALLA: init_main: {e:?}");
        unsafe { raw::exit_group(1) }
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
macro_rules! say { ($($t:tt)*) => {{ let _ = writeln!(Out, $($t)*); }}; }

#[panic_handler]
fn panic(i: &core::panic::PanicInfo) -> ! {
    let _ = writeln!(Out, "PÁNICO: {i}");
    unsafe { raw::exit_group(101) }
}

static FAILS: AtomicU32 = AtomicU32::new(0);
/// 1 con el argumento --medir.
static MEDIR: AtomicU32 = AtomicU32::new(0);
fn check(ok: bool, what: core::fmt::Arguments) {
    if !ok {
        FAILS.fetch_add(1, Relaxed);
    }
    say!("{}  {what}", if ok { "ok   " } else { "FALLA" });
}

/// Un generador chico y determinista (xorshift), para que las corridas se repitan.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Un bloque con su firma: los primeros y los últimos bytes llevan un patrón que depende del dueño y del
/// número de bloque. Si el allocator entregara el mismo bloque dos veces, la firma se pisaría.
struct Firmado {
    p: *mut u8,
    l: Layout,
    tag: u8,
}
unsafe impl Send for Firmado {}
impl Firmado {
    fn nuevo(size: usize, align: usize, tag: u8) -> Firmado {
        let l = Layout::from_size_align(size, align).unwrap();
        let p = unsafe { HEAP.alloc(l) };
        if p.is_null() {
            say!("FALLA: alloc({size}, {align}) dio NULL");
            unsafe { raw::exit_group(1) }
        }
        if !(p as usize).is_multiple_of(align) {
            say!("FALLA: alloc({size}, {align}) dio {p:p}, sin alinear");
            unsafe { raw::exit_group(1) }
        }
        // La firma: la mitad de adelante (hasta 64 bytes) con `tag` y la de atrás con `tag ^ 0x5a`, sin
        // superponerse (un bloque de 1 byte lleva sólo la de adelante).
        let n = (size / 2).min(64);
        unsafe {
            core::ptr::write_bytes(p, tag, size.min(64).max(n));
            core::ptr::write_bytes(p.add(size - n), tag ^ 0x5a, n);
        }
        Firmado { p, l, tag }
    }
    fn sano(&self) -> bool {
        let size = self.l.size();
        let n = (size / 2).min(64);
        let h = if n == 0 { 1 } else { n };
        unsafe {
            (0..h).all(|k| *self.p.add(k) == self.tag) && (0..n).all(|k| *self.p.add(size - n + k) == self.tag ^ 0x5a)
        }
    }
    fn liberar(self) {
        unsafe { HEAP.dealloc(self.p, self.l) }
    }
}

const TAMANOS: [usize; 14] = [1, 8, 16, 24, 48, 64, 100, 128, 500, 1024, 2000, 4096, 5000, 200_000];

fn un_hilo() {
    say!("== un hilo: todas las clases, grandes y alineados, con firma");
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut vivos: Vec<Firmado> = Vec::new();
    let mut malos = 0;
    for i in 0..300_000u32 {
        if vivos.len() < 4000 && (!rng.next().is_multiple_of(3) || vivos.is_empty()) {
            let size = TAMANOS[(rng.next() % TAMANOS.len() as u64) as usize];
            let align = [8usize, 16, 32, 64, 4096][(rng.next() % 5) as usize].min(if size >= 4096 { 4096 } else { 64 });
            vivos.push(Firmado::nuevo(size, align, (i % 251) as u8));
        } else {
            let k = (rng.next() % vivos.len() as u64) as usize;
            let b = vivos.swap_remove(k);
            if !b.sano() {
                malos += 1;
            }
            b.liberar();
        }
    }
    for b in vivos.drain(..) {
        if !b.sano() {
            malos += 1;
        }
        b.liberar();
    }
    check(
        malos == 0,
        format_args!("300.000 operaciones al azar: ningún bloque pisado ({malos} malos)"),
    );
    let s = midlanx_core::alloc::stats();
    check(
        s.refills > 0 && s.flushes > 0 && s.large > 0,
        format_args!(
            "pasó por los caminos lentos: {} rellenos, {} vaciados, {} grandes, {} spans",
            s.refills, s.flushes, s.large, s.spans
        ),
    );
    check(
        s.fallback == 0,
        format_args!(
            "el hilo principal tiene rseq: 0 operaciones por la ranura de respaldo ({})",
            s.fallback
        ),
    );
}

/// El control de la firma: si el allocator entregara un bloque dos veces, ¿la firma lo ve? Se fuerza con un
/// free doble local (el límite conocido): el mismo bloque sale dos veces, se firman distinto, y el primero
/// tiene que quedar pisado. Si no, "ningún bloque pisado" no probaría nada.
fn control_firma() {
    say!("== control: la firma detecta un bloque entregado dos veces");
    let l = Layout::from_size_align(80, 16).unwrap();
    let p = unsafe { HEAP.alloc(l) };
    unsafe {
        HEAP.dealloc(p, l);
        HEAP.dealloc(p, l); // free doble local: la pila lo guarda dos veces
    }
    let a = Firmado::nuevo(80, 16, 0x11);
    let b = Firmado::nuevo(80, 16, 0x22);
    let mismo = a.p == b.p;
    let pisado = !a.sano();
    check(
        mismo && pisado,
        format_args!(
            "el mismo bloque salió dos veces ({}) y la firma del primero quedó pisada ({})",
            mismo, pisado
        ),
    );
    // No se liberan: devolverlos dos veces sería otro free doble; el proceso sigue con un bloque perdido.
}

fn remotos() {
    say!("== free remotos: un hilo pide, otro libera; el dueño los aplica");
    let antes = midlanx_core::alloc::stats();
    let lote: Vec<Firmado> = (0..20_000).map(|i| Firmado::nuevo(64, 16, (i % 200) as u8)).collect();
    let malos = Arc::new(AtomicUsize::new(0));
    let m2 = malos.clone();
    let h = thread::spawn(move || {
        for b in lote {
            if !b.sano() {
                m2.fetch_add(1, Relaxed);
            }
            b.liberar();
        }
    })
    .unwrap();
    h.join();
    // El dueño drena su cola la próxima vez que pasa por el camino lento.
    let otra: Vec<Firmado> = (0..20_000).map(|i| Firmado::nuevo(64, 16, (i % 200) as u8)).collect();
    let mal2 = otra.iter().filter(|b| !b.sano()).count();
    otra.into_iter().for_each(Firmado::liberar);
    let s = midlanx_core::alloc::stats();
    let (rq, rd, dr) = (
        s.remote_queued - antes.remote_queued,
        s.remote_direct - antes.remote_direct,
        s.drained - antes.drained,
    );
    check(
        malos.load(Relaxed) == 0 && mal2 == 0,
        format_args!("ningún bloque pisado en los dos lados"),
    );
    check(
        rq + rd == 20_000,
        format_args!(
            "los 20.000 free del otro hilo fueron remotos: {rq} por la cola, {rd} directos con el lock del dueño"
        ),
    );
    check(dr > 0, format_args!("el dueño drenó su cola: {dr} aplicados"));
}

fn estres(nhilos: usize) {
    say!("== {nhilos} hilos (más que CPUs: fuerza reinicios de rseq y ranuras compartidas), con frees cruzados");
    const RING: usize = 1024;
    let ring: Arc<Vec<AtomicUsize>> = Arc::new((0..RING).map(|_| AtomicUsize::new(0)).collect());
    let malos = Arc::new(AtomicUsize::new(0));
    let mut hs = Vec::new();
    for t in 0..nhilos {
        let ring = ring.clone();
        let malos = malos.clone();
        hs.push(
            thread::spawn(move || {
                let mut rng = Rng(0x1234_5678 + t as u64 * 7919);
                let mut mios: Vec<Firmado> = Vec::new();
                for i in 0..60_000u32 {
                    let r = rng.next();
                    if r.is_multiple_of(4) && !mios.is_empty() {
                        // Pasarle un bloque a otro hilo por el anillo (y tomar el que haya ahí).
                        let b = mios.swap_remove((r >> 8) as usize % mios.len());
                        let raw_b = Box::into_raw(Box::new(b)) as usize;
                        let viejo = ring[(r >> 20) as usize % RING].swap(raw_b, AcqRel);
                        if viejo != 0 {
                            let b = *unsafe { Box::from_raw(viejo as *mut Firmado) };
                            if !b.sano() {
                                malos.fetch_add(1, Relaxed);
                            }
                            b.liberar();
                        }
                    } else if r.is_multiple_of(3) && !mios.is_empty() {
                        let b = mios.swap_remove((r >> 8) as usize % mios.len());
                        if !b.sano() {
                            malos.fetch_add(1, Relaxed);
                        }
                        b.liberar();
                    } else if mios.len() < 500 {
                        let size = TAMANOS[(r >> 32) as usize % 12];
                        mios.push(Firmado::nuevo(size, 16, (t * 31 + i as usize) as u8));
                    }
                }
                for b in mios {
                    if !b.sano() {
                        malos.fetch_add(1, Relaxed);
                    }
                    b.liberar();
                }
            })
            .unwrap(),
        );
    }
    for h in hs {
        h.join();
    }
    for c in ring.iter() {
        let v = c.swap(0, AcqRel);
        if v != 0 {
            let b = *unsafe { Box::from_raw(v as *mut Firmado) };
            if !b.sano() {
                malos.fetch_add(1, Relaxed);
            }
            b.liberar();
        }
    }
    let s = midlanx_core::alloc::stats();
    check(
        malos.load(Relaxed) == 0,
        format_args!(
            "{nhilos} hilos × 60.000 operaciones: ningún bloque pisado ({} malos); remotos {} por cola y {} directos",
            malos.load(Relaxed),
            s.remote_queued,
            s.remote_direct
        ),
    );
}

/// Corre `f` en un proceso hijo y devuelve el estado de `wait4`.
fn en_hijo(f: fn()) -> i32 {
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
    let Some(clone3) = Clone3::sondear() else {
        say!("FALLA: el kernel no tiene clone3 (o lo tapa un filtro de seccomp)");
        unsafe { raw::exit_group(1) }
    };
    let pid = unsafe { clone3.clone3(&mut ca, core::mem::size_of::<clone_args>() as u64) };
    if pid < 0 {
        say!("FALLA: clone3: {pid}");
        unsafe { raw::exit_group(1) }
    }
    if pid == 0 {
        f();
        unsafe { raw::exit_group(0) }
    }
    let mut st = 0i32;
    unsafe { raw::wait4(pid as i32, &mut st, 0, core::ptr::null_mut()) };
    st
}
fn aborto(st: i32) -> bool {
    st & 0x7f == SIGABRT as i32
}

/// Rss y LazyFree del proceso, en KiB (de /proc/self/smaps_rollup).
fn rss_lazy() -> (u64, u64) {
    let fd = unsafe { raw::openat(AT_FDCWD, c"/proc/self/smaps_rollup".as_ptr().cast(), O_RDONLY as i32, 0) };
    if fd < 0 {
        return (0, 0);
    }
    let mut buf = alloc::vec![0u8; 8192];
    let n = unsafe { raw::read(fd as u32, buf.as_mut_ptr(), buf.len() as u64) };
    unsafe { raw::close(fd as u32) };
    let t = core::str::from_utf8(&buf[..n.max(0) as usize]).unwrap_or("");
    let campo = |k: &str| {
        t.lines()
            .find(|l| l.starts_with(k))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    (campo("Rss:"), campo("LazyFree:"))
}

fn grandes() {
    say!("== bloques grandes de 1 a 80 spans: las listas por largo de la arena");
    let antes = midlanx_core::alloc::stats().bump;
    let mut rng = Rng(0xfeed_beef);
    let mut vivos: Vec<Firmado> = Vec::new();
    let mut malos = 0;
    let mut max_vivo = 0usize;
    for i in 0..30_000u32 {
        if vivos.len() < 40 && rng.next().is_multiple_of(2) {
            let spans = 1 + (rng.next() % 80) as usize;
            vivos.push(Firmado::nuevo(
                spans * 65536 - (rng.next() % 1000) as usize,
                16,
                (i % 250) as u8,
            ));
        } else if !vivos.is_empty() {
            let b = vivos.swap_remove((rng.next() % vivos.len() as u64) as usize);
            if !b.sano() {
                malos += 1;
            }
            b.liberar();
        }
        max_vivo = max_vivo.max(vivos.iter().map(|b| b.l.size().div_ceil(65536)).sum());
    }
    for b in vivos.drain(..) {
        if !b.sano() {
            malos += 1;
        }
        b.liberar();
    }
    let crecio = midlanx_core::alloc::stats().bump - antes;
    check(
        malos == 0,
        format_args!("30.000 operaciones: ningún bloque grande pisado ({malos} malos)"),
    );
    // Las corridas vecinas no se juntan, así que la arena crece más que lo vivo; pero acotado, no sin límite.
    check(
        crecio < max_vivo * 4,
        format_args!(
            "la arena creció {crecio} spans con un máximo de {max_vivo} vivos a la vez (reusa las corridas libres)"
        ),
    );
}

fn devolver() {
    say!("== devolver memoria al kernel (por antigüedad, y trim)");
    let l = Layout::from_size_align(64, 16).unwrap();
    let (r0, _) = rss_lazy();
    let v: Vec<usize> = (0..1_500_000)
        .map(|_| unsafe {
            let p = HEAP.alloc(l);
            core::ptr::write_bytes(p, 7, 64);
            p as usize
        })
        .collect();
    let (r1, _) = rss_lazy();
    for p in v {
        unsafe { HEAP.dealloc(p as *mut u8, l) }
    }
    let (r2, z2) = rss_lazy();
    check(
        r2 - z2 + 20_000 > r1,
        format_args!("recién liberados, la memoria sigue (Rss {r2} KiB, LazyFree {z2}): no se devuelve enseguida"),
    );
    let (sp, cl) = midlanx_core::alloc::trim();
    let (r3, z3) = rss_lazy();
    let usada = r1.saturating_sub(r0);
    let bajo = (r2 - z2).saturating_sub(r3.saturating_sub(z3));
    check(
        sp > 1000 && bajo * 10 >= usada * 9,
        format_args!(
            "trim: {sp} spans a la arena y {cl} limpiados con MADV_FREE; Rss − LazyFree baja {bajo} KiB, de {} a {} (se habían usado {usada})",
            r2 - z2,
            r3 - z3
        ),
    );
    // Por antigüedad, sin trim: lo liberado vuelve solo después de AGE pasadas.
    let v: Vec<usize> = (0..1_500_000)
        .map(|_| unsafe {
            let p = HEAP.alloc(l);
            core::ptr::write_bytes(p, 7, 64);
            p as usize
        })
        .collect();
    for p in v {
        unsafe { HEAP.dealloc(p as *mut u8, l) }
    }
    let (r4, z4) = rss_lazy();
    let t0 = midlanx_core::time::monotonic_ns();
    // Los caminos lentos son los que disparan las pasadas: un poco de trabajo durante 3 s.
    while midlanx_core::time::monotonic_ns() - t0 < 3_000_000_000 {
        let w: Vec<usize> = (0..5000)
            .map(|_| unsafe { HEAP.alloc(Layout::from_size_align(300_000, 16).unwrap()) as usize })
            .take(1)
            .collect();
        for p in w {
            unsafe { HEAP.dealloc(p as *mut u8, Layout::from_size_align(300_000, 16).unwrap()) }
        }
        midlanx_core::time::sleep_ms(5);
    }
    let (r5, z5) = rss_lazy();
    let st = midlanx_core::alloc::stats();
    check(
        r5.saturating_sub(z5) + 20_000 < r4.saturating_sub(z4),
        format_args!(
            "por antigüedad, sin trim, en 3 s: Rss − LazyFree pasa de {} a {} KiB ({} pasadas, {} spans devueltos, {} limpiados)",
            r4 - z4,
            r5 - z5,
            st.passes,
            st.released,
            st.cleaned
        ),
    );
}

fn negativos() {
    say!("== lo que tiene que abortar (en un hijo), cada uno con su control");
    // 1. El Layout del dealloc no es el del bloque.
    let st = en_hijo(|| unsafe {
        let p = HEAP.alloc(Layout::from_size_align(64, 16).unwrap());
        HEAP.dealloc(p, Layout::from_size_align(128, 16).unwrap());
    });
    check(
        aborto(st),
        format_args!("dealloc con otro tamaño: aborta (estado {st:#x})"),
    );
    let st = en_hijo(|| unsafe {
        let p = HEAP.alloc(Layout::from_size_align(64, 16).unwrap());
        HEAP.dealloc(p, Layout::from_size_align(60, 16).unwrap()); // 60 cae en la misma clase que 64
    });
    check(
        st == 0,
        format_args!("control: dealloc con un tamaño de la misma clase pasa (estado {st:#x})"),
    );
    // 2. Un puntero que no es el comienzo de un bloque.
    let st = en_hijo(|| unsafe {
        let p = HEAP.alloc(Layout::from_size_align(64, 16).unwrap());
        HEAP.dealloc(p.add(16), Layout::from_size_align(64, 16).unwrap());
    });
    check(
        aborto(st),
        format_args!("dealloc de la mitad de un bloque: aborta (estado {st:#x})"),
    );
    // 3. Un puntero ajeno (de la pila).
    let st = en_hijo(|| unsafe {
        let mut x = [0u8; 64];
        HEAP.dealloc(x.as_mut_ptr(), Layout::from_size_align(64, 16).unwrap());
    });
    check(
        aborto(st),
        format_args!("dealloc de un puntero que no es de la arena: aborta (estado {st:#x})"),
    );
    // 4. Un free doble remoto: dos hilos liberan el mismo bloque del dueño; el dueño lo detecta al drenar.
    let st = en_hijo(|| unsafe {
        let l = Layout::from_size_align(48, 16).unwrap();
        let p = HEAP.alloc(l) as usize;
        for _ in 0..2 {
            thread::spawn(move || HEAP.dealloc(p as *mut u8, l)).unwrap().join();
        }
        for _ in 0..200 {
            let q = HEAP.alloc(l);
            HEAP.dealloc(q, l);
        }
        let _ = HEAP.alloc(Layout::from_size_align(48, 16).unwrap());
        // Forzar el camino lento del dueño: vaciar la pila y pedir más.
        let mut v = Vec::new();
        for _ in 0..300 {
            v.push(HEAP.alloc(l));
        }
    });
    check(
        aborto(st),
        format_args!("free doble remoto: el dueño lo detecta al drenar y aborta (estado {st:#x})"),
    );
    let st = en_hijo(|| unsafe {
        let l = Layout::from_size_align(48, 16).unwrap();
        let p = HEAP.alloc(l) as usize;
        let q = HEAP.alloc(l) as usize;
        for x in [p, q] {
            thread::spawn(move || HEAP.dealloc(x as *mut u8, l)).unwrap().join();
        }
        let mut v = Vec::new();
        for _ in 0..300 {
            v.push(HEAP.alloc(l));
        }
    });
    check(
        st == 0,
        format_args!("control: dos bloques distintos liberados por otros hilos pasan (estado {st:#x})"),
    );
    // 5. Un free doble local: se detecta tarde, cuando la pila llena vuelve al span.
    let st = en_hijo(|| unsafe {
        let l = Layout::from_size_align(32, 16).unwrap();
        let p = HEAP.alloc(l);
        HEAP.dealloc(p, l);
        HEAP.dealloc(p, l);
        let v: Vec<*mut u8> = (0..400).map(|_| HEAP.alloc(l)).collect();
        for q in v {
            HEAP.dealloc(q, l);
        }
    });
    // El límite de la instancia de Midland (RFC 0004 §6): el free rápido no verifica, así que un free doble
    // local desde `unsafe` puede no detectarse nunca. No se cuenta como falla: se informa lo que pasó.
    say!(
        "LÍMITE free doble local desde unsafe: {} (estado {st:#x}); lo cubre la variante verificada (pendiente)",
        if aborto(st) {
            "esta vez se detectó al vaciar la pila"
        } else {
            "NO se detectó"
        }
    );
    // 6. Grande: free doble y Layout.
    let st = en_hijo(|| unsafe {
        let l = Layout::from_size_align(300_000, 16).unwrap();
        let p = HEAP.alloc(l);
        HEAP.dealloc(p, l);
        HEAP.dealloc(p, l);
    });
    check(
        aborto(st),
        format_args!("free doble de un bloque grande: aborta (estado {st:#x})"),
    );
    let st = en_hijo(|| unsafe {
        let l = Layout::from_size_align(300_000, 16).unwrap();
        let p = HEAP.alloc(l);
        HEAP.dealloc(p, Layout::from_size_align(70_000, 16).unwrap());
    });
    check(
        aborto(st),
        format_args!("grande con otro tamaño en el Layout: aborta (estado {st:#x})"),
    );
}

fn kernel() {
    say!("== lo que dio el kernel al arrancar");
    let g = midlanx_core::alloc::R_GUARD.load(Relaxed) as i64;
    let s = midlanx_core::alloc::R_SEAL.load(Relaxed) as i64;
    let h = midlanx_core::alloc::R_HUGE.load(Relaxed) as i64;
    check(g == 0, format_args!("páginas de guarda (MADV_GUARD_INSTALL): {g}"));
    check(s == 0, format_args!("regiones selladas (mseal): {s}"));
    check(h == 0, format_args!("huge pages en la arena (MADV_HUGEPAGE): {h}"));
    // La guarda de la arena: escribir justo antes de la arena mata al hijo con SIGSEGV.
    let st = en_hijo(|| unsafe {
        let (b, _) = midlanx_core::alloc::arena();
        core::ptr::write_volatile((b - 8) as *mut u64, 1);
    });
    check(
        st & 0x7f == SIGSEGV as i32,
        format_args!("escribir en la guarda de la arena: SIGSEGV (estado {st:#x})"),
    );
}

// ───────────────────────── las medidas (como el doc 31: fijado a un núcleo, el mínimo de 5 vueltas) ─────────────────────────

fn pin(cpu: usize) {
    let mut mask = [0u64; 4];
    mask[cpu / 64] = 1 << (cpu % 64);
    unsafe { raw::sched_setaffinity(0, 32, mask.as_mut_ptr()) };
}
fn ns_par(size: usize, n: u64) -> f64 {
    let l = Layout::from_size_align(size, 16).unwrap();
    let mut best = f64::MAX;
    for _ in 0..5 {
        let t0 = midlanx_core::time::monotonic_ns();
        for _ in 0..n {
            let p = unsafe { HEAP.alloc(l) };
            core::hint::black_box(p);
            unsafe { HEAP.dealloc(p, l) };
        }
        let d = (midlanx_core::time::monotonic_ns() - t0) as f64 / n as f64;
        if d < best {
            best = d;
        }
    }
    best
}
fn ns_tanda(size: usize, vueltas: u64) -> f64 {
    let l = Layout::from_size_align(size, 16).unwrap();
    let mut v: Vec<*mut u8> = Vec::with_capacity(1000);
    let mut best = f64::MAX;
    for _ in 0..5 {
        let t0 = midlanx_core::time::monotonic_ns();
        for _ in 0..vueltas {
            for _ in 0..1000 {
                v.push(unsafe { HEAP.alloc(l) });
            }
            for p in v.drain(..) {
                unsafe { HEAP.dealloc(p, l) };
            }
        }
        let d = (midlanx_core::time::monotonic_ns() - t0) as f64 / (vueltas * 1000) as f64;
        if d < best {
            best = d;
        }
    }
    best
}
fn f2(x: f64) -> alloc::string::String {
    let c = (x * 100.0 + 0.5) as u64;
    alloc::format!("{}.{:02}", c / 100, c % 100)
}
fn medir() {
    say!("== las medidas");
    pin(7);
    for size in [16usize, 64, 256, 1024, 4096] {
        say!(
            "MEDIDA par malloc+free {size} B, un hilo (CPU 7): {} ns",
            f2(ns_par(size, 5_000_000))
        );
    }
    for size in [16usize, 64, 256, 1024, 4096] {
        say!(
            "MEDIDA tanda de 1000 {size} B, un hilo: {} ns por par",
            f2(ns_tanda(size, 2000))
        );
    }
    // 8 hilos, cada uno en un núcleo físico, con sus propios bloques.
    let res: Arc<Vec<AtomicUsize>> = Arc::new((0..8).map(|_| AtomicUsize::new(0)).collect());
    let hs: Vec<_> = (0..8)
        .map(|c| {
            let res = res.clone();
            thread::spawn(move || {
                pin(c);
                res[c].store((ns_par(64, 3_000_000) * 1000.0) as usize, Relaxed);
            })
            .unwrap()
        })
        .collect();
    for h in hs {
        h.join();
    }
    let mut v: Vec<usize> = res.iter().map(|x| x.load(Relaxed)).collect();
    v.sort();
    say!(
        "MEDIDA 8 hilos locales, 64 B: {} ns por par (mediana; mín {} máx {})",
        f2(v[4] as f64 / 1000.0),
        f2(v[0] as f64 / 1000.0),
        f2(v[7] as f64 / 1000.0)
    );
    // Free remoto: el dueño (CPU 2) pide 1000, otro hilo (CPU 4) los libera; el dueño vuelve a pedir (drena).
    let l = Layout::from_size_align(64, 16).unwrap();
    let canal: Arc<Vec<AtomicUsize>> = Arc::new((0..1000).map(|_| AtomicUsize::new(0)).collect());
    let turno = Arc::new(AtomicUsize::new(0));
    let (c2, t2) = (canal.clone(), turno.clone());
    let rondas = 2000usize;
    let consumidor = thread::spawn(move || {
        pin(4);
        let mut ns = 0u64;
        for r in 0..rondas {
            while t2.load(Acquire) != 2 * r + 1 {
                core::hint::spin_loop();
            }
            let t0 = midlanx_core::time::monotonic_ns();
            for c in c2.iter() {
                unsafe { HEAP.dealloc(c.load(Relaxed) as *mut u8, l) };
            }
            ns += midlanx_core::time::monotonic_ns() - t0;
            t2.store(2 * r + 2, Release);
        }
        ns
    })
    .unwrap();
    pin(2);
    let mut ns_dueno = 0u64;
    for r in 0..rondas {
        while turno.load(Acquire) != 2 * r {
            core::hint::spin_loop();
        }
        let t0 = midlanx_core::time::monotonic_ns();
        for c in canal.iter() {
            c.store(unsafe { HEAP.alloc(l) } as usize, Relaxed);
        }
        ns_dueno += midlanx_core::time::monotonic_ns() - t0;
        turno.store(2 * r + 1, Release);
    }
    let ns_rem = consumidor.join();
    let n = (rondas * 1000) as f64;
    say!(
        "MEDIDA free remoto 64 B: {} ns por free del otro hilo; {} ns por malloc del dueño (incluye drenar la cola)",
        f2(ns_rem as f64 / n),
        f2(ns_dueno as f64 / n)
    );
}

/// Las curvas (paso 5): el costo por par en función de los bloques vivos, de los hilos y de la proporción de
/// free remotos. Lo O(1) tiene que quedar plano al crecer N; lo que suba es caché o memoria, y se dice.
fn curvas() {
    say!("== las curvas");
    pin(7);
    let l = Layout::from_size_align(64, 16).unwrap();
    // 1. Bloques vivos: N vivos; cada operación libera uno al azar y pide otro (el caso "tabla fría").
    for n in [1_000usize, 10_000, 100_000, 1_000_000, 10_000_000] {
        let mut v: Vec<usize> = (0..n).map(|_| unsafe { HEAP.alloc(l) as usize }).collect();
        let mut rng = Rng(0x5eed ^ n as u64);
        let ops = 2_000_000u64;
        let mut best = f64::MAX;
        for _ in 0..3 {
            let t0 = midlanx_core::time::monotonic_ns();
            for _ in 0..ops {
                let k = (rng.next() % n as u64) as usize;
                unsafe { HEAP.dealloc(v[k] as *mut u8, l) };
                v[k] = unsafe { HEAP.alloc(l) as usize };
            }
            let d = (midlanx_core::time::monotonic_ns() - t0) as f64 / ops as f64;
            if d < best {
                best = d;
            }
        }
        // El control: el mismo recorrido al azar por `v`, sin el allocator. Lo que queda es lo del allocator.
        let mut rng = Rng(0x5eed ^ n as u64);
        let mut base = f64::MAX;
        for _ in 0..3 {
            let t0 = midlanx_core::time::monotonic_ns();
            for _ in 0..ops {
                let k = (rng.next() % n as u64) as usize;
                v[k] = core::hint::black_box(v[k]);
            }
            let d = (midlanx_core::time::monotonic_ns() - t0) as f64 / ops as f64;
            if d < base {
                base = d;
            }
        }
        say!(
            "CURVA vivos {n:>9}: {} ns por par (free al azar + malloc); control sin allocator {} ns; el allocator, {} ns",
            f2(best),
            f2(base),
            f2((best - base).max(0.0))
        );
        for p in v {
            unsafe { HEAP.dealloc(p as *mut u8, l) }
        }
        midlanx_core::alloc::trim();
    }
    // 2. Hilos: 1, 2, 4, 8 en núcleos físicos distintos; 16 con las hermanas SMT (CPU i e i+8).
    for nh in [1usize, 2, 4, 8, 16] {
        let res: Arc<Vec<AtomicUsize>> = Arc::new((0..nh).map(|_| AtomicUsize::new(0)).collect());
        let hs: Vec<_> = (0..nh)
            .map(|i| {
                let res = res.clone();
                thread::spawn(move || {
                    pin(i);
                    res[i].store((ns_par(64, 2_000_000) * 1000.0) as usize, Relaxed);
                })
                .unwrap()
            })
            .collect();
        for h in hs {
            h.join();
        }
        let mut v: Vec<usize> = res.iter().map(|x| x.load(Relaxed)).collect();
        v.sort();
        say!(
            "CURVA hilos {nh:>2}: {} ns por par (mediana; máx {})",
            f2(v[nh / 2] as f64 / 1000.0),
            f2(v[nh - 1] as f64 / 1000.0)
        );
    }
    // 3. Free remotos: 8 hilos en parejas; cada uno libera una fracción de sus bloques en los de su pareja.
    for pct in [0u64, 25, 50, 100] {
        const N: usize = 8;
        let buzones: Arc<Vec<AtomicUsize>> = Arc::new((0..N * 4096).map(|_| AtomicUsize::new(0)).collect());
        let res: Arc<Vec<AtomicUsize>> = Arc::new((0..N).map(|_| AtomicUsize::new(0)).collect());
        let hs: Vec<_> = (0..N)
            .map(|i| {
                let (b, res) = (buzones.clone(), res.clone());
                thread::spawn(move || {
                    pin(i);
                    let mut rng = Rng(0xabc + i as u64);
                    let ops = 1_000_000u64;
                    let mio = i * 4096;
                    let suyo = (i ^ 1) * 4096;
                    let t0 = midlanx_core::time::monotonic_ns();
                    for k in 0..ops {
                        let p = unsafe { HEAP.alloc(l) } as usize;
                        if rng.next() % 100 < pct {
                            // A la pareja: lo libera ella (free remoto para mí, para ella también).
                            let viejo = b[suyo + (k as usize & 4095)].swap(p, AcqRel);
                            if viejo != 0 {
                                unsafe { HEAP.dealloc(viejo as *mut u8, l) }
                            }
                        } else {
                            unsafe { HEAP.dealloc(p as *mut u8, l) }
                        }
                        let _ = mio;
                    }
                    res[i].store(
                        ((midlanx_core::time::monotonic_ns() - t0) * 1000 / ops) as usize,
                        Relaxed,
                    );
                })
                .unwrap()
            })
            .collect();
        for h in hs {
            h.join();
        }
        for c in buzones.iter() {
            let v = c.swap(0, AcqRel);
            if v != 0 {
                unsafe { HEAP.dealloc(v as *mut u8, l) }
            }
        }
        let mut v: Vec<usize> = res.iter().map(|x| x.load(Relaxed)).collect();
        v.sort();
        say!(
            "CURVA remotos {pct:>3} %: {} ns por operación (mediana de 8 hilos; máx {})",
            f2(v[4] as f64 / 1000.0),
            f2(v[7] as f64 / 1000.0)
        );
    }
}

fn main() -> i32 {
    say!("malloc_midland: el malloc de Midland como #[global_allocator], sin libc");
    un_hilo();
    control_firma();
    remotos();
    estres(8);
    estres(40);
    grandes();
    devolver();
    negativos();
    kernel();
    if MEDIR.load(Relaxed) != 0 {
        medir();
        curvas();
    }
    let f = FAILS.load(Relaxed);
    if f == 0 {
        say!("malloc_midland: OK");
        0
    } else {
        say!("malloc_midland: {f} fallas");
        1
    }
}
