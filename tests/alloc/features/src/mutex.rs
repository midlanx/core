use crate::{check, say};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering::*};
use midland_uapi::consts::{EBUSY, EPERM};
use midlanx_core::c_abi::*;
use midlanx_core::errno;
use midlanx_core::recursive_mutex::{RawRecursiveMutex, RecursiveMutex};
use midlanx_core::thread;

const THREADS: usize = 8;
const TURNS: u64 = 50_000;

struct Counter(AtomicU64);
impl Counter {
    /// In two steps on purpose: two threads at once lose counts.
    fn add(&self, between: impl FnOnce(u64)) {
        let n = self.0.load(Relaxed);
        between(n);
        self.0.store(n + 1, Relaxed);
    }
    fn get(&self) -> u64 {
        self.0.load(Relaxed)
    }
}

static M: RecursiveMutex<Counter> = RecursiveMutex::new(Counter(AtomicU64::new(0)));
static LOOSE: Counter = Counter(AtomicU64::new(0));
static RAW: RawRecursiveMutex = RawRecursiveMutex::new();

fn give_up_the_cpu() {
    let _ = midland_uapi::owned::sched_yield();
}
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
            // Still one left.
            c.add(|n| {
                if n.is_multiple_of(64) {
                    give_up_the_cpu();
                }
            });
        }
    });
    let total = THREADS as u64 * TURNS;
    let n = M.lock().get();
    check(n == total, "8 threads taking it three times each: no count is lost");
    // All of them read before any of them writes: at least that turn counts once.
    all_threads(|| {
        static READ: AtomicUsize = AtomicUsize::new(0);
        LOOSE.add(|_| {
            READ.fetch_add(1, SeqCst);
            while READ.load(SeqCst) < THREADS {
                give_up_the_cpu();
            }
        });
        (1..TURNS).for_each(|_| LOOSE.add(|_| {}));
    });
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
