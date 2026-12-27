//! El malloc, los threads y `fork` de este crate con ABI de C (feature `c-abi`): sobre esto se monta la libc de Midland.
//!
//! Los nombres son `midlanx_*`, nunca los de POSIX: `malloc` y `pthread_create` los define la libc, con sus reglas
//! (`errno`, los tamaños mínimos, `free(NULL)`). Acá no hay `errno`: un error de threads vuelve como número positivo.
//!
//! La feature la prende **una sola biblioteca por binario**: la que trae este crate. Ver `BASE` en [`crate::alloc`].

use crate::thread::{self, RawAttr, RawInfo, RawThread};
use crate::{Result, alloc};
use core::ffi::c_void;

fn code(r: Result<()>) -> i32 {
    match r {
        Ok(()) => 0,
        Err(e) => e.0 as i32,
    }
}

/// `size` bytes alineados a `align` (potencia de dos). Nulo si no hay lugar.
#[unsafe(no_mangle)]
pub extern "C" fn midlanx_malloc(size: usize, align: usize) -> *mut c_void {
    alloc::malloc(size, align) as *mut c_void
}

/// Como [`midlanx_malloc`], en cero.
#[unsafe(no_mangle)]
pub extern "C" fn midlanx_zalloc(size: usize, align: usize) -> *mut c_void {
    alloc::zalloc(size, align) as *mut c_void
}

/// # Safety
/// Ver [`alloc::realloc`]: `p` es un bloque en uso, no nulo.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_realloc(p: *mut c_void, size: usize) -> *mut c_void {
    unsafe { alloc::realloc(p as *mut u8, size) as *mut c_void }
}

/// # Safety
/// Ver [`alloc::free`]: `p` es un bloque en uso, no nulo.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_free(p: *mut c_void) {
    unsafe { alloc::free(p as *mut u8) }
}

/// # Safety
/// Ver [`alloc::usable_size`]: `p` es un bloque en uso, no nulo.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_usable_size(p: *const c_void) -> usize {
    unsafe { alloc::usable_size(p as *const u8) }
}

/// Antes de `fork`. Después, siempre, [`midlanx_fork_parent`] en el padre y [`midlanx_fork_child`] en el hijo.
#[unsafe(no_mangle)]
pub extern "C" fn midlanx_fork_prepare() {
    alloc::fork_prepare()
}

#[unsafe(no_mangle)]
pub extern "C" fn midlanx_fork_parent() {
    alloc::fork_parent()
}

#[unsafe(no_mangle)]
pub extern "C" fn midlanx_fork_child() {
    alloc::fork_child();
    thread::fork_child();
}

/// Crea un thread que corre `f(arg)` y deja su handle en `out`. Devuelve 0 o el errno.
///
/// # Safety
/// Ver [`thread::spawn_raw`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_thread_create(
    out: *mut *mut RawThread,
    attr: *const RawAttr,
    f: extern "C" fn(*mut c_void) -> *mut c_void,
    arg: *mut c_void,
) -> i32 {
    code(unsafe { thread::spawn_raw(out, &*attr, f, arg) })
}

/// # Safety
/// Ver [`thread::join_raw`]. `ret` puede ser nulo.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_thread_join(t: *mut RawThread, ret: *mut *mut c_void) -> i32 {
    code(unsafe { thread::join_raw(t) }.map(|r| {
        if !ret.is_null() {
            unsafe { *ret = r };
        }
    }))
}

/// # Safety
/// Ver [`thread::detach_raw`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_thread_detach(t: *mut RawThread) -> i32 {
    code(unsafe { thread::detach_raw(t) })
}

/// # Safety
/// Ver [`thread::exit_raw`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_thread_exit(ret: *mut c_void) -> ! {
    unsafe { thread::exit_raw(ret) }
}

/// El handle del thread actual, o nulo si no lo creó [`midlanx_thread_create`].
#[unsafe(no_mangle)]
pub extern "C" fn midlanx_thread_self() -> *mut RawThread {
    thread::current_raw_thread()
}

/// # Safety
/// Ver [`thread::info_raw`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_thread_info(t: *const RawThread, out: *mut RawInfo) {
    unsafe { *out = thread::info_raw(t) }
}
