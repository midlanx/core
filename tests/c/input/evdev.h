// Input directo del kernel: evdev (/dev/input/event*), sin libinput, sin libevdev, sin udev.
//
// Prototipo en C23 de la fase 4 de MidlandUI. Mide y prueba la interfaz del kernel; la versión
// con ownership va en la capa Rust (ADR 0003). Tres partes:
//
//   1. Abrir y clasificar: open(O_NONBLOCK) + los ioctls EVIOCG* (nombre, id, bits de capacidad).
//      La clasificación es una función pura sobre los bits, testeable sin dispositivos.
//   2. Decodificar: el protocolo de evdev es por *reportes*. Los eventos llegan sueltos (EV_REL,
//      EV_KEY, EV_MSC…) y sólo forman un estado coherente al llegar SYN_REPORT. Si el buffer del
//      kernel se llena, llega SYN_DROPPED: se descarta todo hasta el próximo SYN_REPORT inclusive
//      y se relee el estado de las teclas con EVIOCGKEY (Documentation/input/event-codes.rst).
//   3. Bombear: read() no bloqueante hasta EAGAIN, de a struct input_event enteros.
//
// Todos los timestamps son CLOCK_MONOTONIC en µs (se pide con EVIOCSCLOCKID al abrir), así se
// comparan directo con clock_gettime(CLOCK_MONOTONIC) para medir latencia.
#pragma once

#if !defined(__STDC_VERSION__) || __STDC_VERSION__ < 202311L
#error "evdev.h es C23 (bool, nullptr, enums con tipo base): compilar con -std=c23"
#endif

#include <linux/input.h>
#include <stddef.h>
#include <stdint.h>

#define EVDEV_BITS_PER_LONG (8 * sizeof(unsigned long))
#define EVDEV_LONGS(n) (((n) + EVDEV_BITS_PER_LONG - 1) / EVDEV_BITS_PER_LONG)

static inline bool evdev_bit(const unsigned long *bits, unsigned n) {
  return (bits[n / EVDEV_BITS_PER_LONG] >> (n % EVDEV_BITS_PER_LONG)) & 1ul;
}

// Qué es un dispositivo, según sus capacidades. Puede ser varias cosas a la vez (hay teclados
// con touchpad que exponen todo en un solo nodo).
enum evdev_kind : uint32_t {
  EVDEV_KEYBOARD = 1u << 0, // EV_KEY con las teclas 1..31 (KEY_ESC..KEY_S): un teclado de verdad
  EVDEV_POINTER = 1u << 1,  // EV_REL con REL_X, REL_Y y BTN_LEFT: un mouse
  EVDEV_WHEEL = 1u << 2,    // EV_REL con REL_WHEEL
};

// Bits de capacidad tal como los devuelve EVIOCGBIT.
struct evdev_caps {
  unsigned long ev[EVDEV_LONGS(EV_CNT)];
  unsigned long key[EVDEV_LONGS(KEY_CNT)];
  unsigned long rel[EVDEV_LONGS(REL_CNT)];
};

// Función pura: de los bits a enum evdev_kind. El criterio de teclado es el de input_id de udev
// (las primeras 31 teclas presentes): descarta "Power Button" y "Video Bus", que tienen EV_KEY
// pero sólo un par de teclas.
uint32_t evdev_classify(const struct evdev_caps *caps);

// Una transición de tecla o botón (los botones del mouse también son EV_KEY: BTN_LEFT = 0x110).
struct evdev_key {
  uint64_t t_us;  // timestamp del kernel, CLOCK_MONOTONIC
  uint16_t code;  // KEY_* o BTN_*
  int8_t value;   // 0 suelta, 1 aprieta, 2 autorrepetición
};

enum {
  EVDEV_KEYQ = 64,        // cola de transiciones consolidadas que la app todavía no leyó
  EVDEV_PENDING_KEYS = 32 // transiciones dentro de un mismo reporte (antes de SYN_REPORT)
};

// Estado consolidado. Sólo cambia en SYN_REPORT: la app nunca ve medio reporte (por ejemplo, el
// REL_X de un movimiento sin su REL_Y). Varios dispositivos (teclado y mouse) alimentan el mismo.
struct evdev_input {
  int64_t dx, dy, wheel;                 // movimiento relativo acumulado; se consume con take
  unsigned long down[EVDEV_LONGS(KEY_CNT)]; // teclas y botones apretados ahora
  struct evdev_key queue[EVDEV_KEYQ];    // transiciones en orden, para leer con evdev_next_key
  uint32_t q_head, q_len;
  uint64_t q_lost;                       // transiciones perdidas por cola llena (falla visible)
  uint64_t reports;                      // SYN_REPORT aplicados
  uint64_t dropped;                      // SYN_DROPPED recibidos
  uint64_t last_report_us;               // timestamp del último SYN_REPORT aplicado, de
                                         // cualquier dispositivo: la edad del input más nuevo
  bool needs_resync;                     // hubo SYN_DROPPED: releer teclas con evdev_resync
};

// Lo que llegó de un dispositivo desde su último SYN_REPORT. Uno por dispositivo: los reportes
// de dos dispositivos no se mezclan.
struct evdev_decoder {
  int32_t dx, dy, wheel;
  struct evdev_key keys[EVDEV_PENDING_KEYS];
  uint32_t nkeys;
  uint64_t overflow; // transiciones de un reporte que no entraron en keys[] (falla visible)
  bool dropping;     // después de SYN_DROPPED, hasta el próximo SYN_REPORT inclusive
  bool resync;       // terminó un SYN_DROPPED: evdev_pump relee las teclas con EVIOCGKEY
};

// Aplica eventos crudos. Función pura sobre las dos estructuras: es lo que testea input_decode con
// secuencias grabadas, sin dispositivos.
void evdev_decode(struct evdev_decoder *d, struct evdev_input *in, const struct input_event *ev,
                  size_t n);

static inline bool evdev_is_down(const struct evdev_input *in, unsigned code) {
  return code < KEY_CNT && evdev_bit(in->down, code);
}

// Saca la próxima transición de la cola. false si no hay.
bool evdev_next_key(struct evdev_input *in, struct evdev_key *out);

// Un dispositivo abierto. Es dueño de `fd`: evdev_close lo cierra (y suelta el grab, si lo hay).
struct evdev_device {
  int fd;
  uint32_t kinds; // enum evdev_kind
  struct input_id id;
  struct evdev_caps caps;
  struct evdev_decoder dec;
  bool grabbed;
  char path[32];
  char name[128];
};

// Abre `path` (O_RDONLY | O_NONBLOCK | O_CLOEXEC), pide timestamps CLOCK_MONOTONIC, lee nombre, id
// y capacidades, y clasifica. Devuelve 0 o -errno (-EACCES sin permiso). Con error, dev->fd = -1.
int evdev_open(struct evdev_device *dev, const char *path);

// EVIOCGRAB: con `on`, este fd recibe los eventos en exclusiva; ni la consola (el handler kbd del
// kernel) ni otros lectores los ven. Así una tecla apretada en la app no se escribe en la tty de
// abajo. El kernel suelta el grab solo al cerrar el fd, también si el proceso muere.
int evdev_grab(struct evdev_device *dev, bool on);

void evdev_close(struct evdev_device *dev);

// Recorre /dev/input/event*, abre los que tengan alguno de los `want` (enum evdev_kind) y cierra
// el resto. Devuelve cuántos dejó en out[0..max). En `denied` cuenta los que dieron EACCES: si
// hay dispositivos pero ninguno se pudo abrir, el problema es de permisos, no de hardware.
// Sólo out[0..n) son válidos; out[n] puede quedar escrito con fd = -1 (se usó de prueba).
size_t evdev_scan(struct evdev_device *out, size_t max, uint32_t want, size_t *seen,
                  size_t *denied);

// Como evdev_scan, pero si no hay ninguno espera a que aparezca, hasta `timeout_ms` (-1: sin
// plazo). Con `name_prefix` distinto de nullptr, sólo cuentan los dispositivos cuyo nombre empieza
// así (los tests lo usan para no tomar un teclado real).
//
// Vigila /dev/input con inotify (IN_CREATE | IN_ATTRIB). El nodo nuevo nace root:input 0660, y
// el ACL se lo pone udev o logind un instante después: un EACCES en ese momento no es definitivo.
// Por eso se reintenta en cada IN_ATTRIB, y además cada 250 ms por las dudas. El watch se pone
// antes del primer escaneo, así no se pierde un dispositivo que aparece justo en el medio.
// Devuelve cuántos dejó en out[0..max), 0 si venció el plazo, o -errno.
int evdev_wait(struct evdev_device *out, size_t max, uint32_t want, const char *name_prefix,
               int timeout_ms);

// Lee del fd hasta EAGAIN y decodifica sobre `in`. Devuelve la cantidad de eventos leídos, o
// -errno (-ENODEV si el dispositivo se desenchufó). Si hubo SYN_DROPPED, resincroniza sola.
int evdev_pump(struct evdev_device *dev, struct evdev_input *in);

// Después de SYN_DROPPED: relee con EVIOCGKEY qué teclas de este dispositivo están apretadas,
// actualiza in->down y encola como transiciones las que cambiaron mientras se perdían eventos
// (si no, un Esc apretado durante la pérdida no llegaría nunca). Devuelve 0 o -errno.
int evdev_resync(struct evdev_device *dev, struct evdev_input *in);

// Nombre corto de una tecla o botón para logs ("KEY_ESC", "BTN_LEFT"); "?" si no está en la tabla.
const char *evdev_key_name(unsigned code);
