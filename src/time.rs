//! `CLOCK_MONOTONIC`: el reloj de los timestamps de evdev (con `EVIOCSCLOCKID`).
//!
//! Las lecturas de `CLOCK_MONOTONIC` van por el vDSO ([`crate::vdso`]), sin entrar al kernel; si el proceso no tiene vDSO,
//! por la syscall.

use crate::vdso;
use midland_uapi::consts::CLOCK_MONOTONIC;
use midland_uapi::raw;
use midland_uapi::types::__kernel_timespec;

/// Microsegundos de `CLOCK_MONOTONIC`. No falla: el reloj existe siempre.
#[inline]
pub fn monotonic_us() -> u64 {
    let mut ts = __kernel_timespec { tv_sec: 0, tv_nsec: 0 };
    let r = vdso::clock_gettime(CLOCK_MONOTONIC as i32, &mut ts);
    assert!(r == 0, "clock_gettime(CLOCK_MONOTONIC) falló: {r}");
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1_000
}

/// Nanosegundos de CPU que gastó este thread (`CLOCK_THREAD_CPUTIME_ID`). Para medir cuánto
/// cuesta estar esperando. Va directo por la syscall: el vDSO no resuelve los relojes de CPU y hace
/// la syscall por dentro (1.000.000 de lecturas por el vDSO = 1.000.000 de `clock_gettime` en
/// bpftrace), y pasar por él costaba ~9 ns más por llamada (`just vdso-clock-test`, 2026-12-01).
pub fn thread_cpu_ns() -> u64 {
    let mut ts = __kernel_timespec { tv_sec: 0, tv_nsec: 0 };
    let r = vdso::clock_gettime_syscall(midland_uapi::consts::CLOCK_THREAD_CPUTIME_ID as i32, &mut ts);
    assert!(r == 0, "clock_gettime(CLOCK_THREAD_CPUTIME_ID) falló: {r}");
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// Duerme `ms` milisegundos (reintenta si una señal lo despierta antes).
pub fn sleep_ms(ms: u64) {
    let mut req = __kernel_timespec {
        tv_sec: (ms / 1000) as i64,
        tv_nsec: ((ms % 1000) * 1_000_000) as i64,
    };
    loop {
        let mut rem = __kernel_timespec { tv_sec: 0, tv_nsec: 0 };
        let r = unsafe { raw::clock_nanosleep(CLOCK_MONOTONIC as i32, 0, &req, &mut rem) };
        if r == -(midland_uapi::consts::EINTR as isize) {
            req = rem;
            continue;
        }
        return;
    }
}

/// Nanosegundos de `CLOCK_MONOTONIC`.
#[inline]
pub fn monotonic_ns() -> u64 {
    let mut ts = __kernel_timespec { tv_sec: 0, tv_nsec: 0 };
    let r = vdso::clock_gettime(CLOCK_MONOTONIC as i32, &mut ts);
    assert!(r == 0, "clock_gettime(CLOCK_MONOTONIC) falló: {r}");
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}
