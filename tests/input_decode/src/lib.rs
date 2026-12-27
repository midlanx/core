//! Oráculo (b), ADR 0003 §6: `tests/input/input_decode.c` portada a Rust sobre `midlanx-core`.
//! Decodificación de evdev sin dispositivos: secuencias de `input_event` con la forma exacta que
//! entrega el kernel, pasadas por el `Decoder`, y la clasificación por capacidades.
//! Sale 0 si todo pasa, 1 si algo falla.
#![no_std]

extern crate midlanx_core;

use core::fmt::Write;
use core::sync::atomic::{AtomicU32, Ordering};
use midland_uapi::consts::*;
use midland_uapi::raw;
use midland_uapi::types::{epoll_event, input_event, input_id};
use midlanx_core::input::decode::{KEY_LONGS, KEYQ, PENDING_KEYS, bit};
use midlanx_core::input::{Caps, Decoder, InputState, Key, Kinds, classify};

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

static FAILURES: AtomicU32 = AtomicU32::new(0);

macro_rules! check {
    ($c:expr) => {
        if !($c) {
            outln!("FALLA {}:{}: {}", file!(), line!(), stringify!($c));
            FAILURES.fetch_add(1, Ordering::Relaxed);
        }
    };
}

/// Un evento con timestamp en µs (el kernel lo da como timeval).
fn ev(t_us: u64, ty: u32, code: u32, value: i32) -> input_event {
    input_event {
        __sec: t_us / 1_000_000,
        __usec: t_us % 1_000_000,
        r#type: ty as u16,
        code: code as u16,
        value,
    }
}

fn syn(t: u64) -> input_event {
    ev(t, EV_SYN, SYN_REPORT, 0)
}

fn set(bits: &mut [u64], n: u32) {
    bits[(n / 64) as usize] |= 1u64 << (n % 64);
}

fn unset(bits: &mut [u64], n: u32) {
    bits[(n / 64) as usize] &= !(1u64 << (n % 64));
}

fn test_classify() {
    // "Power Button" de esta máquina: EV_KEY con KEY_POWER y nada más. No es un teclado.
    let mut power = Caps::default();
    set(&mut power.ev, EV_SYN);
    set(&mut power.ev, EV_KEY);
    set(&mut power.key, KEY_POWER);
    check!(classify(&power) == Kinds::NONE);

    // Teclado: las teclas 1..31 y más.
    let mut kbd = Caps::default();
    set(&mut kbd.ev, EV_KEY);
    set(&mut kbd.ev, EV_MSC);
    set(&mut kbd.ev, EV_LED);
    for k in KEY_ESC..=KEY_KPDOT {
        set(&mut kbd.key, k);
    }
    check!(classify(&kbd) == Kinds::KEYBOARD);

    // Le falta una (KEY_TAB): no es un teclado completo.
    let mut partial = kbd;
    unset(&mut partial.key, KEY_TAB);
    check!(classify(&partial) == Kinds::NONE);

    // Mouse con rueda.
    let mut mouse = Caps::default();
    set(&mut mouse.ev, EV_KEY);
    set(&mut mouse.ev, EV_REL);
    set(&mut mouse.key, BTN_LEFT);
    set(&mut mouse.key, BTN_RIGHT);
    set(&mut mouse.rel, REL_X);
    set(&mut mouse.rel, REL_Y);
    set(&mut mouse.rel, REL_WHEEL);
    check!(classify(&mouse) == Kinds::POINTER.union(Kinds::WHEEL));

    // Ejes relativos sin botón izquierdo (un dial, por ejemplo): no es un mouse.
    let mut dial = mouse;
    unset(&mut dial.key, BTN_LEFT);
    check!(!classify(&dial).intersects(Kinds::POINTER));
}

fn test_motion() {
    let mut d = Decoder::default();
    let mut st = InputState::default();
    // Movimiento de mouse: REL_X y REL_Y en el mismo reporte.
    let a = [
        ev(1000, EV_REL, REL_X, 3),
        ev(1000, EV_REL, REL_Y, -2),
        syn(1000),
        ev(9000, EV_REL, REL_X, -1),
        syn(9000),
        ev(17000, EV_REL, REL_WHEEL, 1),
        syn(17000),
    ];
    d.decode(&mut st, &a);
    check!(st.dx == 2 && st.dy == -2 && st.wheel == 1);
    check!(st.reports == 3);
    check!(st.last_report_us == 17000);

    // Un reporte a medias no se ve: REL_X llegó, SYN_REPORT todavía no.
    d.decode(&mut st, &[ev(25000, EV_REL, REL_X, 40)]);
    check!(st.dx == 2);
    check!(st.reports == 3);
    // Llega el resto del reporte en otro read(): se aplica entero.
    d.decode(&mut st, &[ev(25000, EV_REL, REL_Y, 5), syn(25000)]);
    check!(st.dx == 42 && st.dy == 3);
    // take_motion devuelve lo acumulado y lo deja en cero.
    check!(st.take_motion() == (42, 3, 1));
    check!(st.take_motion() == (0, 0, 0));
}

fn test_keys() {
    let mut d = Decoder::default();
    let mut st = InputState::default();
    // Teclado USB: cada tecla viene con su MSC_SCAN (código HID) antes del EV_KEY.
    let a = [
        ev(100, EV_MSC, MSC_SCAN, 0x70029),
        ev(100, EV_KEY, KEY_ESC, 1),
        syn(100),
        ev(600, EV_KEY, KEY_ESC, 2),
        syn(600), // autorrepetición
        ev(700, EV_MSC, MSC_SCAN, 0x70029),
        ev(700, EV_KEY, KEY_ESC, 0),
        syn(700),
        // Botón del mouse.
        ev(800, EV_MSC, MSC_SCAN, 0x90001),
        ev(800, EV_KEY, BTN_LEFT, 1),
        syn(800),
    ];
    d.decode(&mut st, &a[..3]);
    check!(st.is_down(KEY_ESC));
    d.decode(&mut st, &a[3..]);
    check!(!st.is_down(KEY_ESC));
    check!(st.is_down(BTN_LEFT));

    check!(
        st.next_key()
            == Some(Key {
                t_us: 100,
                code: KEY_ESC as u16,
                value: 1
            })
    );
    check!(
        st.next_key()
            == Some(Key {
                t_us: 600,
                code: KEY_ESC as u16,
                value: 2
            })
    );
    check!(
        st.next_key()
            == Some(Key {
                t_us: 700,
                code: KEY_ESC as u16,
                value: 0
            })
    );
    check!(matches!(st.next_key(), Some(k) if k.code == BTN_LEFT as u16 && k.value == 1));
    check!(st.next_key().is_none());

    // Código fuera de rango y valor inválido: se ignoran, no escriben fuera del bitmap.
    d.decode(
        &mut st,
        &[ev(900, EV_KEY, KEY_CNT, 1), ev(900, EV_KEY, KEY_A, 7), syn(900)],
    );
    check!(st.next_key().is_none());
    check!(!st.is_down(KEY_A));
    check!(!st.is_down(KEY_CNT));
}

fn test_dropped() {
    let mut d = Decoder::default();
    let mut st = InputState::default();
    // Se llenó el buffer del kernel: lo de antes de SYN_DROPPED en el reporte, y todo hasta el
    // próximo SYN_REPORT inclusive, se descarta.
    let a = [
        ev(10, EV_REL, REL_X, 100),
        ev(10, EV_SYN, SYN_DROPPED, 0),
        ev(20, EV_REL, REL_X, 50),
        ev(20, EV_KEY, KEY_A, 1),
        syn(20),
        ev(30, EV_REL, REL_X, 7),
        syn(30),
    ];
    d.decode(&mut st, &a);
    check!(st.dx == 7);
    check!(st.dropped == 1);
    check!(st.reports == 1);
    check!(d.needs_resync);
    check!(!st.is_down(KEY_A)); // se perdió; InputDevice::resync la recupera con EVIOCGKEY

    // Lo que el C hace con EVIOCGKEY, acá con el bitmap a mano: KEY_A estaba apretada.
    let mut caps_key = [0u64; KEY_LONGS];
    let mut now = [0u64; KEY_LONGS];
    set(&mut caps_key, KEY_A);
    set(&mut now, KEY_A);
    st.resync_keys(&caps_key, &now, 40);
    check!(st.is_down(KEY_A));
    check!(
        st.next_key()
            == Some(Key {
                t_us: 40,
                code: KEY_A as u16,
                value: 1
            })
    );
    check!(bit(&now, KEY_A) && !bit(&now, KEY_ESC));
}

fn test_limits() {
    let mut d = Decoder::default();
    let mut st = InputState::default();
    // Más transiciones en un reporte que las que entran: se cuentan, no se pisan.
    let mut a = [syn(1); PENDING_KEYS + 2];
    for (i, e) in a.iter_mut().enumerate().take(PENDING_KEYS + 1) {
        *e = ev(1, EV_KEY, KEY_ESC + i as u32, 1);
    }
    d.decode(&mut st, &a);
    check!(d.overflow == 1);
    let mut queued = 0;
    while st.next_key().is_some() {
        queued += 1;
    }
    check!(queued == PENDING_KEYS);

    // Cola llena: las que no entran cuentan como perdidas.
    let mut full = InputState::default();
    for i in 0..(KEYQ + 6) as u64 {
        d.decode(&mut full, &[ev(i, EV_KEY, KEY_A, (i % 2 == 0) as i32), syn(i)]);
    }
    check!(full.q_lost == 6);
    // La más vieja sigue primera.
    check!(matches!(full.next_key(), Some(k) if k.t_us == 0));
    let mut queued = 1;
    while full.next_key().is_some() {
        queued += 1;
    }
    check!(queued == KEYQ);
}

/// Nuevo respecto del C: el layout de `input_event` que el kernel copia en `read()`, chequeado en
/// ejecución además de los `const assert!` del crate generado.
fn test_layout() {
    use core::mem::{align_of, offset_of, size_of};
    // 24 bytes en x86_64 (timeval de 16 + 2 + 2 + 4).
    check!(size_of::<input_event>() == 24);
    check!(align_of::<input_event>() == 8);
    // Los offsets de `struct input_event` en C (include/uapi/linux/input.h).
    check!(offset_of!(input_event, __sec) == 0);
    check!(offset_of!(input_event, __usec) == 8);
    check!(offset_of!(input_event, r#type) == 16);
    check!(offset_of!(input_event, code) == 18);
    check!(offset_of!(input_event, value) == 20);
    // Y los otros dos que cruzan el límite con el kernel en estas pruebas.
    check!(size_of::<input_id>() == 8);
    check!(size_of::<epoll_event>() == 12);
}

#[unsafe(no_mangle)]
pub extern "C" fn main(_argc: i32, _argv: *const *const u8) -> i32 {
    test_layout();
    test_classify();
    test_motion();
    test_keys();
    test_dropped();
    test_limits();
    let f = FAILURES.load(Ordering::Relaxed);
    if f != 0 {
        outln!("input_decode: {f} fallas");
        return 1;
    }
    outln!("input_decode: OK (layout, clasificación, movimiento, teclas, SYN_DROPPED, límites)");
    0
}
