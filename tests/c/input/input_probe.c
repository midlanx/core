// Lista los dispositivos de entrada reales (teclados y mouse) y, si se pide, los lee en vivo.
// Uso: input_probe [segundos] [--grab]
//   sin segundos: sólo lista y sale 0.
//   con segundos: lee hasta el plazo o hasta que se apriete Esc. Imprime movimiento acumulado y
//   cada transición de tecla con su edad (ahora - timestamp del kernel).
//   --grab: toma los teclados en exclusiva, así lo que se teclee no llega a la tty.
// Sale 77 (SKIP) si no hay /dev/input, no hay permisos o no hay teclado ni mouse.

#include "evdev.h"

#include <errno.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#define TEST_PREFIX "midland-input-test" // los nombres de input_uinput
#define MAX_DEVS 32

static uint64_t now_us(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return (uint64_t)ts.tv_sec * 1'000'000u + (uint64_t)ts.tv_nsec / 1'000u;
}

static void print_kinds(uint32_t k) {
  if (k & EVDEV_KEYBOARD)
    printf(" teclado");
  if (k & EVDEV_POINTER)
    printf(" mouse");
  if (k & EVDEV_WHEEL)
    printf(" rueda");
}

int main(int argc, char **argv) {
  long seconds = 0;
  bool grab = false;
  for (int i = 1; i < argc; i++) {
    if (strcmp(argv[i], "--grab") == 0) {
      grab = true;
    } else {
      char *end;
      seconds = strtol(argv[i], &end, 10);
      if (*end != '\0' || seconds < 0) {
        printf("uso: input_probe [segundos] [--grab]\n");
        return 2;
      }
    }
  }

  static struct evdev_device devs[MAX_DEVS];
  for (size_t i = 0; i < MAX_DEVS; i++)
    devs[i].fd = -1;
  size_t seen = 0, denied = 0;
  size_t n = evdev_scan(devs, MAX_DEVS, EVDEV_KEYBOARD | EVDEV_POINTER | EVDEV_WHEEL, &seen,
                        &denied);

  // Los dispositivos virtuales de las pruebas (input_uinput: "midland-input-test…") no son
  // hardware: si quedaron vivos, contarlos haría salir OK sin ningún teclado ni mouse real.
  size_t ignored = 0;
  for (size_t i = 0; i < n;) {
    if (strncmp(devs[i].name, TEST_PREFIX, sizeof TEST_PREFIX - 1) == 0) {
      printf("ignorado: %s \"%s\" (dispositivo de prueba, no es hardware)\n", devs[i].path,
             devs[i].name);
      evdev_close(&devs[i]);
      devs[i] = devs[n - 1];
      devs[n - 1].fd = -1;
      n--;
      ignored++;
    } else {
      i++;
    }
  }

  if (seen == 0) {
    printf("SKIP: no hay nodos /dev/input/event* visibles (¿sandbox sin /dev/input?)\n");
    return 77;
  }
  if (n == 0 && ignored > 0) {
    printf("SKIP: sólo hay dispositivos de prueba (%zu); ningún teclado ni mouse real (%zu sin "
           "permiso)\n",
           ignored, denied);
    return 77;
  }
  if (n == 0 && denied > 0) {
    printf("SKIP: %zu dispositivos de entrada, ninguno se pudo abrir: sin permiso. Probá "
           "'sudo setfacl -m u:$USER:rw /dev/input/event*'\n",
           denied);
    return 77;
  }
  if (n == 0) {
    printf("SKIP: hay %zu dispositivos de entrada pero ninguno es teclado ni mouse\n", seen);
    return 77;
  }

  printf("%zu dispositivos de entrada vistos, %zu teclados/mouse abiertos (%zu sin permiso)\n",
         seen, n, denied);
  for (size_t i = 0; i < n; i++) {
    printf("  %s  \"%s\"  bus=0x%04x vendor=0x%04x product=0x%04x  [", devs[i].path, devs[i].name,
           devs[i].id.bustype, devs[i].id.vendor, devs[i].id.product);
    print_kinds(devs[i].kinds);
    printf(" ]\n");
  }

  if (seconds == 0) {
    for (size_t i = 0; i < n; i++)
      evdev_close(&devs[i]);
    return 0;
  }

  if (grab) {
    for (size_t i = 0; i < n; i++) {
      if (!(devs[i].kinds & EVDEV_KEYBOARD))
        continue;
      int r = evdev_grab(&devs[i], true);
      if (r == 0)
        printf("grab: %s tomado en exclusiva\n", devs[i].path);
      else
        printf("grab: %s falló (%s); lo que teclees seguirá llegando a la tty\n", devs[i].path,
               strerror(-r));
    }
  }

  printf("leyendo %ld s (Esc para salir)...\n", seconds);
  struct evdev_input in = {};
  size_t alive = n;
  bool quit = false;
  uint64_t deadline = now_us() + (uint64_t)seconds * 1'000'000u;

  while (!quit && alive > 0) {
    uint64_t t = now_us();
    if (t >= deadline)
      break;
    struct pollfd pf[MAX_DEVS];
    for (size_t i = 0; i < n; i++) {
      pf[i].fd = devs[i].fd; // un fd negativo lo ignora poll
      pf[i].events = POLLIN;
      pf[i].revents = 0;
    }
    int r = poll(pf, n, (int)((deadline - t + 999) / 1000));
    if (r < 0) {
      if (errno == EINTR)
        continue;
      printf("FALLA: poll: %s\n", strerror(errno));
      break;
    }
    for (size_t i = 0; i < n; i++) {
      if (devs[i].fd < 0 || !(pf[i].revents & (POLLIN | POLLERR | POLLHUP)))
        continue;
      int p = evdev_pump(&devs[i], &in);
      if (p == -ENODEV) {
        printf("%s se desenchufó\n", devs[i].path);
        evdev_close(&devs[i]);
        alive--;
        continue;
      }
      if (p < 0) {
        printf("FALLA: evdev_pump(%s): %s\n", devs[i].path, strerror(-p));
        evdev_close(&devs[i]);
        alive--;
      }
    }
    if (in.dx != 0 || in.dy != 0 || in.wheel != 0) {
      printf("mov dx=%lld dy=%lld rueda=%lld\n", (long long)in.dx, (long long)in.dy,
             (long long)in.wheel);
      in.dx = in.dy = in.wheel = 0;
    }
    struct evdev_key k;
    while (evdev_next_key(&in, &k)) {
      uint64_t t_now = now_us();
      long long age = t_now >= k.t_us ? (long long)(t_now - k.t_us) : -(long long)(k.t_us - t_now);
      printf("%s %s edad=%lld us\n", evdev_key_name(k.code),
             k.value == 1 ? "apretada" : k.value == 0 ? "suelta" : "repite", age);
      if (k.code == KEY_ESC && k.value == 1)
        quit = true;
    }
  }

  if (alive == 0)
    printf("no quedan dispositivos\n");
  printf("reportes=%llu dropped=%llu q_lost=%llu\n", (unsigned long long)in.reports,
         (unsigned long long)in.dropped, (unsigned long long)in.q_lost);
  for (size_t i = 0; i < n; i++)
    evdev_close(&devs[i]);
  return 0;
}
