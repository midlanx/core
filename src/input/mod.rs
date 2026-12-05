//! Input directo de evdev (`/dev/input/event*`), sin libinput, libevdev ni udev. La versión con
//! dueño de `tests/input/evdev.c`.
//!
//! - [`decode`]: clasificar y decodificar, funciones puras.
//! - [`InputDevice`]: dueño del fd de un dispositivo; [`Grab`] es el préstamo exclusivo.
//! - [`scan`] y [`wait`]: encontrar dispositivos, o esperar a que aparezcan.

pub mod decode;
mod device;

pub use decode::{classify, Caps, Decoder, InputState, Key, Kinds};
pub use device::{scan, wait, Grab, GrabError, InputDevice, ScanStats};
