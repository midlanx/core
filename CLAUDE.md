# midland2/core/kernel

**`midland-kernel`**: los recursos del kernel con dueño (ADR 0003 §1), en Rust `no_std` y sin libc, sobre
`midland-uapi`. Cada fd, mapeo o hilo tiene un dueño que lo cierra exactamente una vez:
- `SyncFile`, `DmaBuf` y los tipos de DRM/KMS (`src/drm.rs`, `src/dma_buf.rs`, `src/sync_file.rs`);
- el bucle de eventos sobre epoll y `EventFd` (`src/epoll.rs`, `src/event_fd.rs`), inotify y directorios;
- input directo de evdev y uinput (`src/input/`, `src/uinput.rs`), sin libinput, libevdev ni udev;
- los hilos sobre `clone3`, `futex`, `futex_waitv` y `rseq` (`src/thread.rs`, `src/sync.rs`, `src/rseq.rs`);
- el reloj por el vDSO, sin syscall (`src/vdso.rs`).

Las pruebas contra el kernel real viven en `tests/`: en Rust (staticlib, miembros del workspace) y en C23
(`tests/c/input`, el input sobre la libc de la isla).

## De quién depende y quién depende de él

- **Depende de** `core/uapi` (`midland-uapi`, por git). Las pruebas traen además `core/rt` (el malloc de Midland
  y el panic handler), que a su vez trae `core/alloc`; el `[patch]` de la raíz hace que usen este mismo
  `midland-kernel`. Las pruebas que se enlazan con C toman **lo compilado de `core/libc`** (el sysroot y
  `libmidland-c.a`) por la ruta del árbol: `~/midland2/core/libc/build/`.
- **Lo usan** `core/alloc` (el reloj del vDSO), `core/rt` (los hilos), `core/libc` (`swift-exec`, el ejecutor de
  Swift sobre hilos de Midland), `frameworks/ui`, `frameworks/video` y `platform/compositor`.

El grafo de core es `uapi ← kernel ← alloc ← rt`; `core/libc` está al costado y lo usan todos para lo que se
enlaza con C.

## El árbol ~/midland2 y cómo se usan los repos entre sí

Core se partió el 2026-12-01 en cinco repos (RFC 0007 §4 J; William: "hagalo ahora"), con la historia de sus
archivos: `core/uapi`, `core/kernel`, `core/alloc`, `core/rt` y `core/libc`. Los docs de todo Midland (RFC 0001
y sus anexos, RFC 0007, ADR 0001) están en [platform/docs](https://gitlab.com/midland2/platform/docs).

**El árbol local** es `~/midland2`, con las mismas rutas que el grupo `midland2` de GitLab. Cada repo es un
clon normal en `feat/poc`, no un worktree:

```
~/midland2/core/{uapi,kernel,alloc,rt,libc}
~/midland2/frameworks/{ui,video,audio}
~/midland2/platform/{compositor,devtools,docs}
~/midland2/apps/{reloj,calculadora}   ~/midland2/apps/mousike/macos
~/midland2/.cargo/config.toml          el [patch] local de todo el árbol
```

Para armarlo: `git clone -b feat/poc https://gitlab.com/midland2/<ruta>.git ~/midland2/<ruta>` por repo. El
`.cargo/config.toml` del árbol se copia del CLAUDE.md de `frameworks/ui`.

**Las dependencias son de Rust, por Cargo, y nunca por submódulo:**
- El grafo es `uapi ← kernel ← alloc ← rt` (RFC 0007 §2).
- Se declaran por git, con
  `midland-kernel = { git = "https://gitlab.com/midland2/core/kernel.git", branch = "feat/poc" }`. Cuando haya
  versiones, por tag.
- **En el árbol, Cargo usa la carpeta.** `~/midland2/.cargo/config.toml` tiene un
  `[patch."https://gitlab.com/midland2/…"]` por repo, que apunta a `~/midland2/<ruta>`. Cargo busca la config
  subiendo desde el directorio donde corre, así que vale para todo el árbol. Editar core y verlo en un
  consumidor no pide ningún commit.
- **El `Cargo.lock` que se commitea es el de GitLab.** Mientras el `[patch]` está puesto, Cargo le borra las
  líneas `source` de los crates parchados. No se commitea así: `just lock` lo regenera desde `/`, fuera del
  árbol, y lo verifica con `--locked`.
- Cada repo patchea en su raíz su propia URL a `.`. Así, si una prueba trae `midland-rt` por git, sigue usando
  el `midland-kernel` de este clon y no hay dos copias.

**Lo compilado** se toma por la ruta del árbol, sin copias:
- de `core/libc` (el sysroot con LLVM libc, libc++ y los headers del kernel; `libmidland-c`; el runtime de
  Swift), en `~/midland2/core/libc/build/`;
- de `frameworks/video` (radv).

Publicarlo en el Package Registry de GitLab desde las ramas protegidas, por CI, es la fase siguiente
(pendiente).

**El toolchain y el target** son copias en cada repo: `rust-toolchain.toml` y
`targets/x86_64-unknown-linux-midland.json`. La fuente es `core/uapi` (`generator/targets/`).
`just check-igual-al-arbol`, que corre dentro de `just check`, falla si la copia de este repo es distinta.

**Los submódulos que quedan** son externos y sólo los tiene el repo que los usa: `linux` en `core/uapi`,
`llvm-project` en `core/libc` y `mesa` en `frameworks/video`. Llevan `update = none`, para que Cargo y
SwiftPM no los bajen en cada consumidor. Las recetas que los necesitan los bajan con `--checkout`.

## Comandos

Todo comando vive en el `justfile`; no hay scripts sueltos. `just` lista las recetas. Rust y los paquetes del
sistema se instalan con `just deps` y `just rust-install` de `core/uapi`.

```bash
# antes, en core/libc (lo compilado que piden las pruebas): just llvm-libc libcxx libc
just build                         # midland-kernel y sus pruebas para el target propio
just test                          # todas las pruebas en Rust (las que no pueden correr salen SKIP, 77)
just rust-input-test kms_types_mem # una prueba de tests/<nombre>: input_decode, input_uinput, input_probe,
                                   #   kms_types_mem, kms_types_card0, event_loop, seqpacket, vdso_clock
just rust-input-check              # las tres de input en Rust
just input-test input_probe        # una prueba en C23 de tests/c/input/<nombre>.c, sobre la libc de core/libc
just input-check                   # las tres de input en C23
just vdso-clock-test               # el reloj por el vDSO, con su control de syscalls (bpftrace) y los ciclos
just suite                         # todo lo de arriba y check (build/suite.txt)
just check                         # reglas duras y toolchain igual al de core/uapi
just lock                          # regenera el Cargo.lock contra GitLab (el único modo de commitearlo)
```

Un SKIP es 77 hasta el final, nunca 0. Las recetas que corren varias pruebas siguen después de una que no pudo
correr y salen 1 si alguna falla, 77 si alguna no pudo correr y 0 si pasan todas.

Lo que pide hardware o permisos (medido el 2026-12-01, por SSH):
- `kms_types_card0` sale 77 sin `--card0`: abrir card0 sin master lo vuelve master, y card0 tiene un solo dueño.
  Correrlo con `--card0` pide el OK de William.
- `input_uinput` y `event_loop` salen 77 si `/dev/uinput` no se puede abrir (es `root:root 0600`).
- `vdso-clock-test` sale 77 sin el grupo `midland-perf` (perf y bpftrace con capacidades).

## Reglas duras

1. **Sin glibc.** No es "sin libc": Mesa, libc++ y el runtime de Swift necesitan una, y la traemos
   nosotros. Base: LLVM libc; lo que falta, en C23 propio (`libc/`). No musl, no Alpine.
   [ADR 0002](https://gitlab.com/midland2/core/libc/-/blob/feat/poc/docs/adr/0002-la-libc-de-midland-ui.md), en core/libc.
2. **Nada de GNU en la pila de runtime.** C++ es libc++/libc++abi/libunwind de LLVM, nunca libstdc++
   ni libgcc_s. Se enlaza con `lld`, nunca con `ld.bfd`.
3. **De la máquina, sólo el kernel.** Ninguna librería ni archivo de datos de la distro. Todo lo
   ajeno (kernel, LLVM, Mesa) se compila desde el fuente, fijado a un commit.
4. **Pasarle los problemas al kernel.** Sincronización sobre `futex`, eventos con `eventfd`,
   memoria con `memfd`; no capas propias que reimplementen lo que el kernel ya resuelve.
5. **Fallar ruidoso.** Nada de stubs que reporten éxito sin hacer nada (el `dladdr` de LLVM libc
   hacía eso). Un test que no puede correr en el entorno sale con 77 (SKIP), nunca como OK.
6. **No rehacer lo que existe.** LLVM libc, Mesa y libc++ se usan; se reemplazan piezas de a una y
   sólo con una suite de tests que lo cubra.
7. **Lenguajes:** Rust, C23 y C++23/26 donde ayude. Swift para la UI.
8. **El piso primero.** Medido, testeado, con pruebas contra el kernel real.

**Reglas de William de esta fase** ([RFC 0001](https://gitlab.com/midland2/platform/docs/-/blob/feat/poc/docs/rfc/0001-la-arquitectura-de-midland-ui.md) §1, §3 y §10, en platform/docs; las citas están ahí):

- **RFC antes de ADR.** Toda pregunta de arquitectura se escribe primero en un RFC (`docs/rfc/`), con
  opciones, pros, contras y lo medido. Un ADR sólo registra lo que William decidió en el RFC, con su
  cita. Lo que no está en el RFC 0001 §3 no está decidido, aunque un doc lo dé por hecho.
- **Midland cumple la UAPI del kernel, no POSIX.** El código de Midland (Rust) habla con el kernel por
  `midland-uapi` y `midland-kernel`, con las primitivas modernas (`futex_waitv`, `rseq`, `io_uring`,
  `pidfd`, `clone3`, `memfd` sellado…). La libc es una isla para Mesa, libc++ y el runtime de Swift, y
  se usa lo mínimo posible.
- **midland-libc parchea LLVM libc cuando es la mejor ingeniería** (William, 2026-12-01: "USAMOS MIDLAND-libc que
  es el mecanismo que ya tenemos.!!!!!! para parchar la libc!!!!! usando la mejor solucion de ingenieria"; "parchar..
  o hacer un PR no es de ingenieria.!!! es de burocracia opensource"). Lo que falla se arregla con una pieza propia
  (sobre `midland-kernel` o en C23) o con un parche numerado en `libc/patches/llvm/`, que `just llvm-libc` aplica
  sobre una copia del fuente fijado (`build/llvm-libc-src`). Cada parche entra con una prueba que falla sin él. No se
  manda nada a LLVM.
- **Los criterios son hipótesis de exploración, no leyes.** Cada PoC prueba las opciones y también los
  criterios; si uno cuesta demasiado, se dice con el número.
- **El foco es el framework.** Nadie toma decisiones del userspace fuera del framework (procesos
  aparte, aislamiento, varias apps) mientras dure esta fase.


## Trampas

- **Permisos de pantalla e input:**
  - **La sesión de la consola (`seat0`) recibe `card0` sola, pero no el teclado ni el mouse**
    (medido el 2026-11-16 con `getfacl /dev/input/event*`): logind da ACL sólo a lo que tiene el
    tag `uaccess`, y en Fedora `70-uaccess.rules` se lo pone sólo a los joysticks. Hace falta la
    regla `/etc/udev/rules.d/71-midland-input-uaccess.rules`, aplicada el 2026-11-16.
  - **Por SSH, un `setfacl` no dura:** cada cambio de entrada del monitor compartido es un hotplug,
    y logind rehace el ACL de `card0`.
  - **`/dev/uinput` es `root:root 0600` para todos.**
- **Teclado y mouse:** cuelgan del hub USB del monitor, que sigue a la entrada de video. Con el
  monitor en el Mac no hay teclado ni mouse en el Fedora (`input_probe` no ve ninguno).
- **El `Cargo.lock` en el árbol:** cada build con el `[patch]` de `~/midland2/.cargo/config.toml` lo reescribe
  (`[[patch.unused]]`, sin `source`). No se commitea así: `git checkout -- Cargo.lock` y, si cambió una
  dependencia, `just lock`.
- **Rust, el toolchain:** está fijado en `rust-toolchain.toml` (1.98.1 con `rust-src`); el `rustup default`
  del usuario no importa dentro del repo.
- **Rust, target propio:** necesita `RUSTC_BOOTSTRAP=1` (las recetas lo ponen). La primera
  compilación baja de crates.io las dependencias de `std` y escribe en `~/.cargo`: necesita red.

## Docs

- `docs/12-input-y-capa-rust.md`: input con evdev, el spike de Rust, el generador por manifiesto y
  `midland-kernel`.
- `docs/adr/0003-recursos-del-kernel-con-dueno.md`: la capa Rust con ownership, el target propio y los tipos de
  la `Surface`.
- Lo de todo Midland (la historia, RFC 0001 y sus anexos, RFC 0007, ADR 0001) está en
  [platform/docs](https://gitlab.com/midland2/platform/docs).

## Cómo se trabaja el repo: GitLab Flow

## Convenciones

- Docs y commits en español, con el porqué; código e identificadores en inglés.
- Toda pregunta de arquitectura va primero a un RFC; el ADR sólo registra lo que William decidió ahí, con su
  cita. Los RFC de todo Midland viven en [platform/docs](https://gitlab.com/midland2/platform/docs).
- Los docs distinguen lo **medido** (con fuente o comando) de la **inferencia** (marcada como tal).
- Nada entra sin test. Los tests corren contra el kernel real, no contra mocks.
- Los submódulos se fijan a un commit; mover uno invalida lo medido hasta re-medir.
- Nunca `git commit -a` ni `git add -A`: rutas explícitas. Nunca `push --force`.
