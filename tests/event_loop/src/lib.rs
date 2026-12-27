//! #18: el bucle de eventos de una app sobre `midlanx-core`, contra el kernel real.
//!
//! Un `Epoll` que junta las dos fuentes de una app: el `EventFd` del ritmo de frames (ADR 0003
//! §4) y un `InputDevice` (un teclado virtual de uinput, tomado con grab para no tocar la
//! consola). Prueba que el bucle despacha cada una por su token, que varias señales de frame se
//! juntan en una lectura, y mide:
//!  - el costo de una vuelta del bucle en el mismo thread (signal → epoll_wait vuelve → take): el
//!    piso, sin cambio de contexto. La latencia entre threads la mide `tests/input/loop_bench.c`
//!    (esta prueba va sin threads: "la capa Rust no crea threads" es una propuesta del ADR 0003,
//!    no decidida, RFC 0001 §4);
//!  - la CPU que gasta el thread bloqueado 1 s en `epoll_wait` sin eventos.
//!
//! Sale 0 si pasa, 77 si no hay `/dev/uinput` o permiso, 1 si algo falla.
#![no_std]

extern crate midlanx_core;

use core::fmt::Write;
use midland_uapi::consts::*;
use midland_uapi::raw;
use midland_uapi::types::input_id;
use midlanx_core::epoll::{Epoll, Event};
use midlanx_core::event_fd::EventFd;
use midlanx_core::input::{InputDevice, InputState};
use midlanx_core::time::{monotonic_us, sleep_ms, thread_cpu_ns};
use midlanx_core::uinput::{Builder, VirtualDevice};
use midlanx_core::{Errno, errno};

/// Empieza con "midland-input-test": input_probe lo ignora (#5).
const DEV_NAME: &[u8] = b"midland-input-test-loop";
const DEADLINE_US: u64 = 2_000_000;
const FRAME: u64 = 1;
const INPUT: u64 = 2;
const ITERS: usize = 10_000;

struct Out;

impl Write for Out {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let mut b = s.as_bytes();
        while !b.is_empty() {
            let n = unsafe { raw::write(1, b.as_ptr(), b.len() as u64) };
            if n == -(EINTR as isize) {
                continue;
            }
            if n <= 0 {
                return Err(core::fmt::Error);
            }
            b = &b[n as usize..];
        }
        Ok(())
    }
}

macro_rules! outln {
    ($($a:tt)*) => {{ let _ = writeln!(Out, $($a)*); }};
}

macro_rules! require {
    ($c:expr, $($a:tt)*) => {
        if !($c) {
            let _ = write!(Out, "FALLA {}:{}: ", file!(), line!());
            outln!($($a)*);
            return 1;
        }
    };
}

macro_rules! tri {
    ($e:expr, $($a:tt)*) => {
        match $e {
            Ok(v) => v,
            Err(e) => {
                let _ = write!(Out, "FALLA {}:{}: ", file!(), line!());
                let _ = write!(Out, $($a)*);
                outln!(": {}", En(e));
                return 1;
            }
        }
    };
}

struct En(Errno);

impl core::fmt::Display for En {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let n = match self.0.0 as u32 {
            EPERM => "EPERM",
            ENOENT => "ENOENT",
            EBADF => "EBADF",
            EACCES => "EACCES",
            ENODEV => "ENODEV",
            EINVAL => "EINVAL",
            ENOTTY => "ENOTTY",
            _ => "?",
        };
        write!(f, "errno {} ({n})", self.0.0)
    }
}

fn open_event_node(ud: &VirtualDevice, deadline: u64) -> midlanx_core::Result<InputDevice> {
    let mut buf = [0u8; 64];
    loop {
        match ud.event_node(&mut buf) {
            Ok(path) => {
                // ENOENT: devtmpfs todavía no creó el nodo. EACCES/EPERM: el ACL no llegó.
                match InputDevice::open(path) {
                    Err(e) if e == errno(ENOENT) || e == errno(EACCES) || e == errno(EPERM) => {
                        if monotonic_us() >= deadline {
                            return Err(e);
                        }
                    }
                    r => return r,
                }
            }
            // sysfs lo crea de forma asíncrona.
            Err(e) if e == errno(ENOENT) => {
                if monotonic_us() >= deadline {
                    return Err(errno(ETIMEDOUT));
                }
            }
            Err(e) => return Err(e),
        }
        sleep_ms(10);
    }
}

fn report(ud: &VirtualDevice, ty: u32, code: u32, value: i32) -> midlanx_core::Result<()> {
    ud.emit(ty, code, value)?;
    ud.emit(EV_SYN, SYN_REPORT, 0)
}

fn keyboard() -> midlanx_core::Result<VirtualDevice> {
    let b = Builder::open()?;
    b.event(EV_SYN)?.event(EV_KEY)?;
    for k in 1..=31 {
        b.key(k)?;
    }
    b.create(
        DEV_NAME,
        input_id {
            bustype: BUS_VIRTUAL as u16,
            vendor: 0x1234,
            product: 0x567a,
            version: 1,
        },
    )
}

fn pct(v: &[u64], p: usize) -> u64 {
    v[(v.len() * p / 100).min(v.len() - 1)]
}

fn run() -> i32 {
    let ud = match keyboard() {
        Ok(u) => u,
        Err(e) if e == errno(EACCES) || e == errno(EPERM) || e == errno(ENOENT) => {
            outln!(
                "SKIP: no se puede usar /dev/uinput ({}): hace falta para la fuente de input",
                En(e)
            );
            return 77;
        }
        Err(e) => {
            outln!("FALLA: crear el teclado virtual: {}", En(e));
            return 1;
        }
    };
    let mut dev = match open_event_node(&ud, monotonic_us() + DEADLINE_US) {
        Ok(d) => d,
        Err(e) if e == errno(EACCES) || e == errno(EPERM) => {
            outln!("SKIP: sin permiso sobre el nodo del teclado virtual ({})", En(e));
            return 77;
        }
        Err(e) => {
            outln!("FALLA: abrir el nodo del teclado virtual: {}", En(e));
            return 1;
        }
    };
    let mut grab = tri!(
        dev.grab().map_err(|f| f.errno),
        "EVIOCGRAB (sin grab no se inyecta: tocaría la consola)"
    );
    let mut st = InputState::default();

    let frame = tri!(EventFd::new(), "eventfd2");
    let ep = tri!(Epoll::new(), "epoll_create1");
    tri!(ep.add(frame.as_fd(), EPOLLIN, FRAME), "epoll_ctl(frame)");
    tri!(ep.add(grab.as_fd(), EPOLLIN, INPUT), "epoll_ctl(input)");
    let mut evs = [Event { events: 0, data: 0 }; 4];

    // 1. Despacho por token: un frame y una tecla, en el mismo bucle.
    tri!(frame.signal(1), "signal");
    tri!(report(&ud, EV_KEY, KEY_A, 1), "emit KEY_A");
    tri!(report(&ud, EV_KEY, KEY_A, 0), "emit KEY_A suelta");
    let (mut frames, mut keys) = (0u64, 0u32);
    let t_end = monotonic_us() + DEADLINE_US;
    while (frames == 0 || keys < 2) && monotonic_us() < t_end {
        let n = tri!(ep.wait(&mut evs, 100), "epoll_wait");
        for ev in &evs[..n] {
            match ev.data {
                FRAME => frames += tri!(frame.take(), "take").unwrap_or(0),
                INPUT => {
                    tri!(grab.pump(&mut st), "pump");
                    while st.next_key().is_some() {
                        keys += 1;
                    }
                }
                t => {
                    outln!("FALLA: token desconocido {t}");
                    return 1;
                }
            }
        }
    }
    require!(
        frames == 1 && keys == 2,
        "despacho: {frames} frames y {keys} teclas, esperaba 1 y 2"
    );
    outln!("despacho por token: 1 frame (eventfd) y 2 transiciones de tecla (evdev) en el mismo epoll: ok");

    // 2. Las señales se juntan: tres antes de mirar, una sola lectura que vale 3.
    for _ in 0..3 {
        tri!(frame.signal(1), "signal");
    }
    let n = tri!(ep.wait(&mut evs, 100), "epoll_wait");
    require!(n == 1 && evs[0].data == FRAME, "tres señales: {n} eventos");
    require!(
        tri!(frame.take(), "take") == Some(3),
        "tres señales no se juntaron en 3"
    );
    require!(tri!(frame.take(), "take").is_none(), "take después de leer no dio None");
    outln!("tres señales antes de mirar: una lectura de 3, después nada: ok");

    // 3. Una vuelta del bucle en el mismo thread: signal → epoll_wait vuelve → take.
    let mut lat = [0u64; ITERS];
    for l in lat.iter_mut() {
        let t0 = monotonic_us();
        tri!(frame.signal(1), "signal");
        let n = tri!(ep.wait(&mut evs, -1), "epoll_wait");
        require!(n == 1 && evs[0].data == FRAME, "vuelta: {n} eventos");
        tri!(frame.take(), "take");
        *l = monotonic_us() - t0;
    }
    lat.sort_unstable();
    outln!(
        "vuelta del bucle en el mismo thread ({ITERS}): p50 {} us, p99 {} us, max {} us (piso: sin cambio de contexto)",
        pct(&lat, 50),
        pct(&lat, 99),
        lat[ITERS - 1]
    );

    // 4. Reposo: 1 s en epoll_wait sin eventos.
    let (c0, w0) = (thread_cpu_ns(), monotonic_us());
    let n = tri!(ep.wait(&mut evs, 1000), "epoll_wait en reposo");
    let (c1, w1) = (thread_cpu_ns(), monotonic_us());
    require!(n == 0, "en reposo llegaron {n} eventos");
    outln!(
        "reposo: {} us de CPU en {} ms bloqueado en epoll_wait",
        (c1 - c0) / 1000,
        (w1 - w0) / 1000
    );

    drop(grab);
    outln!("event_loop: OK");
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn main(_argc: i32, _argv: *const *const u8) -> i32 {
    run()
}
