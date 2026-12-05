// Prueba de la decodificación de evdev, sin dispositivos: secuencias de struct input_event con la
// forma exacta que entrega el kernel (la misma que muestra evtest con un mouse y un teclado USB),
// pasadas por evdev_decode, y la clasificación por capacidades.
// Uso: input_decode. Sale 0 si todo pasa.

#include "evdev.h"

#include <stdio.h>

static int failures = 0;

#define CHECK(cond)                                                                          \
  do {                                                                                       \
    if (!(cond)) {                                                                           \
      printf("FALLA %s:%d: %s\n", __FILE__, __LINE__, #cond);                                \
      failures++;                                                                            \
    }                                                                                        \
  } while (0)

// Un evento con timestamp en µs (el kernel lo da como timeval).
static struct input_event ev(uint64_t t_us, uint16_t type, uint16_t code, int32_t value) {
  struct input_event e = {};
  e.input_event_sec = (long)(t_us / 1'000'000u);
  e.input_event_usec = (long)(t_us % 1'000'000u);
  e.type = type;
  e.code = code;
  e.value = value;
  return e;
}
#define SYN(t) ev(t, EV_SYN, SYN_REPORT, 0)
#define N(a) (sizeof(a) / sizeof((a)[0]))

static void set(unsigned long *bits, unsigned n) {
  bits[n / EVDEV_BITS_PER_LONG] |= 1ul << (n % EVDEV_BITS_PER_LONG);
}

static void test_classify(void) {
  // "Power Button" de esta máquina: EV_KEY con KEY_POWER y nada más. No es un teclado.
  struct evdev_caps power = {};
  set(power.ev, EV_SYN);
  set(power.ev, EV_KEY);
  set(power.key, KEY_POWER);
  CHECK(evdev_classify(&power) == 0);

  // Teclado: las teclas 1..31 y más.
  struct evdev_caps kbd = {};
  set(kbd.ev, EV_KEY);
  set(kbd.ev, EV_MSC);
  set(kbd.ev, EV_LED);
  for (unsigned k = KEY_ESC; k <= KEY_KPDOT; k++)
    set(kbd.key, k);
  CHECK(evdev_classify(&kbd) == EVDEV_KEYBOARD);

  // Le falta una (KEY_TAB): no es un teclado completo.
  struct evdev_caps partial = kbd;
  partial.key[0] &= ~(1ul << KEY_TAB);
  CHECK(evdev_classify(&partial) == 0);

  // Mouse con rueda.
  struct evdev_caps mouse = {};
  set(mouse.ev, EV_KEY);
  set(mouse.ev, EV_REL);
  set(mouse.key, BTN_LEFT);
  set(mouse.key, BTN_RIGHT);
  set(mouse.rel, REL_X);
  set(mouse.rel, REL_Y);
  set(mouse.rel, REL_WHEEL);
  CHECK(evdev_classify(&mouse) == (EVDEV_POINTER | EVDEV_WHEEL));

  // Ejes relativos sin botón izquierdo (un dial, por ejemplo): no es un mouse.
  struct evdev_caps dial = mouse;
  dial.key[BTN_LEFT / EVDEV_BITS_PER_LONG] &= ~(1ul << (BTN_LEFT % EVDEV_BITS_PER_LONG));
  CHECK((evdev_classify(&dial) & EVDEV_POINTER) == 0);
}

static void test_motion(void) {
  struct evdev_decoder d = {};
  struct evdev_input in = {};
  // Movimiento de mouse: REL_X y REL_Y en el mismo reporte.
  const struct input_event a[] = {
      ev(1000, EV_REL, REL_X, 3),  ev(1000, EV_REL, REL_Y, -2), SYN(1000),
      ev(9000, EV_REL, REL_X, -1), SYN(9000),
      ev(17000, EV_REL, REL_WHEEL, 1), SYN(17000),
  };
  evdev_decode(&d, &in, a, N(a));
  CHECK(in.dx == 2 && in.dy == -2 && in.wheel == 1);
  CHECK(in.reports == 3);
  CHECK(in.last_report_us == 17000);

  // Un reporte a medias no se ve: REL_X llegó, SYN_REPORT todavía no.
  const struct input_event b[] = {ev(25000, EV_REL, REL_X, 40)};
  evdev_decode(&d, &in, b, N(b));
  CHECK(in.dx == 2);
  CHECK(in.reports == 3);
  // Llega el resto del reporte en otro read(): se aplica entero.
  const struct input_event c[] = {ev(25000, EV_REL, REL_Y, 5), SYN(25000)};
  evdev_decode(&d, &in, c, N(c));
  CHECK(in.dx == 42 && in.dy == 3);
}

static void test_keys(void) {
  struct evdev_decoder d = {};
  struct evdev_input in = {};
  // Teclado USB: cada tecla viene con su MSC_SCAN (código HID) antes del EV_KEY.
  const struct input_event a[] = {
      ev(100, EV_MSC, MSC_SCAN, 0x70029), ev(100, EV_KEY, KEY_ESC, 1), SYN(100),
      ev(600, EV_KEY, KEY_ESC, 2), SYN(600), // autorrepetición
      ev(700, EV_MSC, MSC_SCAN, 0x70029), ev(700, EV_KEY, KEY_ESC, 0), SYN(700),
      // Botón del mouse.
      ev(800, EV_MSC, MSC_SCAN, 0x90001), ev(800, EV_KEY, BTN_LEFT, 1), SYN(800),
  };
  evdev_decode(&d, &in, a, 3);
  CHECK(evdev_is_down(&in, KEY_ESC));
  evdev_decode(&d, &in, a + 3, N(a) - 3);
  CHECK(!evdev_is_down(&in, KEY_ESC));
  CHECK(evdev_is_down(&in, BTN_LEFT));

  struct evdev_key k;
  CHECK(evdev_next_key(&in, &k) && k.code == KEY_ESC && k.value == 1 && k.t_us == 100);
  CHECK(evdev_next_key(&in, &k) && k.code == KEY_ESC && k.value == 2 && k.t_us == 600);
  CHECK(evdev_next_key(&in, &k) && k.code == KEY_ESC && k.value == 0 && k.t_us == 700);
  CHECK(evdev_next_key(&in, &k) && k.code == BTN_LEFT && k.value == 1);
  CHECK(!evdev_next_key(&in, &k));

  // Código fuera de rango y valor inválido: se ignoran, no escriben fuera del bitmap.
  const struct input_event bad[] = {ev(900, EV_KEY, KEY_CNT, 1), ev(900, EV_KEY, KEY_A, 7),
                                    SYN(900)};
  evdev_decode(&d, &in, bad, N(bad));
  CHECK(!evdev_next_key(&in, &k));
  CHECK(!evdev_is_down(&in, KEY_A));
  CHECK(!evdev_is_down(&in, KEY_CNT));
}

static void test_dropped(void) {
  struct evdev_decoder d = {};
  struct evdev_input in = {};
  // Se llenó el buffer del kernel: lo de antes de SYN_DROPPED en el reporte, y todo hasta el
  // próximo SYN_REPORT inclusive, se descarta.
  const struct input_event a[] = {
      ev(10, EV_REL, REL_X, 100),  ev(10, EV_SYN, SYN_DROPPED, 0),
      ev(20, EV_REL, REL_X, 50),   ev(20, EV_KEY, KEY_A, 1), SYN(20),
      ev(30, EV_REL, REL_X, 7),    SYN(30),
  };
  evdev_decode(&d, &in, a, N(a));
  CHECK(in.dx == 7);
  CHECK(in.dropped == 1);
  CHECK(in.reports == 1);
  CHECK(in.needs_resync && d.resync);
  CHECK(!evdev_is_down(&in, KEY_A)); // se perdió; evdev_resync lo recupera con EVIOCGKEY
}

static void test_limits(void) {
  struct evdev_decoder d = {};
  struct evdev_input in = {};
  // Más transiciones en un reporte que las que entran: se cuentan, no se pisan.
  struct input_event a[EVDEV_PENDING_KEYS + 2];
  for (unsigned i = 0; i < EVDEV_PENDING_KEYS + 1; i++)
    a[i] = ev(1, EV_KEY, (uint16_t)(KEY_ESC + i), 1);
  a[EVDEV_PENDING_KEYS + 1] = SYN(1);
  evdev_decode(&d, &in, a, N(a));
  CHECK(d.overflow == 1);
  CHECK(in.q_len == EVDEV_PENDING_KEYS);

  // Cola llena: las que no entran cuentan como perdidas.
  struct evdev_input full = {};
  for (unsigned i = 0; i < EVDEV_KEYQ + 6; i++) {
    const struct input_event p[] = {ev(i, EV_KEY, KEY_A, (int32_t)(i % 2 == 0)), SYN(i)};
    evdev_decode(&d, &full, p, N(p));
  }
  CHECK(full.q_len == EVDEV_KEYQ);
  CHECK(full.q_lost == 6);
  struct evdev_key k;
  CHECK(evdev_next_key(&full, &k) && k.t_us == 0); // la más vieja sigue primera
}

int main(void) {
  // El layout que el kernel copia en read(): 24 bytes en x86_64 (timeval de 16 + 2 + 2 + 4).
  CHECK(sizeof(struct input_event) == 24);
  test_classify();
  test_motion();
  test_keys();
  test_dropped();
  test_limits();
  if (failures) {
    printf("input_decode: %d fallas\n", failures);
    return 1;
  }
  printf("input_decode: OK (clasificación, movimiento, teclas, SYN_DROPPED, límites)\n");
  return 0;
}
