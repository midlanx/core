// Input directo de evdev. Ver evdev.h.

#include "evdev.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <poll.h>
#include <sys/inotify.h>
#include <sys/ioctl.h>
#include <time.h>
#include <unistd.h>

uint32_t evdev_classify(const struct evdev_caps *c) {
  uint32_t kinds = 0;
  if (evdev_bit(c->ev, EV_KEY)) {
    bool all = true;
    for (unsigned k = KEY_ESC; k <= KEY_S; k++) // 1..31, el criterio de input_id de udev
      all = all && evdev_bit(c->key, k);
    if (all)
      kinds |= EVDEV_KEYBOARD;
  }
  if (evdev_bit(c->ev, EV_REL)) {
    if (evdev_bit(c->rel, REL_X) && evdev_bit(c->rel, REL_Y) && evdev_bit(c->ev, EV_KEY) &&
        evdev_bit(c->key, BTN_LEFT))
      kinds |= EVDEV_POINTER;
    if (evdev_bit(c->rel, REL_WHEEL))
      kinds |= EVDEV_WHEEL;
  }
  return kinds;
}

static uint64_t event_us(const struct input_event *e) {
  return (uint64_t)e->input_event_sec * 1'000'000u + (uint64_t)e->input_event_usec;
}

static void set_bit(unsigned long *bits, unsigned n, bool on) {
  unsigned long m = 1ul << (n % EVDEV_BITS_PER_LONG);
  if (on)
    bits[n / EVDEV_BITS_PER_LONG] |= m;
  else
    bits[n / EVDEV_BITS_PER_LONG] &= ~m;
}

static void push_key(struct evdev_input *in, struct evdev_key k) {
  if (in->q_len == EVDEV_KEYQ) {
    in->q_lost++;
    return;
  }
  in->queue[(in->q_head + in->q_len) % EVDEV_KEYQ] = k;
  in->q_len++;
}

bool evdev_next_key(struct evdev_input *in, struct evdev_key *out) {
  if (in->q_len == 0)
    return false;
  *out = in->queue[in->q_head];
  in->q_head = (in->q_head + 1) % EVDEV_KEYQ;
  in->q_len--;
  return true;
}

static void clear_pending(struct evdev_decoder *d) {
  d->dx = d->dy = d->wheel = 0;
  d->nkeys = 0;
}

void evdev_decode(struct evdev_decoder *d, struct evdev_input *in, const struct input_event *ev,
                  size_t n) {
  for (size_t i = 0; i < n; i++) {
    const struct input_event *e = &ev[i];
    if (e->type == EV_SYN && e->code == SYN_DROPPED) {
      // El buffer del kernel se llenó: lo que había en este reporte ya no es confiable.
      clear_pending(d);
      d->dropping = true;
      in->dropped++;
      in->needs_resync = true;
      continue;
    }
    if (e->type == EV_SYN && e->code == SYN_REPORT) {
      if (d->dropping) {
        // El SYN_REPORT que cierra la pérdida también se descarta; desde acá, eventos sanos.
        clear_pending(d);
        d->dropping = false;
        d->resync = true;
        continue;
      }
      in->dx += d->dx;
      in->dy += d->dy;
      in->wheel += d->wheel;
      for (uint32_t k = 0; k < d->nkeys; k++) {
        const struct evdev_key *t = &d->keys[k];
        if (t->value == 0 || t->value == 1)
          set_bit(in->down, t->code, t->value == 1);
        push_key(in, *t);
      }
      in->reports++;
      in->last_report_us = event_us(e);
      clear_pending(d);
      continue;
    }
    if (d->dropping)
      continue;
    switch (e->type) {
    case EV_REL:
      if (e->code == REL_X)
        d->dx += e->value;
      else if (e->code == REL_Y)
        d->dy += e->value;
      else if (e->code == REL_WHEEL)
        d->wheel += e->value;
      break;
    case EV_KEY:
      if (e->code >= KEY_CNT || e->value < 0 || e->value > 2)
        break;
      if (d->nkeys == EVDEV_PENDING_KEYS) {
        d->overflow++;
        break;
      }
      d->keys[d->nkeys++] = (struct evdev_key){event_us(e), e->code, (int8_t)e->value};
      break;
    default: // EV_MSC (MSC_SCAN acompaña a cada tecla), EV_LED, EV_REP…: no cambian el estado
      break;
    }
  }
}

int evdev_open(struct evdev_device *dev, const char *path) {
  *dev = (struct evdev_device){.fd = -1};
  snprintf(dev->path, sizeof dev->path, "%s", path);
  int fd = open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
  if (fd < 0)
    return -errno;
  int clk = CLOCK_MONOTONIC;
  if (ioctl(fd, EVIOCSCLOCKID, &clk) < 0 || ioctl(fd, EVIOCGID, &dev->id) < 0 ||
      ioctl(fd, EVIOCGNAME(sizeof dev->name - 1), dev->name) < 0 ||
      ioctl(fd, EVIOCGBIT(0, sizeof dev->caps.ev), dev->caps.ev) < 0) {
    int err = errno;
    close(fd);
    return -err;
  }
  // Los bits de EV_KEY y EV_REL sólo existen si el dispositivo tiene ese tipo de evento.
  if (evdev_bit(dev->caps.ev, EV_KEY) &&
      ioctl(fd, EVIOCGBIT(EV_KEY, sizeof dev->caps.key), dev->caps.key) < 0) {
    int err = errno;
    close(fd);
    return -err;
  }
  if (evdev_bit(dev->caps.ev, EV_REL) &&
      ioctl(fd, EVIOCGBIT(EV_REL, sizeof dev->caps.rel), dev->caps.rel) < 0) {
    int err = errno;
    close(fd);
    return -err;
  }
  dev->fd = fd;
  dev->kinds = evdev_classify(&dev->caps);
  return 0;
}

int evdev_grab(struct evdev_device *dev, bool on) {
  if (ioctl(dev->fd, EVIOCGRAB, (void *)(uintptr_t)(on ? 1 : 0)) < 0)
    return -errno;
  dev->grabbed = on;
  return 0;
}

void evdev_close(struct evdev_device *dev) {
  if (dev->fd >= 0)
    close(dev->fd); // suelta también el grab: es del fd, el kernel lo limpia
  dev->fd = -1;
  dev->grabbed = false;
}

static size_t scan(struct evdev_device *out, size_t max, uint32_t want, const char *prefix,
                   size_t *seen, size_t *denied) {
  size_t n = 0, s = 0, d = 0;
  DIR *dir = opendir("/dev/input");
  if (dir != nullptr) {
    struct dirent *e;
    while ((e = readdir(dir)) != nullptr && n < max) {
      if (strncmp(e->d_name, "event", 5) != 0)
        continue;
      char path[32];
      snprintf(path, sizeof path, "/dev/input/%s", e->d_name);
      s++;
      int r = evdev_open(&out[n], path);
      if (r == -EACCES || r == -EPERM) {
        d++;
        continue;
      }
      if (r < 0)
        continue;
      bool name_ok = prefix == nullptr || strncmp(out[n].name, prefix, strlen(prefix)) == 0;
      if ((out[n].kinds & want) && name_ok)
        n++;
      else
        evdev_close(&out[n]);
    }
    closedir(dir);
  }
  if (seen)
    *seen = s;
  if (denied)
    *denied = d;
  return n;
}

size_t evdev_scan(struct evdev_device *out, size_t max, uint32_t want, size_t *seen,
                  size_t *denied) {
  return scan(out, max, want, nullptr, seen, denied);
}

static uint64_t mono_ms(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return (uint64_t)ts.tv_sec * 1'000u + (uint64_t)ts.tv_nsec / 1'000'000u;
}

int evdev_wait(struct evdev_device *out, size_t max, uint32_t want, const char *name_prefix,
               int timeout_ms) {
  int ifd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
  if (ifd < 0)
    return -errno;
  // El watch antes del primer escaneo: lo que aparezca después genera un evento sí o sí.
  if (inotify_add_watch(ifd, "/dev/input", IN_CREATE | IN_ATTRIB) < 0) {
    int err = errno;
    close(ifd);
    return -err;
  }
  const uint64_t end = timeout_ms < 0 ? UINT64_MAX : mono_ms() + (uint64_t)timeout_ms;
  size_t n = 0;
  for (;;) {
    n = scan(out, max, want, name_prefix, nullptr, nullptr);
    if (n > 0)
      break;
    uint64_t now = mono_ms();
    if (now >= end)
      break;
    uint64_t left = end - now;
    struct pollfd p = {.fd = ifd, .events = POLLIN};
    int r = poll(&p, 1, (int)(left < 250 ? left : 250));
    if (r < 0 && errno != EINTR) {
      int err = errno;
      close(ifd);
      return -err;
    }
    // Sólo importa que pasó algo: se vacía la cola y se vuelve a escanear.
    char buf[4096] __attribute__((aligned(__alignof__(struct inotify_event))));
    while (read(ifd, buf, sizeof buf) > 0) {
    }
  }
  close(ifd);
  return (int)n;
}

int evdev_resync(struct evdev_device *dev, struct evdev_input *in) {
  unsigned long now[EVDEV_LONGS(KEY_CNT)] = {};
  if (ioctl(dev->fd, EVIOCGKEY(sizeof now), now) < 0)
    return -errno;
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  uint64_t t = (uint64_t)ts.tv_sec * 1'000'000u + (uint64_t)ts.tv_nsec / 1'000u;
  for (unsigned k = 0; k < KEY_CNT; k++) {
    if (!evdev_bit(dev->caps.key, k))
      continue; // las teclas de otros dispositivos no son de éste
    bool was = evdev_bit(in->down, k), is = evdev_bit(now, k);
    if (was != is) {
      set_bit(in->down, k, is);
      push_key(in, (struct evdev_key){t, (uint16_t)k, (int8_t)(is ? 1 : 0)});
    }
  }
  dev->dec.resync = false;
  in->needs_resync = false;
  return 0;
}

int evdev_pump(struct evdev_device *dev, struct evdev_input *in) {
  struct input_event buf[64];
  int total = 0;
  for (;;) {
    ssize_t r = read(dev->fd, buf, sizeof buf);
    if (r < 0) {
      if (errno == EAGAIN)
        break;
      if (errno == EINTR)
        continue;
      return -errno;
    }
    if (r == 0)
      break;
    // El kernel entrega siempre eventos enteros (evdev_read); otra cosa es un error de ABI.
    if ((size_t)r % sizeof buf[0] != 0)
      return -EIO;
    size_t n = (size_t)r / sizeof buf[0];
    evdev_decode(&dev->dec, in, buf, n);
    total += (int)n;
    if (dev->dec.resync) {
      int e = evdev_resync(dev, in);
      if (e < 0)
        return e;
    }
  }
  return total;
}

const char *evdev_key_name(unsigned code) {
  static const struct {
    unsigned code;
    const char *name;
  } names[] = {
      {KEY_ESC, "KEY_ESC"},     {KEY_Q, "KEY_Q"},         {KEY_A, "KEY_A"},
      {KEY_SPACE, "KEY_SPACE"}, {KEY_ENTER, "KEY_ENTER"}, {KEY_LEFTCTRL, "KEY_LEFTCTRL"},
      {KEY_C, "KEY_C"},         {KEY_UP, "KEY_UP"},       {KEY_DOWN, "KEY_DOWN"},
      {KEY_LEFT, "KEY_LEFT"},   {KEY_RIGHT, "KEY_RIGHT"}, {BTN_LEFT, "BTN_LEFT"},
      {BTN_RIGHT, "BTN_RIGHT"}, {BTN_MIDDLE, "BTN_MIDDLE"},
  };
  for (size_t i = 0; i < sizeof names / sizeof names[0]; i++)
    if (names[i].code == code)
      return names[i].name;
  return "?";
}
