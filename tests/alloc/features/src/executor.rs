use crate::{check, say};
use alloc::vec::Vec;
use core::ffi::c_void;
use core::ptr::{null, null_mut};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use midland_uapi::consts::*;
use midlanx_core::c_abi::*;
use midlanx_core::errno;
use midlanx_core::event_fd::EventFd;
use midlanx_core::executor::{EventQueue, Executor, Job};
use midlanx_core::sync::Mutex;
use midlanx_core::{thread, time};

static DONE: AtomicUsize = AtomicUsize::new(0);
static ORDER: Mutex<Vec<(usize, u64)>> = Mutex::new(Vec::new());
static PUSHED: AtomicU64 = AtomicU64::new(0);

/// Waits up to `ms`. Nothing here should take that long: it is what tells a hang from a slow machine.
fn wait_for(ms: u64, f: impl Fn() -> bool) -> bool {
    let end = time::monotonic_ns() + ms * 1_000_000;
    while !f() {
        if time::monotonic_ns() > end {
            return false;
        }
        time::sleep_ms(1);
    }
    true
}

extern "C" fn count(_: *mut c_void) {
    DONE.fetch_add(1, SeqCst);
}
extern "C" fn note(job: *mut c_void) {
    ORDER.lock().push((job as usize, time::monotonic_ns()));
}
fn job(n: usize) -> Job {
    Job(n as *mut c_void)
}

pub fn all() {
    say!("== executor");
    check(
        Executor::start(0, count).err() == Some(errno(EINVAL)),
        "EINVAL without threads",
    );
    pool();
    order_and_delays();
    queue();
    ping_pong();
    from_c();
}

fn pool() {
    let e = Executor::start(4, count).unwrap();
    let v: Vec<_> = (0..8)
        .map(|_| thread::spawn(move || (0..50_000).for_each(|n| e.push(job(n)))).unwrap())
        .collect();
    for t in v {
        t.join();
    }
    check(
        wait_for(20_000, || DONE.load(SeqCst) >= 400_000) && DONE.load(SeqCst) == 400_000,
        "400000 jobs from 8 threads to 4: each one runs once",
    );
    // One at a time, so that the pool is asleep at every push.
    let mut lost = 0;
    for i in 0..5_000 {
        e.push(job(i));
        let n = 400_001 + i;
        let end = time::monotonic_ns() + 5_000_000_000;
        while DONE.load(SeqCst) < n {
            if time::monotonic_ns() > end {
                lost += 1;
                break;
            }
            core::hint::spin_loop();
        }
    }
    check(lost == 0, "5000 jobs to a sleeping pool: no wake-up is lost");
}

fn order_and_delays() {
    let e = Executor::start(1, note).unwrap();
    (0..10_000).for_each(|n| e.push(job(n)));
    let all = wait_for(10_000, || ORDER.lock().len() == 10_000);
    let sorted = ORDER.lock().iter().map(|x| x.0).eq(0..10_000);
    check(all && sorted, "with one thread, the jobs run in order");

    ORDER.lock().clear();
    let start = time::monotonic_ns();
    let ms = [60, 20, 40, 20, 0, 22, 80]; // some earlier than what is being waited for, and two almost together
    ms.iter().for_each(|&n| e.push_after(n * 1_000_000, job(n as usize)));
    e.push_after(u64::MAX, job(999)); // never
    let all = wait_for(10_000, || ORDER.lock().len() == 7);
    let got = ORDER.lock().clone();
    let order: Vec<_> = got.iter().map(|x| x.0).collect();
    let early = got.iter().filter(|x| x.1 < start + x.0 as u64 * 1_000_000).count();
    let late = got
        .iter()
        .map(|x| (x.1 - start) / 1000 - x.0 as u64 * 1000)
        .max()
        .unwrap_or(0);
    say!("      the latest delay ran {late} us after its time");
    check(
        all && order == [0, 20, 20, 22, 40, 60, 80] && early == 0,
        "the delays run by deadline, and never before it",
    );
}

struct Ready(AtomicU32, AtomicU32, AtomicU32);
extern "C" fn ready(r: *mut c_void, events: u32) {
    let r = unsafe { &*(r as *const Ready) };
    r.0.fetch_add(1, SeqCst);
    r.1.store(events, SeqCst);
    r.2.store(unsafe { midland_uapi::raw::gettid() } as u32, SeqCst);
}

fn queue() {
    static Q: Mutex<Option<&'static EventQueue>> = Mutex::new(None);
    let q: &'static EventQueue = alloc::boxed::Box::leak(alloc::boxed::Box::new(EventQueue::new().unwrap()));
    *Q.lock() = Some(q);
    (1..=100).for_each(|n| q.push(job(n)));
    check((1..=100).all(|n| q.take() == job(n)), "EventQueue: in order");

    let fd = EventFd::new().unwrap();
    let r = Ready(AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0));
    let ctx = &raw const r as *mut c_void;
    q.wait_fd(fd.as_fd(), EPOLLIN, ready, ctx).unwrap();
    let busy = q.wait_fd(fd.as_fd(), EPOLLIN, ready, ctx) == Err(errno(EBUSY));
    let raw = fd.as_fd().as_raw();
    let mut calls = Vec::new();
    for n in 1..=3 {
        // The fd first and the job later: `take` makes the call while it waits for the job.
        let t = thread::spawn(move || {
            time::sleep_ms(5);
            let fd = unsafe { midland_uapi::fd::BorrowedFd::borrow_raw(raw) };
            let one = 1u64;
            unsafe { midland_uapi::raw::write(fd.as_raw() as u32, (&raw const one).cast(), 8) };
            time::sleep_ms(5);
            Q.lock().unwrap().push(job(n));
        })
        .unwrap();
        assert!(q.take() == job(n));
        t.join();
        calls.push(r.0.load(SeqCst));
        if n == 1 {
            continue; // not armed again: the second write must not call
        }
        fd.take().unwrap();
        if n == 2 {
            q.wait_fd(fd.as_fd(), EPOLLIN, ready, ctx).unwrap();
        }
    }
    check(
        busy && calls == [1, 1, 2] && r.1.load(SeqCst) == EPOLLIN && r.2.load(SeqCst) == thread::current_tid(),
        "EventQueue: an fd calls once per wait, in the thread that takes",
    );
    let bad = unsafe { midland_uapi::fd::BorrowedFd::borrow_raw(12345) };
    check(
        (0..3).all(|_| q.wait_fd(bad, EPOLLIN, ready, ctx) == Err(errno(EBADF))),
        "EventQueue: an fd that is not open is EBADF, and leaves no wait behind",
    );
}

/// A job bounces between the pool and the queue: both sleep all the time, and one lost wake-up hangs it.
fn ping_pong() {
    static Q: Mutex<Option<&'static EventQueue>> = Mutex::new(None);
    static STOP: AtomicBool = AtomicBool::new(false);
    extern "C" fn back(j: *mut c_void) {
        let q = Q.lock().unwrap();
        q.push(Job(j));
    }
    let q: &'static EventQueue = alloc::boxed::Box::leak(alloc::boxed::Box::new(EventQueue::new().unwrap()));
    *Q.lock() = Some(q);
    let e = Executor::start(2, back).unwrap();
    let watch = thread::spawn(|| {
        let mut last = u64::MAX;
        while !STOP.load(SeqCst) {
            let n = PUSHED.load(SeqCst);
            assert!(n != last, "EventQueue: hung after {n} turns");
            last = n;
            (0..500)
                .take_while(|_| !STOP.load(SeqCst))
                .for_each(|_| time::sleep_ms(10));
        }
    })
    .unwrap();
    let mut good = 0;
    for n in 1..=50_000 {
        e.push(job(n));
        good += (q.take() == job(n)) as usize;
        PUSHED.fetch_add(1, SeqCst);
    }
    STOP.store(true, SeqCst);
    watch.join();
    check(good == 50_000, "50000 round trips between the pool and the queue");
}

fn from_c() {
    DONE.store(0, SeqCst);
    let ok = unsafe {
        let (mut e, mut q) = (null(), null_mut());
        assert_eq!(midlanx_executor_start(&mut e, 2, count), 0);
        assert_eq!(midlanx_event_queue_new(&mut q), 0);
        midlanx_executor_push(e, null_mut());
        midlanx_executor_push_after(e, 1_000_000, null_mut());
        midlanx_event_queue_push(q, 7 as *mut c_void);
        let took = midlanx_event_queue_take(q) as usize == 7;
        let bad = midlanx_event_queue_wait_fd(q, 12345, EPOLLIN, ready, null_mut()) == EBADF as i32;
        midlanx_event_queue_free(q);
        took && bad && wait_for(5_000, || DONE.load(SeqCst) == 2)
    };
    check(ok, "midlanx_executor_* and midlanx_event_queue_*: the same from C");
}
