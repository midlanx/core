//! Las funciones `midlanx_*` (feature `c-abi`), llamadas por su nombre como las llama la libc de Midland, en un binario
//! sin libc. Cada garantía con su control: lo que tiene que abortar, colgarse o perder memoria se hace a propósito y se
//! mira que pase; si no pasara, la prueba de al lado no probaría nada.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::ffi::c_void;
use core::fmt::Write;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering::*};
use midland_uapi::arch;
use midland_uapi::consts::*;
use midland_uapi::disponible::Clone3;
use midland_uapi::raw;
use midland_uapi::types::*;
use midlanx_core::alloc::MidlandAlloc;
use midlanx_core::thread::{self, RawAttr, RawInfo, RawThread};

unsafe extern "C" {
    fn midlanx_malloc(size: usize, align: usize) -> *mut c_void;
    fn midlanx_zalloc(size: usize, align: usize) -> *mut c_void;
    fn midlanx_realloc(p: *mut c_void, size: usize) -> *mut c_void;
    fn midlanx_free(p: *mut c_void);
    fn midlanx_usable_size(p: *const c_void) -> usize;
    fn midlanx_fork_prepare();
    fn midlanx_fork_parent();
    fn midlanx_fork_child();
    fn midlanx_thread_create(
        out: *mut *mut RawThread,
        attr: *const RawAttr,
        f: extern "C" fn(*mut c_void) -> *mut c_void,
        arg: *mut c_void,
    ) -> i32;
    fn midlanx_thread_join(t: *mut RawThread, ret: *mut *mut c_void) -> i32;
    fn midlanx_thread_detach(t: *mut RawThread) -> i32;
    fn midlanx_thread_exit(ret: *mut c_void) -> !;
    fn midlanx_thread_self() -> *mut RawThread;
    fn midlanx_thread_info(t: *const RawThread, out: *mut RawInfo);
}

#[global_allocator]
static HEAP: MidlandAlloc = MidlandAlloc;

/// # Safety
/// La entrada del proceso: sólo la llama el kernel, con la pila de `execve`.
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _start() -> ! {
    core::arch::naked_asm!("xor ebp, ebp", "mov rdi, rsp", "and rsp, -16", "call {m}", "ud2", m = sym start_rust);
}

extern "C" fn start_rust(_: *const usize) -> ! {
    // In a child, since what it checks for is a crash.
    let without_threads = before_init();
    if let Err(e) = thread::init_main() {
        let _ = writeln!(Out, "FALLA: init_main: {e:?}");
        unsafe { raw::exit_group(1) }
    }
    check(
        without_threads == 0,
        format_args!("before init_main: no current thread, and fork works (status {without_threads:#x})"),
    );
    let code = main();
    unsafe { raw::exit_group(code) }
}

/// The functions that can be called without `init_main`. Gives the status of `wait4`.
fn before_init() -> i32 {
    en_hijo(5000, true, || {
        let t = unsafe { midlanx_thread_self() };
        unsafe { raw::exit_group(!t.is_null() as i32) }
    })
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
fn check(ok: bool, what: core::fmt::Arguments) {
    if !ok {
        FAILS.fetch_add(1, Relaxed);
    }
    say!("{}  {what}", if ok { "ok   " } else { "FALLA" });
}

fn layout(size: usize, align: usize) -> Layout {
    Layout::from_size_align(size, align).unwrap()
}
unsafe fn fill(p: *mut c_void, n: usize, v: u8) {
    unsafe { core::ptr::write_bytes(p as *mut u8, v, n) }
}
unsafe fn all(p: *const c_void, n: usize, v: u8) -> bool {
    unsafe { core::slice::from_raw_parts(p as *const u8, n) }
        .iter()
        .all(|&b| b == v)
}

// ── Procesos hijos, con límite de tiempo: un hijo trabado en un lock es justo lo que hay que ver ──

const COLGADO: i32 = -1;

fn dormir_ms(ms: i64) {
    let ts = __kernel_timespec {
        tv_sec: 0,
        tv_nsec: ms * 1_000_000,
    };
    let w = 0u32;
    // Nadie despierta este futex: es la espera con tiempo que trae el crate.
    unsafe {
        raw::futex(
            &raw const w as *mut u32,
            (FUTEX_WAIT | FUTEX_PRIVATE_FLAG) as i32,
            0,
            &raw const ts as *const _,
            null_mut(),
            0,
        )
    };
}

/// Un `fork` y `f` en el hijo. Devuelve el estado de `wait4`, o `COLGADO` si no terminó en `ms` (y lo mata).
fn en_hijo(ms: i64, seguro: bool, f: impl Fn()) -> i32 {
    let mut ca: clone_args = unsafe { core::mem::zeroed() };
    ca.exit_signal = SIGCHLD as u64;
    let clone3 = Clone3::sondear().expect("el kernel no tiene clone3");
    if seguro {
        unsafe { midlanx_fork_prepare() };
    }
    let pid = unsafe { clone3.clone3(&mut ca, core::mem::size_of::<clone_args>() as u64) };
    if pid == 0 {
        if seguro {
            unsafe { midlanx_fork_child() };
        } else {
            // El control es sólo del heap: el tid del hijo se corrige igual.
            thread::fork_child();
        }
        f();
        unsafe { raw::exit_group(0) }
    }
    if seguro {
        unsafe { midlanx_fork_parent() };
    }
    assert!(pid > 0, "fork: {pid}");
    let mut st = 0i32;
    for _ in 0..ms {
        if unsafe { raw::wait4(pid as i32, &mut st, WNOHANG as i32, null_mut()) } == pid {
            return st;
        }
        dormir_ms(1);
    }
    unsafe {
        raw::kill(pid as i32, SIGKILL as i32);
        raw::wait4(pid as i32, &mut st, 0, null_mut());
    }
    COLGADO
}
fn murio_con(st: i32, sig: u32) -> bool {
    st != COLGADO && st & 0x7f == sig as i32
}

/// Las páginas mapeadas y las residentes del proceso (/proc/self/statm).
fn statm() -> (usize, usize) {
    let mut b = [0u8; 128];
    let n = unsafe {
        let fd = raw::openat(AT_FDCWD, c"/proc/self/statm".as_ptr() as *const _, O_RDONLY as i32, 0);
        assert!(fd >= 0, "statm: {fd}");
        let n = raw::read(fd as u32, b.as_mut_ptr(), b.len() as u64);
        raw::close(fd as u32);
        n as usize
    };
    let mut it = core::str::from_utf8(&b[..n])
        .unwrap()
        .split(' ')
        .map(|x| x.trim().parse::<usize>().unwrap_or(0));
    (it.next().unwrap(), it.next().unwrap())
}

// ── Memoria ──

fn memoria() {
    say!("== memoria: liberar sólo con el puntero, un solo heap para Rust y C");
    let tam: Vec<usize> = (0..=4200)
        .chain([5000, 65535, 65536, 65537, 200_000, 3 << 20])
        .collect();
    let (mut malos, mut n) = (0, 0);
    for &size in &tam {
        for align in [16usize, 64, 4096] {
            unsafe {
                // C pide y C libera; C pide y Rust libera; Rust pide y C libera.
                let a = midlanx_malloc(size, align);
                let b = midlanx_malloc(size, align);
                let c = HEAP.alloc(layout(size.max(1), align)) as *mut c_void;
                for (p, v) in [(a, 1u8), (b, 2), (c, 3)] {
                    let u = midlanx_usable_size(p);
                    if p.is_null() || !(p as usize).is_multiple_of(align) || u < size {
                        malos += 1;
                    }
                    fill(p, u, v); // los bytes útiles se pueden usar enteros
                }
                if !(all(a, size, 1) && all(b, size, 2) && all(c, size, 3)) {
                    malos += 1;
                }
                midlanx_free(a);
                HEAP.dealloc(b as *mut u8, layout(size.max(1), align));
                midlanx_free(c);
                n += 3;
            }
        }
    }
    check(
        malos == 0,
        format_args!(
            "{n} bloques de 0 a 3 MiB, de C a Rust y al revés: alineados, enteros y sin pisarse ({malos} malos)"
        ),
    );

    // Alineaciones mayores que un span: lo que sobra a los costados vuelve a la arena.
    let antes = midlanx_core::alloc::stats().bump;
    let mut malos = 0;
    for _ in 0..200 {
        for align in [128usize << 10, 1 << 20, 4 << 20] {
            unsafe {
                let p = midlanx_malloc(100_000, align);
                if p.is_null() || !(p as usize).is_multiple_of(align) || midlanx_usable_size(p) != 131_072 {
                    malos += 1;
                }
                fill(p, 100_000, 7);
                midlanx_free(p);
            }
        }
    }
    let crecio = midlanx_core::alloc::stats().bump - antes;
    check(
        malos == 0 && crecio <= 300,
        format_args!("alineados a 128 KiB, 1 y 4 MiB, 600 veces: la arena creció {crecio} spans ({malos} malos)"),
    );

    // zalloc sobre memoria usada.
    let mut sucios = 0;
    for size in [1usize, 40, 1000, 4096, 70_000, 1 << 20] {
        for _ in 0..200 {
            unsafe {
                let p = midlanx_malloc(size, 16);
                fill(p, size, 0xa5);
                midlanx_free(p);
                let q = midlanx_zalloc(size, 16);
                if !all(q, size, 0) {
                    sucios += 1;
                }
                fill(q, size, 0xa5);
                midlanx_free(q);
            }
        }
    }
    check(
        sucios == 0,
        format_args!("zalloc de bloques reusados: siempre en cero ({sucios} sucios)"),
    );
    unsafe {
        let p = midlanx_malloc(1 << 20, 16);
        check(
            !all(p, 1 << 20, 0),
            format_args!("control: malloc de un bloque reusado trae lo que había"),
        );
        midlanx_free(p);
        let r0 = statm().1;
        let p = midlanx_zalloc(1 << 30, 16);
        let r1 = statm().1;
        check(
            !p.is_null() && r1 - r0 < 1024,
            format_args!(
                "zalloc de 1 GiB sin usar no toca sus páginas ({} KiB residentes de más)",
                (r1 - r0) * 4
            ),
        );
        midlanx_free(p);
    }

    // realloc.
    let mut malos = 0;
    unsafe {
        let mut p = midlanx_malloc(1, 16);
        fill(p, 1, 0x3c);
        let mut n = 1usize;
        for m in [10usize, 16, 17, 100, 5000, 70_000, 65_537, 500_000, 90_000, 4096, 33, 1] {
            p = midlanx_realloc(p, m);
            if p.is_null() || !all(p, n.min(m), 0x3c) || midlanx_usable_size(p) < m {
                malos += 1;
            }
            fill(p, m, 0x3c);
            n = m;
        }
        let q = midlanx_realloc(p, usize::MAX);
        check(
            malos == 0 && q.is_null() && all(p, 1, 0x3c),
            format_args!("realloc conserva el contenido; uno imposible da nulo y deja el bloque vivo ({malos} malos)"),
        );
        midlanx_free(p);
        check(
            midlanx_malloc(usize::MAX, 16).is_null() && midlanx_malloc(1 << 50, 1 << 20).is_null(),
            format_args!("pedir más que la arena da nulo"),
        );
    }

    say!("== lo que tiene que abortar (en un hijo), con su control");
    let st = en_hijo(5000, true, || unsafe { midlanx_free(midlanx_malloc(64, 16)) });
    check(st == 0, format_args!("control: un free bueno pasa (estado {st:#x})"));
    let casos: [(&str, fn()); 5] = [
        ("free de la mitad de un bloque chico", || unsafe {
            midlanx_free(midlanx_malloc(64, 16).byte_add(16))
        }),
        ("free de la mitad de un bloque grande", || unsafe {
            midlanx_free(midlanx_malloc(300_000, 16).byte_add(65_536))
        }),
        ("free doble de un bloque grande", || unsafe {
            let p = midlanx_malloc(300_000, 16);
            midlanx_free(p);
            midlanx_free(p);
        }),
        ("free de un puntero de la pila", || unsafe {
            let mut x = [0u8; 64];
            midlanx_free(x.as_mut_ptr() as *mut c_void);
        }),
        ("realloc de un puntero ajeno", || unsafe {
            midlanx_realloc(0x1000 as *mut c_void, 10);
        }),
    ];
    for (que, f) in casos {
        let st = en_hijo(5000, true, f);
        check(murio_con(st, SIGABRT), format_args!("{que}: aborta (estado {st:#x})"));
    }
}

// ── Threads ──

const PILA: usize = 64 << 10;
const NORMAL: RawAttr = RawAttr {
    stack: null_mut(),
    stack_size: PILA,
    guard_size: 4096,
    detached: 0,
};
const SOLTADO: RawAttr = RawAttr { detached: 1, ..NORMAL };

fn crear(attr: &RawAttr, f: extern "C" fn(*mut c_void) -> *mut c_void, arg: usize) -> *mut RawThread {
    let mut t = null_mut();
    let r = unsafe { midlanx_thread_create(&mut t, attr, f, arg as *mut c_void) };
    assert!(r == 0 && !t.is_null(), "midlanx_thread_create: {r}");
    t
}
fn join(t: *mut RawThread) -> usize {
    let mut r = null_mut();
    let e = unsafe { midlanx_thread_join(t, &mut r) };
    assert!(e == 0, "midlanx_thread_join: {e}");
    r as usize
}
fn esperar(c: &AtomicUsize, n: usize) -> bool {
    for _ in 0..20_000 {
        if c.load(Acquire) == n {
            return true;
        }
        dormir_ms(1);
    }
    false
}

/// How many pages more than `base` are mapped, once it is less than `max` or after 20 s: a detached thread unmaps its
/// region after saying that it finished.
fn paginas_de_mas(base: usize, max: usize) -> usize {
    for _ in 0..20_000 {
        let n = statm().0.saturating_sub(base);
        if n < max {
            return n;
        }
        dormir_ms(1);
    }
    statm().0.saturating_sub(base)
}

static HECHOS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn doble(a: *mut c_void) -> *mut c_void {
    (a as usize * 2) as *mut c_void
}
/// Pide y libera (así registra su área de rseq) y cuenta que pasó.
extern "C" fn trabaja(a: *mut c_void) -> *mut c_void {
    let mut v = [null_mut(); 32];
    for (i, p) in v.iter_mut().enumerate() {
        unsafe {
            *p = midlanx_malloc(16 + i * 40, 16);
            fill(*p, 16, i as u8);
        }
    }
    for (i, p) in v.iter().enumerate() {
        assert!(unsafe { all(*p, 16, i as u8) }, "un bloque pisado");
        unsafe { midlanx_free(*p) };
    }
    HECHOS.fetch_add(1, Release);
    a
}
extern "C" fn sale_de_adentro(a: *mut c_void) -> *mut c_void {
    #[inline(never)]
    fn baja(n: usize, a: *mut c_void) -> usize {
        if n == 0 {
            unsafe { midlanx_thread_exit(a) }
        }
        core::hint::black_box(baja(n - 1, a)) + 1
    }
    baja(20, a) as *mut c_void
}
extern "C" fn desborda(_: *mut c_void) -> *mut c_void {
    #[inline(never)]
    fn baja(n: usize) -> usize {
        let x = core::hint::black_box([n; 64]);
        if n == 0 { 0 } else { baja(n - 1) + x[0] }
    }
    baja(1 << 20) as *mut c_void
}

extern "C" fn espera_su_turno(turno: *mut c_void) -> *mut c_void {
    while unsafe { &*(turno as *const AtomicUsize) }.load(Acquire) == 0 {
        core::hint::spin_loop();
    }
    null_mut()
}

/// Suelta un thread y ocupa el lugar de su Tcb apenas él lo desmapea, antes de que haga su `exit`. Devuelve si el
/// kernel escribió ahí: el 0 del tid de un thread que ya no tiene nada en esa dirección.
fn ocupar_el_lugar() -> bool {
    let turno = AtomicUsize::new(0);
    let t = crear(&SOLTADO, espera_su_turno, &raw const turno as usize);
    // La página del RawThread y la de antes: ahí está el Tcb.
    let (de, n) = ((t as usize & !4095) - 4096, 8192usize);
    let mut i: RawInfo = unsafe { core::mem::zeroed() };
    unsafe { midlanx_thread_info(t, &mut i) };
    turno.store(1, Release);
    unsafe {
        loop {
            let flags = (MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE | MAP_POPULATE) as u64;
            let p = raw::mmap(de as u64, n as u64, (PROT_READ | PROT_WRITE) as u64, flags, u64::MAX, 0);
            if p == de as isize {
                break;
            }
            assert!(p == -(EEXIST as isize), "mmap: {p}");
        }
        let q = de as *mut c_void;
        fill(q, n, 0xff);
        // Hasta que el kernel no tenga más el tid: tgkill (234) con la señal 0 sólo pregunta si existe.
        while arch::syscall3(234, raw::getpid() as usize, i.tid as usize, 0) == 0 {
            raw::sched_yield();
        }
        let pisada = !all(q, n, 0xff);
        raw::munmap(de as u64, n as u64);
        pisada
    }
}

fn threads() {
    say!("== threads: join, exit, atributos");
    let v: Vec<_> = (0..200).map(|i| (i, crear(&NORMAL, doble, i))).collect();
    let bien = v.into_iter().all(|(i, t)| join(t) == i * 2);
    check(bien, format_args!("200 threads a la vez: cada join devuelve lo suyo"));
    check(
        join(crear(&NORMAL, sale_de_adentro, 77)) == 77,
        format_args!("exit desde 20 llamadas adentro: join recibe el valor"),
    );

    extern "C" fn mira(_: *mut c_void) -> *mut c_void {
        let yo = unsafe { midlanx_thread_self() };
        let mut i: RawInfo = unsafe { core::mem::zeroed() };
        unsafe { midlanx_thread_info(yo, &mut i) };
        let x = 0u8;
        let (sp, lo) = (&raw const x as usize, i.attr.stack as usize);
        let bien = i.tid == unsafe { raw::gettid() } as u32
            && (lo..lo + i.attr.stack_size).contains(&sp)
            && i.attr.guard_size == 4096
            && unsafe { midlanx_thread_join(yo, null_mut()) } == EDEADLK as i32;
        bien as usize as *mut c_void
    }
    check(
        join(crear(&NORMAL, mira, 0)) == 1,
        format_args!("self, tid, límites de la pila, y join de sí mismo da EDEADLK"),
    );
    check(
        unsafe { midlanx_thread_self() }.is_null(),
        format_args!("el principal no es de midlanx_thread_create: self es nulo"),
    );

    // Pila de quien llama, desalineada a propósito.
    extern "C" fn en_mi_pila(a: *mut c_void) -> *mut c_void {
        let x = 0u8;
        let _ = trabaja(a);
        core::hint::black_box(&raw const x) as usize as *mut c_void
    }
    let mut pila: Vec<u8> = alloc::vec![0x5a; PILA + 8];
    let (lo, n) = (unsafe { pila.as_mut_ptr().add(3) }, PILA);
    let attr = RawAttr {
        stack: lo as *mut c_void,
        stack_size: n,
        ..NORMAL
    };
    let dentro = (0..100).all(|_| (lo as usize..lo as usize + n).contains(&join(crear(&attr, en_mi_pila, 0))));
    let bordes = pila[..3].iter().chain(&pila[3 + n..]).all(|&b| b == 0x5a);
    check(
        dentro && bordes,
        format_args!("100 threads sobre una pila dada: corren adentro y no pisan los bordes"),
    );

    let mut t = null_mut();
    let malo = RawAttr {
        stack_size: 0,
        ..NORMAL
    };
    let r = unsafe { midlanx_thread_create(&mut t, &malo, doble, null_mut()) };
    check(r == EINVAL as i32, format_args!("sin tamaño de pila: EINVAL ({r})"));
    let enorme = RawAttr {
        stack_size: 1 << 47,
        ..NORMAL
    };
    let r = unsafe { midlanx_thread_create(&mut t, &enorme, doble, null_mut()) };
    check(r == ENOMEM as i32, format_args!("una pila que no entra: ENOMEM ({r})"));

    let st = en_hijo(5000, true, || {
        join(crear(&NORMAL, desborda, 0));
    });
    check(
        murio_con(st, SIGSEGV),
        format_args!("desbordar la pila pega en la guarda: SIGSEGV (estado {st:#x})"),
    );

    say!("== threads soltados: cada uno libera su región");
    let base = statm().0;
    HECHOS.store(0, Relaxed);
    const N: usize = 40_000;
    for i in 0..N {
        crear(&SOLTADO, trabaja, i);
        // Que no se acumulen de más: a lo sumo 64 vivos.
        while i + 1 - HECHOS.load(Acquire) > 64 {
            unsafe { raw::sched_yield() };
        }
    }
    let todos = esperar(&HECHOS, N);
    let crecio = paginas_de_mas(base, 64);
    check(
        todos && crecio < 64,
        format_args!("{N} threads que nacen soltados, con malloc adentro: {crecio} páginas mapeadas de más"),
    );
    // detach desde afuera, con el thread terminando a la vez: los dos caminos de la carrera.
    HECHOS.store(0, Relaxed);
    let mut malos = 0;
    for i in 0..N {
        let t = crear(&NORMAL, trabaja, i);
        for _ in 0..(i % 64) * 20 {
            core::hint::spin_loop();
        }
        if unsafe { midlanx_thread_detach(t) } != 0 {
            malos += 1;
        }
    }
    let todos = esperar(&HECHOS, N);
    let crecio = paginas_de_mas(base, 64);
    check(
        todos && malos == 0 && crecio < 64,
        format_args!("{N} detach en carrera con el fin del thread: {crecio} páginas de más, {malos} errores"),
    );
    // El control de la medida: threads que nadie espera ni suelta. Sus regiones tienen que verse.
    let v: Vec<_> = (0..100).map(|i| crear(&NORMAL, doble, i)).collect();
    dormir_ms(50);
    let sin = statm().0.saturating_sub(base);
    check(
        sin >= 100 * (PILA / 4096),
        format_args!("control: 100 threads sin join ni detach dejan {sin} páginas"),
    );
    for t in v {
        join(t);
    }

    // El lugar de un thread soltado lo puede tomar enseguida otro `mmap`: el kernel ya no puede escribir ahí.
    const VECES: usize = 20_000;
    let pisadas = (0..VECES).filter(|_| ocupar_el_lugar()).count();
    check(
        pisadas == 0,
        format_args!(
            "{VECES} veces otro mapa ocupa el lugar de un thread soltado: {pisadas} escrituras del kernel ahí"
        ),
    );

    static PUERTA: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn espera_puerta(_: *mut c_void) -> *mut c_void {
        while PUERTA.load(Acquire) == 0 {
            unsafe { raw::sched_yield() };
        }
        null_mut()
    }
    let t = crear(&SOLTADO, espera_puerta, 0);
    let (j, d) = unsafe { (midlanx_thread_join(t, null_mut()), midlanx_thread_detach(t)) };
    PUERTA.store(1, Release);
    check(
        j == EINVAL as i32 && d == EINVAL as i32,
        format_args!("join y detach de uno ya soltado: EINVAL ({j}, {d})"),
    );
}

// ── fork ──

static PARAR: AtomicU32 = AtomicU32::new(0);

/// Pide y libera sin parar, chicos y grandes, y manda bloques a otros threads (las colas).
extern "C" fn martilla(a: *mut c_void) -> *mut c_void {
    static BUZON: [AtomicUsize; 64] = [const { AtomicUsize::new(0) }; 64];
    let mut x = a as usize as u64 * 0x9e37_79b9 + 1;
    while PARAR.load(Relaxed) == 0 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let size = if x.is_multiple_of(4) {
            70_000
        } else {
            (x >> 8) as usize % 4096
        };
        let p = unsafe { midlanx_malloc(size, 16) };
        let q = BUZON[(x >> 32) as usize % 64].swap(p as usize, AcqRel);
        if q != 0 {
            unsafe { midlanx_free(q as *mut c_void) };
        }
    }
    null_mut()
}

/// Lo que hace un hijo: usar el heap entero, y un thread.
fn usa_todo() {
    let mut v = Vec::new();
    for size in (0..4100).step_by(13).chain([70_000, 300_000]) {
        for _ in 0..70 {
            v.push(unsafe { midlanx_malloc(size, 16) });
        }
    }
    for p in v {
        assert!(!p.is_null(), "sin memoria");
        unsafe { midlanx_free(p) };
    }
    midlanx_core::alloc::trim();
    assert!(join(crear(&NORMAL, doble, 21)) == 42);
    assert!(
        thread::current_tid() == unsafe { raw::gettid() } as u32,
        "el tid del hijo"
    );
}

fn fork() {
    say!("== fork con 8 threads pidiendo memoria");
    PARAR.store(0, Relaxed);
    let v: Vec<_> = (1..=8).map(|i| crear(&NORMAL, martilla, i)).collect();
    let (mut mal, mut colgados) = (0, 0);
    for _ in 0..400 {
        match en_hijo(10_000, true, usa_todo) {
            0 => {}
            COLGADO => colgados += 1,
            _ => mal += 1,
        }
    }
    check(
        mal == 0 && colgados == 0,
        format_args!("400 fork: cada hijo usa todo el heap y crea un thread ({colgados} colgados, {mal} muertos)"),
    );
    // El control: sin tomar los locks antes, algún hijo tiene que heredar uno tomado.
    let (mut n, mut st) = (0, 0);
    while n < 2000 && st == 0 {
        n += 1;
        st = en_hijo(1000, false, usa_todo);
    }
    check(
        st == COLGADO,
        format_args!("control: sin midlanx_fork_prepare, el hijo del fork {n} se cuelga en un lock (estado {st:#x})"),
    );
    PARAR.store(1, Relaxed);
    for t in v {
        join(t);
    }
}

/// A thread that is not the main one forks and ends in the child, where another one joins it.
fn fork_and_join() {
    extern "C" fn join_it(t: *mut c_void) -> *mut c_void {
        let ok = join(t.cast()) == 7;
        unsafe { raw::exit_group(!ok as i32) }
    }
    extern "C" fn forks(_: *mut c_void) -> *mut c_void {
        en_hijo(5000, true, || {
            let me = unsafe { midlanx_thread_self() };
            crear(&NORMAL, join_it, me as usize);
            unsafe { midlanx_thread_exit(7 as *mut c_void) }
        }) as usize as *mut c_void
    }
    let st = join(crear(&NORMAL, forks, 0)) as i32;
    check(
        st == 0,
        format_args!("the thread that forked can be joined in the child (status {st:#x})"),
    );
}

fn main() -> i32 {
    say!("c_abi: las funciones midlanx_* como las usa C, sin libc");
    memoria();
    threads();
    fork();
    fork_and_join();
    let f = FAILS.load(Relaxed);
    if f == 0 {
        say!("c_abi: OK");
        0
    } else {
        say!("c_abi: {f} fallas");
        1
    }
}
