//! Las corridas libres de la arena (RFC 0004 §6, paso 3): spans seguidos que no usa nadie, en listas por
//! largo, con las etiquetas de borde para juntar las vecinas.
//!
//! - **Tomar n spans es O(1) para n ≤ 64:** la lista exacta más chica que alcanza (un `trailing_zeros`
//!   sobre `mask`), y lo que sobra va a la lista de su largo. Sólo más de 64 spans (> 4 MiB) recorre la
//!   lista 0.
//! - **Al devolver, la corrida se junta con sus vecinas libres** (O(1)): la corrida libre lleva
//!   `TAG_START` en su primer span y `TAG_END` en el último, y los dos guardan el largo. Sin esto la arena
//!   se partía y crecía sin límite (medido: 64.461 spans con 1.891 vivos).
//!
//! Todo con el lock de la arena tomado (lo toma quien llama). Lógica pura, sin `asm!` ni syscalls: la
//! prueba Miri contra un modelo (`tools/malloc-logica`).

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};

pub const NONE: u32 = u32::MAX;
pub const NBINS: usize = 65;
pub const TAG_START: u32 = 1;
pub const TAG_END: u32 = 2;

/// Los datos de un span (en una tabla aparte de los bloques).
#[repr(C)]
pub struct Meta {
    /// Chico: cuántos bloques están fuera del span. Grande o corrida libre: cuántos spans.
    pub count: AtomicU32,
    /// El siguiente en la lista (parciales de su dueño, o la lista de su largo).
    pub next: AtomicU32,
    /// Chico: 1 si está en la lista de parciales de su dueño. Corrida libre: 1 si ya se marcó con MADV_FREE.
    pub listed: AtomicU32,
    /// Desde qué pasada de mantenimiento el span chico está vacío, o la corrida está libre sin limpiar.
    pub since: AtomicU32,
    /// Corrida libre: el anterior en su lista (listas dobles: sacar una vecina es O(1)).
    pub prev: AtomicU32,
    /// Corrida libre: `TAG_START` en el primer span, `TAG_END` en el último.
    pub tag: AtomicU32,
    _pad: [u32; 2],
}

impl Default for Meta {
    fn default() -> Meta {
        Meta::new()
    }
}

impl Meta {
    pub const fn new() -> Meta {
        Meta {
            count: AtomicU32::new(0),
            next: AtomicU32::new(0),
            listed: AtomicU32::new(0),
            since: AtomicU32::new(0),
            prev: AtomicU32::new(0),
            tag: AtomicU32::new(0),
            _pad: [0; 2],
        }
    }
}

pub struct Runs {
    bins: [AtomicU32; NBINS],
    mask: AtomicU64,
    bump: AtomicUsize,
    limit: usize,
}

fn bin_of(len: usize) -> usize {
    if len <= 64 { len } else { 0 }
}

impl Runs {
    /// `limit`: cuántos spans tiene la arena.
    pub const fn new(limit: usize) -> Runs {
        Runs {
            bins: [const { AtomicU32::new(NONE) }; NBINS],
            mask: AtomicU64::new(0),
            bump: AtomicUsize::new(0),
            limit,
        }
    }

    /// Hasta dónde se usó la arena alguna vez, en spans.
    pub fn bump(&self) -> usize {
        self.bump.load(Relaxed)
    }

    /// Marca `s..s+len` como corrida libre y la pone en la lista de su largo.
    pub fn insert(&self, m: &[Meta], s: usize, len: usize) {
        let e = s + len - 1;
        m[s].count.store(len as u32, Relaxed);
        m[e].count.store(len as u32, Relaxed);
        m[s].tag
            .store(if len == 1 { TAG_START | TAG_END } else { TAG_START }, Relaxed);
        if len > 1 {
            m[e].tag.store(TAG_END, Relaxed);
        }
        let b = bin_of(len);
        let head = self.bins[b].load(Relaxed);
        m[s].next.store(head, Relaxed);
        m[s].prev.store(NONE, Relaxed);
        if head != NONE {
            m[head as usize].prev.store(s as u32, Relaxed);
        }
        self.bins[b].store(s as u32, Relaxed);
        if b > 0 {
            self.mask.fetch_or(1 << (b - 1), Relaxed);
        }
    }

    /// Saca la corrida `s` de su lista y le borra las etiquetas. Devuelve su largo.
    pub fn remove(&self, m: &[Meta], s: usize) -> usize {
        let len = m[s].count.load(Relaxed) as usize;
        let b = bin_of(len);
        let (prev, next) = (m[s].prev.load(Relaxed), m[s].next.load(Relaxed));
        if prev == NONE {
            self.bins[b].store(next, Relaxed)
        } else {
            m[prev as usize].next.store(next, Relaxed)
        }
        if next != NONE {
            m[next as usize].prev.store(prev, Relaxed);
        }
        if b > 0 && self.bins[b].load(Relaxed) == NONE {
            self.mask.fetch_and(!(1 << (b - 1)), Relaxed);
        }
        m[s].tag.store(0, Relaxed);
        m[s + len - 1].tag.store(0, Relaxed);
        len
    }

    /// De la corrida `s` (ya fuera de su lista) se usan `n`; lo que sobra, con la misma limpieza y
    /// antigüedad, vuelve a su lista.
    fn split(&self, m: &[Meta], s: usize, len: usize, n: usize) {
        if len > n {
            let r = s + n;
            m[r].listed.store(m[s].listed.load(Relaxed), Relaxed);
            m[r].since.store(m[s].since.load(Relaxed), Relaxed);
            self.insert(m, r, len - n);
        }
    }

    /// `n` spans seguidos (n ≥ 1), o `None` si la arena no tiene lugar.
    pub fn take(&self, m: &[Meta], n: usize) -> Option<usize> {
        if n <= 64 {
            let k = self.mask.load(Relaxed) >> (n - 1);
            if k != 0 {
                let b = n + k.trailing_zeros() as usize;
                let s = self.bins[b].load(Relaxed) as usize;
                let len = self.remove(m, s);
                self.split(m, s, len, n);
                return Some(s);
            }
        }
        let mut s = self.bins[0].load(Relaxed);
        while s != NONE {
            let next = m[s as usize].next.load(Relaxed);
            if m[s as usize].count.load(Relaxed) as usize >= n {
                let len = self.remove(m, s as usize);
                self.split(m, s as usize, len, n);
                return Some(s as usize);
            }
            s = next;
        }
        let i = self.bump.load(Relaxed);
        if i + n > self.limit {
            return None;
        }
        self.bump.store(i + n, Relaxed);
        Some(i)
    }

    /// Devuelve `s..s+n`, sin usarse desde la pasada `since`, y la junta con sus vecinas libres: la corrida
    /// queda sin limpiar y con la antigüedad de la más nueva de las partes.
    pub fn give(&self, m: &[Meta], s: usize, n: usize, since: u32) {
        let (mut s, mut n, mut since) = (s, n, since);
        let right = s + n;
        if right < self.bump.load(Relaxed) && m[right].tag.load(Relaxed) & TAG_START != 0 {
            since = since.max(m[right].since.load(Relaxed));
            n += self.remove(m, right);
        }
        if s > 0 && m[s - 1].tag.load(Relaxed) & TAG_END != 0 {
            let l = s - m[s - 1].count.load(Relaxed) as usize;
            since = since.max(m[l].since.load(Relaxed));
            n += self.remove(m, l);
            s = l;
        }
        m[s].listed.store(0, Relaxed);
        m[s].since.store(since, Relaxed);
        self.insert(m, s, n);
    }

    /// Cada corrida libre (su primer span), en todas las listas.
    pub fn for_each(&self, m: &[Meta], mut f: impl FnMut(usize) -> bool) {
        for bin in self.bins.iter() {
            let mut s = bin.load(Relaxed);
            while s != NONE {
                let next = m[s as usize].next.load(Relaxed);
                if !f(s as usize) {
                    return;
                }
                s = next;
            }
        }
    }
}
