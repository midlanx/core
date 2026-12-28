//! Oráculo (b), ADR 0003 §6: `tests/input/input_probe.c` portada a Rust sobre `midlanx-core`.
//!
//! Lista los dispositivos de entrada reales (teclados y mouse) y, si se pide, los lee en vivo.
//! Uso: `input_probe [segundos] [--grab]`
//!   sin segundos: sólo lista y sale 0.
//!   con segundos: lee hasta el plazo o hasta que se apriete Esc. Imprime movimiento acumulado y
//!   cada transición de tecla con su edad (ahora - timestamp del kernel).
//!   `--grab`: toma los teclados en exclusiva, así lo que se teclee no llega a la tty.
//! Sale 77 (SKIP) si no hay /dev/input, no hay permisos o no hay teclado ni mouse; 2 si el uso
//! está mal.
#![no_std]

extern crate midlanx_core;

use core::ffi::CStr;
use core::fmt::Write;
use midland_uapi::consts::*;
use midland_uapi::raw;
use midlanx_core::epoll::{Epoll, Event};
use midlanx_core::input::{Grab, InputDevice, InputState, Kinds, scan};
use midlanx_core::time::monotonic_us;
use midlanx_core::{Errno, errno};

/// Los nombres de los dispositivos virtuales de input_uinput.
const TEST_PREFIX: &[u8] = b"midland-input-test";
const MAX_DEVS: usize = 32;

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

macro_rules! out {
    ($($a:tt)*) => {{ let _ = write!(Out, $($a)*); }};
}
macro_rules! outln {
    ($($a:tt)*) => {{ let _ = writeln!(Out, $($a)*); }};
}

fn s(b: &[u8]) -> &str {
    core::str::from_utf8(b).unwrap_or("?")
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
            _ => "?",
        };
        write!(f, "errno {} ({n})", self.0.0)
    }
}

/// Nombre de una tecla o botón; los que no conocemos, por número.
struct KeyName(u16);

impl core::fmt::Display for KeyName {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 as u32 {
            KEY_ESC => f.write_str("KEY_ESC"),
            KEY_A => f.write_str("KEY_A"),
            KEY_UP => f.write_str("KEY_UP"),
            KEY_DOWN => f.write_str("KEY_DOWN"),
            KEY_LEFT => f.write_str("KEY_LEFT"),
            KEY_RIGHT => f.write_str("KEY_RIGHT"),
            BTN_LEFT => f.write_str("BTN_LEFT"),
            BTN_RIGHT => f.write_str("BTN_RIGHT"),
            BTN_MIDDLE => f.write_str("BTN_MIDDLE"),
            n => write!(f, "KEY_{n}"),
        }
    }
}

fn print_kinds(k: Kinds) {
    if k.intersects(Kinds::KEYBOARD) {
        out!(" teclado");
    }
    if k.intersects(Kinds::POINTER) {
        out!(" mouse");
    }
    if k.intersects(Kinds::WHEEL) {
        out!(" rueda");
    }
}

/// Un dispositivo de la lectura en vivo: suelto, o tomado en exclusiva (se usa a través del `Grab`).
enum Entry<'a> {
    Plain(&'a mut InputDevice),
    Grabbed(Grab<'a>),
}

impl Entry<'_> {
    fn dev(&mut self) -> &mut InputDevice {
        match self {
            Entry::Plain(d) => d,
            Entry::Grabbed(g) => g,
        }
    }
}

/// Los argumentos: `(segundos, grab)`, o `None` si el uso está mal.
fn parse_args(argc: i32, argv: *const *const u8) -> Option<(u64, bool)> {
    let (mut seconds, mut grab) = (0u64, false);
    for i in 1..argc.max(0) as usize {
        // SAFETY: crt1 pasa argc punteros a strings C válidos.
        let a = unsafe { CStr::from_ptr((*argv.add(i)).cast()) }.to_bytes();
        if a == b"--grab" {
            grab = true;
        } else {
            seconds = 0;
            for &c in a {
                if !c.is_ascii_digit() {
                    return None;
                }
                seconds = seconds.checked_mul(10)?.checked_add((c - b'0') as u64)?;
            }
        }
    }
    Some((seconds, grab))
}

fn run(argc: i32, argv: *const *const u8) -> i32 {
    let Some((seconds, grab)) = parse_args(argc, argv) else {
        outln!("uso: input_probe [segundos] [--grab]");
        return 2;
    };

    let mut devs: [Option<InputDevice>; MAX_DEVS] = [const { None }; MAX_DEVS];
    let mut n = 0;
    // Los dispositivos virtuales de las pruebas (input_uinput: "midland-input-test…") no son
    // hardware: si quedaron vivos, contarlos haría salir OK sin ningún teclado ni mouse real.
    let mut ignored = 0usize;
    let stats = scan(Kinds::KEYBOARD.union(Kinds::POINTER).union(Kinds::WHEEL), None, |d| {
        if d.name().starts_with(TEST_PREFIX) {
            outln!(
                "ignorado: {} \"{}\" (dispositivo de prueba, no es hardware)",
                s(d.path()),
                s(d.name())
            );
            ignored += 1;
            return true; // se suelta acá: el Drop cierra el fd
        }
        if n < MAX_DEVS {
            devs[n] = Some(d);
            n += 1;
        }
        true
    });
    let stats = match stats {
        Ok(st) => st,
        Err(e) => {
            outln!(
                "SKIP: no hay nodos /dev/input/event* visibles (¿sandbox sin /dev/input?): {}",
                En(e)
            );
            return 77;
        }
    };
    let (seen, denied) = (stats.seen, stats.denied);

    if seen == 0 {
        outln!("SKIP: no hay nodos /dev/input/event* visibles (¿sandbox sin /dev/input?)");
        return 77;
    }
    if n == 0 && ignored > 0 {
        outln!(
            "SKIP: sólo hay dispositivos de prueba ({ignored}); ningún teclado ni mouse real ({denied} sin permiso)"
        );
        return 77;
    }
    if n == 0 && denied > 0 {
        outln!(
            "SKIP: {denied} dispositivos de entrada, ninguno se pudo abrir: sin permiso. Probá \
             'sudo setfacl -m u:$USER:rw /dev/input/event*'"
        );
        return 77;
    }
    if n == 0 {
        outln!("SKIP: hay {seen} dispositivos de entrada pero ninguno es teclado ni mouse");
        return 77;
    }

    outln!("{seen} dispositivos de entrada vistos, {n} teclados/mouse abiertos ({denied} sin permiso)");
    for d in devs[..n].iter().flatten() {
        let id = d.id();
        out!(
            "  {}  \"{}\"  bus=0x{:04x} vendor=0x{:04x} product=0x{:04x}  [",
            s(d.path()),
            s(d.name()),
            id.bustype,
            id.vendor,
            id.product
        );
        print_kinds(d.kinds());
        outln!(" ]");
    }

    if seconds == 0 {
        return 0;
    }

    let ep = match Epoll::new() {
        Ok(e) => e,
        Err(e) => {
            outln!("FALLA: epoll_create1: {}", En(e));
            return 1;
        }
    };
    let mut entries: [Option<Entry<'_>>; MAX_DEVS] = [const { None }; MAX_DEVS];
    for (i, slot) in devs[..n].iter_mut().enumerate() {
        let Some(d) = slot.as_mut() else { continue };
        if let Err(e) = ep.add(d.as_fd(), EPOLLIN, i as u64) {
            outln!("FALLA: epoll_ctl({}): {}", s(d.path()), En(e));
            return 1;
        }
        entries[i] = Some(if grab && d.kinds().intersects(Kinds::KEYBOARD) {
            match d.grab() {
                Ok(g) => {
                    outln!("grab: {} tomado en exclusiva", s(g.path()));
                    Entry::Grabbed(g)
                }
                // El error devuelve el préstamo del dispositivo: sigue sin grab.
                Err(f) => {
                    outln!(
                        "grab: {} falló ({}); lo que teclees seguirá llegando a la tty",
                        s(f.dev.path()),
                        En(f.errno)
                    );
                    Entry::Plain(f.dev)
                }
            }
        } else {
            Entry::Plain(d)
        });
    }

    outln!("leyendo {seconds} s (Esc para salir)...");
    let mut st = InputState::default();
    let mut alive = n;
    let mut quit = false;
    let deadline = monotonic_us() + seconds.saturating_mul(1_000_000);
    let mut evs = [Event { events: 0, data: 0 }; MAX_DEVS];

    while !quit && alive > 0 {
        let t = monotonic_us();
        if t >= deadline {
            break;
        }
        let ms = (deadline - t).div_ceil(1000).min(i32::MAX as u64) as i32;
        let got = match ep.wait(&mut evs, ms) {
            Ok(k) => k,
            Err(e) => {
                outln!("FALLA: epoll_wait: {}", En(e));
                break;
            }
        };
        for ev in &evs[..got] {
            let i = ev.data as usize;
            let Some(entry) = entries.get_mut(i).and_then(|e| e.as_mut()) else {
                continue;
            };
            let dead = match entry.dev().pump(&mut st) {
                Ok(_) => false,
                Err(e) if e == errno(ENODEV) => {
                    outln!("{} se desenchufó", s(entry.dev().path()));
                    true
                }
                Err(e) => {
                    outln!("FALLA: pump({}): {}", s(entry.dev().path()), En(e));
                    true
                }
            };
            if dead {
                // Se saca de epoll (un dispositivo desenchufado reporta HUP para siempre) y se
                // suelta: el `Grab`, si había, y el fd.
                let _ = ep.remove(entry.dev().as_fd());
                entries[i] = None;
                alive -= 1;
            }
        }
        if st.dx != 0 || st.dy != 0 || st.wheel != 0 {
            let (dx, dy, wheel) = st.take_motion();
            outln!("mov dx={dx} dy={dy} rueda={wheel}");
        }
        while let Some(k) = st.next_key() {
            let t_now = monotonic_us();
            let age = t_now as i64 - k.t_us as i64;
            let what = match k.value {
                1 => "apretada",
                0 => "suelta",
                _ => "repite",
            };
            outln!("{} {what} edad={age} us", KeyName(k.code));
            if k.code as u32 == KEY_ESC && k.value == 1 {
                quit = true;
            }
        }
    }

    if alive == 0 {
        outln!("no quedan dispositivos");
    }
    outln!("reportes={} dropped={} q_lost={}", st.reports, st.dropped, st.q_lost);
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn main(argc: i32, argv: *const *const u8) -> i32 {
    run(argc, argv)
}
