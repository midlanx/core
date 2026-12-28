//! P1 del RAID del PoC: `CLOCK_MONOTONIC` por el vDSO, sin libc, contra el kernel real.
//!
//! Sin argumentos, la prueba:
//!  1. el vDSO se encontró (`midlanx_core::vdso::source()`), y la función queda dentro del
//!     mapeo `[vdso]` de `/proc/self/maps`. En x86_64 con este kernel tiene que estar: si no, FALLA
//!     (no SKIP);
//!  2. 100.000 lecturas del vDSO intercaladas con la syscall son monótonas entre sí
//!     (syscall ≤ vDSO ≤ syscall siguiente), y `monotonic_ns()` también;
//!  3. CLOCK_THREAD_CPUTIME_ID por el vDSO queda entre dos syscalls (el vDSO lo resuelve con la
//!     syscall por dentro; por eso `thread_cpu_ns()` va directo por la syscall);
//!  4. CLOCK_MONOTONIC_COARSE (el reloj del malloc de Midland) por el vDSO queda entre dos syscalls;
//!  5. el costo por llamada de cada camino, por lotes (el reloj se lee al principio y al final del
//!     lote, no en cada llamada): mediana, mínimo y máximo de varias corridas.
//!
//! Con `loop <camino> <n>` sólo hace `n` lecturas por ese camino (`vdso`, `syscall`, `thread`,
//! `thread-syscall`, `coarse`, `coarse-syscall`): es lo que corren el control con bpftrace (`just perf-syscalls`) y los ciclos
//! (`just perf-stat`), desde la receta `vdso-clock-test`.
//!
//! Sale 0 si pasa, 1 si algo falla, 2 si el uso está mal.
#![no_std]

extern crate midlanx_core;

use core::ffi::CStr;
use core::fmt::Write;
use core::hint::black_box;
use midland_uapi::consts::*;
use midland_uapi::types::__kernel_timespec;
use midland_uapi::{owned, raw};
use midlanx_core::time::monotonic_ns;
use midlanx_core::vdso::{self, Source};

const INTERLEAVED: usize = 100_000;
const BATCH: u64 = 200_000;
const RUNS: usize = 15;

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

#[derive(Copy, Clone, PartialEq)]
enum Path {
    Vdso,
    Syscall,
    Thread,
    ThreadSyscall,
    Coarse,
    CoarseSyscall,
}

fn ns(clock: u32, path: Path) -> u64 {
    let mut ts = __kernel_timespec { tv_sec: 0, tv_nsec: 0 };
    let r = match path {
        Path::Vdso | Path::Thread | Path::Coarse => vdso::clock_gettime(clock as i32, &mut ts),
        Path::Syscall | Path::ThreadSyscall | Path::CoarseSyscall => vdso::clock_gettime_syscall(clock as i32, &mut ts),
    };
    assert!(r == 0, "clock_gettime({clock}) falló: {r}");
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

fn read_path(path: Path) -> u64 {
    match path {
        Path::Vdso | Path::Syscall => ns(CLOCK_MONOTONIC, path),
        Path::Thread | Path::ThreadSyscall => ns(CLOCK_THREAD_CPUTIME_ID, path),
        Path::Coarse | Path::CoarseSyscall => ns(CLOCK_MONOTONIC_COARSE, path),
    }
}

/// `n` lecturas por `path`; el último valor, para que el compilador no las borre.
#[inline(never)]
fn spin(path: Path, n: u64) -> u64 {
    let mut last = 0;
    for _ in 0..n {
        last = black_box(read_path(black_box(path)));
    }
    last
}

/// El rango `[desde, hasta)` del mapeo `[vdso]` en /proc/self/maps.
fn vdso_mapping() -> Option<(usize, usize)> {
    let fd = owned::openat(AT_FDCWD, c"/proc/self/maps", (O_RDONLY | O_CLOEXEC) as i32, 0).ok()?;
    let mut buf = [0u8; 16384];
    let mut len = 0;
    loop {
        let n = unsafe { raw::read(fd.as_raw() as u32, buf.as_mut_ptr().add(len), (buf.len() - len) as u64) };
        if n == -(EINTR as isize) {
            continue;
        }
        if n <= 0 {
            break;
        }
        len += n as usize;
        if len == buf.len() {
            break;
        }
    }
    let hex = |s: &[u8]| {
        s.iter()
            .try_fold(0usize, |a, &c| Some(a * 16 + (c as char).to_digit(16)? as usize))
    };
    for line in buf[..len].split(|&c| c == b'\n') {
        if line.ends_with(b"[vdso]") {
            let range = line.split(|&c| c == b' ').next()?;
            let mut it = range.split(|&c| c == b'-');
            return Some((hex(it.next()?)?, hex(it.next()?)?));
        }
    }
    None
}

/// ns por llamada de cada corrida de `BATCH` lecturas, ordenado. Lee el reloj por el vDSO al
/// principio y al final del lote.
fn per_call(path: Path) -> [u64; RUNS] {
    spin(path, BATCH / 10); // calentar
    let mut r = [0u64; RUNS];
    for x in r.iter_mut() {
        let t0 = monotonic_ns();
        spin(path, BATCH);
        let t1 = monotonic_ns();
        *x = (t1 - t0) * 1000 / BATCH; // milésimas de ns
    }
    r.sort_unstable();
    r
}

fn show(name: &str, r: &[u64; RUNS]) -> u64 {
    let f = |x: u64| (x / 1000, x % 1000);
    let (m, mf) = f(r[RUNS / 2]);
    let (lo, lof) = f(r[0]);
    let (hi, hif) = f(r[RUNS - 1]);
    outln!(
        "    {name:<40} mediana {m}.{mf:03} ns · min {lo}.{lof:03} · max {hi}.{hif:03} ({RUNS} corridas de {BATCH})"
    );
    r[RUNS / 2]
}

fn run() -> i32 {
    // 1. el vDSO
    let addr = match vdso::source() {
        Source::Vdso(a) => a,
        Source::Syscall => {
            outln!("FALLA: no se encontró __vdso_clock_gettime@LINUX_2.6 (x86_64 con este kernel lo tiene)");
            return 1;
        }
    };
    let Some((lo, hi)) = vdso_mapping() else {
        outln!("FALLA: no hay [vdso] en /proc/self/maps");
        return 1;
    };
    require!(
        lo <= addr && addr < hi,
        "__vdso_clock_gettime en {addr:#x}, fuera de [vdso] {lo:#x}-{hi:#x}"
    );
    outln!(
        "ok  vDSO: __vdso_clock_gettime@LINUX_2.6 en {addr:#x}, dentro de [vdso] {lo:#x}-{hi:#x} ({} KiB)",
        (hi - lo) / 1024
    );

    // 2. monotonía intercalada
    let mut s_prev = ns(CLOCK_MONOTONIC, Path::Syscall);
    let mut v_prev = 0;
    for i in 0..INTERLEAVED {
        let v = if i % 2 == 0 {
            ns(CLOCK_MONOTONIC, Path::Vdso)
        } else {
            monotonic_ns()
        };
        let s = ns(CLOCK_MONOTONIC, Path::Syscall);
        require!(
            s_prev <= v && v <= s,
            "iteración {i}: syscall {s_prev} ≤ vDSO {v} ≤ syscall {s} no se cumple"
        );
        require!(v_prev <= v, "iteración {i}: el vDSO retrocedió ({v_prev} → {v})");
        s_prev = s;
        v_prev = v;
    }
    outln!("ok  {INTERLEAVED} lecturas intercaladas: syscall ≤ vDSO ≤ syscall siguiente, y el vDSO no retrocede");

    // 3. el reloj de CPU del hilo
    for i in 0..10_000 {
        let a = ns(CLOCK_THREAD_CPUTIME_ID, Path::ThreadSyscall);
        let b = ns(CLOCK_THREAD_CPUTIME_ID, Path::Thread);
        let c = ns(CLOCK_THREAD_CPUTIME_ID, Path::ThreadSyscall);
        require!(
            a <= b && b <= c,
            "iteración {i}: thread_cpu syscall {a} ≤ vDSO {b} ≤ syscall {c} no se cumple"
        );
    }
    outln!("ok  CLOCK_THREAD_CPUTIME_ID por el vDSO: entre dos syscalls, 10000 veces");

    // 4. el reloj grueso (CLOCK_MONOTONIC_COARSE: el del mantenimiento del malloc de Midland). Avanza de a un
    // tick, así que entre dos syscalls el vDSO puede dar el mismo valor que una de ellas, nunca uno de afuera.
    let mut c_prev = 0;
    for i in 0..INTERLEAVED {
        let a = ns(CLOCK_MONOTONIC_COARSE, Path::CoarseSyscall);
        let b = ns(CLOCK_MONOTONIC_COARSE, Path::Coarse);
        let c = ns(CLOCK_MONOTONIC_COARSE, Path::CoarseSyscall);
        require!(
            a <= b && b <= c,
            "iteración {i}: coarse syscall {a} ≤ vDSO {b} ≤ syscall {c} no se cumple"
        );
        require!(
            c_prev <= b,
            "iteración {i}: el coarse del vDSO retrocedió ({c_prev} → {b})"
        );
        c_prev = b;
    }
    outln!("ok  CLOCK_MONOTONIC_COARSE por el vDSO: entre dos syscalls y sin retroceder, {INTERLEAVED} veces");

    // 5. el costo
    outln!("costo por llamada (medido por lotes con el reloj del vDSO):");
    let v = show("CLOCK_MONOTONIC por el vDSO", &per_call(Path::Vdso));
    let s = show("CLOCK_MONOTONIC por la syscall", &per_call(Path::Syscall));
    show("CLOCK_THREAD_CPUTIME_ID por el vDSO", &per_call(Path::Thread));
    show("CLOCK_THREAD_CPUTIME_ID por la syscall", &per_call(Path::ThreadSyscall));
    let cv = show("CLOCK_MONOTONIC_COARSE por el vDSO", &per_call(Path::Coarse));
    let cs = show("CLOCK_MONOTONIC_COARSE por la syscall", &per_call(Path::CoarseSyscall));
    require!(
        cv < cs,
        "el COARSE por el vDSO ({cv}) no es más barato que por la syscall ({cs})"
    );
    require!(v < s, "el vDSO ({v}) no es más barato que la syscall ({s})");
    outln!("OK");
    0
}

/// # Safety
/// Sólo la llama la libc, con el `argc` y el `argv` del proceso.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn main(argc: i32, argv: *const *const u8) -> i32 {
    if argc == 1 {
        return run();
    }
    // SAFETY: argv tiene argc cadenas terminadas en 0 (lo arma el kernel y lo pasa crt1).
    let arg = |i: usize| unsafe { CStr::from_ptr((*argv.add(i)).cast()) }.to_bytes();
    if argc != 4 || arg(1) != b"loop" {
        outln!("uso: vdso_clock [loop vdso|syscall|thread|thread-syscall|coarse|coarse-syscall <n>]");
        return 2;
    }
    let path = match arg(2) {
        b"vdso" => Path::Vdso,
        b"syscall" => Path::Syscall,
        b"thread" => Path::Thread,
        b"thread-syscall" => Path::ThreadSyscall,
        b"coarse" => Path::Coarse,
        b"coarse-syscall" => Path::CoarseSyscall,
        _ => {
            outln!("camino desconocido");
            return 2;
        }
    };
    let Some(n) = arg(3)
        .iter()
        .try_fold(0u64, |a, &c| Some(a * 10 + (c as char).to_digit(10)? as u64))
    else {
        outln!("n no es un número");
        return 2;
    };
    // El vDSO se busca antes del lazo: así sus 3 syscalls (openat, read, close) no se cuentan como
    // lecturas del reloj.
    let _ = vdso::source();
    black_box(spin(path, n));
    0
}
