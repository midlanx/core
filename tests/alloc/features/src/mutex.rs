use crate::{check, say};
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use midland_uapi::consts::{EBUSY, EPERM};
use midlanx_core::c_abi::*;
use midlanx_core::errno;
use midlanx_core::recursive_mutex::{RawRecursiveMutex, RecursiveMutex};
use midlanx_core::thread;

const THREADS: usize = 8;
const TURNS: u64 = 50_000;

struct Counter(UnsafeCell<u64>);
unsafe impl Send for Counter {}
unsafe impl Sync for Counter {}
impl Counter {
    /// Not atomic on purpose: two threads at once lose counts. Giving up the CPU in the middle makes sure of it, even
    /// with a single one.
    fn add(&self) {
        let p = self.0.get();
        let n = unsafe { p.read_volatile() };
        if n.is_multiple_of(64) {
            let _ = midland_uapi::owned::sched_yield();
        }
        unsafe { p.write_volatile(n + 1) };
    }
    fn get(&self) -> u64 {
        unsafe { self.0.get().read_volatile() }
    }
}

static M: RecursiveMutex<Counter> = RecursiveMutex::new(Counter(UnsafeCell::new(0)));
static LOOSE: Counter = Counter(UnsafeCell::new(0));
static RAW: RawRecursiveMutex = RawRecursiveMutex::new();

fn all_threads(f: fn()) {
    let v: Vec<_> = (0..THREADS).map(|_| thread::spawn(f).unwrap()).collect();
    for t in v {
        t.join();
    }
}
/// What `f` gives in another thread.
fn elsewhere<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    thread::spawn(f).unwrap().join()
}

pub fn all() {
    say!("== recursive-mutex");
    all_threads(|| {
        for _ in 0..TURNS {
            let a = M.lock();
            let b = M.lock();
            let c = M.try_lock().unwrap();
            drop(a);
            drop(b);
            c.add(); // still one left
        }
    });
    let total = THREADS as u64 * TURNS;
    let n = M.lock().get();
    check(n == total, "8 threads taking it three times each: no count is lost");
    all_threads(|| (0..TURNS).for_each(|_| LOOSE.add()));
    check(LOOSE.get() < total, "control: without the mutex, counts are lost");

    let g = M.lock();
    let g2 = M.lock();
    let free = || elsewhere(|| M.try_lock().is_some());
    let taken = [free(), free()]; // twice: a failed try_lock must not release it
    drop(g);
    let still = free();
    drop(g2);
    check(
        taken == [false, false] && !still && free(),
        "it is free only after the last release",
    );

    let raw = &raw const RAW;
    let r = unsafe {
        [
            midlanx_recursive_mutex_unlock(raw),
            midlanx_recursive_mutex_lock(raw),
            midlanx_recursive_mutex_try_lock(raw),
            elsewhere(|| midlanx_recursive_mutex_try_lock(&RAW)),
            elsewhere(|| midlanx_recursive_mutex_unlock(&RAW)),
            midlanx_recursive_mutex_unlock(raw),
            midlanx_recursive_mutex_unlock(raw),
            midlanx_recursive_mutex_unlock(raw),
        ]
    };
    check(
        r == [EPERM, 0, 0, EBUSY, EPERM, 0, 0, EPERM].map(|e| e as i32) && RAW.unlock() == Err(errno(EPERM)),
        "midlanx_recursive_mutex_*: only the owner releases it, and as many times as it took it",
    );
}
