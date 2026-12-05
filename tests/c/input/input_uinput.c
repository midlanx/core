// Ida y vuelta por un dispositivo virtual, contra el kernel real: se crea un teclado+mouse con
// /dev/uinput, se le inyectan eventos, y se leen por su nodo /dev/input/eventN con el módulo evdev
// (evdev_open, evdev_pump, evdev_next_key). Cubre lo que input_decode no puede: el kernel de
// verdad (timestamps CLOCK_MONOTONIC, EVIOCGRAB, SYN_DROPPED por desborde, EVIOCGKEY) y mide la
// latencia write() -> evdev_pump(). También: un "Power Button" virtual no se clasifica como teclado,
// evdev_wait ve un teclado que aparece tarde (inotify) y evdev_pump da -ENODEV al desenchufar.
// Uso: input_uinput. Sale 0 si todo pasa, 77 (SKIP) si no hay /dev/uinput o permisos, 1 si falla.

#include "evdev.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/uinput.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <time.h>
#include <unistd.h>

#define DEV_NAME "midland-input-test"
#define POWER_NAME "midland-input-test-power"
#define LATE_NAME "midland-input-test-late"
#define DEADLINE_US 2'000'000u

static uint64_t now_us(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return (uint64_t)ts.tv_sec * 1'000'000u + (uint64_t)ts.tv_nsec / 1'000u;
}

static void sleep_ms(long ms) {
  struct timespec ts = {.tv_sec = 0, .tv_nsec = ms * 1'000'000L};
  nanosleep(&ts, nullptr);
}

// Falla fuerte: imprime y salta a la limpieza (que siempre destruye el dispositivo virtual).
#define REQUIRE(cond, ...)                                                                   \
  do {                                                                                       \
    if (!(cond)) {                                                                           \
      printf("FALLA %s:%d: ", __FILE__, __LINE__);                                           \
      printf(__VA_ARGS__);                                                                   \
      printf("\n");                                                                          \
      rc = 1;                                                                                \
      goto out;                                                                              \
    }                                                                                        \
  } while (0)

// Un evento hacia uinput. El kernel pone el timestamp: lo dejamos en cero.
static bool emit(int fd, uint16_t type, uint16_t code, int32_t value) {
  struct input_event e = {};
  e.type = type;
  e.code = code;
  e.value = value;
  return write(fd, &e, sizeof e) == (ssize_t)sizeof e;
}

static bool syn(int fd) { return emit(fd, EV_SYN, SYN_REPORT, 0); }

// Un reporte completo (un evento + SYN_REPORT) en un solo write: el kernel los ve contiguos.
static bool report(int fd, uint16_t type, uint16_t code, int32_t value) {
  struct input_event e[2] = {};
  e[0].type = type;
  e[0].code = code;
  e[0].value = value;
  e[1].type = EV_SYN;
  e[1].code = SYN_REPORT;
  return write(fd, e, sizeof e) == (ssize_t)sizeof e;
}

// Espera (poll + pump) hasta que in->reports llegue a `reports` o venza el plazo. false si venció.
static bool pump_until(struct evdev_device *dev, struct evdev_input *in, uint64_t reports,
                       uint64_t deadline) {
  while (in->reports < reports) {
    uint64_t t = now_us();
    if (t >= deadline)
      return false;
    struct pollfd p = {.fd = dev->fd, .events = POLLIN};
    int r = poll(&p, 1, (int)((deadline - t + 999) / 1000));
    if (r < 0 && errno != EINTR)
      return false;
    if (r > 0 && evdev_pump(dev, in) < 0)
      return false;
  }
  return true;
}

// Busca el nodo eventM del dispositivo en /sys/devices/virtual/input/<sysname>/. Reintenta hasta
// `deadline`: sysfs y devtmpfs lo crean de forma asíncrona. Devuelve el número M, o -1.
static int find_event_number(const char *sysname, uint64_t deadline) {
  char dir[128];
  snprintf(dir, sizeof dir, "/sys/devices/virtual/input/%s", sysname);
  for (;;) {
    DIR *d = opendir(dir);
    if (d != nullptr) {
      struct dirent *e;
      while ((e = readdir(d)) != nullptr) {
        if (strncmp(e->d_name, "event", 5) == 0 && e->d_name[5] >= '0' && e->d_name[5] <= '9') {
          int m = atoi(e->d_name + 5);
          closedir(d);
          return m;
        }
      }
      closedir(d);
    }
    if (now_us() >= deadline)
      return -1;
    sleep_ms(10);
  }
}

static int cmp_u64(const void *a, const void *b) {
  uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
  return (x > y) - (x < y);
}

// Los dispositivos que crea esta prueba, por su nombre de sysfs (inputN). Antes de salir se
// espera a que el kernel los saque: si no, una prueba que corre después (input_probe) los vería
// como si fueran hardware. Lo llenan setup_device y setup_keys (también desde el hilo del
// teclado tardío, que corre mientras el hilo principal sólo espera).
static char g_created[8][64];
static _Atomic int g_ncreated;

static void record_created(int ufd) {
  int i = g_ncreated++;
  if (i < 8 && ioctl(ufd, UI_GET_SYSNAME(sizeof g_created[i]), g_created[i]) < 0)
    g_created[i][0] = '\0';
}

// Espera hasta `deadline` a que no quede ninguno en sysfs. Devuelve cuántos quedan.
static int wait_created_gone(uint64_t deadline);

static bool setup_device(int ufd) {
  if (ioctl(ufd, UI_SET_EVBIT, EV_SYN) < 0 || ioctl(ufd, UI_SET_EVBIT, EV_KEY) < 0 ||
      ioctl(ufd, UI_SET_EVBIT, EV_REL) < 0)
    return false;
  // Teclas 1..31 (KEY_ESC..KEY_S): lo que evdev_classify pide para un teclado.
  for (int k = 1; k <= 31; k++)
    if (ioctl(ufd, UI_SET_KEYBIT, k) < 0)
      return false;
  const int extra[] = {KEY_UP, KEY_DOWN, KEY_LEFT, KEY_RIGHT, KEY_A, BTN_LEFT, BTN_RIGHT, BTN_MIDDLE};
  for (size_t i = 0; i < sizeof extra / sizeof extra[0]; i++)
    if (ioctl(ufd, UI_SET_KEYBIT, extra[i]) < 0)
      return false;
  if (ioctl(ufd, UI_SET_RELBIT, REL_X) < 0 || ioctl(ufd, UI_SET_RELBIT, REL_Y) < 0 ||
      ioctl(ufd, UI_SET_RELBIT, REL_WHEEL) < 0)
    return false;
  struct uinput_setup us = {};
  us.id.bustype = BUS_VIRTUAL;
  us.id.vendor = 0x1234;
  us.id.product = 0x5678;
  us.id.version = 1;
  snprintf(us.name, sizeof us.name, "%s", DEV_NAME);
  if (ioctl(ufd, UI_DEV_SETUP, &us) < 0)
    return false;
  if (ioctl(ufd, UI_DEV_CREATE) < 0)
    return false;
  record_created(ufd);
  return true;
}

// Un dispositivo sólo de teclas first..last, para clasificarlo sin mouse (teclado de verdad con
// 1..31; el "Power Button" real tiene sólo KEY_POWER).
static bool setup_keys(int ufd, const char *name, int first, int last) {
  if (ioctl(ufd, UI_SET_EVBIT, EV_SYN) < 0 || ioctl(ufd, UI_SET_EVBIT, EV_KEY) < 0)
    return false;
  for (int k = first; k <= last; k++)
    if (ioctl(ufd, UI_SET_KEYBIT, k) < 0)
      return false;
  struct uinput_setup us = {};
  us.id.bustype = BUS_VIRTUAL;
  us.id.vendor = 0x1234;
  us.id.product = 0x5679;
  us.id.version = 1;
  snprintf(us.name, sizeof us.name, "%s", name);
  if (ioctl(ufd, UI_DEV_SETUP, &us) < 0)
    return false;
  if (ioctl(ufd, UI_DEV_CREATE) < 0)
    return false;
  record_created(ufd);
  return true;
}

// Del fd de uinput al nodo /dev/input/eventM abierto con evdev_open. Reintenta hasta `deadline`
// (sysfs, devtmpfs y el ACL de udev llegan de forma asíncrona). 0 o -errno (-ETIMEDOUT si el
// nodo no apareció, -EACCES/-EPERM si no hay permiso).
static int open_event_node(int ufd, struct evdev_device *dev, uint64_t deadline, char *path,
                           size_t path_size) {
  char sysname[64] = {};
  if (ioctl(ufd, UI_GET_SYSNAME(sizeof sysname), sysname) < 0)
    return -errno;
  int m = find_event_number(sysname, deadline);
  if (m < 0)
    return -ETIMEDOUT;
  snprintf(path, path_size, "/dev/input/event%d", m);
  // ENOENT: devtmpfs todavía no creó el nodo. EACCES/EPERM: el nodo nace root:input 0660 y el ACL
  // (regla de udev o logind) llega un instante después. Las dos se reintentan hasta el plazo; si
  // al vencer sigue EACCES, el que llama lo informa como SKIP de permisos.
  for (;;) {
    int orc = evdev_open(dev, path);
    bool transient = orc == -ENOENT || orc == -EACCES || orc == -EPERM;
    if (!transient || now_us() >= deadline)
      return orc;
    sleep_ms(10);
  }
}

// Un archivo de /sys/devices/virtual/input/<sysname>/<file>, con NUL. 0 o -errno.
static int read_sysfs(const char *sysname, const char *file, char *buf, size_t size) {
  char p[160];
  snprintf(p, sizeof p, "/sys/devices/virtual/input/%s/%s", sysname, file);
  int fd = open(p, O_RDONLY | O_CLOEXEC);
  if (fd < 0)
    return -errno;
  size_t n = 0;
  while (n + 1 < size) {
    ssize_t r = read(fd, buf + n, size - 1 - n);
    if (r < 0 && errno == EINTR)
      continue;
    if (r < 0) {
      int e = errno;
      close(fd);
      return -e;
    }
    if (r == 0)
      break;
    n += (size_t)r;
  }
  close(fd);
  buf[n] = '\0';
  if (n > 0 && buf[n - 1] == '\n')
    buf[n - 1] = '\0';
  return 0;
}

// Un bitmap de capabilities/ en sysfs: palabras de unsigned long en hex, de la más alta a la más
// baja, separadas por espacios y sin las palabras en cero de arriba (input_print_bitmap,
// drivers/input/input.c:1494). Son los mismos bits que devuelve EVIOCGBIT. 0 o -EINVAL.
static int parse_bitmap(const char *s, unsigned long *bits, size_t nlongs) {
  unsigned long w[64];
  size_t k = 0;
  while (*s != '\0') {
    while (*s == ' ')
      s++;
    if (*s == '\0')
      break;
    char *end;
    errno = 0;
    unsigned long v = strtoul(s, &end, 16);
    if (end == s || errno != 0 || k == nlongs || k == sizeof w / sizeof w[0])
      return -EINVAL;
    w[k++] = v;
    s = end;
  }
  memset(bits, 0, nlongs * sizeof bits[0]);
  for (size_t i = 0; i < k; i++)
    bits[k - 1 - i] = w[i];
  return 0;
}

// Nombre y capacidades de un dispositivo de input por sysfs, que cualquiera puede leer: para
// clasificar sin abrir el nodo cuando el nodo es root:input 0660 sin ACL. 0 o -errno.
static int caps_from_sysfs(const char *sysname, struct evdev_caps *c, char *name, size_t name_size) {
  char buf[1024];
  int r = read_sysfs(sysname, "name", name, name_size);
  if (r == 0)
    r = read_sysfs(sysname, "capabilities/ev", buf, sizeof buf);
  if (r == 0)
    r = parse_bitmap(buf, c->ev, sizeof c->ev / sizeof c->ev[0]);
  if (r == 0)
    r = read_sysfs(sysname, "capabilities/key", buf, sizeof buf);
  if (r == 0)
    r = parse_bitmap(buf, c->key, sizeof c->key / sizeof c->key[0]);
  if (r == 0)
    r = read_sysfs(sysname, "capabilities/rel", buf, sizeof buf);
  if (r == 0)
    r = parse_bitmap(buf, c->rel, sizeof c->rel / sizeof c->rel[0]);
  return r;
}

static int wait_created_gone(uint64_t deadline) {
  for (;;) {
    int left = 0;
    int n = g_ncreated < 8 ? g_ncreated : 8;
    for (int i = 0; i < n; i++) {
      if (g_created[i][0] == '\0')
        continue;
      char p[128];
      snprintf(p, sizeof p, "/sys/devices/virtual/input/%s", g_created[i]);
      int fd = open(p, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
      if (fd >= 0) {
        close(fd);
        left++;
      }
    }
    if (left == 0 || now_us() >= deadline)
      return left;
    sleep_ms(10);
  }
}

static void close_dev(struct evdev_device *d) {
  if (d->fd >= 0) {
    evdev_close(d);
    d->fd = -1;
  }
}

// Destruye (si se creó) y cierra un fd de uinput. Deja *fd en -1 y *created en false: se puede
// llamar de nuevo sin destruir dos veces.
static void uinput_free(int *fd, bool *created) {
  if (*created) {
    ioctl(*fd, UI_DEV_DESTROY);
    *created = false;
  }
  if (*fd >= 0) {
    close(*fd);
    *fd = -1;
  }
}

// El teclado que aparece tarde (caso B). Lo crea un hilo; main lo destruye después del join
// (el join da el orden de memoria).
struct late_dev {
  int ufd;
  bool created;
  int err;
};

static void *late_thread(void *arg) {
  struct late_dev *l = arg;
  sleep_ms(300);
  l->ufd = open("/dev/uinput", O_WRONLY | O_NONBLOCK | O_CLOEXEC);
  if (l->ufd < 0) {
    l->err = errno;
    return nullptr;
  }
  if (!setup_keys(l->ufd, LATE_NAME, 1, 31)) {
    l->err = errno;
    return nullptr;
  }
  l->created = true;
  return nullptr;
}

int main(void) {
  int rc = 0;
  bool created = false, opened = false;
  struct evdev_device dev = {.fd = -1};
  struct evdev_input in = {};
  uint64_t lat[1000];
  // Dispositivo "Power Button" (caso A).
  int pfd = -1;
  bool pcreated = false;
  const char *power_via = "evdev"; // de dónde salieron los bits del Power Button
  struct evdev_device pdev = {.fd = -1};
  // Teclado tardío (caso B): el hilo, su estado y los dispositivos que devuelve evdev_wait.
  struct late_dev late = {.ufd = -1};
  pthread_t th;
  bool th_started = false, th_joined = false;
  struct evdev_device wdevs[4];
  for (size_t i = 0; i < 4; i++)
    wdevs[i] = (struct evdev_device){.fd = -1};

  int ufd = open("/dev/uinput", O_WRONLY | O_NONBLOCK | O_CLOEXEC);
  if (ufd < 0) {
    int e = errno;
    if (e == ENOENT || e == EACCES || e == EPERM) {
      printf("SKIP: no se puede abrir /dev/uinput (%s); suele ser root:root 0600: correr como "
             "root o darle permiso (sudo setfacl -m u:$USER:rw /dev/uinput)\n",
             strerror(e));
      return 77;
    }
    printf("FALLA: open(/dev/uinput): %s\n", strerror(e));
    return 1;
  }

  REQUIRE(setup_device(ufd), "no se pudo crear el dispositivo virtual: %s", strerror(errno));
  created = true;

  // Nombre de sysfs (inputN) y de ahí el nodo /dev/input/eventM.
  char path[48];
  uint64_t deadline = now_us() + DEADLINE_US;
  int orc = open_event_node(ufd, &dev, deadline, path, sizeof path);
  if (orc == -EACCES || orc == -EPERM) {
    // El nodo nuevo nace root:input 0660 (regla de udev): hace falta el grupo input o ser root.
    printf("SKIP: no se puede abrir %s (%s): el nodo nuevo es root:input 0660; hace falta el "
           "grupo input o correr como root\n",
           path, strerror(-orc));
    rc = 77;
    goto out;
  }
  REQUIRE(orc != -ETIMEDOUT, "no apareció eventM del dispositivo en 2 s");
  REQUIRE(orc == 0, "abrir el nodo del dispositivo: %s", strerror(-orc));
  opened = true;

  REQUIRE(dev.kinds == (EVDEV_KEYBOARD | EVDEV_POINTER | EVDEV_WHEEL),
          "kinds = 0x%x, esperaba teclado|mouse|rueda", dev.kinds);
  REQUIRE(strcmp(dev.name, DEV_NAME) == 0, "nombre '%s', esperaba '%s'", dev.name, DEV_NAME);
  REQUIRE(dev.id.bustype == BUS_VIRTUAL, "bustype 0x%x, esperaba BUS_VIRTUAL", dev.id.bustype);
  printf("dispositivo: %s (%s) bus=0x%04x vendor=0x%04x product=0x%04x\n", path, dev.name,
         dev.id.bustype, dev.id.vendor, dev.id.product);

  // Antes de inyectar nada: el grab. Sin él, las teclas inyectadas (KEY_ESC, KEY_A) llegarían
  // también al handler de teclado del kernel y se escribirían en la consola del usuario que está
  // en la tty1. Con EVIOCGRAB sólo las ve este fd. Si no se consigue, no se inyecta.
  int grc = evdev_grab(&dev, true);
  REQUIRE(grc == 0, "evdev_grab: %s (no se inyecta sin grab para no tocar la consola)",
          strerror(-grc));

  // --- 1. Movimiento, rueda, botón y tecla ---
  {
    bool ok = report(ufd, EV_REL, REL_X, 10) && emit(ufd, EV_REL, REL_Y, -5) && syn(ufd);
    ok = ok && report(ufd, EV_REL, REL_X, 3);
    ok = ok && report(ufd, EV_REL, REL_WHEEL, -1);
    ok = ok && report(ufd, EV_KEY, BTN_LEFT, 1) && report(ufd, EV_KEY, BTN_LEFT, 0);
    ok = ok && report(ufd, EV_KEY, KEY_ESC, 1) && report(ufd, EV_KEY, KEY_ESC, 0);
    REQUIRE(ok, "write a uinput: %s", strerror(errno));
  }
  // Nota: el primer reporte quedó como [REL_X 10] SYN [REL_Y -5] SYN (dos reportes) porque
  // report() ya cerró el primero. Son 8 reportes en total.
  REQUIRE(pump_until(&dev, &in, 8, now_us() + DEADLINE_US),
          "llegaron %llu de 8 reportes en 2 s", (unsigned long long)in.reports);
  REQUIRE(in.dx == 13 && in.dy == -5 && in.wheel == -1, "dx=%lld dy=%lld wheel=%lld",
          (long long)in.dx, (long long)in.dy, (long long)in.wheel);
  {
    static const struct {
      uint16_t code;
      int8_t value;
    } want[] = {{BTN_LEFT, 1}, {BTN_LEFT, 0}, {KEY_ESC, 1}, {KEY_ESC, 0}};
    uint64_t prev = 0, t_now = now_us();
    for (size_t i = 0; i < sizeof want / sizeof want[0]; i++) {
      struct evdev_key k;
      REQUIRE(evdev_next_key(&in, &k), "falta la transición %zu", i);
      REQUIRE(k.code == want[i].code && k.value == want[i].value,
              "transición %zu: %s=%d, esperaba %s=%d", i, evdev_key_name(k.code), k.value,
              evdev_key_name(want[i].code), want[i].value);
      REQUIRE(k.t_us >= prev, "timestamps decrecientes en la transición %zu", i);
      uint64_t diff = t_now > k.t_us ? t_now - k.t_us : k.t_us - t_now;
      REQUIRE(diff < 1'000'000u, "timestamp a %llu us del reloj monotónico (EVIOCSCLOCKID?)",
              (unsigned long long)diff);
      prev = k.t_us;
    }
    struct evdev_key extra;
    REQUIRE(!evdev_next_key(&in, &extra), "sobraron transiciones en la cola");
  }
  printf("reportes, rueda, botones y teclas: ok (timestamps monotónicos y frescos)\n");

  // --- 2. SYN_DROPPED real ---
  // KEY_A apretada y sin soltar; después se inunda sin leer. El buffer del cliente evdev es chico
  // (unas decenas de eventos): se desborda y el kernel inserta SYN_DROPPED.
  in.dx = in.dy = in.wheel = 0;
  uint64_t dropped_before = in.dropped;
  REQUIRE(report(ufd, EV_KEY, KEY_A, 1), "write KEY_A: %s", strerror(errno));
  for (int i = 0; i < 2000; i++)
    REQUIRE(report(ufd, EV_REL, REL_X, 1), "write de la inundación %d: %s", i, strerror(errno));
  // Se junta todo lo que llegue hasta que no haya más (el kernel ya entregó todo al write).
  {
    uint64_t end = now_us() + 500'000u;
    for (;;) {
      struct pollfd p = {.fd = dev.fd, .events = POLLIN};
      uint64_t t = now_us();
      if (t >= end || poll(&p, 1, (int)((end - t) / 1000)) <= 0)
        break;
      REQUIRE(evdev_pump(&dev, &in) >= 0, "evdev_pump falló");
    }
  }
  REQUIRE(in.dropped - dropped_before >= 1,
          "el kernel no descartó nada: no se ejercitó SYN_DROPPED (¿buffer más grande?)");
  REQUIRE(evdev_is_down(&in, KEY_A), "tras la resincronización KEY_A debería estar apretada");
  printf("SYN_DROPPED: %llu, sobrevivieron %lld de 2000 unidades de movimiento\n",
         (unsigned long long)(in.dropped - dropped_before), (long long)in.dx);
  {
    uint64_t r0 = in.reports;
    REQUIRE(report(ufd, EV_KEY, KEY_A, 0), "write soltar KEY_A: %s", strerror(errno));
    REQUIRE(pump_until(&dev, &in, r0 + 1, now_us() + DEADLINE_US), "no llegó el soltar KEY_A");
    REQUIRE(!evdev_is_down(&in, KEY_A), "KEY_A debería estar suelta");
  }
  // Vaciar la cola: lo que quedó (la transición de KEY_A del resync, etc.) no importa más.
  {
    struct evdev_key k;
    while (evdev_next_key(&in, &k)) {}
  }

  // --- 3. Latencia write() -> evdev_pump() ---
  for (int i = 0; i < 1000; i++) {
    uint64_t r0 = in.reports;
    uint64_t t0 = now_us();
    REQUIRE(report(ufd, EV_REL, REL_X, 1), "write de latencia %d: %s", i, strerror(errno));
    REQUIRE(pump_until(&dev, &in, r0 + 1, t0 + DEADLINE_US), "iteración %d sin reporte", i);
    lat[i] = now_us() - t0;
  }
  qsort(lat, 1000, sizeof lat[0], cmp_u64);
  printf("latencia write->pump (1000 iteraciones): min %llu us, mediana %llu us, max %llu us\n",
         (unsigned long long)lat[0], (unsigned long long)lat[500], (unsigned long long)lat[999]);

  // --- 4. Clasificación negativa contra el kernel real ---
  // Un dispositivo con sólo KEY_POWER, como el "Power Button" de esta máquina: tiene EV_KEY pero
  // no es un teclado. No se le inyecta nada, así que no hace falta grab.
  pfd = open("/dev/uinput", O_WRONLY | O_NONBLOCK | O_CLOEXEC);
  REQUIRE(pfd >= 0, "open(/dev/uinput) para el Power Button: %s", strerror(errno));
  REQUIRE(setup_keys(pfd, POWER_NAME, KEY_POWER, KEY_POWER),
          "no se pudo crear el Power Button virtual: %s", strerror(errno));
  pcreated = true;
  {
    char ppath[48];
    int prc = open_event_node(pfd, &pdev, now_us() + DEADLINE_US, ppath, sizeof ppath);
    if (prc == -EACCES || prc == -EPERM) {
      // El nodo nace root:input 0660 y la regla de uaccess (71-midland-input-uaccess.rules) sólo
      // cubre teclados y mouse: que no haya ACL es lo esperable para algo que no es teclado. Los
      // mismos bits que da EVIOCGBIT están en sysfs, legibles por cualquiera: se clasifica con
      // ellos. Cubre evdev_classify con los bits del kernel; no cubre el EVIOCGBIT de evdev_open,
      // que ya pasó por el dispositivo de arriba.
      char psys[64] = {};
      REQUIRE(ioctl(pfd, UI_GET_SYSNAME(sizeof psys), psys) >= 0, "UI_GET_SYSNAME: %s",
              strerror(errno));
      struct evdev_caps pc = {};
      char pname[128];
      int src = caps_from_sysfs(psys, &pc, pname, sizeof pname);
      REQUIRE(src == 0, "leer nombre y capacidades de %s por sysfs: %s", psys, strerror(-src));
      REQUIRE(strcmp(pname, POWER_NAME) == 0, "nombre '%s' en sysfs, esperaba '%s'", pname,
              POWER_NAME);
      // Sin esto, un sysfs mal leído (todo en cero) daría kinds = 0 y pasaría por casualidad.
      REQUIRE(evdev_bit(pc.ev, EV_KEY) && evdev_bit(pc.key, KEY_POWER) &&
                  !evdev_bit(pc.key, KEY_ESC),
              "sysfs de %s no muestra EV_KEY con sólo KEY_POWER: lectura rota", psys);
      uint32_t pk = evdev_classify(&pc);
      REQUIRE(pk == 0, "el Power Button salió con kinds = 0x%x: debería ser 0 (no es teclado)", pk);
      printf("clasificación negativa: %s sin permiso (%s, esperable: no es teclado ni mouse); "
             "por sysfs (%s): EV_KEY con KEY_POWER, kinds=0: ok, no es un teclado\n",
             ppath, strerror(-prc), psys);
      power_via = "sysfs";
    } else {
      REQUIRE(prc == 0, "abrir el nodo del Power Button: %s", strerror(-prc));
      REQUIRE(strcmp(pdev.name, POWER_NAME) == 0, "nombre '%s', esperaba '%s'", pdev.name,
              POWER_NAME);
      REQUIRE(pdev.kinds == 0,
              "el Power Button salió con kinds = 0x%x: debería ser 0 (no es teclado)", pdev.kinds);
      printf("clasificación negativa: %s (%s) kinds=0: ok, no es un teclado\n", ppath, pdev.name);
    }
  }
  close_dev(&pdev);
  uinput_free(&pfd, &pcreated);

  // --- 5. evdev_wait ve un dispositivo que aparece después (camino de inotify) ---
  // El hilo crea el teclado a los 300 ms. El prefijo del nombre evita tomar un teclado real.
  {
    int trc = pthread_create(&th, nullptr, late_thread, &late);
    REQUIRE(trc == 0, "pthread_create: %s", strerror(trc));
    th_started = true;
    uint64_t t0 = now_us();
    int n = evdev_wait(wdevs, 4, EVDEV_KEYBOARD, LATE_NAME, 3000);
    uint64_t elapsed_ms = (now_us() - t0) / 1000u;
    pthread_join(th, nullptr);
    th_joined = true;
    REQUIRE(late.err == 0 && late.created, "el hilo no pudo crear el teclado tardío: %s",
            strerror(late.err));
    REQUIRE(n >= 0, "evdev_wait: %s", strerror(-n));
    REQUIRE(n == 1, "evdev_wait devolvió %d dispositivos, esperaba 1 (0 = venció el plazo)", n);
    REQUIRE(elapsed_ms >= 250, "evdev_wait volvió en %llu ms: antes de que existiera el teclado",
            (unsigned long long)elapsed_ms);
    REQUIRE(strcmp(wdevs[0].name, LATE_NAME) == 0, "nombre '%s', esperaba '%s'", wdevs[0].name,
            LATE_NAME);
    REQUIRE(wdevs[0].kinds & EVDEV_KEYBOARD, "kinds = 0x%x, esperaba teclado", wdevs[0].kinds);
    printf("evdev_wait: el teclado tardío apareció a los %llu ms (inotify): ok\n",
           (unsigned long long)elapsed_ms);
    for (size_t i = 0; i < 4; i++)
      close_dev(&wdevs[i]);
    uinput_free(&late.ufd, &late.created);

    // El camino del plazo: no existe ningún dispositivo con ese nombre.
    t0 = now_us();
    n = evdev_wait(wdevs, 4, EVDEV_KEYBOARD, "midland-input-test-nonexistent", 300);
    elapsed_ms = (now_us() - t0) / 1000u;
    for (size_t i = 0; i < 4; i++)
      close_dev(&wdevs[i]);
    REQUIRE(n == 0, "evdev_wait devolvió %d, esperaba 0 (plazo vencido)", n);
    REQUIRE(elapsed_ms >= 250 && elapsed_ms <= 1000, "el plazo de 300 ms tardó %llu ms",
            (unsigned long long)elapsed_ms);
    printf("evdev_wait: plazo vencido sin dispositivos tras %llu ms: ok\n",
           (unsigned long long)elapsed_ms);
  }

  // --- 6. ENODEV al desenchufar ---
  // Se destruye el dispositivo con el fd de evdev todavía abierto: es lo que pasa cuando el
  // usuario cambia el hub USB del monitor a otra máquina.
  REQUIRE(ioctl(ufd, UI_DEV_DESTROY) >= 0, "UI_DEV_DESTROY: %s", strerror(errno));
  created = false; // ya destruido: la limpieza no lo destruye de nuevo
  {
    struct pollfd p = {.fd = dev.fd, .events = POLLIN};
    int pr;
    do
      pr = poll(&p, 1, 1000);
    while (pr < 0 && errno == EINTR);
    REQUIRE(pr > 0, "poll no despertó en 1 s tras destruir el dispositivo");
    REQUIRE(p.revents & (POLLHUP | POLLERR), "poll revents = 0x%x, esperaba POLLHUP o POLLERR",
            (unsigned)p.revents);
    // Puede quedar algo pendiente en el buffer antes del error: se lee hasta que falle.
    int prc = 0;
    for (int i = 0; i < 8 && prc >= 0; i++)
      prc = evdev_pump(&dev, &in);
    REQUIRE(prc == -ENODEV, "evdev_pump = %d, esperaba -ENODEV (%d)", prc, -ENODEV);
    printf("desenchufe: poll revents=0x%x, evdev_pump = -ENODEV: ok\n", (unsigned)p.revents);
  }
  printf("input_uinput: OK (dx/dy/rueda/teclas, %llu SYN_DROPPED, latencia mediana %llu us, "
         "Power Button por %s, evdev_wait, ENODEV)\n",
         (unsigned long long)in.dropped, (unsigned long long)lat[500], power_via);

out:
  // Cada recurso se libera por su cuenta; los flags evitan destruir dos veces.
  if (th_started && !th_joined)
    pthread_join(th, nullptr);
  for (size_t i = 0; i < 4; i++)
    close_dev(&wdevs[i]);
  uinput_free(&late.ufd, &late.created);
  close_dev(&pdev);
  uinput_free(&pfd, &pcreated);
  if (opened)
    close_dev(&dev);
  uinput_free(&ufd, &created);
  // Que no quede ningún dispositivo de prueba vivo para la prueba siguiente.
  int left = wait_created_gone(now_us() + DEADLINE_US);
  if (left > 0) {
    printf("FALLA: %d dispositivos de prueba siguen en sysfs 2 s después de destruirlos\n", left);
    if (rc != 77)
      rc = 1;
  } else if (rc == 0) {
    printf("limpieza: los %d dispositivos de prueba desaparecieron de sysfs\n", (int)g_ncreated);
  }
  return rc;
}
