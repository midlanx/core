//! Runtime mínimo de Rust dentro de un binario de MidlandUI (ADR 0003 §6), con la feature `rt`.
//!
//! Lo prende **sólo el binario final** (la app, o cada binario de prueba): define el
//! `#[global_allocator]` y el `#[panic_handler]`, que son únicos por programa. Una librería que usa
//! este crate no prende `rt`.
//!
//! **El allocator es el malloc de Midland** ([`crate::alloc`]), el único heap del proceso: el `malloc` de la libc
//! de Midland también es éste, por [`crate::c_abi`]. Una memoria que pide Rust la puede liberar C, y al revés.
//!
//! No le pide nada a la libc: escribir y abortar van directo al kernel. La libc se monta sobre este crate, así que
//! pedirle algo a ella sería un círculo.
use core::fmt::Write;
use midland_uapi::raw;

#[global_allocator]
static ALLOC: crate::alloc::MidlandAlloc = crate::alloc::MidlandAlloc;

/// Escribe a stderr sin alocar. Para el panic y para los mensajes de las pruebas.
pub struct Stderr;

impl Write for Stderr {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let mut b = s.as_bytes();
        while !b.is_empty() {
            let n = unsafe { raw::write(2, b.as_ptr(), b.len() as u64) };
            if n <= 0 {
                return Err(core::fmt::Error);
            }
            b = &b[n as usize..];
        }
        Ok(())
    }
}

/// Fallar ruidoso (regla 5): el mensaje a stderr y SIGABRT.
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    let _ = writeln!(Stderr, "PANIC (rust): {info}");
    crate::abort()
}
