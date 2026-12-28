//! Runs jobs on a pool of threads, now or after a delay ([`Executor`]), and a queue for a single thread that also waits
//! on fds ([`EventQueue`]). Feature `executor`.
//!
//! A job is an opaque pointer: whoever starts the executor says how to run it. Jobs leave the queue in the order they
//! were pushed; with more than one worker, that is not always the order in which they start. The queues live in the heap and grow as needed; running out of memory aborts, since a lost job would hang
//! whoever waits for it.

use crate::epoll::{Epoll, Event};
use crate::event_fd::EventFd;
use crate::heap::boxed::Box;
use crate::heap::collections::{BinaryHeap, VecDeque};
use crate::heap::vec::Vec;
use crate::sync::{Mutex, futex_wait, futex_wait_until, futex_wake};
use crate::{BorrowedFd, Result, errno, thread, time};
use core::cmp::Reverse;
use core::ffi::{CStr, c_void};
use core::sync::atomic::{AtomicU32, Ordering::SeqCst};
use midland_uapi::consts::{EBUSY, EEXIST, EINVAL, EPOLLIN, EPOLLONESHOT, PR_SET_NAME};
use midland_uapi::raw;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[repr(transparent)]
pub struct Job(pub *mut c_void);

// Moving a job to another thread is what it is for.
unsafe impl Send for Job {}

/// How to run a job. Called from the threads of the pool, several at once.
pub type Run = extern "C" fn(*mut c_void);

struct Jobs {
    list: Mutex<VecDeque<Job>>,
    /// Changes on every push: a sleeper waits for it to stop being what it read.
    pushes: AtomicU32,
    sleepers: AtomicU32,
}

impl Jobs {
    const fn new() -> Jobs {
        Jobs {
            list: Mutex::new(VecDeque::new()),
            pushes: AtomicU32::new(0),
            sleepers: AtomicU32::new(0),
        }
    }

    /// Whether someone may be asleep and has to be woken up.
    fn push(&self, job: Job) -> bool {
        self.list.lock().push_back(job);
        self.pushes.fetch_add(1, SeqCst);
        self.sleepers.load(SeqCst) > 0
    }

    fn pop(&self) -> Option<Job> {
        self.list.lock().pop_front()
    }

    /// The next job, calling `sleep` while there is none. The sleeper is counted before looking again: either it sees
    /// the job, or who pushed it sees the sleeper.
    fn take(&self, mut sleep: impl FnMut(u32)) -> Job {
        loop {
            if let Some(job) = self.pop() {
                return job;
            }
            self.sleepers.fetch_add(1, SeqCst);
            let seen = self.pushes.load(SeqCst);
            let job = self.pop();
            if job.is_none() {
                sleep(seen);
            }
            self.sleepers.fetch_sub(1, SeqCst);
            if let Some(job) = job {
                return job;
            }
        }
    }
}

/// By deadline and, for the same one, by order of arrival.
struct Delays {
    heap: BinaryHeap<Reverse<(u64, u64, Job)>>,
    arrivals: u64,
}

/// The threads live as long as the process, so the executor is `'static`.
pub struct Executor {
    jobs: Jobs,
    delays: Mutex<Delays>,
    /// Changes when the earliest deadline does.
    earlier: AtomicU32,
    /// [`STARTING`] until every thread exists.
    state: AtomicU32,
    run: Run,
}

const STARTING: u32 = 0;
const RUNNING: u32 = 1;
const CANCELLED: u32 = 2;

impl Executor {
    /// Starts `workers` threads that run jobs, and one more for the delays. If one cannot be created, those already
    /// created end and the error comes back.
    pub fn start(workers: usize, run: Run) -> Result<&'static Executor> {
        if workers == 0 {
            return Err(errno(EINVAL));
        }
        let owned = Box::into_raw(Box::new(Executor {
            jobs: Jobs::new(),
            delays: Mutex::new(Delays {
                heap: BinaryHeap::new(),
                arrivals: 0,
            }),
            earlier: AtomicU32::new(0),
            state: AtomicU32::new(STARTING),
            run,
        }));
        // SAFETY: it is freed only below, once no thread uses it.
        let e: &'static Executor = unsafe { &*owned };
        let mut threads = Vec::new();
        let created = (0..=workers).try_for_each(|i| {
            threads.push(thread::spawn(move || e.thread(i == workers))?);
            Ok(())
        });
        e.state.store(if created.is_ok() { RUNNING } else { CANCELLED }, SeqCst);
        futex_wake(&e.state, u32::MAX);
        match created {
            Ok(()) => {
                threads.into_iter().for_each(core::mem::forget);
                Ok(e)
            }
            Err(error) => {
                threads.into_iter().for_each(|t| t.join());
                // SAFETY: from `Box::into_raw`, and its threads have ended.
                drop(unsafe { Box::from_raw(owned) });
                Err(error)
            }
        }
    }

    fn thread(&self, delays: bool) {
        while self.state.load(SeqCst) == STARTING {
            futex_wait(&self.state, STARTING);
        }
        if self.state.load(SeqCst) == CANCELLED {
            return;
        }
        if delays { self.watch_delays() } else { self.work() }
    }

    pub fn push(&self, job: Job) {
        if self.jobs.push(job) {
            futex_wake(&self.jobs.pushes, 1);
        }
    }

    /// Runs `job` once `ns` nanoseconds have passed, never before.
    pub fn push_after(&self, ns: u64, job: Job) {
        let deadline = time::monotonic_ns().saturating_add(ns);
        let first = {
            let mut d = self.delays.lock();
            let n = d.arrivals;
            d.arrivals += 1;
            d.heap.push(Reverse((deadline, n, job)));
            d.heap.peek().is_some_and(|Reverse(x)| x.1 == n)
        };
        if first {
            self.earlier.fetch_add(1, SeqCst);
            futex_wake(&self.earlier, 1);
        }
    }

    fn work(&self) {
        name_thread(c"midlanx-worker");
        loop {
            let job = self.jobs.take(|seen| futex_wait(&self.jobs.pushes, seen));
            (self.run)(job.0);
        }
    }

    fn watch_delays(&self) {
        name_thread(c"midlanx-delays");
        loop {
            let seen = self.earlier.load(SeqCst);
            let next = self.due();
            let _ = futex_wait_until(&self.earlier, seen, next);
        }
    }

    /// Pushes what is due and returns the next deadline.
    fn due(&self) -> Option<u64> {
        loop {
            let job = {
                let mut d = self.delays.lock();
                let Reverse((deadline, _, job)) = *d.heap.peek()?;
                if deadline > time::monotonic_ns() {
                    return Some(deadline);
                }
                d.heap.pop();
                job
            };
            self.push(job);
        }
    }
}

/// Called once, in the thread that drains the queue, with the epoll events that `fd` had.
pub type OnReady = extern "C" fn(*mut c_void, u32);

#[derive(Clone, Copy)]
struct Wait {
    fd: i32,
    call: OnReady,
    context: Job,
}

/// Any thread pushes; a single one takes, and while there is nothing to take it waits on the fds.
pub struct EventQueue {
    jobs: Jobs,
    epoll: Epoll,
    wake: EventFd,
    waits: Mutex<Vec<Option<Wait>>>,
}

/// The epoll token of `wake`. Those of the fds are their position in `waits`.
const WAKE: u64 = u64::MAX;

impl EventQueue {
    pub fn new() -> Result<EventQueue> {
        let q = EventQueue {
            jobs: Jobs::new(),
            epoll: Epoll::new()?,
            wake: EventFd::new()?,
            waits: Mutex::new(Vec::new()),
        };
        q.epoll.add(q.wake.as_fd(), EPOLLIN, WAKE)?;
        Ok(q)
    }

    pub fn push(&self, job: Job) {
        if self.jobs.push(job) {
            // Stays readable until it is read, so the wake-up is never lost.
            self.wake.signal(1).expect("EventQueue: eventfd");
        }
    }

    /// The next job, sleeping until there is one. Meanwhile it makes the calls of [`EventQueue::wait_fd`].
    pub fn take(&self) -> Job {
        self.jobs.take(|_| {
            let mut events = [Event { events: 0, data: 0 }; 16];
            let n = self.epoll.wait(&mut events, -1).expect("EventQueue: epoll_wait");
            for e in &events[..n] {
                let (token, events) = (e.data, e.events);
                if token == WAKE {
                    self.wake.take().expect("EventQueue: eventfd");
                    continue;
                }
                let wait = self.waits.lock()[token as usize].take();
                if let Some(w) = wait {
                    (w.call)(w.context.0, events);
                }
            }
        })
    }

    /// Calls `call(context, events)` once, when `fd` has any of `events` (`EPOLLIN`…). No thread is blocked for it.
    /// One wait per fd at a time: `EBUSY` if there is one. `fd` has to stay open until the call.
    pub fn wait_fd(&self, fd: BorrowedFd<'_>, events: u32, call: OnReady, context: *mut c_void) -> Result<()> {
        let mut waits = self.waits.lock();
        if waits.iter().flatten().any(|w| w.fd == fd.as_raw()) {
            return Err(errno(EBUSY));
        }
        let i = waits.iter().position(Option::is_none).unwrap_or_else(|| {
            waits.push(None);
            waits.len() - 1
        });
        // Under the lock: the event can arrive before `epoll_ctl` returns.
        let events = events | EPOLLONESHOT;
        match self.epoll.add(fd, events, i as u64) {
            // It fired before and is still there, disarmed.
            Err(e) if e == errno(EEXIST) => self.epoll.modify(fd, events, i as u64)?,
            r => r?,
        }
        waits[i] = Some(Wait {
            fd: fd.as_raw(),
            call,
            context: Job(context),
        });
        Ok(())
    }
}

/// At most 15 bytes: the kernel cuts the rest.
fn name_thread(name: &CStr) {
    unsafe { raw::prctl(PR_SET_NAME as i32, name.as_ptr() as u64, 0, 0, 0) };
}
