//! El malloc, los threads y `fork` de este crate con ABI de C (feature `c-abi`): sobre esto se monta la libc de Midland.
//! Lo de cada otra feature (`fs`, `users`, `recursive-mutex`, `executor`) está si también se prende esa.
//!
//! Los nombres son `midlanx_*`, nunca los de POSIX: `malloc` y `pthread_create` los define la libc, con sus reglas
//! (`errno`, los tamaños mínimos, `free(NULL)`). Acá no hay `errno`: un error de threads vuelve como número positivo.
//!
//! La feature la prende **una sola biblioteca por binario**: la que trae este crate. Ver `BASE` en [`crate::alloc`].

#[cfg(feature = "fs")]
use crate::BorrowedFd;
#[cfg(feature = "executor")]
use crate::executor::{EventQueue, Executor, Job, OnReady, Run};
#[cfg(feature = "fs")]
use crate::fs::{self, At, walk, walk::Walk, xattr};
#[cfg(any(feature = "fs", feature = "executor"))]
use crate::heap::boxed::Box;
#[cfg(feature = "recursive-mutex")]
use crate::recursive_mutex::RawRecursiveMutex;
use crate::thread::{self, RawAttr, RawInfo, RawThread};
#[cfg(feature = "users")]
use crate::users;
use crate::{Result, alloc};
use core::ffi::c_void;
#[cfg(any(feature = "fs", feature = "users"))]
use core::ffi::{CStr, c_char};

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

/// A size, or the negative errno.
#[cfg(feature = "fs")]
fn size(r: Result<usize>) -> isize {
    match r {
        Ok(n) => n as isize,
        Err(e) => -(e.0 as isize),
    }
}

/// `path`, or `fd` if it is null.
///
/// # Safety
/// `path` is null or a C string that outlives the result.
#[cfg(feature = "fs")]
unsafe fn at<'a>(fd: i32, path: *const c_char, follow: bool) -> At<'a> {
    unsafe {
        if path.is_null() {
            At::Fd(BorrowedFd::borrow_raw(fd))
        } else {
            At::Path {
                path: CStr::from_ptr(path),
                follow,
            }
        }
    }
}

/// A slice of what C gives as pointer and length: the pointer can be null if the length is 0.
///
/// # Safety
/// `p` points to `n` bytes that nobody else uses.
#[cfg(any(feature = "fs", feature = "users"))]
unsafe fn bytes<'a>(p: *mut c_void, n: usize) -> &'a mut [u8] {
    if n == 0 {
        &mut []
    } else {
        unsafe { core::slice::from_raw_parts_mut(p.cast(), n) }
    }
}

/// [`bytes`], only for reading.
///
/// # Safety
/// `p` points to `n` bytes that nobody writes.
#[cfg(feature = "fs")]
unsafe fn const_bytes<'a>(p: *const c_void, n: usize) -> &'a [u8] {
    if n == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(p.cast(), n) }
    }
}

/// Reads an attribute of `path`, or of `fd` if `path` is null. Returns its size, or the negative errno. With `len` 0 it
/// only asks for the size.
///
/// # Safety
/// `path` is null or a C string, `name` is a C string, and `value` has `len` bytes.
#[cfg(feature = "fs")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_xattr_get(
    fd: i32,
    path: *const c_char,
    follow: bool,
    name: *const c_char,
    value: *mut c_void,
    len: usize,
) -> isize {
    unsafe {
        size(xattr::get(
            at(fd, path, follow),
            CStr::from_ptr(name),
            bytes(value, len),
        ))
    }
}

/// Returns 0 or the errno.
///
/// # Safety
/// See [`midlanx_xattr_get`].
#[cfg(feature = "fs")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_xattr_set(
    fd: i32,
    path: *const c_char,
    follow: bool,
    name: *const c_char,
    value: *const c_void,
    len: usize,
    flags: u32,
) -> i32 {
    unsafe {
        code(xattr::set(
            at(fd, path, follow),
            CStr::from_ptr(name),
            const_bytes(value, len),
            flags,
        ))
    }
}

/// The names, each one ending in NUL. Returns their total size, or the negative errno.
///
/// # Safety
/// See [`midlanx_xattr_get`].
#[cfg(feature = "fs")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_xattr_list(
    fd: i32,
    path: *const c_char,
    follow: bool,
    list: *mut c_void,
    len: usize,
) -> isize {
    unsafe { size(xattr::list(at(fd, path, follow), bytes(list, len))) }
}

/// Access and modification times; null is now. Returns 0 or the errno.
///
/// # Safety
/// `path` is null or a C string, and `times` is null or points to two.
#[cfg(feature = "fs")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_set_times(
    fd: i32,
    path: *const c_char,
    follow: bool,
    times: *const [fs::Timespec; 2],
) -> i32 {
    unsafe { code(fs::set_times(at(fd, path, follow), times.as_ref())) }
}

/// See [`fs::temp_name`]. Returns 0 or the errno.
///
/// # Safety
/// `template` is a writable C string.
#[cfg(feature = "fs")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_temp_name(template: *mut c_char) -> i32 {
    unsafe {
        let len = CStr::from_ptr(template).count_bytes() + 1;
        code(fs::temp_name(bytes(template.cast(), len)))
    }
}

#[cfg(feature = "fs")]
#[repr(C)]
pub struct RawWalkOptions {
    pub follow: bool,
    pub follow_root: bool,
    pub same_fs: bool,
    pub no_stat: bool,
}

/// Valid until the next call with the same walk.
#[cfg(feature = "fs")]
#[repr(C)]
pub struct RawEntry {
    pub path: *const c_char,
    /// Inside `path`.
    pub name: *const c_char,
    /// Null if there is none.
    pub stat: *const fs::Stat,
    pub ino: u64,
    pub depth: usize,
    /// The values of [`walk::Kind`].
    pub kind: i32,
    /// 0 if there is none.
    pub error: i32,
}

/// Returns 0 or the errno.
///
/// # Safety
/// `out` is writable and `root` is a C string.
#[cfg(feature = "fs")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_walk_open(
    out: *mut *mut Walk,
    root: *const c_char,
    options: *const RawWalkOptions,
) -> i32 {
    let o = unsafe { &*options };
    let options = walk::Options {
        follow: o.follow,
        follow_root: o.follow_root,
        same_fs: o.same_fs,
        no_stat: o.no_stat,
    };
    code(Walk::new(unsafe { CStr::from_ptr(root) }, options).map(|w| unsafe { *out = Box::into_raw(Box::new(w)) }))
}

/// Returns 1 and fills `out`, 0 at the end, or the negative errno.
///
/// # Safety
/// `w` comes from [`midlanx_walk_open`] and `out` is writable.
#[cfg(feature = "fs")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_walk_next(w: *mut Walk, out: *mut RawEntry) -> isize {
    size(unsafe { &mut *w }.advance().map(|e| match e {
        None => 0,
        Some(e) => {
            let raw = RawEntry {
                path: e.path.as_ptr(),
                name: e.name.as_ptr(),
                stat: e.stat.map_or(core::ptr::null(), |s| s),
                ino: e.ino,
                depth: e.depth,
                kind: e.kind as i32,
                error: e.error.map_or(0, |e| e.0 as i32),
            };
            unsafe { out.write(raw) };
            1
        }
    }))
}

/// Do not enter the directory just returned.
///
/// # Safety
/// `w` comes from [`midlanx_walk_open`].
#[cfg(feature = "fs")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_walk_skip(w: *mut Walk) {
    unsafe { &mut *w }.skip()
}

/// # Safety
/// `w` comes from [`midlanx_walk_open`] and is not used again.
#[cfg(feature = "fs")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_walk_close(w: *mut Walk) {
    drop(unsafe { Box::from_raw(w) })
}

/// Its texts are in the buffer given to [`midlanx_user`].
#[cfg(feature = "users")]
#[repr(C)]
pub struct RawUser {
    pub name: *const c_char,
    pub password: *const c_char,
    pub gecos: *const c_char,
    pub home: *const c_char,
    pub shell: *const c_char,
    pub uid: u32,
    pub gid: u32,
}

/// Its texts and `members` are in the buffer given to [`midlanx_group`].
#[cfg(feature = "users")]
#[repr(C)]
pub struct RawGroup {
    pub name: *const c_char,
    pub password: *const c_char,
    /// Ends in null.
    pub members: *const *const c_char,
    pub gid: u32,
}

/// # Safety
/// `name` is null or a C string that outlives the result.
#[cfg(feature = "users")]
unsafe fn key<'a>(name: *const c_char, id: u32) -> users::Key<'a> {
    if name.is_null() {
        users::Key::Id(id)
    } else {
        users::Key::Name(unsafe { CStr::from_ptr(name) }.to_bytes())
    }
}

/// The user called `name` or, if it is null, the one with `uid`. Returns 0 or the errno, `ERANGE` if `buf` is too small.
/// Not finding it is not an error: `found` says so.
///
/// # Safety
/// `name` is null or a C string, `buf` has `len` bytes, and `out` and `found` are writable.
#[cfg(feature = "users")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_user(
    name: *const c_char,
    uid: u32,
    out: *mut RawUser,
    buf: *mut c_void,
    len: usize,
    found: *mut bool,
) -> i32 {
    unsafe {
        *found = false;
        code(users::user(key(name, uid), bytes(buf, len)).map(|u| {
            if let Some(u) = u {
                out.write(RawUser {
                    name: u.name.as_ptr(),
                    password: u.password.as_ptr(),
                    gecos: u.gecos.as_ptr(),
                    home: u.home.as_ptr(),
                    shell: u.shell.as_ptr(),
                    uid: u.uid,
                    gid: u.gid,
                });
                *found = true;
            }
        }))
    }
}

/// See [`midlanx_user`].
///
/// # Safety
/// See [`midlanx_user`].
#[cfg(feature = "users")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_group(
    name: *const c_char,
    gid: u32,
    out: *mut RawGroup,
    buf: *mut c_void,
    len: usize,
    found: *mut bool,
) -> i32 {
    unsafe {
        *found = false;
        // The array is written through `first`, not through the slice, which belongs to `g`.
        let first = buf.cast::<u8>();
        code(users::group(key(name, gid), bytes(buf, len)).and_then(|g| {
            let Some(g) = g else { return Ok(()) };
            // The array of pointers goes after the texts, which end with the members.
            let start = first.add(g.end().offset_from_unsigned(first));
            let start = start.wrapping_add(start.align_offset(align_of::<*const c_char>()));
            let n = g.members().count() + 1;
            if (start as usize).saturating_add(n * size_of::<*const c_char>()) > first as usize + len {
                return Err(crate::errno(midland_uapi::consts::ERANGE));
            }
            let members = start.cast::<*const c_char>();
            for (i, m) in g.members().enumerate() {
                members.add(i).write(m.as_ptr());
            }
            members.add(n - 1).write(core::ptr::null());
            out.write(RawGroup {
                name: g.name.as_ptr(),
                password: g.password.as_ptr(),
                members,
                gid: g.gid,
            });
            *found = true;
            Ok(())
        }))
    }
}

/// A `RawRecursiveMutex` in zeros is free. These return 0 or the errno: `EAGAIN` with too many locks.
///
/// # Safety
/// `m` points to one.
#[cfg(feature = "recursive-mutex")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_recursive_mutex_lock(m: *const RawRecursiveMutex) -> i32 {
    code(unsafe { &*m }.lock())
}

/// `EBUSY` if another thread has it.
///
/// # Safety
/// See [`midlanx_recursive_mutex_lock`].
#[cfg(feature = "recursive-mutex")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_recursive_mutex_try_lock(m: *const RawRecursiveMutex) -> i32 {
    code(unsafe { &*m }.try_lock().and_then(|taken| {
        if taken {
            Ok(())
        } else {
            Err(crate::errno(midland_uapi::consts::EBUSY))
        }
    }))
}

/// `EPERM` if the calling thread does not have it.
///
/// # Safety
/// See [`midlanx_recursive_mutex_lock`].
#[cfg(feature = "recursive-mutex")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_recursive_mutex_unlock(m: *const RawRecursiveMutex) -> i32 {
    code(unsafe { &*m }.unlock())
}

/// See [`Executor::start`]. It lives as long as the process. Returns 0 or the errno.
///
/// # Safety
/// `out` is writable.
#[cfg(feature = "executor")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_executor_start(out: *mut *const Executor, workers: usize, run: Run) -> i32 {
    code(Executor::start(workers, run).map(|e| unsafe { *out = e }))
}

/// # Safety
/// `e` comes from [`midlanx_executor_start`].
#[cfg(feature = "executor")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_executor_push(e: *const Executor, job: *mut c_void) {
    unsafe { &*e }.push(Job(job))
}

/// Runs `job` once `ns` nanoseconds have passed.
///
/// # Safety
/// `e` comes from [`midlanx_executor_start`].
#[cfg(feature = "executor")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_executor_push_after(e: *const Executor, ns: u64, job: *mut c_void) {
    unsafe { &*e }.push_after(ns, Job(job))
}

/// Returns 0 or the errno.
///
/// # Safety
/// `out` is writable.
#[cfg(feature = "executor")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_event_queue_new(out: *mut *mut EventQueue) -> i32 {
    code(EventQueue::new().map(|q| unsafe { *out = Box::into_raw(Box::new(q)) }))
}

/// # Safety
/// `q` comes from [`midlanx_event_queue_new`].
#[cfg(feature = "executor")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_event_queue_push(q: *const EventQueue, job: *mut c_void) {
    unsafe { &*q }.push(Job(job))
}

/// The next job, sleeping until there is one. Always from the same thread.
///
/// # Safety
/// `q` comes from [`midlanx_event_queue_new`].
#[cfg(feature = "executor")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_event_queue_take(q: *const EventQueue) -> *mut c_void {
    unsafe { &*q }.take().0
}

/// See [`EventQueue::wait_fd`]. Returns 0 or the errno.
///
/// # Safety
/// `q` comes from [`midlanx_event_queue_new`], and `fd` stays open until the call.
#[cfg(feature = "executor")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_event_queue_wait_fd(
    q: *const EventQueue,
    fd: i32,
    events: u32,
    call: OnReady,
    context: *mut c_void,
) -> i32 {
    unsafe { code((&*q).wait_fd(crate::BorrowedFd::borrow_raw(fd), events, call, context)) }
}

/// # Safety
/// `q` comes from [`midlanx_event_queue_new`] and nobody uses it again.
#[cfg(feature = "executor")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn midlanx_event_queue_free(q: *mut EventQueue) {
    drop(unsafe { Box::from_raw(q) })
}
