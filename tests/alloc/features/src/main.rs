//! The features `fs`, `users`, `recursive-mutex` and `executor`, without a libc. `features DIR` runs everything inside
//! DIR, `features DIR old` without the futex calls of Linux 6.7, and `features DIR walk` prints the tree of DIR.

#![no_std]
#![no_main]

extern crate alloc;

mod executor;
mod fs;
mod mutex;
mod users;

use alloc::ffi::CString;
use alloc::format;
use alloc::string::String;
use core::ffi::{CStr, c_char};
use core::fmt::Write;
use core::sync::atomic::{AtomicU32, Ordering::*};
use midland_uapi::consts::*;
use midland_uapi::raw;
use midlanx_core::alloc::MidlandAlloc;
use midlanx_core::thread;

#[global_allocator]
static HEAP: MidlandAlloc = MidlandAlloc;

/// # Safety
/// The process entry point: only the kernel calls it, with the stack of `execve`.
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _start() -> ! {
    core::arch::naked_asm!("xor ebp, ebp", "mov rdi, rsp", "and rsp, -16", "call {m}", "ud2", m = sym start_rust);
}

extern "C" fn start_rust(sp: *const usize) -> ! {
    thread::init_main().expect("init_main");
    let arg = |i: usize| unsafe {
        let p = *sp.add(1 + i) as *const c_char;
        (i < *sp && !p.is_null()).then(|| CStr::from_ptr(p))
    };
    let dir = arg(1).expect("features DIR [old|walk]");
    let code = main(dir, arg(2).map(|a| a.to_bytes()).unwrap_or(b""));
    unsafe { raw::exit_group(code) }
}

pub struct Out;
impl Write for Out {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        write_all(s.as_bytes());
        Ok(())
    }
}
pub fn write_all(mut b: &[u8]) {
    while !b.is_empty() {
        let r = unsafe { raw::write(1, b.as_ptr(), b.len() as u64) };
        if r <= 0 {
            return;
        }
        b = &b[r as usize..];
    }
}

#[macro_export]
macro_rules! say { ($($t:tt)*) => {{ use core::fmt::Write; let _ = writeln!($crate::Out, $($t)*); }}; }

#[panic_handler]
fn panic(i: &core::panic::PanicInfo) -> ! {
    say!("PANIC: {i}");
    unsafe { raw::exit_group(101) }
}

static FAILS: AtomicU32 = AtomicU32::new(0);
pub fn check(ok: bool, what: &str) {
    if !ok {
        FAILS.fetch_add(1, Relaxed);
    }
    say!("{}  {what}", if ok { "ok  " } else { "FAIL" });
}

/// `dir/name`.
pub fn join(dir: &CStr, name: &str) -> CString {
    let mut s = String::from(dir.to_str().unwrap());
    s.push('/');
    s.push_str(name);
    CString::new(s).unwrap()
}

/// futex_wake and futex_wait answer ENOSYS from here on, as before Linux 6.7.
fn hide_new_futex() {
    #[repr(C)]
    struct Filter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }
    #[repr(C)]
    struct Program {
        len: u16,
        filter: *const Filter,
    }
    let f = |code, jt, jf, k| Filter { code, jt, jf, k };
    let filter = [
        f(0x20, 0, 0, 0), // the call number
        f(0x15, 1, 0, 454),
        f(0x15, 0, 1, 455),
        f(0x06, 0, 0, 0x0005_0000 | ENOSYS),
        f(0x06, 0, 0, 0x7fff_0000),
    ];
    let program = Program {
        len: filter.len() as u16,
        filter: filter.as_ptr(),
    };
    unsafe {
        assert_eq!(raw::prctl(PR_SET_NO_NEW_PRIVS as i32, 1, 0, 0, 0), 0);
        assert_eq!(raw::prctl(PR_SET_SECCOMP as i32, 2, &raw const program as u64, 0, 0), 0);
        #[allow(deprecated)]
        let r = raw::futex_wake(core::ptr::null_mut(), 0, 0, 0);
        assert_eq!(r, -(ENOSYS as isize), "the filter does not work");
    }
}

fn main(dir: &CStr, mode: &[u8]) -> i32 {
    match mode {
        b"walk" => return fs::print(dir),
        b"old" => {
            say!("== without futex_wait nor futex_wake (before Linux 6.7)");
            hide_new_futex();
        }
        _ => {
            fs::all(dir);
            users::all();
        }
    }
    mutex::all();
    executor::all();
    let n = FAILS.load(Relaxed);
    say!(
        "features: {}",
        if n == 0 {
            String::from("OK")
        } else {
            format!("{n} failed")
        }
    );
    (n != 0) as i32
}
