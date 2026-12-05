// #18: la espera del bucle de eventos, medida contra el kernel real.
//
// Un hilo "señalador" hace de vblank: duerme un rato, toma la hora y escribe 1 en un eventfd. El
// hilo principal está bloqueado esperando ese eventfd y, al despertar, toma la hora. La diferencia
// es la latencia de despertar entre hilos. Se mide igual con tres formas de esperar:
//   epoll    epoll_wait sobre un epoll que vigila el eventfd (lo que usa midland-kernel hoy)
//   read     read() bloqueante sobre el eventfd (la referencia: nada en el medio)
//   io_uring un IORING_OP_READ sobre el eventfd y io_uring_enter(GETEVENTS) para esperarlo
// Además, el uso de CPU en reposo: cuánta CPU gasta el hilo principal bloqueado 1 s sin eventos
// (CLOCK_THREAD_CPUTIME_ID antes y después).
//
// Uso: loop_bench [iteraciones]. Sale 0 si midió todo, 77 si io_uring no está disponible (se
// miden igual epoll y read, y lo dice), 1 si algo falla.

#include <errno.h>
#include <linux/io_uring.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

static uint64_t now_ns(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return (uint64_t)ts.tv_sec * 1'000'000'000u + (uint64_t)ts.tv_nsec;
}

static uint64_t thread_cpu_ns(void) {
  struct timespec ts;
  clock_gettime(CLOCK_THREAD_CPUTIME_ID, &ts);
  return (uint64_t)ts.tv_sec * 1'000'000'000u + (uint64_t)ts.tv_nsec;
}

static void sleep_us(long us) {
  struct timespec ts = {.tv_sec = us / 1'000'000, .tv_nsec = (us % 1'000'000) * 1000};
  while (nanosleep(&ts, &ts) < 0 && errno == EINTR) {
  }
}

// ── io_uring sin liburing: tres syscalls y tres mmap ─────────────────────────────────────────
// LLVM libc no trae syscall() (doc 14 §3): se llama con la instrucción, como hace midland-uapi.
static long sys3(long n, long a, long b, long c) {
  long r;
  __asm__ volatile("syscall" : "=a"(r) : "a"(n), "D"(a), "S"(b), "d"(c) : "rcx", "r11", "memory");
  return r;
}
static long sys6(long n, long a, long b, long c, long d, long e, long f) {
  long r;
  register long r10 __asm__("r10") = d;
  register long r8 __asm__("r8") = e;
  register long r9 __asm__("r9") = f;
  __asm__ volatile("syscall"
                   : "=a"(r)
                   : "a"(n), "D"(a), "S"(b), "d"(c), "r"(r10), "r"(r8), "r"(r9)
                   : "rcx", "r11", "memory");
  return r;
}
enum { NR_io_uring_setup = 425, NR_io_uring_enter = 426 }; // arch/x86/entry/syscalls/syscall_64.tbl

struct ring {
  int fd;
  _Atomic uint32_t *sq_tail;
  uint32_t *sq_mask, *sq_array;
  _Atomic uint32_t *cq_head, *cq_tail;
  uint32_t *cq_mask;
  struct io_uring_sqe *sqes;
  struct io_uring_cqe *cqes;
};

static int ring_init(struct ring *r) {
  struct io_uring_params p = {};
  long fd = sys3(NR_io_uring_setup, 4, (long)&p, 0);
  if (fd < 0)
    return (int)fd;
  r->fd = (int)fd;
  size_t sq_sz = p.sq_off.array + p.sq_entries * sizeof(uint32_t);
  size_t cq_sz = p.cq_off.cqes + p.cq_entries * sizeof(struct io_uring_cqe);
  if (p.features & IORING_FEAT_SINGLE_MMAP)
    sq_sz = cq_sz = sq_sz > cq_sz ? sq_sz : cq_sz;
  char *sq = mmap(nullptr, sq_sz, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_POPULATE, r->fd,
                  IORING_OFF_SQ_RING);
  if (sq == MAP_FAILED)
    return -errno;
  char *cq = sq;
  if (!(p.features & IORING_FEAT_SINGLE_MMAP)) {
    cq = mmap(nullptr, cq_sz, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_POPULATE, r->fd,
              IORING_OFF_CQ_RING);
    if (cq == MAP_FAILED)
      return -errno;
  }
  r->sqes = mmap(nullptr, p.sq_entries * sizeof(struct io_uring_sqe), PROT_READ | PROT_WRITE,
                 MAP_SHARED | MAP_POPULATE, r->fd, IORING_OFF_SQES);
  if (r->sqes == MAP_FAILED)
    return -errno;
  r->sq_tail = (_Atomic uint32_t *)(sq + p.sq_off.tail);
  r->sq_mask = (uint32_t *)(sq + p.sq_off.ring_mask);
  r->sq_array = (uint32_t *)(sq + p.sq_off.array);
  r->cq_head = (_Atomic uint32_t *)(cq + p.cq_off.head);
  r->cq_tail = (_Atomic uint32_t *)(cq + p.cq_off.tail);
  r->cq_mask = (uint32_t *)(cq + p.cq_off.ring_mask);
  r->cqes = (struct io_uring_cqe *)(cq + p.cq_off.cqes);
  return 0;
}

// Encola un READ de 8 bytes del eventfd y lo entrega al kernel, sin esperar.
static int ring_submit_read(struct ring *r, int efd, uint64_t *dst) {
  uint32_t tail = atomic_load_explicit(r->sq_tail, memory_order_relaxed);
  uint32_t i = tail & *r->sq_mask;
  struct io_uring_sqe *s = &r->sqes[i];
  memset(s, 0, sizeof *s);
  s->opcode = IORING_OP_READ;
  s->fd = efd;
  s->addr = (uint64_t)(uintptr_t)dst;
  s->len = sizeof *dst;
  s->off = (uint64_t)-1; // posición actual: el eventfd no tiene offset
  r->sq_array[i] = i;
  atomic_store_explicit(r->sq_tail, tail + 1, memory_order_release);
  long n = sys6(NR_io_uring_enter, r->fd, 1, 0, 0, 0, 0);
  return n < 0 ? (int)n : 0;
}

// Espera una completion (io_uring_enter con GETEVENTS) y la consume. Devuelve su res.
static int ring_wait(struct ring *r) {
  for (;;) {
    uint32_t head = atomic_load_explicit(r->cq_head, memory_order_relaxed);
    if (head != atomic_load_explicit(r->cq_tail, memory_order_acquire)) {
      int res = r->cqes[head & *r->cq_mask].res;
      atomic_store_explicit(r->cq_head, head + 1, memory_order_release);
      return res;
    }
    long n = sys6(NR_io_uring_enter, r->fd, 0, 1, IORING_ENTER_GETEVENTS, 0, 0);
    if (n < 0 && n != -EINTR)
      return (int)n;
  }
}

// ── el señalador ─────────────────────────────────────────────────────────────────────────────
struct shared {
  int efd;
  int iters;
  long gap_us;                  // cuánto duerme antes de cada señal: el principal ya está dormido
  _Atomic uint64_t t_signal;    // la hora justo antes del write
  _Atomic int acked;            // el principal ya midió esta iteración
  _Atomic int stop;
};

static void *signaler(void *arg) {
  struct shared *s = arg;
  for (int i = 0; i < s->iters && !atomic_load(&s->stop); i++) {
    sleep_us(s->gap_us);
    atomic_store(&s->acked, 0);
    uint64_t one = 1;
    atomic_store(&s->t_signal, now_ns());
    if (write(s->efd, &one, sizeof one) != sizeof one)
      return nullptr;
    while (!atomic_load(&s->acked) && !atomic_load(&s->stop))
      sleep_us(20);
  }
  return nullptr;
}

static int cmp_u64(const void *a, const void *b) {
  uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
  return (x > y) - (x < y);
}

enum mode { M_EPOLL, M_READ, M_URING };
static const char *const MODE_NAME[] = {"epoll", "read", "io_uring"};

// Una espera de la forma `m`. Devuelve 0 o -errno.
static int wait_once(enum mode m, int efd, int ep, struct ring *r) {
  uint64_t v;
  switch (m) {
  case M_EPOLL: {
    struct epoll_event ev;
    int n;
    do
      n = epoll_wait(ep, &ev, 1, -1);
    while (n < 0 && errno == EINTR);
    if (n != 1)
      return -errno;
    return read(efd, &v, sizeof v) == sizeof v ? 0 : -errno;
  }
  case M_READ:
    return read(efd, &v, sizeof v) == sizeof v ? 0 : -errno;
  case M_URING: {
    int rc = ring_submit_read(r, efd, &v);
    if (rc < 0)
      return rc;
    int res = ring_wait(r);
    return res == sizeof v ? 0 : (res < 0 ? res : -EIO);
  }
  }
  return -EINVAL;
}

static int bench(enum mode m, int iters, struct ring *r) {
  int efd = eventfd(0, EFD_CLOEXEC); // bloqueante: read() y io_uring esperan de verdad
  if (efd < 0) {
    printf("FALLA: eventfd: %s\n", strerror(errno));
    return 1;
  }
  int ep = epoll_create1(EPOLL_CLOEXEC);
  struct epoll_event ev = {.events = EPOLLIN, .data.u64 = 1};
  if (ep < 0 || epoll_ctl(ep, EPOLL_CTL_ADD, efd, &ev) < 0) {
    printf("FALLA: epoll: %s\n", strerror(errno));
    return 1;
  }
  uint64_t *lat = calloc((size_t)iters, sizeof *lat);
  struct shared s = {.efd = efd, .iters = iters, .gap_us = 500};
  pthread_t th;
  if (pthread_create(&th, nullptr, signaler, &s) != 0) {
    printf("FALLA: pthread_create\n");
    return 1;
  }
  for (int i = 0; i < iters; i++) {
    int rc = wait_once(m, efd, ep, r);
    uint64_t t1 = now_ns();
    if (rc < 0) {
      printf("FALLA: %s: %s\n", MODE_NAME[m], strerror(-rc));
      atomic_store(&s.stop, 1);
      pthread_join(th, nullptr);
      return 1;
    }
    lat[i] = t1 - atomic_load(&s.t_signal);
    atomic_store(&s.acked, 1);
  }
  pthread_join(th, nullptr);

  // Reposo: 1 s bloqueado sin eventos; la señal llega al final y lo despierta.
  struct shared idle = {.efd = efd, .iters = 1, .gap_us = 1'000'000};
  pthread_create(&th, nullptr, signaler, &idle);
  uint64_t c0 = thread_cpu_ns(), w0 = now_ns();
  int rc = wait_once(m, efd, ep, r);
  uint64_t c1 = thread_cpu_ns(), w1 = now_ns();
  atomic_store(&idle.acked, 1);
  pthread_join(th, nullptr);
  if (rc < 0) {
    printf("FALLA: %s en reposo: %s\n", MODE_NAME[m], strerror(-rc));
    return 1;
  }

  qsort(lat, (size_t)iters, sizeof *lat, cmp_u64);
  printf("%-8s despertar entre hilos (%d): min %6.1f µs  p50 %6.1f  p90 %6.1f  p99 %6.1f  max %7.1f"
         "  · reposo: %llu µs de CPU en %llu ms\n",
         MODE_NAME[m], iters, lat[0] / 1e3, lat[iters / 2] / 1e3, lat[iters * 9 / 10] / 1e3,
         lat[iters * 99 / 100] / 1e3, lat[iters - 1] / 1e3,
         (unsigned long long)((c1 - c0) / 1000), (unsigned long long)((w1 - w0) / 1'000'000));
  free(lat);
  close(ep);
  close(efd);
  return 0;
}

int main(int argc, char **argv) {
  int iters = argc > 1 ? atoi(argv[1]) : 2000;
  if (iters < 100) {
    printf("uso: loop_bench [iteraciones ≥ 100]\n");
    return 2;
  }
  printf("loop_bench: %d iteraciones por forma, una señal cada ~500 µs; el principal duerme de verdad\n",
         iters);
  if (bench(M_EPOLL, iters, nullptr) || bench(M_READ, iters, nullptr))
    return 1;
  struct ring r;
  int rc = ring_init(&r);
  if (rc < 0) {
    printf("SKIP io_uring: io_uring_setup: %s (kernel.io_uring_disabled o seccomp)\n", strerror(-rc));
    return 77;
  }
  if (bench(M_URING, iters, &r))
    return 1;
  printf("loop_bench: OK\n");
  return 0;
}
