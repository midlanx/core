//! Sincronización de Midland sobre `futex`, sin la libc (RFC 0001 §10).
//!
//! - [`Mutex`]: el mutex de tres estados de Drepper ("Futexes are tricky", 2011): 0 libre,
//!   1 tomado, 2 tomado con esperas. Sin contención, tomar y soltar es un CAS y un swap, sin
//!   syscalls; sólo se entra al kernel si hay que dormir o despertar.
//! - [`wait_any`]: esperar varias palabras a la vez con `futex_waitv` (kernel ≥ 5.16).

use crate::{Errno, Result, check, errno};
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU32, Ordering};
use midland_uapi::consts::{
    CLOCK_MONOTONIC, EAGAIN, EINTR, EINVAL, ENOSYS, ETIMEDOUT, FUTEX_BITSET_MATCH_ANY, FUTEX_PRIVATE_FLAG,
    FUTEX_WAIT_BITSET, FUTEX_WAKE, FUTEX2_PRIVATE, FUTEX2_SIZE_U32,
};
use midland_uapi::raw;
use midland_uapi::types::{__kernel_timespec, futex_waitv};

const FUTEX2: u32 = FUTEX2_SIZE_U32 | FUTEX2_PRIVATE;
const ANY: u64 = FUTEX_BITSET_MATCH_ANY as u64;

/// Duerme mientras `*word == expected` (privado al proceso). Vuelve al despertar, si el valor ya
/// no era `expected`, o por una señal: quien llama vuelve a mirar su condición.
pub fn futex_wait(word: &AtomicU32, expected: u32) {
    let _ = futex_wait_until(word, expected, None);
}

/// Like [`futex_wait`], until `deadline_ns` of `CLOCK_MONOTONIC`. `ETIMEDOUT` if it passed; every other reason to
/// wake up is `Ok`.
pub fn futex_wait_until(word: &AtomicU32, expected: u32, deadline_ns: Option<u64>) -> Result<()> {
    let mut ts = __kernel_timespec { tv_sec: 0, tv_nsec: 0 };
    let ts = deadline_ns.map_or(core::ptr::null_mut(), |ns| {
        ts.tv_sec = (ns / 1_000_000_000) as i64;
        ts.tv_nsec = (ns % 1_000_000_000) as i64;
        &raw mut ts
    });
    let clock = CLOCK_MONOTONIC as i32;
    #[allow(deprecated)] // Linux 6.7. Before that, ENOSYS and the old call: no probe to pay or to keep.
    let mut r = unsafe { raw::futex_wait(word.as_ptr().cast(), expected as u64, ANY, FUTEX2, ts, clock) };
    if r == -(ENOSYS as isize) {
        let op = (FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG) as i32; // Its deadline is also absolute.
        r = unsafe {
            raw::futex(
                word.as_ptr(),
                op,
                expected,
                ts,
                core::ptr::null_mut(),
                FUTEX_BITSET_MATCH_ANY,
            )
        };
    }
    if r == -(ETIMEDOUT as isize) {
        Err(errno(ETIMEDOUT))
    } else {
        Ok(())
    }
}

/// Despierta hasta `n` threads dormidos en `word`. Devuelve cuántos despertó.
pub fn futex_wake(word: &AtomicU32, n: u32) -> usize {
    let n = n.min(i32::MAX as u32);
    #[allow(deprecated)] // As in `futex_wait_until`.
    let mut r = unsafe { raw::futex_wake(word.as_ptr().cast(), ANY, n as i32, FUTEX2) };
    if r == -(ENOSYS as isize) {
        let op = (FUTEX_WAKE | FUTEX_PRIVATE_FLAG) as i32;
        r = unsafe { raw::futex(word.as_ptr(), op, n, core::ptr::null(), core::ptr::null_mut(), 0) };
    }
    if r < 0 { 0 } else { r as usize }
}

pub struct Mutex<T> {
    state: AtomicU32,
    data: UnsafeCell<T>,
}

unsafe impl<T: Send> Send for Mutex<T> {}
unsafe impl<T: Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    pub const fn new(v: T) -> Mutex<T> {
        Mutex {
            state: AtomicU32::new(0),
            data: UnsafeCell::new(v),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        if self
            .state
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            self.lock_contended();
        }
        MutexGuard { m: self }
    }

    #[cold]
    fn lock_contended(&self) {
        // Sin espera activa (el mutex 2 de Drepper puro, como libc/src/pthread_mutex.c). Medido en
        // esta máquina (Ryzen de la 780M, 16 CPU), 8 threads × 100000 con contención: sin giro ~10 ms; girando 100 vueltas antes
        // de dormir ~49 ms; el algoritmo de la std de Rust (gira sólo mientras está en 1) ~26 ms.
        // Con una sección crítica tan corta, girar mantiene la línea de cache rebotando. Cuál
        // conviene para cargas reales es una pregunta abierta (/tmp/midland-threads-poc.txt).
        // Marcar "con esperas" (2) y dormir mientras siga tomado.
        while self.state.swap(2, Ordering::Acquire) != 0 {
            futex_wait(&self.state, 2);
        }
    }

    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        self.state
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| MutexGuard { m: self })
    }

    pub fn into_inner(self) -> T {
        self.data.into_inner()
    }
}

pub struct MutexGuard<'a, T> {
    m: &'a Mutex<T>,
}

impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.m.data.get() }
    }
}

impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.m.data.get() }
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        // Si había esperas (2), despertar a uno.
        if self.m.state.swap(0, Ordering::Release) == 2 {
            futex_wake(&self.m.state, 1);
        }
    }
}

/// Espera hasta que alguna de las palabras deje de valer su `expected` (o la despierten), con
/// `futex_waitv`. Devuelve el índice de la que despertó. `timeout_ns`: plazo relativo en
/// nanosegundos sobre `CLOCK_MONOTONIC`, o `None` para esperar sin plazo. `EAGAIN` si alguna ya no
/// valía lo esperado al entrar; `ETIMEDOUT` si venció el plazo; `ENOSYS` en un kernel < 5.16.
pub fn wait_any(words: &[(&AtomicU32, u32)], timeout_ns: Option<u64>) -> Result<usize> {
    const MAX: usize = 128; // FUTEX_WAITV_MAX
    if words.is_empty() || words.len() > MAX {
        return Err(errno(EINVAL));
    }
    let mut w = [futex_waitv {
        val: 0,
        uaddr: 0,
        flags: 0,
        __reserved: 0,
    }; MAX];
    for (i, (word, expected)) in words.iter().enumerate() {
        w[i] = futex_waitv {
            val: *expected as u64,
            uaddr: word.as_ptr() as u64,
            flags: FUTEX2_SIZE_U32 | FUTEX2_PRIVATE,
            __reserved: 0,
        };
    }
    // El plazo de futex_waitv es absoluto, sobre el reloj que se pasa.
    let mut abs;
    let ts = match timeout_ns {
        None => core::ptr::null_mut(),
        Some(ns) => {
            let now = crate::time::monotonic_ns();
            let t = now + ns;
            abs = __kernel_timespec {
                tv_sec: (t / 1_000_000_000) as i64,
                tv_nsec: (t % 1_000_000_000) as i64,
            };
            &mut abs as *mut __kernel_timespec
        }
    };
    // Directa y sin su prueba (`disponible::FutexWaitv`) a propósito: `wait_any` no tiene dónde guardarla, y sondear
    // acá sería una syscall más en cada espera. Si el kernel no la tiene (< 5.16), quien llama recibe `ENOSYS`.
    #[allow(deprecated)]
    loop {
        match check(unsafe { raw::futex_waitv(w.as_mut_ptr(), words.len() as u32, 0, ts, CLOCK_MONOTONIC as i32) }) {
            Err(e) if e == errno(EINTR) => continue,
            Err(e) if e == errno(EAGAIN) || e == errno(ETIMEDOUT) => return Err(e),
            r => return r.map_err(|e: Errno| e),
        }
    }
}
