---
name: medir
description: El procedimiento para medir el rendimiento en Midland con perf y bpftrace (Systems Performance, Gregg): preparar el entorno, las recetas de core, el método USE de Midland, cómo reportar, y las trampas ya conocidas. Usala antes de cualquier medición de rendimiento.
---

# Medir en Midland

## 0. Las herramientas y el permiso

- `perf` y `bpftrace` son copias con capacidades en `/usr/local/libexec/midland-perf/`
  (perf: `cap_perfmon,cap_sys_ptrace,cap_syslog`; bpftrace: `cap_bpf,cap_perfmon,cap_dac_read_search,
  cap_dac_override,cap_sys_resource`), sólo para el grupo `midland-perf`. Las arma
  `/usr/local/sbin/midland-perf-setup` (hay que correrlo de nuevo con sudo después de que dnf actualice perf o
  bpftrace: eso lo hace William).
- `perf_event_paranoid` sigue en 2 para el resto del sistema. `/usr/bin/perf` sin el grupo ve sólo el espacio
  de usuario.
- Si el proceso no tiene el grupo activo, las recetas usan `sg midland-perf -c '…'` (no pide contraseña).
- Son herramientas del host: nunca entran en un binario de Midland.

## 1. Antes de medir: el entorno (benchmarking activo, cap. 12)

1. `just medir-entorno`: el gobernador, la preferencia de energía, el SMT, la carga y las herramientas.
2. **El gobernador** suele estar en `powersave`, y entonces la frecuencia se mueve con la carga y los números
   entre corridas también. Para medir fino, William corre `sudo cpupower frequency-set -g performance` y
   después lo vuelve a `powersave`. Si no está en `performance`, anotalo en el reporte, y usá ciclos e
   instrucciones (no ns) como número principal.
3. **La máquina es compartida** (doc 31): esperá a que la carga de 1 minuto baje de 2 y que ningún otro
   proceso use más de media CPU; anotá la carga y los procesos de arriba. El patrón está en la receta
   `_alloc-esperar` del justfile de core.
4. **Fijar la CPU:** elegí un núcleo físico cuyo hermano SMT esté libre (`/sys/devices/system/cpu/cpuN/
   topology/thread_siblings_list`) y que no usen otras mediciones (`ps -L -o psr`); corré con `taskset -c N`.
5. Calentá: la primera corrida no cuenta (cachés, page faults del primer toque).

## 2. Las recetas (justfile de core; en un framework se importan)

| Receta | Para qué |
|---|---|
| `just medir-entorno` | el entorno (arriba) |
| `just perf-stat <cmd…>` | contadores con `perf stat -r` (`MEDIR_CORRIDAS`, por defecto 5; `MEDIR_EVENTOS` para elegir eventos) |
| `just perf-record <nombre> <cmd…>` | muestreo con pila (`-F 999 -g --call-graph dwarf,16384`) → `build/perf/<nombre>/` con `perf.data`, `reporte.txt` y `flamegraph.html` |
| `just perf-syscalls <cmd…>` | cuántas syscalls hace el comando y cuánto tarda cada una (bpftrace `-c`) |
| `just bpf-syscalls <proceso> [segundos]` | lo mismo sobre un proceso que ya corre |

Si la ui todavía no tiene estas recetas (su submódulo `core` puede ser anterior), corré la receta desde el
clon de core o usá el mismo comando a mano con la copia con capacidades.

## 3. Qué medir (método USE de Midland, cap. 2)

Por cada recurso: **uso**, **saturación** y **errores**.

| Recurso | Uso | Saturación | Errores |
|---|---|---|---|
| CPU | `perf stat` ciclos, instrucciones, IPC | cola de ejecución, `sched:sched_switch` | — |
| Memoria | RSS, page faults (`perf stat -e page-faults`), `mmap`/`madvise` del malloc | reclaim, `major-faults` | ENOMEM |
| GPU | `gpu_ns` del motor, tiempos de `vkQueueSubmit` | esperas de fence (`waits_blocked`) | `VK_ERROR_*` |
| Canal app ↔ compositor | mensajes por frame, bytes | buffers en vuelo, vblank perdidos | cierres del canal |
| Syscalls | `perf-syscalls`: cantidad y latencia | — | errno |

Y además:
- **CPU (cap. 6):** `perf stat` con **4 a 6 eventos por corrida**: más eventos multiplexan la PMU (ya se vio
  62 %) y los números se vuelven estimaciones. Eventos útiles: `cycles`, `instructions`, `branch-misses`,
  `cache-misses`, `L1-dcache-load-misses`, y `:k`/`:u` para separar kernel de usuario.
- **Flame graphs:** `perf-record`; mirá el reporte por función propia (`--no-children`).
- **Fuera de la CPU:** cuánto espera cada hilo y por qué (`futex`, `epoll`, el vblank), con bpftrace sobre
  `sched:sched_switch` o `offcputime`.
- **Trazas del kernel (caps. 13 a 15):** latencia de los ioctl de KMS, tracepoints de DRM, planificación.

## 4. Cómo reportar

- La pregunta, el comando exacto, el commit medido y el entorno (gobernador, carga, CPU fijada).
- Varias corridas: **mediana, p99 y dispersión**; nunca una corrida sola.
- **Medido** (con su comando) separado de la **inferencia** (marcada como tal).
- Lo que limita la medición (benchmarking activo), con la evidencia.
- Las mediciones crudas van a `docs/medidas/` del repo que corresponde, si la tarea lo pide.

## 5. Trampas ya conocidas (2026-12-01)

- **El reloj:** desde core bad741b, `midland_kernel::time::monotonic_ns` va por el vDSO (~18–21 ns, 0 syscalls);
  antes era la syscall (~300–365 ns). Un binario que lea el reloj con `midland_uapi::raw::clock_gettime` sigue
  pagando la syscall: verificalo con `perf-syscalls`.
- **Los `mmap` y `madvise` del PoC C1** (311 y 291 en la medición del 2026-12, ui `docs/medidas/
  c1-regiones-2026-12-gregg.txt`): el malloc de Midland (`init_slow`) hizo sólo unos 12 y 19; el resto sale de la
  libc (inferencia: Scudo, el malloc de Swift). Atribuí las syscalls con la pila antes de culpar a un malloc.
- **El malloc de Midland lee `CLOCK_MONOTONIC_COARSE` por el vDSO** desde el 2026-12-01 ("midland-alloc: el reloj del mantenimiento por el vDSO"): ~3,6 ns y 17 ciclos
  por lectura, 0 syscalls (`just vdso-clock-test`, `just malloc-midland-test`); antes era la syscall (~273 ns,
  1313 ciclos; 3302 `clock_gettime` en `malloc_midland`). Un binario con un core anterior sigue pagando la syscall.
- **Con el reloj por el vDSO (~20 ns), un frame de decenas de ns sigue siendo casi todo medición:** medí por lotes
  o con ciclos.
- **Correr varias variantes en el mismo proceso cambia el número** (caché fría entre variantes: hasta 6x en el
  PoC C1). Decí si medís intercalado (el primer frame después de otra cosa) o solo (el régimen caliente).
- **Flame graphs en HTML** piden `js-d3-flame-graph` en el host (lo instala William con dnf); sin eso, el reporte
  de texto con pila.
- **El runtime de Swift** aparece en los perfiles: chequeos de exclusividad, Hasher/KeyPath, metadatos
  genéricos. Separalo del motor en el reporte.
- **Scudo** (el malloc de la libc, el de Swift) también aparece: no es el malloc de Midland.
- El gobernador `powersave` y la máquina compartida (arriba).
