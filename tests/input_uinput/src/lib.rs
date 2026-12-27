//! Oráculo (b), ADR 0003 §6: `tests/input/input_uinput.c` portada a Rust sobre `midlanx-core`.
//!
//! Ida y vuelta por un dispositivo virtual, contra el kernel real: se crea un teclado+mouse con
//! `/dev/uinput`, se le inyectan eventos y se leen por su nodo `/dev/input/eventN` con
//! `InputDevice`. Cubre lo que `input_decode` no puede: el kernel de verdad (timestamps
//! `CLOCK_MONOTONIC`, `EVIOCGRAB`, `SYN_DROPPED` por desborde, `EVIOCGKEY`) y mide la latencia
//! `write()` -> `pump()`. También: un "Power Button" virtual no se clasifica como teclado, `wait`
//! ve un teclado que aparece tarde y `pump` da ENODEV al desenchufar.
//!
//! Sale 0 si todo pasa, 77 (SKIP) si no hay `/dev/uinput` o permisos, 1 si falla.
//!
//! Diferencias con la de C, a propósito (ADR 0003 §6, la capa Rust no crea threads):
//!  - El dispositivo "que aparece tarde" se crea sin thread; ver `late_device`.
//!  - `report()` son dos `write` (evento y `SYN_REPORT`) en vez de uno de dos eventos: el
//!    `VirtualDevice` inyecta de a uno. El kernel entrega el mismo reporte.
//!  - "Desenchufar": en vez de `poll`, `Epoll` (el manifiesto no trae `poll`).
//!  - Limpieza: no hay `goto out`; cada recurso tiene dueño y se suelta al salir de `run`
//!    (destruir el dispositivo virtual es cerrar su fd).
#![no_std]

extern crate midlanx_core;

use core::fmt::Write;
use midland_uapi::consts::*;
use midland_uapi::types::input_id;
use midland_uapi::{owned, raw};
use midlanx_core::epoll::{Epoll, Event};
use midlanx_core::inotify::Inotify;
use midlanx_core::input::{Caps, InputDevice, InputState, Kinds, classify, decode::bit, wait};
use midlanx_core::time::{monotonic_us, sleep_ms};
use midlanx_core::uinput::{Builder, VirtualDevice};
use midlanx_core::{Errno, errno};

const DEV_NAME: &[u8] = b"midland-input-test";
const POWER_NAME: &[u8] = b"midland-input-test-power";
const LATE_NAME: &[u8] = b"midland-input-test-late";
const DEADLINE_US: u64 = 2_000_000;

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

/// Falla fuerte: imprime y sale de `run` con 1 (los dueños sueltan todo al salir).
macro_rules! require {
    ($c:expr, $($a:tt)*) => {
        if !($c) {
            let _ = write!(Out, "FALLA {}:{}: ", file!(), line!());
            outln!($($a)*);
            return 1;
        }
    };
}

/// Un `Result` que tiene que ser `Ok`.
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

/// Un errno para imprimir: número y, si lo conocemos, el nombre.
struct En(Errno);

impl core::fmt::Display for En {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let n = match self.0.0 as u32 {
            EPERM => "EPERM",
            ENOENT => "ENOENT",
            EIO => "EIO",
            EACCES => "EACCES",
            ENODEV => "ENODEV",
            EINVAL => "EINVAL",
            ETIMEDOUT => "ETIMEDOUT",
            _ => "?",
        };
        write!(f, "errno {} ({n})", self.0.0)
    }
}

fn s(b: &[u8]) -> &str {
    core::str::from_utf8(b).unwrap_or("?")
}

fn id(product: u16) -> input_id {
    input_id {
        bustype: BUS_VIRTUAL as u16,
        vendor: 0x1234,
        product,
        version: 1,
    }
}

/// Un reporte completo: un evento y su `SYN_REPORT`.
fn report(ud: &VirtualDevice, ty: u32, code: u32, value: i32) -> midlanx_core::Result<()> {
    ud.emit(ty, code, value)?;
    ud.emit(EV_SYN, SYN_REPORT, 0)
}

/// Espera (epoll + pump) hasta que `st.reports` llegue a `reports` o venza el plazo. `false` si
/// venció.
fn pump_until(dev: &mut InputDevice, ep: &Epoll, st: &mut InputState, reports: u64, deadline: u64) -> bool {
    let mut evs = [Event { events: 0, data: 0 }; 1];
    while st.reports < reports {
        let t = monotonic_us();
        if t >= deadline {
            return false;
        }
        match ep.wait(&mut evs, ((deadline - t).div_ceil(1000)).min(i32::MAX as u64) as i32) {
            Ok(0) => {}
            Ok(_) => {
                if dev.pump(st).is_err() {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    true
}

/// Teclado+mouse con rueda: teclas 1..31 (lo que `classify` pide para un teclado), flechas, `A`
/// y tres botones.
/// Los dispositivos que crea esta prueba, por su nombre de sysfs (`inputN`). Antes de salir se
/// espera a que el kernel los saque: si no, una prueba que corre después (`input_probe`) los vería
/// como si fueran hardware. La prueba no crea threads, así que alcanza con un `Cell`.
struct Created {
    names: core::cell::UnsafeCell<[[u8; 64]; 8]>,
    n: core::cell::Cell<usize>,
}
// SAFETY: un solo thread (la capa Rust no crea threads; ver `late_device`).
unsafe impl Sync for Created {}
static CREATED: Created = Created {
    names: core::cell::UnsafeCell::new([[0; 64]; 8]),
    n: core::cell::Cell::new(0),
};

fn record(r: midlanx_core::Result<VirtualDevice>) -> midlanx_core::Result<VirtualDevice> {
    if let Ok(ud) = &r {
        let i = CREATED.n.get();
        if i < 8 {
            // SAFETY: un solo thread, y nadie más tiene una referencia a `names`.
            let slot = unsafe { &mut (*CREATED.names.get())[i] };
            let mut b = [0u8; 64];
            if let Ok(sys) = ud.sysname(&mut b) {
                slot[..sys.len()].copy_from_slice(sys);
            }
        }
        CREATED.n.set(i + 1);
    }
    r
}

/// Espera hasta `deadline` a que no quede ninguno en sysfs. Devuelve cuántos quedan.
fn wait_created_gone(deadline: u64) -> usize {
    loop {
        let mut left = 0;
        // SAFETY: un solo thread; sólo lectura.
        let names = unsafe { &*CREATED.names.get() };
        for name in &names[..CREATED.n.get().min(8)] {
            let len = name.iter().position(|&c| c == 0).unwrap_or(0);
            if len == 0 {
                continue;
            }
            let pre = b"/sys/devices/virtual/input/";
            let mut p = [0u8; 128];
            p[..pre.len()].copy_from_slice(pre);
            p[pre.len()..pre.len() + len].copy_from_slice(&name[..len]);
            let Ok(path) = core::ffi::CStr::from_bytes_until_nul(&p) else {
                continue;
            };
            if owned::openat(AT_FDCWD, path, (O_RDONLY | O_DIRECTORY | O_CLOEXEC) as i32, 0).is_ok() {
                left += 1;
            }
        }
        if left == 0 || monotonic_us() >= deadline {
            return left;
        }
        sleep_ms(10);
    }
}

fn setup_device() -> midlanx_core::Result<VirtualDevice> {
    let b = Builder::open()?;
    b.event(EV_SYN)?.event(EV_KEY)?.event(EV_REL)?;
    for k in 1..=31 {
        b.key(k)?;
    }
    for k in [
        KEY_UP, KEY_DOWN, KEY_LEFT, KEY_RIGHT, KEY_A, BTN_LEFT, BTN_RIGHT, BTN_MIDDLE,
    ] {
        b.key(k)?;
    }
    b.rel(REL_X)?.rel(REL_Y)?.rel(REL_WHEEL)?;
    record(b.create(DEV_NAME, id(0x5678)))
}

/// Un dispositivo sólo de teclas `first..=last`, para clasificarlo sin mouse (teclado de verdad
/// con 1..31; el "Power Button" real tiene sólo `KEY_POWER`).
fn setup_keys(name: &[u8], first: u32, last: u32) -> midlanx_core::Result<VirtualDevice> {
    let b = Builder::open()?;
    b.event(EV_SYN)?.event(EV_KEY)?;
    for k in first..=last {
        b.key(k)?;
    }
    record(b.create(name, id(0x5679)))
}

/// Del dispositivo virtual al nodo `/dev/input/eventM` abierto como `InputDevice`. Reintenta hasta
/// `deadline`: sysfs, devtmpfs y el ACL llegan de forma asíncrona. `ETIMEDOUT` si el nodo no
/// apareció; `EACCES`/`EPERM` si al vencer sigue sin permiso (el nodo nuevo nace `root:input 0660`
/// y el ACL llega un instante después).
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

/// Un archivo de `/sys/devices/virtual/input/<sys>/<file>`, sin el `\n` final.
fn read_sysfs<'b>(sys: &[u8], file: &[u8], buf: &'b mut [u8]) -> midlanx_core::Result<&'b [u8]> {
    let pre = b"/sys/devices/virtual/input/";
    let mut p = [0u8; 160];
    let len = pre.len() + sys.len() + 1 + file.len();
    if len >= p.len() {
        return Err(errno(EINVAL));
    }
    p[..pre.len()].copy_from_slice(pre);
    p[pre.len()..pre.len() + sys.len()].copy_from_slice(sys);
    p[pre.len() + sys.len()] = b'/';
    p[pre.len() + sys.len() + 1..len].copy_from_slice(file);
    let path = core::ffi::CStr::from_bytes_until_nul(&p).map_err(|_| errno(EINVAL))?;
    let fd = owned::openat(AT_FDCWD, path, (O_RDONLY | O_CLOEXEC) as i32, 0)?;
    let mut n = 0;
    while n < buf.len() {
        let r = unsafe { raw::read(fd.as_raw() as u32, buf[n..].as_mut_ptr(), (buf.len() - n) as u64) };
        if r == -(EINTR as isize) {
            continue;
        }
        if r < 0 {
            return Err(Errno((-r) as u16));
        }
        if r == 0 {
            break;
        }
        n += r as usize;
    }
    if n > 0 && buf[n - 1] == b'\n' {
        n -= 1;
    }
    Ok(&buf[..n])
}

/// Un bitmap de `capabilities/` en sysfs: palabras de 64 bits en hex, de la más alta a la más
/// baja, separadas por espacios y sin las palabras en cero de arriba (`input_print_bitmap`,
/// `drivers/input/input.c:1494`). Son los mismos bits que devuelve `EVIOCGBIT`.
fn parse_bitmap(text: &[u8], bits: &mut [u64]) -> midlanx_core::Result<()> {
    let mut w = [0u64; 64];
    let mut k = 0;
    for tok in text.split(|&c| c == b' ').filter(|t| !t.is_empty()) {
        if k == bits.len() || k == w.len() || tok.len() > 16 {
            return Err(errno(EINVAL));
        }
        let mut v = 0u64;
        for &c in tok {
            let d = match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                _ => return Err(errno(EINVAL)),
            };
            v = v << 4 | d as u64;
        }
        w[k] = v;
        k += 1;
    }
    bits.fill(0);
    for i in 0..k {
        bits[k - 1 - i] = w[i];
    }
    Ok(())
}

/// Las capacidades de un dispositivo de input por sysfs, que cualquiera puede leer: para
/// clasificar sin abrir el nodo cuando el nodo es `root:input 0660` sin ACL.
fn caps_from_sysfs(sys: &[u8]) -> midlanx_core::Result<Caps> {
    let mut c = Caps::default();
    let mut buf = [0u8; 1024];
    parse_bitmap(read_sysfs(sys, b"capabilities/ev", &mut buf)?, &mut c.ev)?;
    parse_bitmap(read_sysfs(sys, b"capabilities/key", &mut buf)?, &mut c.key)?;
    parse_bitmap(read_sysfs(sys, b"capabilities/rel", &mut buf)?, &mut c.rel)?;
    Ok(c)
}

/// El teclado que aparece tarde (caso B), sin thread.
///
/// En C un thread lo crea a los 300 ms mientras `evdev_wait` bloquea. Acá la capa Rust no crea
/// threads, así que se arma lo que `wait` arma por dentro (un `Inotify` sobre `/dev/input` y un
/// `Epoll`) ANTES de crear el dispositivo, se lo crea, y se espera la notificación.
///
/// Cubre: que el kernel avise por inotify (`IN_CREATE | IN_ATTRIB`) cuando aparece un nodo en
/// `/dev/input`, que `Epoll` lo despierte, y que `wait` encuentre y clasifique el dispositivo
/// recién creado (incluido el reintento por `EACCES` mientras llega el ACL).
/// No cubre: `wait` bloqueado adentro del `epoll_wait` mientras el dispositivo aparece a la vez
/// (el camino "durmió y lo despertó el watch"): eso pide otro thread u otro proceso.
fn late_device() -> i32 {
    let ino = tri!(Inotify::new(), "inotify_init1");
    tri!(
        ino.add_watch(c"/dev/input", IN_CREATE | IN_ATTRIB),
        "inotify_add_watch(/dev/input)"
    );
    let ep = tri!(Epoll::new(), "epoll_create1");
    tri!(ep.add(ino.as_fd(), EPOLLIN, 0), "epoll_ctl(inotify)");

    // Ya con el watch puesto, aparece el dispositivo.
    let t0 = monotonic_us();
    let late = tri!(setup_keys(LATE_NAME, 1, 31), "crear el teclado tardío");

    let mut evs = [Event { events: 0, data: 0 }; 1];
    let n = tri!(ep.wait(&mut evs, 3000), "epoll_wait(inotify)");
    require!(n == 1, "inotify no avisó que apareció un nodo en /dev/input en 3 s");
    require!(
        tri!(ino.drain(), "leer inotify"),
        "inotify despertó pero no tenía eventos"
    );
    let notified_ms = (monotonic_us() - t0) / 1000;

    // El prefijo del nombre evita tomar un teclado real.
    let mut found: Option<InputDevice> = None;
    let mut count = 0;
    let t1 = monotonic_us();
    let taken = tri!(
        wait(Kinds::KEYBOARD, Some(LATE_NAME), 3000, |d| {
            count += 1;
            found = Some(d);
            true
        }),
        "wait"
    );
    let elapsed_ms = (monotonic_us() - t1) / 1000;
    require!(
        taken == 1 && count == 1,
        "wait devolvió {taken} dispositivos ({count} entregados), esperaba 1"
    );
    let Some(dev) = found else { return 1 };
    require!(
        dev.name() == LATE_NAME,
        "nombre '{}', esperaba '{}'",
        s(dev.name()),
        s(LATE_NAME)
    );
    require!(
        dev.kinds().contains(Kinds::KEYBOARD),
        "kinds = {:?}, esperaba teclado",
        dev.kinds()
    );
    outln!("wait: el teclado tardío avisó por inotify a los {notified_ms} ms y wait lo tomó en {elapsed_ms} ms: ok");
    drop(dev);
    drop(late);

    // El camino del plazo: no existe ningún dispositivo con ese nombre.
    let t0 = monotonic_us();
    let taken = tri!(
        wait(Kinds::KEYBOARD, Some(b"midland-input-test-nonexistent"), 300, |_| true),
        "wait (plazo)"
    );
    let elapsed_ms = (monotonic_us() - t0) / 1000;
    require!(taken == 0, "wait devolvió {taken}, esperaba 0 (plazo vencido)");
    require!(
        (250..=1000).contains(&elapsed_ms),
        "el plazo de 300 ms tardó {elapsed_ms} ms"
    );
    outln!("wait: plazo vencido sin dispositivos tras {elapsed_ms} ms: ok");
    0
}

fn run() -> i32 {
    let ud = match setup_device() {
        Ok(d) => d,
        Err(e) if e == errno(ENOENT) || e == errno(EACCES) || e == errno(EPERM) => {
            outln!(
                "SKIP: no se puede abrir /dev/uinput ({}); suele ser root:root 0600: correr como root \
                 o darle permiso (sudo setfacl -m u:$USER:rw /dev/uinput)",
                En(e)
            );
            return 77;
        }
        Err(e) => {
            outln!("FALLA: crear el dispositivo virtual: {}", En(e));
            return 1;
        }
    };

    let mut dev = match open_event_node(&ud, monotonic_us() + DEADLINE_US) {
        Ok(d) => d,
        Err(e) if e == errno(EACCES) || e == errno(EPERM) => {
            // El nodo nuevo nace root:input 0660 (regla de udev): hace falta el grupo input o ser root.
            outln!(
                "SKIP: no se puede abrir el nodo del dispositivo virtual ({}): el nodo nuevo es \
                 root:input 0660; hace falta el grupo input o correr como root",
                En(e)
            );
            return 77;
        }
        Err(e) if e == errno(ETIMEDOUT) => {
            outln!("FALLA: no apareció eventM del dispositivo en 2 s");
            return 1;
        }
        Err(e) => {
            outln!("FALLA: abrir el nodo del dispositivo: {}", En(e));
            return 1;
        }
    };

    require!(
        dev.kinds() == Kinds::KEYBOARD.union(Kinds::POINTER).union(Kinds::WHEEL),
        "kinds = {:?}, esperaba teclado|mouse|rueda",
        dev.kinds()
    );
    require!(
        dev.name() == DEV_NAME,
        "nombre '{}', esperaba '{}'",
        s(dev.name()),
        s(DEV_NAME)
    );
    require!(
        dev.id().bustype == BUS_VIRTUAL as u16,
        "bustype 0x{:x}, esperaba BUS_VIRTUAL",
        dev.id().bustype
    );
    outln!(
        "dispositivo: {} ({}) bus=0x{:04x} vendor=0x{:04x} product=0x{:04x}",
        s(dev.path()),
        s(dev.name()),
        dev.id().bustype,
        dev.id().vendor,
        dev.id().product
    );

    // Para esperar lectura: se registra antes del grab (el préstamo del fd dura sólo la llamada).
    let ep = tri!(Epoll::new(), "epoll_create1");
    tri!(ep.add(dev.as_fd(), EPOLLIN, 0), "epoll_ctl(dispositivo)");

    // Antes de inyectar nada: el grab. Sin él, las teclas inyectadas (KEY_ESC, KEY_A) llegarían
    // también al handler de teclado del kernel y se escribirían en la consola del usuario que está
    // en la tty1. Con EVIOCGRAB sólo las ve este fd. Si no se consigue, no se inyecta. El `Grab`
    // es el préstamo exclusivo: de acá en más el dispositivo se usa a través de él.
    let mut grab = tri!(
        dev.grab().map_err(|f| f.errno),
        "EVIOCGRAB (no se inyecta sin grab para no tocar la consola)"
    );
    let mut st = InputState::default();

    // --- 1. Movimiento, rueda, botón y tecla ---
    // [REL_X 10] SYN [REL_Y -5] SYN: dos reportes. Son 8 reportes en total.
    tri!(report(&ud, EV_REL, REL_X, 10), "write a uinput");
    tri!(report(&ud, EV_REL, REL_Y, -5), "write a uinput");
    tri!(report(&ud, EV_REL, REL_X, 3), "write a uinput");
    tri!(report(&ud, EV_REL, REL_WHEEL, -1), "write a uinput");
    tri!(report(&ud, EV_KEY, BTN_LEFT, 1), "write a uinput");
    tri!(report(&ud, EV_KEY, BTN_LEFT, 0), "write a uinput");
    tri!(report(&ud, EV_KEY, KEY_ESC, 1), "write a uinput");
    tri!(report(&ud, EV_KEY, KEY_ESC, 0), "write a uinput");
    require!(
        pump_until(&mut grab, &ep, &mut st, 8, monotonic_us() + DEADLINE_US),
        "llegaron {} de 8 reportes en 2 s",
        st.reports
    );
    require!(
        st.dx == 13 && st.dy == -5 && st.wheel == -1,
        "dx={} dy={} wheel={}",
        st.dx,
        st.dy,
        st.wheel
    );
    {
        let want: [(u32, i8); 4] = [(BTN_LEFT, 1), (BTN_LEFT, 0), (KEY_ESC, 1), (KEY_ESC, 0)];
        let mut prev = 0;
        let t_now = monotonic_us();
        for (i, (code, value)) in want.iter().enumerate() {
            let Some(k) = st.next_key() else {
                outln!("FALLA {}:{}: falta la transición {i}", file!(), line!());
                return 1;
            };
            require!(
                k.code as u32 == *code && k.value == *value,
                "transición {i}: código {}={}, esperaba {code}={value}",
                k.code,
                k.value
            );
            require!(k.t_us >= prev, "timestamps decrecientes en la transición {i}");
            let diff = t_now.abs_diff(k.t_us);
            require!(
                diff < 1_000_000,
                "timestamp a {diff} us del reloj monotónico (EVIOCSCLOCKID?)"
            );
            prev = k.t_us;
        }
        require!(st.next_key().is_none(), "sobraron transiciones en la cola");
    }
    outln!("reportes, rueda, botones y teclas: ok (timestamps monotónicos y frescos)");

    // --- 2. SYN_DROPPED real ---
    // KEY_A apretada y sin soltar; después se inunda sin leer. El buffer del cliente evdev es chico
    // (unas decenas de eventos): se desborda y el kernel inserta SYN_DROPPED.
    (st.dx, st.dy, st.wheel) = (0, 0, 0);
    let dropped_before = st.dropped;
    tri!(report(&ud, EV_KEY, KEY_A, 1), "write KEY_A");
    for i in 0..2000 {
        tri!(report(&ud, EV_REL, REL_X, 1), "write de la inundación {i}");
    }
    // Se junta todo lo que llegue hasta que no haya más (el kernel ya entregó todo al write).
    {
        let end = monotonic_us() + 500_000;
        let mut evs = [Event { events: 0, data: 0 }; 1];
        loop {
            let t = monotonic_us();
            if t >= end {
                break;
            }
            let n = tri!(ep.wait(&mut evs, ((end - t) / 1000) as i32), "epoll_wait");
            if n == 0 {
                break;
            }
            tri!(grab.pump(&mut st), "pump");
        }
    }
    require!(
        st.dropped - dropped_before >= 1,
        "el kernel no descartó nada: no se ejercitó SYN_DROPPED (¿buffer más grande?)"
    );
    require!(
        st.is_down(KEY_A),
        "tras la resincronización KEY_A debería estar apretada"
    );
    outln!(
        "SYN_DROPPED: {}, sobrevivieron {} de 2000 unidades de movimiento",
        st.dropped - dropped_before,
        st.dx
    );
    {
        let r0 = st.reports;
        tri!(report(&ud, EV_KEY, KEY_A, 0), "write soltar KEY_A");
        require!(
            pump_until(&mut grab, &ep, &mut st, r0 + 1, monotonic_us() + DEADLINE_US),
            "no llegó el soltar KEY_A"
        );
        require!(!st.is_down(KEY_A), "KEY_A debería estar suelta");
    }
    // Vaciar la cola: lo que quedó (la transición de KEY_A del resync, etc.) no importa más.
    while st.next_key().is_some() {}

    // --- 3. Latencia write() -> pump() ---
    let mut lat = [0u64; 1000];
    for (i, l) in lat.iter_mut().enumerate() {
        let r0 = st.reports;
        let t0 = monotonic_us();
        tri!(report(&ud, EV_REL, REL_X, 1), "write de latencia {i}");
        require!(
            pump_until(&mut grab, &ep, &mut st, r0 + 1, t0 + DEADLINE_US),
            "iteración {i} sin reporte"
        );
        *l = monotonic_us() - t0;
    }
    lat.sort_unstable();
    outln!(
        "latencia write->pump (1000 iteraciones): min {} us, mediana {} us, max {} us",
        lat[0],
        lat[500],
        lat[999]
    );

    // --- 4. Clasificación negativa contra el kernel real ---
    let mut power_via = "evdev"; // de dónde salieron los bits del Power Button
    // Un dispositivo con sólo KEY_POWER, como el "Power Button" de esta máquina: tiene EV_KEY pero
    // no es un teclado. No se le inyecta nada, así que no hace falta grab.
    {
        let pud = tri!(
            setup_keys(POWER_NAME, KEY_POWER, KEY_POWER),
            "crear el Power Button virtual"
        );
        match open_event_node(&pud, monotonic_us() + DEADLINE_US) {
            Ok(pdev) => {
                require!(
                    pdev.name() == POWER_NAME,
                    "nombre '{}', esperaba '{}'",
                    s(pdev.name()),
                    s(POWER_NAME)
                );
                require!(
                    pdev.kinds() == Kinds::NONE,
                    "el Power Button salió con kinds = {:?}: debería ser NONE (no es teclado)",
                    pdev.kinds()
                );
                outln!(
                    "clasificación negativa: {} ({}) kinds=NONE: ok, no es un teclado",
                    s(pdev.path()),
                    s(pdev.name())
                );
            }
            // El nodo nace root:input 0660 y la regla de uaccess (71-midland-input-uaccess.rules)
            // sólo cubre teclados y mouse: que no haya ACL es lo esperable para algo que no es
            // teclado. Los mismos bits que da EVIOCGBIT están en sysfs, legibles por cualquiera.
            // Cubre `classify` con los bits del kernel; no cubre el EVIOCGBIT de
            // `InputDevice::open`, que ya pasó por el dispositivo de arriba.
            Err(e) if e == errno(EACCES) || e == errno(EPERM) => {
                let mut sb = [0u8; 64];
                let sys = tri!(pud.sysname(&mut sb), "UI_GET_SYSNAME");
                let mut nb = [0u8; 128];
                let name = tri!(read_sysfs(sys, b"name", &mut nb), "leer el nombre por sysfs");
                require!(
                    name == POWER_NAME,
                    "nombre '{}' en sysfs, esperaba '{}'",
                    s(name),
                    s(POWER_NAME)
                );
                let pc = tri!(caps_from_sysfs(sys), "leer las capacidades de {} por sysfs", s(sys));
                // Sin esto, un sysfs mal leído (todo en cero) daría NONE y pasaría por casualidad.
                require!(
                    bit(&pc.ev, EV_KEY) && bit(&pc.key, KEY_POWER) && !bit(&pc.key, KEY_ESC),
                    "sysfs de {} no muestra EV_KEY con sólo KEY_POWER: lectura rota",
                    s(sys)
                );
                let k = classify(&pc);
                require!(
                    k == Kinds::NONE,
                    "el Power Button salió con kinds = {:?}: debería ser NONE (no es teclado)",
                    k
                );
                outln!(
                    "clasificación negativa: sin permiso sobre el nodo ({}, esperable: no es teclado ni mouse); \
                     por sysfs ({}): EV_KEY con KEY_POWER, kinds=NONE: ok, no es un teclado",
                    En(e),
                    s(sys)
                );
                power_via = "sysfs";
            }
            Err(e) => {
                outln!(
                    "FALLA {}:{}: abrir el nodo del Power Button: {}",
                    file!(),
                    line!(),
                    En(e)
                );
                return 1;
            }
        }
    }

    // --- 5. wait ve un dispositivo que aparece después (camino de inotify) ---
    let r = late_device();
    if r != 0 {
        return r;
    }

    // --- 6. ENODEV al desenchufar ---
    // Se destruye el dispositivo con el fd de evdev todavía abierto: es lo que pasa cuando el
    // usuario cambia el hub USB del monitor a otra máquina.
    tri!(ud.destroy(), "UI_DEV_DESTROY");
    {
        let mut evs = [Event { events: 0, data: 0 }; 1];
        let n = tri!(ep.wait(&mut evs, 1000), "epoll_wait");
        require!(n == 1, "epoll no despertó en 1 s tras destruir el dispositivo");
        let revents = evs[0].events;
        require!(
            revents & (EPOLLHUP | EPOLLERR) != 0,
            "epoll revents = 0x{revents:x}, esperaba EPOLLHUP o EPOLLERR"
        );
        // Puede quedar algo pendiente en el buffer antes del error: se lee hasta que falle.
        let mut last = Ok(0);
        for _ in 0..8 {
            last = grab.pump(&mut st);
            if last.is_err() {
                break;
            }
        }
        require!(
            last == Err(errno(ENODEV)),
            "pump = {:?}, esperaba ENODEV ({ENODEV})",
            last.map_err(|e| e.0)
        );
        outln!("desenchufe: epoll revents=0x{revents:x}, pump = ENODEV: ok");
    }
    outln!(
        "input_uinput: OK (dx/dy/rueda/teclas, {} SYN_DROPPED, latencia mediana {} us, Power Button por {}, wait, ENODEV)",
        st.dropped,
        lat[500],
        power_via
    );
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn main(_argc: i32, _argv: *const *const u8) -> i32 {
    // `run` suelta todo al volver (cada dispositivo virtual se destruye al cerrar su fd).
    let mut rc = run();
    // Que no quede ningún dispositivo de prueba vivo para la prueba siguiente.
    let left = wait_created_gone(monotonic_us() + DEADLINE_US);
    if left > 0 {
        outln!("FALLA: {left} dispositivos de prueba siguen en sysfs 2 s después de destruirlos");
        if rc != 77 {
            rc = 1;
        }
    } else if rc == 0 {
        outln!(
            "limpieza: los {} dispositivos de prueba desaparecieron de sysfs",
            CREATED.n.get()
        );
    }
    rc
}
