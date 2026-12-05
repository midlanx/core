# 12 — Input con evdev (fase 4) y el camino a la capa Rust (fase 5)

Fecha: 2026-11-15; la sección 6 es del 2026-11-16. Estado de las fases 4 y 5, en la rama `claude/midland-ui-fases-a28d21`. Lo que
hay acá se integra después en `04-estado.md`, desde la sesión que coordina; este doc no lo toca.

Todo lo marcado **medido** tiene comando o salida. Lo marcado *inferencia* no se midió.

---

## Resumen

| | Estado |
|---|---|
| Módulo evdev en C23 (`tests/input/evdev.{h,c}`) | Hecho. Probado contra el kernel real con los 12 dispositivos de esta máquina |
| Decodificación (reportes, `SYN_DROPPED`, colas) | Hecho. `input_decode` OK |
| Ida y vuelta por un dispositivo virtual (`input_uinput`) | Escrito. **Sin correr**: `/dev/uinput` es `root:root 0600` |
| La primera app interactiva (`vk_input`) | Escrita, compilada (19 MB, estática). **Sin correr**: falta teclado y mouse, y coordinar la pantalla |
| ADR 0003 (Resource Safety, la capa Rust) | **Propuesto**. El usuario aprobó el 2026-11-16 §6 y §7 (sin rustix, generador de UAPI, target propio) y cerró el contrato de §4 (`Surface` frame a frame; el árbol de capas, dentro de la plataforma) |
| Spike de Rust `no_std` sobre nuestra libc | Hecho. Enlaza y corre |
| Target propio `x86_64-unknown-linux-midland` | Hecho. Compila con el estable + `RUSTC_BOOTSTRAP=1` (sección 6) |
| Generador de UAPI acotado por un manifiesto (`just uapi-ui`) | Hecho. 18 syscalls, 1185 constantes, 52 ioctls, 19 tipos; incremental |
| Oráculo (a): constantes e ioctls contra clang (`just uapi-ui-oracle`) | **Pasa**: 1263 ítems idénticos. Encontró 3 constantes que sólo existen en la vista del kernel |
| `midland-kernel`: `InputDevice`, `Grab`, `Epoll`, `Inotify`, uinput | Hecho. Oráculo (b): `input_decode` OK, `input_probe` igual al de C contra el kernel real, `input_uinput` sin correr (sin acceso a `/dev/uinput`) |

**El hardware de esta máquina.** El teclado y el mouse cuelgan del hub USB del monitor Dell, y el
hub sigue a la entrada de video.

- **Mientras el monitor muestra el Mac** (casi siempre: se trabaja por SSH desde ahí), este Fedora
  no ve ningún teclado ni mouse.
- **Al pasar el monitor al Fedora** aparecen nodos `eventN` nuevos, y al volver desaparecen.
- **`DP-1` sigue `connected`** aunque el monitor muestre el Mac.

Por eso hay dos piezas que no necesitan a nadie:

- **`evdev_wait`** espera con inotify a que aparezca el teclado.
- **`vk_input --wait`** se lanza por SSH. Arranca recién cuando llega el teclado, que llega junto
  con la pantalla, y sale limpio si el teclado se va.

**Qué falta para ver la fase 4 en el monitor:**

1. **Enchufar un teclado y un mouse.** Hoy no hay ninguno (*medido*, abajo).
2. **Volver a dar el permiso.** El `setfacl` sobre `/dev/input/event*` ya está, pero vale sólo para
   los nodos que existían cuando se corrió. Un teclado nuevo crea un `eventN` nuevo, sin ACL para
   `developer`, así que después de enchufar hay que repetirlo.
3. **Coordinar `card0` con la sesión del compositor**, que la usa. KMS admite un solo master.

## 1. La interfaz del kernel para input

### Abrir y clasificar

`evdev_open` hace, en orden:

1. `open(O_RDONLY | O_NONBLOCK | O_CLOEXEC)`;
2. `EVIOCSCLOCKID(CLOCK_MONOTONIC)`;
3. `EVIOCGID`;
4. `EVIOCGNAME`;
5. `EVIOCGBIT(0)` y, si corresponde, `EVIOCGBIT(EV_KEY)` y `EVIOCGBIT(EV_REL)`.

Son 6 ioctls, sobre `open`, `read`, `ioctl` y `close` de LLVM libc. No hizo falta agregar nada a
`libc/`: `poll`, `epoll_*`, `opendir`/`readdir` y `ioctl` ya estaban (*medido* con `nm` sobre
`libc.a`).

La clasificación es una función pura sobre los bits:

- **Teclado:** tiene las teclas 1 a 31, el mismo criterio que el `input_id` de udev.
- **Mouse:** tiene `REL_X`, `REL_Y` y `BTN_LEFT`.

`EVIOCSCLOCKID` hace que los timestamps de los eventos estén en el mismo reloj que
`clock_gettime(CLOCK_MONOTONIC)`. Así se mide latencia restando, sin convertir.

**Medido contra el kernel real, fuera del sandbox, con `evdev_open` sobre cada nodo:**

```
/dev/input/event0  Power Button                       bus=0019 ev=0x3  teclas=  2 kinds=0
/dev/input/event1  Power Button                       bus=0019 ev=0x3  teclas=  2 kinds=0
/dev/input/event2  Video Bus                          bus=0019 ev=0x3  teclas=  8 kinds=0
/dev/input/event3  HD-Audio Generic HDMI/DP,pcm=3     bus=0000 ev=0x21 teclas=  0 kinds=0
…                  (8 jacks de audio más, todos ev=0x21: EV_SYN | EV_SW)
```

Las 12 lecturas coinciden con `/proc/bus/input/devices`. Ninguna es un teclado ni un mouse:

- "Power Button" y "Video Bus" tienen `EV_KEY`, pero con 2 y 8 teclas;
- los jacks sólo tienen `EV_SW`.

El criterio de udev los descarta bien. **Esta máquina no tiene teclado ni mouse conectados.**
`input_probe` lo informa como SKIP, con el motivo exacto.

### El protocolo: reportes, no eventos

evdev manda eventos sueltos y los cierra con `SYN_REPORT`. Un movimiento de mouse es `REL_X`,
`REL_Y`, `SYN_REPORT`. El decodificador acumula lo pendiente de cada dispositivo y lo aplica entero
al llegar el `SYN_REPORT`, así que la app nunca ve medio movimiento.

Cuando el buffer del cliente en el kernel se llena, llega `SYN_DROPPED`. Entonces, siguiendo
`Documentation/input/event-codes.rst`:

1. Se descarta todo hasta el próximo `SYN_REPORT` inclusive.
2. Se relee con `EVIOCGKEY` qué teclas están apretadas.
3. Las que cambiaron durante la pérdida se encolan como transiciones. Sin eso, un Esc apretado
   durante la pérdida no llegaría nunca y la app no saldría.

`input_decode` prueba todo eso con secuencias de la forma exacta que entrega el kernel (las de
`evtest` con un mouse y un teclado USB). También prueba la clasificación y los topes de las colas.
Un tope excedido se cuenta (`q_lost`, `overflow`); nunca se pisa.

### Esperar a que aparezca: `evdev_wait`

`evdev_wait` vigila `/dev/input` con inotify (`IN_CREATE | IN_ATTRIB`):

- **El watch se pone antes del primer escaneo.** Un dispositivo que aparece justo en el medio genera
  un evento igual.
- **El nodo nuevo nace `root:input 0660`, y el ACL llega un instante después** (de udev o logind).
  Un `EACCES` en ese momento no es definitivo: se reescanea en cada `IN_ATTRIB` y, por las dudas,
  cada 250 ms.
- **Un prefijo de nombre opcional** sirve para que los tests no tomen un teclado real.

**Medido** contra el `/dev/input` real, sin teclado: con un plazo de 1.000 ms, vuelve 0 a los
1.115 ms. Lo que sobra es el costo de reescanear y abrir los 12 nodos unas 5 veces.

### `EVIOCGRAB`: por qué `vk_input` toma el teclado

La app se dibuja sobre la consola de texto (fbcon). Sin grab, cada tecla llega también al handler
`kbd` del kernel y se escribe en el shell de la tty de abajo. Una `q` para salir de la app
terminaría escrita en el shell de `wandres` en tty1.

Con `EVIOCGRAB` el fd recibe los eventos en exclusiva. Por eso `vk_input` maneja Ctrl+C él mismo:
con el grab, la tty no lo convierte en `SIGINT`.

El grab es del fd: si el proceso muere, el kernel lo suelta solo. Es la regla 4, y es la base del
ADR 0003.

## 2. Las pruebas

| Prueba | Qué prueba | Necesita | Resultado hoy |
|---|---|---|---|
| `just input-test input_decode` | Decodificación y clasificación, sin dispositivos | nada | **OK** |
| `just input-test input_probe [seg] [--grab]` | Lista los dispositivos reales; con `seg`, los lee en vivo y muestra la edad de cada evento | acceso a `/dev/input/event*` y un teclado o mouse | SKIP: "hay 12 dispositivos de entrada pero ninguno es teclado ni mouse" |
| `just input-test input_uinput` | Ida y vuelta completa por el kernel con dispositivos virtuales: eventos, `SYN_DROPPED`, un Power Button falso que no tiene que pasar por teclado, `evdev_wait` (dispositivo que aparece 300 ms después), plazo vencido y `-ENODEV` al desenchufar | `/dev/uinput`, y leer los nodos nuevos | SKIP: `/dev/uinput` es `root:root 0600` |
| `just radv-test vk_input [seg]`, o `vk_input --wait SEC [seg]` | La primera app interactiva (sección 3); con `--wait`, espera el teclado antes de tocar la pantalla | `card0`, input y un teclado o mouse | SKIP en el sandbox; **no se corrió afuera** |
| `just input-check` | Las tres primeras | | |

**Qué hace `input_uinput`:**

1. Crea un teclado y mouse virtual con uinput.
2. Lo toma con `EVIOCGRAB` **antes** de inyectar nada, así las teclas inyectadas no llegan a la
   consola de tty1.
3. Inyecta movimiento, rueda, botón y Esc, y verifica valores, orden y timestamps.
4. Provoca un `SYN_DROPPED` real: aprieta `KEY_A` y después inunda con 2.000 reportes sin leer.
   Verifica que la resincronización recupera la tecla apretada.
5. Mide la latencia de `write` a `evdev_pump` en 1.000 iteraciones.

**Para correrlo:** es la única prueba de input que no necesita manos en la máquina. Pero el nodo
`eventN` que crea es `root:input 0660`, y un `setfacl` previo no lo alcanza. O se corre como root
(`sudo build/input-tests/input_uinput`; es un binario estático, se puede leer entero en
`tests/input/input_uinput.c`), o `developer` entra al grupo `input`. Las dos cosas son decisión
del usuario. Dar uinput a un usuario le permite inyectar teclas en cualquier sesión.

## 3. `vk_input`: el triángulo que sigue al mouse

`tests/radv/vk_input.c` es `vk_display.c` más input:

- **Busca el input antes de tocar Vulkan.** Si no hay teclado ni mouse usables, sale con SKIP sin
  abrir `card0`.
- **Toma cada dispositivo con `EVIOCGRAB`.**
- **Mueve el triángulo** con un push constant (`tri_move.vert`):
  - el mouse suma sus deltas convertidos de píxeles a NDC, usando el tamaño de la swapchain;
  - las flechas lo mueven 8 px por frame.
- **Sale** con Esc, Q o Ctrl+C. También sale si se va el último teclado, porque el monitor volvió
  a la otra entrada y sin teclado no hay Esc. La pantalla se suelta por el camino normal.
- **`--wait SEC`:** antes de tocar Vulkan espera hasta SEC segundos a que aparezca un teclado
  (`evdev_wait`). Después espera 500 ms a que el resto del hub (el mouse) llegue con su ACL, y
  recién entonces escanea, toma los dispositivos y abre la pantalla. Así se lanza por SSH y arranca
  cuando el usuario pasa el monitor al Fedora.
- **Tiene un plazo duro** (30 s por defecto). Pase lo que pase, la pantalla se suelta.
- **Al salir mide:**
  - frames y FPS;
  - latencia evento→`vkQueuePresentKHR` (min, mediana, máx). No es la latencia hasta el fotón:
    falta el scanout;
  - reportes, `SYN_DROPPED` y transiciones perdidas.

Compila con `-Wall -Wextra -Werror` y sale estático (19 MB, sin `PT_INTERP` ni `NEEDED`). evdev
entra como unity build (`#include "../input/evdev.c"`), porque `radv-test` compila un solo archivo.

**Para correrlo en el monitor:**

1. Confirmar que la sesión del compositor no está usando `card0`.
2. Que los nodos nuevos reciban el ACL: la regla de udev que prepara la sesión coordinadora, o un
   `setfacl` después de cada cambio de entrada del monitor.
3. Lanzar por SSH, fuera del sandbox: `build/radv-tests/vk_input --wait 120 30`.
4. Pasar el monitor al Fedora, jugar, apretar Esc y volver al Mac.

Otra opción es correrlo como `wandres` en tty1. logind le da el ACL de `card0` y de los
`event*` nuevos solo, porque es la sesión activa del asiento.

**Para medir después** (*inferencia*, a confirmar A/B en la máquina): hoy el input se lee antes de
esperar la fence del frame y antes del `acquire`. Leerlo después del `acquire` ("late latching")
debería bajar la latencia evento→present hasta en un frame (~16 ms a 60 Hz).

## 4. Spike: Rust `no_std` sobre la libc de MidlandUI

Es la base medida del ADR 0003 (§6). Vive en el scratchpad, no en el repo: fue una medición, no la
capa. Un `staticlib` con:

- **Target:** `x86_64-unknown-linux-none` (Linux sin libc), con
  `RUSTC_BOOTSTRAP=1 cargo build -Zbuild-std=core,alloc` sobre el Rust estable del host (1.98.1).
- **Dependencias:** rustix 1.1.6, con `default-features = false` y el backend `linux_raw` (syscalls
  directas, sin el crate `libc`). Trae `bitflags` y `linux-raw-sys`.
- **Allocator:** un `GlobalAlloc` sobre `aligned_alloc`/`free` de la libc.
- **Panic:** `panic = "abort"`, con un `panic_handler` que escribe el mensaje con `write(2)`.

Exporta dos funciones `extern "C"`:

- una crea un `eventfd` con rustix y lo entrega a C como fd dueño (`into_raw_fd`);
- otra usa `Vec<f32>` y abre `/dev/null`.

| Medición | Resultado |
|---|---|
| Compila | Sí, 17 s la primera vez (incluye `core` y `alloc`) |
| `librspike.a` | 1,5 MB |
| Enlace estático con C, crt y nuestra libc | Sí, sin `PT_INTERP` ni `PT_DYNAMIC` |
| El fd de Rust usado desde C (`write` 7 y `read` 7) | OK |
| Un `f32` que vuelve a C | OK (5,0) |
| Lo que pide de la libc | `aligned_alloc`, `free`, `abort`, `write`, `memcpy`, `memmove`, `memset`, `memcmp`, `strlen`, `fma` y builtins de compiler-rt |

**Targets descartados, medido:**

- `x86_64-unknown-none` trae `core` compilado (tier 2), pero `rustc --print cfg` da sólo
  `target_feature="fxsr"`: sin SSE, soft-float. Los `float` no cruzarían bien a C.
- `-gnu` y `-musl` quedan afuera por regla y por ABI (ADR 0003 §6).

### Falla nueva de la libc: `aligned_alloc` de Scudo

La primera corrida abortó con `memory allocation of 20 bytes failed`. Medido en C sobre nuestra
libc:

```
aligned_alloc(16,20)   = (nullptr) errno=22 (Invalid argument)
aligned_alloc(16,32)   = ok
posix_memalign(16,20)  = 0 ok
```

Scudo, el `malloc` de LLVM libc, aplica la regla de C11: el tamaño tiene que ser múltiplo de la
alineación. C17 la aflojó (DR 460). No es silenciosa: devuelve `EINVAL`. Pero un `GlobalAlloc` de
Rust ingenuo, que pide `size` tal cual, falla con tamaños comunes.

En el spike, redondear el tamaño a la alineación lo resolvió.

#### Análisis para decidir (2026-11-16)

**Medido de nuevo** con el build actual. Es un programa suelto contra `libmidland-c.a` + `libc.a`
y no quedó en el repo:

| Llamada | `aligned_alloc` | `posix_memalign` |
|---|---|---|
| (16, 20), (64, 100), (4096, 100) | `nullptr`, `EINVAL` | OK, alineado |
| (16, 32), (4096, 8192), (8, 8), (16, 0) | OK | OK |
| (3, 9): alineación que no es potencia de 2 | `nullptr`, `EINVAL` | `EINVAL` |

**De dónde viene:**

- **El código:** `compiler-rt/lib/scudo/standalone/wrappers_c_checks.h:33`,
  `!isPowerOfTwo(Alignment) || !isAligned(Size, Alignment)`. Llega a `EINVAL` y no a abort porque
  `canReturnNull()` está activo.
- **El símbolo:** `aligned_alloc` es **débil** (`W`) en `wrappers_c.cpp.o` dentro de `libc.a`.
  Una definición fuerte en `libmidland-c.a` gana sin conflicto, igual que con `getenv`.
- **La norma:** el proyecto compila con `-std=c23`. Desde C17 la única condición de falla es una
  alineación no soportada. Scudo no cumple C17 ni C23 en este punto.

**Quién lo usa hoy:**

- **libc++ redondea solo:** `libcxx/src/include/aligned_alloc.h:35-44` pide
  `max(size, round_up(size, align))`. El `operator new` alineado no pega.
- **Mesa usa `posix_memalign`:** `mesa/src/util/os_memory_aligned.h:47`, sin llamadas a
  `aligned_alloc` en lo que compilamos.
- **`midland-rt` redondea a mano:** `rust/midland-rt/src/lib.rs:31-33`.
- **Swift, que no existe todavía. Inferencia, sin fuente a mano:** su runtime en Linux usaría
  `posix_memalign` para las reservas alineadas. Hay que verificarlo cuando entre.

**Opciones:**

| | A. Reemplazar en `libmidland-c` | B. Sólo documentar | C. Parchear Scudo |
|---|---|---|---|
| Qué | `aligned_alloc` propio en C23: valida la potencia de 2, sube la alineación a `sizeof(void*)` si hace falta y llama a `posix_memalign` de Scudo (mismo heap, mismo `free`). Con test en `libc/` (los casos de la tabla) | La fila del doc 10 (ya está) y el redondeo en `midland-rt`, que sigue | Un parche a `wrappers_c_checks.h` en `patches/llvm/` |
| A favor | Cumple C17/C23. Ningún consumidor futuro (Swift, C de terceros) tiene que saberlo. Es el patrón que ya se usó con `getenv`, `sysconf` y `dladdr`. ~15 líneas + test | Cero código. Los tres consumidores reales ya lo esquivan | Arregla en el origen, y el cambio se puede mandar upstream |
| En contra | Una función más reemplazada. Se aparta de lo que hace Scudo upstream | Trampa para cada consumidor nuevo. El síntoma engaña: parece falta de memoria | Abre un mecanismo de parches a LLVM que hoy no existe (`patches/` sólo tiene `mesa/`). Recompila LLVM libc. Cada versión de LLVM hay que re-verificarla |
| Reglas | 5 (falla ruidosa → correcta), 6 (se reemplaza una pieza, con test) | 6 (no rehacer) | 3 y 6, pero suma mantenimiento |

Es una decisión abierta (William). A y C dejan el comportamiento igual. Con A, `midland-rt`
podría sacar el redondeo, aunque dejarlo no cuesta nada.

## 5. Notas de entorno de esta sesión

- **Submódulos en un worktree, sin red.** `git -c protocol.file.allow=always -c
  submodule.<s>.url=file://<checkout principal>/<s> submodule update --init --depth 1 <s>`
  funcionó para `mesa` y `linux`. **No funcionó para `llvm-project`:** el checkout principal es un
  clon parcial (`blob:none`) y no puede servir los blobs que no tiene. Para no recompilar LLVM libc
  y libc++, se copió `build/sysroot` del checkout principal: mismo commit, mismos submódulos.
- **Los wraps de Mesa (zlib, libdrm) bajan de GitHub.** El sandbox lo bloquea y `radv-midland`
  falla en `meson setup`. Copiar `mesa/subprojects/packagecache/*.tar.*` del checkout principal lo
  resuelve sin red.
- **Permisos:** al empezar la sesión, `/dev/input/event*` no tenía ACL. Durante la sesión apareció
  `user:developer:rw-`. `/dev/uinput` sigue `root:root 0600`.

## 6. Fase 5: la UAPI generada, el target propio y los tipos de input en Rust

El usuario decidió el 2026-11-16 (ADR 0003 §6): sin rustix; las syscalls, los ioctls y los layouts
salen del generador de UAPI de Midland (`generator/`, caja blanca, ADR 0001), acotado por un
manifiesto; target propio. Esta sección es lo hecho con eso.

### El toolchain, medido

El `rustc` del host es el **estable 1.98.1 de rustup** (`~/.rustup/toolchains/stable-*`), no un
paquete de Fedora: `/usr/bin/rustc` no existe. Tiene el componente `rust-src`, que `build-std`
necesita.

| Prueba | Resultado |
|---|---|
| `rustc -Z unstable-options --print target-spec-json` sin `RUSTC_BOOTSTRAP` | `error: the option Z is only accepted on the nightly compiler` |
| `rustc --target <json>`, con o sin `RUSTC_BOOTSTRAP` | `custom targets are unstable and require -Zunstable-options` |
| `cargo build --target <json>` (estable) | `.json target specs require -Zjson-target-spec` |
| `cargo build -Zjson-target-spec …` sin `RUSTC_BOOTSTRAP` | `the -Z flag is only accepted on the nightly channel of Cargo` |
| `RUSTC_BOOTSTRAP=1 cargo build -Zjson-target-spec --target <json>`, sin `build-std` | `E0463`: no hay `core` para ese target |
| `RUSTC_BOOTSTRAP=1 cargo build --offline -Zjson-target-spec -Zbuild-std=core,alloc --target <json>` | **Compila**: `compiler_builtins`, `core`, `alloc` y el crate, 25 s, sin red |
| Lo mismo desde `.cargo/config.toml` (`[unstable] build-std`, `json-target-spec = true`) | **Compila**; `RUSTC_BOOTSTRAP` tiene que estar en el entorno, cargo no lo toma del config |
| Un `extern "C" fn(f64, f64) -> f64` | `mulsd %xmm1, %xmm0` / `addsd`: ABI con SSE, no soft-float |
| El `staticlib` enlazado con C sobre nuestra libc (`crt1.o` … `libc.a` … `crtn.o`) | Corre: `tc_mul(3,4)=12.25` |

Conclusión medida: **no hace falta nightly**; hace falta `RUSTC_BOOTSTRAP=1`, y con él los mismos
flags que pediría un nightly. Cuál de las dos es la pregunta abierta 1 del ADR; no se decidió acá.

**El target** (`generator/targets/x86_64-unknown-linux-midland.json`) es la salida de
`--print target-spec-json` de `x86_64-unknown-linux-none` con cinco cambios: `linker` `ld.lld` (no
`rust-lld`), `dynamic-linking`, `has-rpath`, `position-independent-executables` y
`static-position-independent-executables` en `false`, y la descripción. Sin `features` explícitas:
el x86-64 base, con SSE2.

`generator/test-rust` usaba `x86_64-unknown-none` (`rustc-abi: softfloat`, `-sse`,
`code-model: kernel`). Ya no: corre en el target propio, sale 42 con las mismas verificaciones de
`poc-uapi` (OwnedFd, EBADF tras Drop, ENOENT, estático, 0 símbolos indefinidos, E0382 con
`compile_fail_demo`), y las rustflags `relocation-model=static` y `--no-pie` sobran.

### El manifiesto y el generador

`generator/manifest/midland-ui.manifest` dice qué usa MidlandUI del kernel: 7 archivos `src` que
definen syscalls, 2 `tu` que aportan los flags de Kbuild para los headers, 11 `header`, y
`exclude` (force feedback y 3 constantes de 32 bits, abajo). El extractor (C23 + libclang) es
genérico; el manifiesto acota la salida.

| | Medido |
|---|---|
| Syscalls | 18, todas encontradas: `openat`, `close`, `read`, `write`, `ioctl`, `getdents64`, `clock_gettime`, `clock_nanosleep`, `epoll_create`, `epoll_create1`, `epoll_ctl`, `epoll_wait`, `epoll_pwait`, `epoll_pwait2`, `inotify_init`, `inotify_init1`, `inotify_add_watch`, `inotify_rm_watch` |
| Constantes (`#define` enteros) | 1185, con su tipo C (`unsigned`, tamaño) |
| Ioctls | 52; 13 con parámetros (`EVIOCGNAME(len)`, `EVIOCGBIT(ev, len)`, `EVIOCGABS(abs)`, `UI_GET_SYSNAME(len)`…) salen como `const fn` |
| Tipos | 19, con 109 asserts de layout. `input_event` sale en la vista del kernel: `__sec`, `__usec` (`u64`), `type`, `code`, `value`; 24 bytes |
| Macros que no son enteros | 26 en `coverage.skipped_macros`, con el motivo (guardas de include, las `_IO*` de la codificación, `input_event_sec` → `__sec`, `EPOLL_PACKED`) |
| Objetos del kernel compilados | 9: los 7 `src` y los 2 `tu` (`allyesconfig`, fuera del árbol), no los ~100 de toda la UAPI |
| `just uapi-ui` desde cero (con el kernel ya configurado) | 12,8 s |
| `just uapi-ui` sin cambios | 0,09 s: la clave es commit del kernel + sha256 del manifiesto + sha256 del extractor |

**El número de ioctl no lo arma el generador.** El extractor decodifica la macro
(`_IOR('E', 0x02, struct input_id)` → dirección, familia, número, tipo y su `sizeof` según clang)
con un evaluador de expresiones propio, y el crate lo arma con `ioctl::_IOC`, escrita con las
constantes `_IOC_*SHIFT` que salen del propio `asm-generic/ioctl.h`. Si el argumento es un tipo
emitido, el tamaño se escribe `size_of::<input_id>()`: queda atado al layout.

**Fallas ruidosas, probadas:** un patrón `syscall` que no matchea, una syscall pedida que no está
en ningún `src`, un `header` que ningún TU incluye y un tipo emitido con un campo de un tipo
excluido hacen fallar al extractor con mensaje. Una macro no evaluable no es falla: queda listada.

**Procedencia, el cimiento de `@available`:** el IR vive en `build/midland-ui/uapi/<commit>/` y
lleva el sha256 del manifiesto; cada constante, ioctl y tipo, su `header:línea`. El crate expone
`KERNEL_REV` y `MANIFEST_SHA256`. Nada más de `@available`.

### Oráculo (a): cada número contra clang

`just uapi-ui-oracle` genera dos programas que imprimen `NOMBRE VALOR` para cada constante, cada
ioctl sin parámetros y cada ioctl con parámetros aplicado a tres juegos de argumentos (todos 0;
`1, 2, 3…`; `5, 17, 29…`):

- **C:** las macros evaluadas por clang contra los headers instalados (`build/sysroot/include`,
  `headers_install` del mismo kernel, vista userspace), enlazado con nuestra libc;
- **Rust:** las `const` y `const fn` del crate generado, compilado para el target propio y enlazado
  igual.

Y los compara. **Medido:** 1263 líneas idénticas (1185 constantes, 39 ioctls, 39 llamadas con
parámetros), 0 diferencias. Una mutación a mano (`EPERM` 1 → 2, `_IOC_SIZESHIFT` 16 → 17) la
detecta en 70 líneas.

**Lo que encontró.** La primera corrida dio 3 diferencias: `F_GETLK64`, `F_SETLK64` y `F_SETLKW64`
existen en el crate (12, 13, 14) y no en userspace. `asm-generic/fcntl.h` las define bajo
`__BITS_PER_LONG == 32 || defined(__KERNEL__)`, y el extractor lee los headers con los flags del
kernel. En x86_64 no sirven: `fs/fcntl.c` las atiende sólo en `fcntl64` (32 bits) y en el camino
compat. Se excluyeron en el manifiesto, con el motivo. Es la clase de diferencia para la que
existe el oráculo: la vista del kernel (que se eligió a propósito, por `input_event`) no es la de
userspace, y donde difieren tiene que decidirse a la vista, no en silencio.

### Hallazgos del generador, sin resolver

- **`epoll_create1` salía como `may_return_fd`, no `new_fd` (resuelto el 2026-11-16).**
  - **Causa:** `do_epoll_create` (`linux/fs/eventpoll.c:2476`) usa `FD_PREPARE` del kernel 7.x y
    devuelve el error en un campo: `if (fdf.err) { …; return fdf.err; }`. La guarda de
    `analysis.c` reconocía `if (v) return v;` sólo cuando `v` es una variable (`DeclRefExpr`). Con
    un campo (`MemberRefExpr`), `classify` caía en `default` → "otra cosa". Sumado al
    `return fd_publish(fdf)` (fd), daba `may_return_fd`.
  - **Arreglo:** la guarda reconoce también el mismo campo de la misma variable
    (`member_of_var`, `refers_to_member`), con la misma regla que antes: el `if` más cercano tiene
    que probar exactamente el valor que se devuelve.
  - **Medido:** en el IR de `uapi-ui` cambian sólo `epoll_create` y `epoll_create1`, a `new_fd`.
    `owned::epoll_create1` devuelve `OwnedFd`, `Epoll::new` ya no tiene `unsafe` y desapareció
    `owned_from`. `uapi-ui-oracle`: 1.263 idénticos.
  - **Guarda contra regresiones:** `just uapi-ui` falla si `openat`, `epoll_create*` o
    `inotify_init*` no salen `new_fd`. Probado por la negativa con un IR adulterado.
  - **Falta (punto 3, bloqueado):** correr `Epoll::new` en `input_uinput` e `input_probe` contra
    el kernel real.
  - **Límite heredado, no nuevo:** si el `return v` está en la rama `else` de un `if (v)`, se lo
    toma por error. Pasa igual con variables. No apareció en las 18 syscalls del manifiesto.
- **`OwnedFd::drop` no revisaba el resultado de `close`.** La plantilla (`templates/fd.rs`) ahora
  hace lo que dice el ADR 0003 §1: `EBADF` es un panic (abort con mensaje), y hay
  `close(self) -> Result` explícito.

### `midland-kernel`: los tipos con dueño de input

`rust/` es el workspace de los crates escritos a mano (`rust/.cargo/config.toml` pone el target
propio). Sin `alloc` en `midland-kernel`.

| Módulo | Tipo | Dueño de | Notas |
|---|---|---|---|
| `input` | `InputDevice` | el fd de `/dev/input/eventN` | `open` hace `EVIOCSCLOCKID`, `EVIOCGID`, `EVIOCGNAME`, `EVIOCGBIT` y clasifica; `pump(&mut self, &mut InputState)` lee hasta `EAGAIN`, devuelve `ENODEV` al desenchufar y resincroniza solo tras `SYN_DROPPED` |
| `input` | `Grab<'a>` | un préstamo exclusivo (`&'a mut InputDevice`) | `grab(&mut self)` hace `EVIOCGRAB 1`; el `Drop`, `EVIOCGRAB 0` (tolera `ENODEV`; otro error es un bug y aborta); `Deref` al dispositivo |
| `input` | `scan`, `wait` | entregan cada `InputDevice` **por valor** a un closure | `wait` = inotify (`IN_CREATE \| IN_ATTRIB`) + epoll, reescaneo cada 250 ms; sin threads |
| `input::decode` | `Decoder`, `InputState`, `classify` | — | el mismo algoritmo que `evdev.c`, puro |
| `epoll` | `Epoll` | el fd de epoll | `add` presta el fd vigilado |
| `inotify` | `Inotify` | el fd de inotify | |
| `dir` | `for_each` | el fd del directorio, el tiempo del recorrido | `getdents64`; `linux_dirent64` no es UAPI, la da el IR por alcanzabilidad |
| `uinput` | `Builder` → `VirtualDevice` | el fd de `/dev/uinput` | `create(self)` consume el builder; el dispositivo muere al cerrar el fd (lo hace el kernel, regla 4) |

`midland-rt` es lo único que va una vez por binario: el `#[global_allocator]` sobre
`aligned_alloc` (con el redondeo de la sección 4) y el `#[panic_handler]` (mensaje a stderr y
`abort`).

### Oráculo (b): las pruebas de input, en Rust

Las tres pruebas de C portadas a Rust sobre `midland-kernel` (`rust/tests/`), con los mismos casos
y los mismos códigos de salida. Cada una es un `staticlib` que exporta `main` y se enlaza estático
con nuestra libc con la misma línea que las de C: `just rust-input-test <nombre>`,
`just rust-input-check`.

| Prueba | Sandbox | Kernel real (fuera del sandbox) |
|---|---|---|
| `input_decode` (+ layout de `input_event` en runtime: 24 bytes, offsets 0/8/16/18/20) | **OK** | no hace falta |
| `input_probe` (listado, sin grab) | SKIP: sin `/dev/input` | **Igual que el de C:** abre los 12 dispositivos sin `EACCES` y ninguno clasifica como teclado ni mouse; SKIP 77 en los dos |
| `input_uinput` | SKIP: sin `/dev/uinput` | **Sin correr:** `/dev/uinput` sigue `root:root 0600`, sin ACL. Falta la regla de udev |

Diferencias con las de C, por diseño: la capa Rust no crea threads (ADR 0003 §6), así que "un
dispositivo que aparece tarde" se prueba armando inotify y epoll antes de crearlo y llamando a
`wait` después. Eso cubre que inotify avisa y que `wait` lo encuentra (con el reintento por
`EACCES`), pero no a `wait` bloqueado en `epoll_wait` mientras el dispositivo aparece. Y el
desenchufe se ve con `EPOLLHUP | EPOLLERR` de epoll, porque `poll` no está en el manifiesto.

**Un cambio de API que salió del port.** `InputDevice::grab` devolvía `Result<Grab, Errno>`, y con
eso el borrow checker no deja usar el dispositivo en la rama del error: el préstamo del `Ok` la
cubre. `input_probe` necesitaba exactamente eso (si el grab falla, seguir leyendo sin grab), y el
port lo había resuelto con un puntero crudo. Ahora el error devuelve el préstamo:
`Err(GrabError { errno, dev })`, y el `unsafe` desapareció. `GrabError` se convierte en `Errno`
para usar `?`.

## 7. Qué sigue

1. **El usuario:** enchufar el teclado y el mouse, repetir el `setfacl` y avisar cuándo está libre
   `card0`. Con eso, correr `input_probe 10 --grab` y después `vk_input`, y anotar acá las
   latencias.
2. **ADR 0003:** quedan abiertas la 1 (`RUSTC_BOOTSTRAP` o nightly, ya medido) y la 4. §4 está
   cerrada. `midland-kernel` ya tiene el input; lo próximo es `midland-platform`: `Surface`, `Frame`
   y `App` sobre `DirectDisplay`. Antes, medir en nuestro radv lo que §4 da por supuesto: dma-buf
   exportable, modificadores DRM y semáforos `SYNC_FD`.
3. **Oráculo (b) contra el kernel real:** correr `just rust-input-check` fuera del sandbox con
   `/dev/uinput` accesible (la regla de udev de la sesión que coordina).
4. ~~**`epoll_create1` en el análisis** del extractor~~: resuelto (arriba).
5. **Late latching** en `vk_input`, medido A/B.
6. **`aligned_alloc`:** decidir entre reemplazo y documentación, y agregarlo a la tabla del doc 10.
