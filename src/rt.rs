//! Runtime mínimo de Rust dentro de un binario de MidlandUI (ADR 0003 §6), con la feature `rt`.
//!
//! Lo prende **sólo el binario final** (la app, o cada binario de prueba): define el
//! `#[global_allocator]` y el `#[panic_handler]`, que son únicos por programa. Una librería que usa
//! este crate no prende `rt`.
//!
//! **El allocator es el malloc de Midland** ([`crate::alloc`], RFC 0004 §0 y §6): la instancia de Midland,
//! con su propia memoria, aparte del heap de la libc (Scudo, por ahora). El código de Rust ya no pasa por
//! la libc para pedir memoria (RFC 0001 §10, "mundos separados"). Una memoria que pide Rust no la puede
//! liberar C, ni al revés: el malloc de Midland lo detecta en el `dealloc` y aborta con un mensaje.
//!
//! Lo que le pide todavía a la libc de MidlandUI (LLVM libc + libmidland-c): `write` y `abort`.
use core::fmt::Write;

unsafe extern "C" {
    fn write(fd: i32, buf: *const u8, n: usize) -> isize;
    fn abort() -> !;
}

#[global_allocator]
static ALLOC: crate::alloc::MidlandAlloc = crate::alloc::MidlandAlloc;

/// Escribe a stderr sin alocar. Para el panic y para los mensajes de las pruebas.
pub struct Stderr;

impl Write for Stderr {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let mut b = s.as_bytes();
        while !b.is_empty() {
            let n = unsafe { write(2, b.as_ptr(), b.len()) };
            if n <= 0 {
                return Err(core::fmt::Error);
            }
            b = &b[n as usize..];
        }
        Ok(())
    }
}

/// Fallar ruidoso (regla 5): el mensaje a stderr y `abort`, que el kernel convierte en SIGABRT.
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    let _ = writeln!(Stderr, "PANIC (rust): {info}");
    unsafe { abort() }
}
