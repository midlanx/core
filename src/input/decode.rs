//! Clasificar y decodificar evdev: funciones puras, sin fds. Es el mismo algoritmo que
//! `tests/input/evdev.c` (la versión C de la fase 4), con los tipos y las constantes de
//! `midland-uapi`, generados desde el kernel.
//!
//! El protocolo de evdev es por *reportes*: los eventos llegan sueltos (`EV_REL`, `EV_KEY`,
//! `EV_MSC`…) y sólo forman un estado coherente al llegar `SYN_REPORT`. Si el buffer del kernel se
//! llena llega `SYN_DROPPED`: se descarta todo hasta el próximo `SYN_REPORT` inclusive y se releen
//! las teclas con `EVIOCGKEY` (Documentation/input/event-codes.rst).

use midland_uapi::consts::{
    BTN_LEFT, EV_CNT, EV_KEY, EV_REL, EV_SYN, KEY_CNT, KEY_ESC, KEY_S, REL_CNT, REL_WHEEL, REL_X, REL_Y, SYN_DROPPED,
    SYN_REPORT,
};
use midland_uapi::types::input_event;

/// Palabras de 64 bits para `n` bits, como las devuelve `EVIOCGBIT` en x86_64.
pub const fn longs(n: u32) -> usize {
    (n as usize).div_ceil(64)
}

pub const EV_LONGS: usize = longs(EV_CNT);
pub const KEY_LONGS: usize = longs(KEY_CNT);
pub const REL_LONGS: usize = longs(REL_CNT);

#[inline]
pub fn bit(bits: &[u64], n: u32) -> bool {
    let (w, b) = ((n / 64) as usize, n % 64);
    w < bits.len() && (bits[w] >> b) & 1 == 1
}

#[inline]
fn set_bit(bits: &mut [u64], n: u32, on: bool) {
    let (w, m) = ((n / 64) as usize, 1u64 << (n % 64));
    if on { bits[w] |= m } else { bits[w] &= !m }
}

/// Bits de capacidad, tal como los devuelve `EVIOCGBIT`.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Caps {
    pub ev: [u64; EV_LONGS],
    pub key: [u64; KEY_LONGS],
    pub rel: [u64; REL_LONGS],
}

/// Qué es un dispositivo. Puede ser varias cosas a la vez (hay teclados con touchpad).
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Kinds(pub u32);

impl Kinds {
    /// `EV_KEY` con las teclas 1..31 (`KEY_ESC..KEY_S`): el criterio de `input_id` de udev.
    pub const KEYBOARD: Kinds = Kinds(1 << 0);
    /// `EV_REL` con `REL_X`, `REL_Y` y `BTN_LEFT`.
    pub const POINTER: Kinds = Kinds(1 << 1);
    /// `EV_REL` con `REL_WHEEL`.
    pub const WHEEL: Kinds = Kinds(1 << 2);
    pub const NONE: Kinds = Kinds(0);

    pub const fn contains(self, o: Kinds) -> bool {
        self.0 & o.0 == o.0 && o.0 != 0
    }
    pub const fn intersects(self, o: Kinds) -> bool {
        self.0 & o.0 != 0
    }
    pub const fn union(self, o: Kinds) -> Kinds {
        Kinds(self.0 | o.0)
    }
}

/// De los bits a [`Kinds`]. Descarta "Power Button" y "Video Bus", que tienen `EV_KEY` con un par
/// de teclas.
pub fn classify(c: &Caps) -> Kinds {
    let mut k = Kinds::NONE;
    if bit(&c.ev, EV_KEY) && (KEY_ESC..=KEY_S).all(|n| bit(&c.key, n)) {
        k = k.union(Kinds::KEYBOARD);
    }
    if bit(&c.ev, EV_REL) {
        if bit(&c.rel, REL_X) && bit(&c.rel, REL_Y) && bit(&c.ev, EV_KEY) && bit(&c.key, BTN_LEFT) {
            k = k.union(Kinds::POINTER);
        }
        if bit(&c.rel, REL_WHEEL) {
            k = k.union(Kinds::WHEEL);
        }
    }
    k
}

/// Una transición de tecla o botón (los botones del mouse también son `EV_KEY`).
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Key {
    /// Timestamp del kernel, `CLOCK_MONOTONIC`, en µs.
    pub t_us: u64,
    pub code: u16,
    /// 0 suelta, 1 aprieta, 2 autorrepetición.
    pub value: i8,
}

pub const KEYQ: usize = 64;
pub const PENDING_KEYS: usize = 32;

/// Estado consolidado. Sólo cambia en `SYN_REPORT`: nunca se ve medio reporte. Varios
/// dispositivos (teclado y mouse) alimentan el mismo.
#[derive(Clone, Debug)]
pub struct InputState {
    pub dx: i64,
    pub dy: i64,
    pub wheel: i64,
    down: [u64; KEY_LONGS],
    queue: [Key; KEYQ],
    q_head: usize,
    q_len: usize,
    /// Transiciones perdidas por cola llena (falla visible, no silenciosa).
    pub q_lost: u64,
    pub reports: u64,
    pub dropped: u64,
    /// Timestamp del último `SYN_REPORT` aplicado, de cualquier dispositivo.
    pub last_report_us: u64,
}

impl Default for InputState {
    fn default() -> Self {
        InputState {
            dx: 0,
            dy: 0,
            wheel: 0,
            down: [0; KEY_LONGS],
            queue: [Key::default(); KEYQ],
            q_head: 0,
            q_len: 0,
            q_lost: 0,
            reports: 0,
            dropped: 0,
            last_report_us: 0,
        }
    }
}

impl InputState {
    pub fn is_down(&self, code: u32) -> bool {
        code < KEY_CNT && bit(&self.down, code)
    }

    /// Saca la próxima transición, en orden.
    pub fn next_key(&mut self) -> Option<Key> {
        if self.q_len == 0 {
            return None;
        }
        let k = self.queue[self.q_head];
        self.q_head = (self.q_head + 1) % KEYQ;
        self.q_len -= 1;
        Some(k)
    }

    /// Movimiento relativo acumulado desde la última vez; lo deja en cero.
    pub fn take_motion(&mut self) -> (i64, i64, i64) {
        let m = (self.dx, self.dy, self.wheel);
        (self.dx, self.dy, self.wheel) = (0, 0, 0);
        m
    }

    fn push_key(&mut self, k: Key) {
        if self.q_len == KEYQ {
            self.q_lost += 1;
            return;
        }
        self.queue[(self.q_head + self.q_len) % KEYQ] = k;
        self.q_len += 1;
    }

    /// Después de `SYN_DROPPED`: con las teclas que el kernel dice que están apretadas ahora
    /// (`EVIOCGKEY`), actualiza el estado y encola como transiciones las que cambiaron mientras
    /// se perdían eventos. Sólo mira las teclas que el dispositivo tiene (`caps_key`).
    pub fn resync_keys(&mut self, caps_key: &[u64; KEY_LONGS], now: &[u64; KEY_LONGS], t_us: u64) {
        for k in 0..KEY_CNT {
            if !bit(caps_key, k) {
                continue;
            }
            let (was, is) = (bit(&self.down, k), bit(now, k));
            if was != is {
                set_bit(&mut self.down, k, is);
                self.push_key(Key {
                    t_us,
                    code: k as u16,
                    value: is as i8,
                });
            }
        }
    }
}

/// Lo que llegó de un dispositivo desde su último `SYN_REPORT`. Uno por dispositivo: los
/// reportes de dos dispositivos no se mezclan.
#[derive(Clone, Debug)]
pub struct Decoder {
    dx: i32,
    dy: i32,
    wheel: i32,
    keys: [Key; PENDING_KEYS],
    nkeys: usize,
    /// Transiciones de un reporte que no entraron (falla visible).
    pub overflow: u64,
    dropping: bool,
    /// Terminó un `SYN_DROPPED`: hay que releer las teclas con `EVIOCGKEY`.
    pub needs_resync: bool,
}

impl Default for Decoder {
    fn default() -> Self {
        Decoder {
            dx: 0,
            dy: 0,
            wheel: 0,
            keys: [Key::default(); PENDING_KEYS],
            nkeys: 0,
            overflow: 0,
            dropping: false,
            needs_resync: false,
        }
    }
}

fn event_us(e: &input_event) -> u64 {
    e.__sec * 1_000_000 + e.__usec
}

impl Decoder {
    fn clear_pending(&mut self) {
        (self.dx, self.dy, self.wheel, self.nkeys) = (0, 0, 0, 0);
    }

    /// Aplica eventos crudos sobre `st`. Función pura sobre las dos estructuras.
    pub fn decode(&mut self, st: &mut InputState, events: &[input_event]) {
        for e in events {
            let (ty, code) = (e.r#type as u32, e.code as u32);
            if ty == EV_SYN && code == SYN_DROPPED {
                // El buffer del kernel se llenó: lo que había en este reporte ya no es confiable.
                self.clear_pending();
                self.dropping = true;
                st.dropped += 1;
                continue;
            }
            if ty == EV_SYN && code == SYN_REPORT {
                if self.dropping {
                    // El SYN_REPORT que cierra la pérdida también se descarta.
                    self.clear_pending();
                    self.dropping = false;
                    self.needs_resync = true;
                    continue;
                }
                st.dx += self.dx as i64;
                st.dy += self.dy as i64;
                st.wheel += self.wheel as i64;
                for t in &self.keys[..self.nkeys] {
                    if t.value == 0 || t.value == 1 {
                        set_bit(&mut st.down, t.code as u32, t.value == 1);
                    }
                    st.push_key(*t);
                }
                st.reports += 1;
                st.last_report_us = event_us(e);
                self.clear_pending();
                continue;
            }
            if self.dropping {
                continue;
            }
            match ty {
                EV_REL if code == REL_X => self.dx += e.value,
                EV_REL if code == REL_Y => self.dy += e.value,
                EV_REL if code == REL_WHEEL => self.wheel += e.value,
                EV_KEY if code < KEY_CNT && (0..=2).contains(&e.value) => {
                    if self.nkeys == PENDING_KEYS {
                        self.overflow += 1;
                    } else {
                        self.keys[self.nkeys] = Key {
                            t_us: event_us(e),
                            code: code as u16,
                            value: e.value as i8,
                        };
                        self.nkeys += 1;
                    }
                }
                // EV_MSC (MSC_SCAN acompaña a cada tecla), EV_LED, EV_REP…: no cambian el estado.
                _ => {}
            }
        }
    }
}
