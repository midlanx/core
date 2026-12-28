//! A mutex that its owner can take again (feature `recursive-mutex`). Each `lock` needs its own `unlock`.

use crate::sync::{futex_wait, futex_wake};
use crate::{Result, errno, thread};
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ops::Deref;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering::*};
use midland_uapi::consts::{EAGAIN, EPERM};

const FREE: u32 = 0;
const TAKEN: u32 = 1;
const CONTENDED: u32 = 2;

/// Without data nor guard, for C. All zeros is a free mutex.
#[repr(C)]
pub struct RawRecursiveMutex {
    state: AtomicU32,
    /// Only the owner touches it.
    count: UnsafeCell<u32>,
    /// The owner's thread pointer: unique while the thread lives, no syscall, and the same after a `fork`.
    owner: AtomicUsize,
}

unsafe impl Send for RawRecursiveMutex {}
unsafe impl Sync for RawRecursiveMutex {}

impl Default for RawRecursiveMutex {
    fn default() -> Self {
        Self::new()
    }
}

impl RawRecursiveMutex {
    pub const fn new() -> Self {
        RawRecursiveMutex {
            state: AtomicU32::new(FREE),
            count: UnsafeCell::new(0),
            owner: AtomicUsize::new(0),
        }
    }

    /// `EAGAIN` if the owner already took it `u32::MAX` times.
    pub fn lock(&self) -> Result<()> {
        if self.is_mine() {
            return self.again();
        }
        if !self.take() {
            while self.state.swap(CONTENDED, Acquire) != FREE {
                futex_wait(&self.state, CONTENDED);
            }
        }
        self.own();
        Ok(())
    }

    /// `false` if another thread has it.
    pub fn try_lock(&self) -> Result<bool> {
        if self.is_mine() {
            return self.again().map(|_| true);
        }
        let taken = self.take();
        if taken {
            self.own();
        }
        Ok(taken)
    }

    /// `EPERM` if the calling thread is not the owner.
    pub fn unlock(&self) -> Result<()> {
        if !self.is_mine() {
            return Err(errno(EPERM));
        }
        // SAFETY: only the owner gets here.
        let count = unsafe { &mut *self.count.get() };
        *count -= 1;
        if *count == 0 {
            self.owner.store(0, Relaxed);
            if self.state.swap(FREE, Release) == CONTENDED {
                futex_wake(&self.state, 1);
            }
        }
        Ok(())
    }

    /// Relaxed is enough: only this thread writes its own identity, so it cannot read a stale match.
    fn is_mine(&self) -> bool {
        self.owner.load(Relaxed) == thread::current() as usize
    }

    fn take(&self) -> bool {
        self.state.compare_exchange(FREE, TAKEN, Acquire, Relaxed).is_ok()
    }

    fn own(&self) {
        self.owner.store(thread::current() as usize, Relaxed);
        // SAFETY: this thread just took it.
        unsafe { *self.count.get() = 1 };
    }

    fn again(&self) -> Result<()> {
        // SAFETY: only the owner gets here.
        let count = unsafe { &mut *self.count.get() };
        *count = count.checked_add(1).ok_or(errno(EAGAIN))?;
        Ok(())
    }
}

/// The guard only gives `&T`: its owner can hold several at once.
pub struct RecursiveMutex<T> {
    raw: RawRecursiveMutex,
    data: T,
}

unsafe impl<T: Send> Sync for RecursiveMutex<T> {}

impl<T> RecursiveMutex<T> {
    pub const fn new(data: T) -> Self {
        RecursiveMutex {
            raw: RawRecursiveMutex::new(),
            data,
        }
    }

    /// Panics if the owner already took it `u32::MAX` times.
    pub fn lock(&self) -> RecursiveMutexGuard<'_, T> {
        self.raw.lock().expect("RecursiveMutex: too many locks");
        RecursiveMutexGuard {
            m: self,
            _not_send: PhantomData,
        }
    }

    pub fn try_lock(&self) -> Option<RecursiveMutexGuard<'_, T>> {
        self.raw
            .try_lock()
            .expect("RecursiveMutex: too many locks")
            .then(|| RecursiveMutexGuard {
                m: self,
                _not_send: PhantomData,
            })
    }
}

/// Stays in the thread that took the mutex: only the owner can release it.
pub struct RecursiveMutexGuard<'a, T> {
    m: &'a RecursiveMutex<T>,
    _not_send: PhantomData<*const ()>,
}

impl<T> Deref for RecursiveMutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.m.data
    }
}

impl<T> Drop for RecursiveMutexGuard<'_, T> {
    fn drop(&mut self) {
        let r = self.m.raw.unlock();
        debug_assert!(r.is_ok());
    }
}
