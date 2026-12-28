//! La cola MPSC acotada de Vyukov: los free remotos al dueño (RFC 0004 §6). Cualquier hilo encola con
//! `try_push` (devuelve `false` si está llena: quien libera aplica el bloque él mismo, con el lock del
//! dueño); sólo el dueño desencola, con su lock tomado.
//!
//! Lógica pura, sin `asm!` ni syscalls: la prueban loom (todas las intercalaciones, `--cfg loom`) y Miri
//! (`tools/malloc-logica`). Con `--cfg loom` los atomics son los de loom.

#[cfg(not(loom))]
use core::sync::atomic::{AtomicUsize, Ordering::*};
#[cfg(loom)]
use loom::sync::atomic::{AtomicUsize, Ordering::*};

/// `N` casillas (potencia de dos). Cada casilla tiene su número de secuencia: `pos` si está libre para el
/// productor que reservó `pos`; `pos + 1` si tiene un valor para el consumidor.
#[repr(C)]
pub struct Queue<const N: usize> {
    _p0: [u64; 8],
    tail: AtomicUsize,
    _p1: [u64; 8],
    head: AtomicUsize,
    seq: [AtomicUsize; N],
    val: [AtomicUsize; N],
}

impl<const N: usize> Queue<N> {
    /// Una cola nueva (para las pruebas; el allocator la arma en memoria cero y llama a `init`).
    #[cfg(any(test, loom, feature = "logica"))]
    #[allow(clippy::new_without_default)] // sólo existe para las pruebas
    pub fn new() -> Self {
        Queue {
            _p0: [0; 8],
            tail: AtomicUsize::new(0),
            _p1: [0; 8],
            head: AtomicUsize::new(0),
            seq: core::array::from_fn(AtomicUsize::new),
            val: core::array::from_fn(|_| AtomicUsize::new(0)),
        }
    }

    /// Deja la cola vacía: cada casilla con su número de secuencia. Para memoria que arranca en cero.
    pub fn init(&self) {
        const { assert!(N.is_power_of_two()) };
        for i in 0..N {
            self.seq[i].store(i, Relaxed);
        }
    }

    /// Cualquier hilo. `false` si está llena.
    pub fn try_push(&self, v: usize) -> bool {
        let mut pos = self.tail.load(Relaxed);
        loop {
            let i = pos & (N - 1);
            let s = self.seq[i].load(Acquire);
            let d = s as isize - pos as isize;
            if d == 0 {
                match self.tail.compare_exchange_weak(pos, pos + 1, Relaxed, Relaxed) {
                    Ok(_) => {
                        self.val[i].store(v, Relaxed);
                        self.seq[i].store(pos + 1, Release);
                        return true;
                    }
                    Err(p) => pos = p,
                }
            } else if d < 0 {
                return false;
            } else {
                pos = self.tail.load(Relaxed);
            }
            #[cfg(loom)]
            loom::thread::yield_now();
        }
    }

    /// Sólo el dueño (con su lock).
    pub fn pop(&self) -> Option<usize> {
        let h = self.head.load(Relaxed);
        let i = h & (N - 1);
        if self.seq[i].load(Acquire) != h + 1 {
            return None;
        }
        let v = self.val[i].load(Relaxed);
        self.seq[i].store(h + N, Release);
        self.head.store(h + 1, Relaxed);
        Some(v)
    }

    /// En el hijo de un `fork`, donde queda un solo hilo: saca lo que hay y deja la cola vacía. Un productor que no
    /// existe en el hijo pudo reservar una casilla sin llegar a publicarla; `pop` se detendría ahí para siempre, y
    /// acá se saltea. Devuelve cuántas salteó: son bloques que ese hilo estaba liberando y que el hijo pierde.
    pub fn reset_after_fork(&self, mut f: impl FnMut(usize)) -> usize {
        let (head, tail) = (self.head.load(Relaxed), self.tail.load(Relaxed));
        let mut lost = 0;
        for pos in head..tail {
            let i = pos & (N - 1);
            if self.seq[i].load(Acquire) == pos + 1 {
                f(self.val[i].load(Relaxed));
            } else {
                lost += 1;
            }
        }
        self.init();
        self.head.store(0, Relaxed);
        self.tail.store(0, Relaxed);
        lost
    }

    /// Para las pruebas: un productor que reserva su casilla y no la publica (el hilo que `fork` no copió).
    #[cfg(any(test, loom, feature = "logica"))]
    pub fn reserve_unpublished(&self) {
        self.tail.fetch_add(1, Relaxed);
    }
}
