//! El asignador mínimo del PoC, sobre `mmap` y sin `malloc`: clases de tamaño en potencias de 2
//! (16 B a 4 KiB) con una lista libre por clase protegida por el `Mutex` de futex de Midland; los
//! bloques salen de arenas de 1 MiB. Lo más grande va directo a `mmap`/`munmap`. Sólo para el PoC
//! (el diseño del asignador de Midland es una pregunta abierta del RFC 0001 §10).

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::null_mut;
use midlanx_core::mem::Mapping;
use midlanx_core::sync::Mutex;

const CLASSES: usize = 9; // 16, 32, …, 4096
const ARENA: usize = 1 << 20;

struct Heap {
    free: [*mut u8; CLASSES],
    bump: *mut u8,
    end: *mut u8,
}

pub struct MidlandAlloc(Mutex<Heap>);
unsafe impl Sync for MidlandAlloc {}
unsafe impl Send for Heap {}

impl MidlandAlloc {
    pub const fn new() -> MidlandAlloc {
        MidlandAlloc(Mutex::new(Heap {
            free: [null_mut(); CLASSES],
            bump: null_mut(),
            end: null_mut(),
        }))
    }
}

fn class(l: &Layout) -> Option<usize> {
    let n = l.size().max(l.align()).max(16).next_power_of_two();
    if n > 4096 {
        None
    } else {
        Some(n.trailing_zeros() as usize - 4)
    }
}

unsafe impl GlobalAlloc for MidlandAlloc {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let Some(c) = class(&l) else {
            // Grande: una región propia (alineada a página; más que eso no se pide en el PoC).
            if l.align() > 4096 {
                return null_mut();
            }
            return Mapping::anon(l.size(), 0).map_or(null_mut(), |m| m.leak());
        };
        let size = 16usize << c;
        let mut h = self.0.lock();
        let p = h.free[c];
        if !p.is_null() {
            h.free[c] = unsafe { *(p as *mut *mut u8) };
            return p;
        }
        // Bloques de tamaño potencia de 2 alineados a su tamaño: redondear el puntero de la arena.
        let mut b = (h.bump as usize).next_multiple_of(size) as *mut u8;
        if h.bump.is_null() || b as usize + size > h.end as usize {
            let Ok(m) = Mapping::anon(ARENA, 0) else {
                return null_mut();
            };
            let base = m.leak();
            h.bump = base;
            h.end = unsafe { base.add(ARENA) };
            b = base; // las arenas vienen alineadas a página
        }
        h.bump = unsafe { b.add(size) };
        b
    }

    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        let Some(c) = class(&l) else {
            let len = l.size().div_ceil(4096) * 4096;
            let r = unsafe { midland_uapi::raw::munmap(p as u64, len as u64) };
            assert!(r == 0, "munmap: {r}");
            return;
        };
        let mut h = self.0.lock();
        unsafe { *(p as *mut *mut u8) = h.free[c] };
        h.free[c] = p;
    }
}
