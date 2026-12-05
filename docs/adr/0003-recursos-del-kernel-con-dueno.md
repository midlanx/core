# ADR 0003 — Resource Safety: los recursos del kernel tienen dueño

- **Fecha:** 2026-11-15
- **Estado:** propuesto. Falta el acuerdo del usuario; la capa Rust no se escribe antes.
  - **2026-11-16, aprobado por el usuario:** sin rustix; las syscalls, los ioctls y los layouts
    salen del generador de UAPI de Midland (`midland-uapi`), acotado por un manifiesto; target
    propio `x86_64-unknown-linux-midland`. Cambia §1 (de dónde sale `OwnedFd`), §6 y §7, y cierra
    la pregunta abierta 2.
  - **2026-11-16, contrato de la app cerrado por el usuario:** la base es la `Surface` frame a
    frame; el árbol de capas vive dentro de la plataforma y no va en el protocolo de la app. §4
    pasa a ser dueño de los tipos de Rust de ese contrato, y el ADR 0004 del protocolo. Cierra la
    pregunta abierta 3.
- **Evidencia:**
  - el spike de Rust `no_std` sobre nuestra libc;
  - la fase 4 (input con evdev).

  Las dos están en [`docs/12-input-y-capa-rust.md`](../12-input-y-capa-rust.md).
- **Contexto general:**
  - [`docs/08-midland-ui-analisis.md`](../08-midland-ui-analisis.md) (cómo cruza Swift a Rust);
  - [ADR 0002](0002-la-libc-de-midland-ui.md) (la libc).

---

## Contexto

MidlandUI le habla al kernel con un puñado de recursos. Casi todos son un **fd**:

- el render node de la GPU;
- `/dev/input/eventN`;
- `eventfd`, `epoll`, `memfd`;
- un dma-buf (una imagen que viaja entre procesos o hacia KMS);
- un sync_file (una fence de GPU como fd).

Otros cuelgan de un fd:

- un `mmap`;
- el **grab** de un dispositivo de input (`EVIOCGRAB`);
- el **DRM master** de la pantalla.

Y otros los maneja el driver:

- buffers e imágenes de Vulkan, con su memoria.

En C, la vida de cada uno es disciplina del programador. Las fallas tienen nombre:

| Falla | Qué pasa | Por qué es grave |
|---|---|---|
| Cerrar dos veces | El segundo `close` cierra el fd que el kernel le dio a **otro** subsistema con el mismo número | Corrupción silenciosa lejos del bug |
| Usar después de cerrar | `read`/`ioctl` sobre un número reciclado | Lee o configura el recurso equivocado |
| Olvidar | Fuga de fd; master o grab retenidos | La pantalla o el teclado quedan tomados |
| Liberar lo que la GPU usa | `vkFreeMemory` con un comando en vuelo | La GPU lee memoria ajena; cuelgue o basura en pantalla |
| Presentar dos veces | Una imagen del swapchain entregada dos veces | Error de validación o tearing |

**Lo que el kernel ya garantiza** (medido en la fase 4: el grab de `EVIOCGRAB` es del fd y se
suelta al cerrarlo). Cuando el proceso muere, el kernel:

- cierra todos sus fds;
- con eso suelta los grabs y el DRM master;
- deshace los mapeos.

Es la regla 4: no hay que reimplementar nada de eso. Lo que falta es la misma garantía **dentro**
del proceso, mientras vive: que cada recurso tenga exactamente un dueño, que se libere una vez, y
que no se use después.

Este ADR decide cómo, y además fija una restricción de arquitectura que no se puede romper después:
**la app nunca es dueña de la pantalla.**

## Decisión

### 1. Un recurso, un tipo dueño; el destructor es la operación del kernel

Cada clase de recurso es un tipo de Rust distinto, dueño de su fd (o de su handle). `Drop` hace la
operación del kernel que lo termina, y nada más.

| Recurso | Tipo | `Drop` hace | Lo que además suelta el kernel |
|---|---|---|---|
| Un fd genérico | `OwnedFd` (de `midland-uapi`, generado) | `close` | — |
| Dispositivo de input | `InputDevice(OwnedFd)` | `close` | el grab |
| GPU, para dibujar | `RenderNode(OwnedFd)` | `close` | contextos y BOs del proceso |
| `eventfd`, `epoll`, `memfd` | `EventFd`, `Epoll`, `MemFd` | `close` | — |
| Imagen entre procesos | `DmaBuf(OwnedFd)` | `close` | la referencia al buffer |
| Fence de GPU como fd | `SyncFile(OwnedFd)` | `close` | — |
| Un mapeo | `Mapping<'a>` (presta el fd) | `munmap` | — |
| Pantalla (sólo en la plataforma, ver §4) | `Display` | suelta planos y modo, `close` | el DRM master |
| Memoria de GPU | `GpuBuffer`, `GpuImage` | **no libera**: encola (ver §3) | — |

**Tipos distintos por clase de fd, no un `OwnedFd` para todo.** Cada operación existe sólo en el
tipo donde vale:

- `grab` está en `InputDevice`;
- `export_sync_file` está en `DmaBuf`.

Así el número de ioctl y el tipo de su argumento quedan atados al tipo del fd, y el compilador no
deja mandarle `EVIOCGRAB` a un dma-buf. El número del ioctl y el layout de su argumento los genera
`midland-uapi` desde el kernel fijado (`linux/`), con asserts de layout; lo que se escribe a mano
es la operación con dueño encima (`InputDevice::grab`), que es la "frontera del diseño a mano" del
doc 07. Ver §6.

**Errores al cerrar.** `Drop` no tiene a quién devolver un error. Por eso:

- **`close(self) -> Result<()>` explícito**, para quien quiera saberlo.
- **En `Drop`, `EBADF` aborta** con un mensaje. Un `EBADF` al cerrar algo que creíamos nuestro
  significa que otro lo cerró: es el bug de "cerrar dos veces" visto desde el otro lado, y ya pudo
  haber cerrado un fd ajeno. Regla 5: fallar ruidoso.
- **`EINTR` y `EIO` se ignoran.** En Linux el fd queda cerrado igual.

### 2. Prestar o consumir: la firma dice qué le pasa al recurso

| Firma | Significa | Ejemplos |
|---|---|---|
| `&self` | Consultar sin cambiar nada | tamaño, capacidades, nombre del dispositivo |
| `&mut self` | Operar sin terminar el recurso | leer eventos, grabar comandos, redimensionar |
| `self` | **Terminar o transformar** | `close`, `present`, `into_raw_fd`, mandarlo por `SCM_RIGHTS`, pasar a otro estado |

Dos patrones salen de ahí.

**Guardas, para un estado temporal.** Mientras viva la guarda, el estado vale. Cuando la guarda
muere, se deshace:

```rust
impl InputDevice {
    pub fn grab(&mut self) -> io::Result<Grab<'_>>;   // EVIOCGRAB 1
}
impl Drop for Grab<'_> { fn drop(&mut self) { /* EVIOCGRAB 0 */ } }
```

Con un `Grab` vivo, el borrow checker no deja cerrar ni mover el dispositivo.

**Consumir, para lo que se usa una sola vez.** Un frame en vuelo presta exclusivamente la
superficie, y presentarlo lo consume:

```rust
impl Surface<'_> {
    pub fn frame(&mut self) -> Result<Option<Frame<'_>>>;   // imagen + fence de "ya podés dibujar"
}
impl Frame<'_> {
    pub fn target(&self) -> &GpuImage;
    pub fn present(self, rendered: SyncFile, damage: Damage<'_>) -> Result<()>;   // consume el frame y la fence
}
```

Eso impide, en tiempo de compilación:

- pedir otro frame con uno en vuelo;
- presentar dos veces;
- dibujar después de presentar.

`present` también consume la fence: la plataforma (o el servidor del ADR 0004) espera sobre ella, y la app
ya no la tiene. El contrato completo de `Surface` está en §4.

### 3. GPU: soltar no es liberar

La vida de un recurso de GPU no termina cuando Rust lo suelta: termina cuando la GPU deja de usarlo.
Por eso `Drop` de `GpuBuffer` o `GpuImage` lo encola con el valor del timeline semaphore de la
última submission que lo usó. La memoria se libera recién cuando el semáforo pasa ese valor, y eso
se revisa en cada `frame()`.

Es el único lugar donde la propiedad no es lineal: una submission retiene lo que usa. Ahí, y sólo
ahí, se acepta conteo de referencias. *Inferencia:* es el patrón de wgpu y de los motores sobre
Vulkan; se mide cuando exista la capa.

### 4. La app nunca es dueña de la pantalla: dibuja frame a frame en una `Surface`

Contrato cerrado por el usuario el 2026-11-16. El reparto con el
[ADR 0004](0004-el-contrato-entre-apps-y-compositor.md), de la sesión del compositor:

- **El ADR 0004 es dueño del protocolo:** el transporte, los modos de composición, el menú, el
  segundo plano y las versiones.
- **Esta sección es dueña de los tipos de Rust** que lo llevan del lado de la app, y de su
  ownership. No repite el protocolo: cuando dice que algo "llega" o "se manda", el cómo está en el
  0004.

**Quién es dueño de qué.**

- **La plataforma** es dueña de lo físico y de la composición:
  - el `Display` (DRM master, conectores, modos, planos);
  - los `InputDevice` y el cursor;
  - **el árbol de capas**: la app al frente, la barra global, la tira de apps y el cursor. Por
    defecto (Stage Manager) cada uno va en un plano: la app en el primario, la barra y la tira en
    los dos overlays, y el cursor en el suyo. Así no se compone nada por frame. El modo es dinámico:
    la plataforma lo elige probando configuraciones con commits atómicos `TEST_ONLY` (ADR 0004);
  - la política: qué app está al frente, a quién va el teclado, qué pasa al desenchufar.
- **La app** recibe lo que la plataforma le presta, y declara datos:
  - una `Surface`, donde dibuja frame a frame con la GPU entera;
  - un flujo de eventos ya dirigidos a ella;
  - su nombre, su ícono y su menú, que declara ella.

En la API de la app no existe ningún tipo que nombre `card0`, un conector, un modo, un plano, una
capa ni `/dev/input`. **El árbol de capas no va en el protocolo:** la app no le describe su
contenido a la plataforma, le entrega imágenes terminadas. Por eso puede dibujar lo que quiera
(abajo), y la plataforma no tiene que saber dibujar los efectos de nadie.

```
Hoy: DirectDisplay, todo en un proceso (las pruebas, vk_display)
┌──────────────────────────────────── proceso ─────────────────────────────────────┐
│ Plataforma: Display (master), InputDevice×N ──► Surface + eventos ──► App        │
│ la Surface va directo al plano primario; no hay barra ni tira                    │
└──────────────────────────────────────────────────────────────────────────────────┘

Con el servidor del ADR 0004
┌──────────── servidor ────────────┐                     ┌──────── proceso de la app ────────┐
│ Display (master), InputDevice×N  │  imagen: dma-buf    │ cliente de la plataforma          │
│ árbol de capas:                  │  + sync_file        │   Surface ◄──► VkImage del device │
│   app al frente  → primario      │ ◄─────────────────► │             de la app (radv)      │
│   barra, tira    → 2 overlays    │  ritmo: eventfd     │   eventos, menú, nombre, ícono    │
│   cursor         → su plano      │  eventos, menú      │                   ▲               │
│ modos por TEST_ONLY, foco        │                     │                   ▼               │
│                                  │                     │                  App              │
└──────────────────────────────────┘                     └───────────────────────────────────┘
```

**La `Surface` y el `Frame`.** Los tipos son los mismos en los dos casos:

```rust
impl App {
    pub fn connect(info: AppInfo) -> Result<App>;               // nombre e ícono, desde el arranque
    pub fn events_fd(&self) -> BorrowedFd<'_>;                  // va al epoll de la app
    pub fn next_event(&mut self) -> Result<Option<AppEvent>>;   // no bloquea
    pub fn create_surface<'d>(&mut self, gpu: &'d GpuDevice, opaque: bool) -> Result<Surface<'d>>;
    pub fn set_menu(&mut self, menu: Menu) -> Result<()>;       // consume: el menú pasa a la plataforma
}

impl<'d> Surface<'d> {
    pub fn pacing_fd(&self) -> BorrowedFd<'_>;                  // el eventfd del ritmo: al mismo epoll
    pub fn frame(&mut self) -> Result<Option<Frame<'_>>>;       // no bloquea; None si no hubo pedido
    pub fn set_opaque(&mut self, opaque: bool);                 // vale desde el próximo present
}

impl Frame<'_> {
    pub fn target(&self) -> &GpuImage;                          // una VkImage del device de la app
    pub fn size(&self) -> (u32, u32);
    pub fn scale(&self) -> f32;
    pub fn age(&self) -> Option<u32>;                           // hace cuántos presents se mostró
    pub fn deadline_ns(&self) -> u64;                           // el vblank para el que es (CLOCK_MONOTONIC)
    pub fn raw(&self) -> RawFrame<'_>;                          // la salida a Vulkan crudo
    pub fn present(self, rendered: SyncFile, damage: Damage<'_>) -> Result<()>;
}

pub enum Damage<'a> { Full, Rects(&'a [Rect]) }                // en píxeles de la imagen
pub enum SurfaceEvent { Configure { width: u32, height: u32, scale: f32 }, Background, Foreground }
```

Lo que el compilador impide:

- pedir otro frame con uno en vuelo, presentar dos veces o dibujar después de presentar (§2);
- que cambie el tamaño en medio de un frame: un `Configure` se aplica en el próximo `frame()`, y
  mientras vive un `Frame` nadie puede rehacer las imágenes, porque el `Frame` presta la `Surface`
  con `&mut`;
- que una `Surface` viva más que el `GpuDevice` de sus imágenes (`Surface<'d>`).

Qué agrega cada pieza, y por qué:

- **El ritmo llega por un `eventfd`, no por un `next_frame` que bloquea.** Un `next_frame`
  bloqueante ata el thread de la app al vblank, y mientras espera no puede atender el input. Con
  el `eventfd`, la app espera todo en un solo `epoll`: el input, el ritmo y sus propios timers
  (regla 4). La plataforma lo dispara sólo cuando la superficie se ve y necesita un frame nuevo.
  `frame()` lee el `eventfd` sin bloquear: si no hubo pedido, devuelve `None`.
- **`opaque`.** La app declara que ningún píxel es transparente. La plataforma no lo puede saber
  sin leer la imagen. Con eso, la puede escanear en un plano sin mezclar, y lo que tiene abajo
  queda tapado. Se aplica junto con el próximo `present`, para que nunca valga para un contenido
  que no es el suyo. Mentir no rompe nada ajeno: los píxeles transparentes salen con un alfa
  ignorado, y el error es de la app.
- **El daño en `present`.** `Damage::Rects` dice qué cambió respecto del frame anterior de esta
  superficie, y `Damage::Full` que cambió todo. Para dibujar sólo el daño, la app necesita saber
  qué tiene la imagen que le tocó. `age()` lo dice: `Some(n)` si esa imagen se mostró hace `n`
  presents, `None` si su contenido no sirve. Es el *buffer age* de EGL. El daño lo usan:
  - la plataforma, cuando compone, para recomponer sólo eso;
  - KMS, como `FB_DAMAGE_CLIPS` del plano, para que el panel de la notebook refresque sólo esa
    zona (*inferencia*: no está medido que amdgpu lo aproveche en la 780M).
- **El segundo plano.** Con `Background`, la plataforma deja de disparar el ritmo y `frame()`
  devuelve `None` hasta `Foreground`. No le saca nada a la app por debajo:
  - un `Frame` en vuelo se puede presentar igual, y el último presentado sirve de miniatura
    (ADR 0004);
  - liberar memoria de GPU en segundo plano es decisión de la app.
- **Las imágenes viejas al redimensionar.** Las que el servidor todavía escanea se liberan cuando
  pasa su fence de liberación, con el mecanismo de §3 (soltar no es liberar).

**La GPU entera: la `Surface` es el `CAMetalLayer` de MidlandUI.** Las imágenes de la `Surface`
son `VkImage` del mismo `VkDevice` de la app (su radv, en su proceso). Se crean con memoria
exportable como dma-buf y con un formato y un modificador que la plataforma puede escanear; la
negociación es del ADR 0004. Adentro, la app dibuja lo que quiera: 3D, post-procesado, blur o
efectos tipo liquid glass. Que la pantalla se componga en planos no quiere decir que la UI sea
plana: los efectos los dibuja la app en su imagen.

La capa de estilo SwiftUI dibuja por el mismo camino. `Frame::raw()` es la salida a Vulkan crudo,
como `CAMetalLayer.nextDrawable().texture` o un `MTKView`:

```rust
pub struct RawFrame<'f> {
    pub image: VkImage,
    pub format: VkFormat,
    pub extent: VkExtent2D,
    pub layout: VkImageLayout,          // en el que llega la imagen
    pub present_layout: VkImageLayout,  // en el que la tiene que dejar
    pub wait: VkSemaphore,              // la fence de "ya podés", importada como semáforo
    _frame: PhantomData<&'f ()>,
}
```

Las reglas de la salida cruda:

- **Los handles valen mientras vive el `Frame`,** y son de la `Surface`: la app no los destruye.
  En Rust lo asegura el préstamo `RawFrame<'f>`. Del lado de C y de Swift es una regla escrita,
  que las capas de validación de Vulkan detectan cuando estén compiladas (ver Consecuencias).
- **Antes de `present`, la imagen queda en `present_layout` y se suelta a
  `VK_QUEUE_FAMILY_FOREIGN_EXT`,** con una barrera, porque quien la lee después (KMS o el
  servidor) no es esta cola. El semáforo que señala el último submit se exporta como `SyncFile` y
  va a `present`.
- *A medir en nuestro build estático:* que radv exponga `VK_EXT_external_memory_dma_buf`,
  `VK_EXT_image_drm_format_modifier` y semáforos `SYNC_FD` (`VK_KHR_external_semaphore_fd`).
  *Inferencia:* Mesa los tiene para GFX11. `vk_display` presentó por `VK_KHR_display` y no tocó
  ninguno de los tres.

**Lo que la app declara: nombre, ícono y menú.** Son datos con dueño (`alloc`), no callbacks:

```rust
pub struct AppInfo { pub name: String, pub icon: Icon }        // Icon: sus píxeles, con dueño
pub struct Menu(pub Vec<MenuItem>);
pub enum MenuItem {
    Command { id: CommandId, title: String, shortcut: Option<Shortcut>, enabled: bool, checked: bool },
    Submenu { title: String, items: Vec<MenuItem> },
    Separator,
}
// La elección vuelve como evento: AppEvent::Command(CommandId).
```

- **Datos y no callbacks:** la barra global la dibuja la plataforma, en otro plano y con el
  servidor en otro proceso, y un callback no cruza procesos; un id sí. En SwiftUI, `.commands {}`
  arma este valor, y los closures se quedan en la app, indexados por `CommandId`.
- **El nombre y el ícono van en `connect`,** así la tira los muestra aunque la app no dibuje
  nunca, por ejemplo en segundo plano.
- **`set_menu` toma el `Menu` por valor:** después de mandarlo, la app no tiene una copia que
  pueda creer vigente.
- **Lo que decide el 0004:** cómo se serializa, si se manda completo o por cambios, y quién
  resuelve los atajos de teclado.

**Capas extra de la app: no en la v1.** Un ejemplo es un video flotante en su propio plano. Si
llegan, son otro tipo, con sus propios frames, y no una bandera de `Surface`. El contrato de
`Surface` no cambia.

**Los eventos de puntero llegan en coordenadas de la superficie**, no como deltas crudos del mouse.
`vk_input` (fase 4) suma `REL_X`/`REL_Y` a mano porque es la plataforma y la app a la vez. En la
API de la app:

- la plataforma integra los deltas, con aceleración y cursor;
- la app recibe "el puntero está en (x, y) de tu superficie".

El teclado llega como tecla más estado de modificadores. El keymap queda para otro ADR (doc 08).

### 5. Cómo cruzan el ownership a C y a Swift

Swift importa headers C. La capa Rust exporta `extern "C"` y un header generado (`midland.h`, con
cbindgen, más un `module.modulemap`). El borde C no puede expresar ownership. La regla es que
**Rust lo vuelve a verificar en runtime en cada función exportada, y Swift lo recupera en tiempo
de compilación.**

**En C:**

- **Recursos compuestos** (`Surface`, `Frame`, `Display`) cruzan como punteros opacos:
  - `midland_surface_destroy(p)` consume;
  - una función que toma `const struct midland_surface *` presta.
- **Los nombres dicen qué pasa:** `_destroy`, `_take`, `_into_*` y `_present` consumen; el resto
  presta.
- **Los fds en el borde son dos tipos C distintos**, para que el compilador de C no deje mezclarlos:

  ```c
  struct midland_owned_fd    { int32_t fd; };  // se transfiere: el receptor lo cierra
  struct midland_borrowed_fd { int32_t fd; };  // prestado: no se cierra ni se guarda
  ```

- **Rust revisa el estado en cada entrada.** Por ejemplo, un `frame()` con un frame en vuelo, o
  un puntero ya destruido, aborta con un mensaje. No es comportamiento indefinido silencioso.
- **Nunca se desenrolla a través del borde:** `panic = "abort"` (medido en el spike).
- **Nulidad** con `_Nonnull` y `_Nullable`, para que Swift no importe todo como opcional.

**En Swift**, cada tipo opaco es un `struct` no copiable (SE-0390). `deinit` llama al `_destroy`, y
los métodos que consumen son `consuming` (SE-0377):

```swift
public struct Surface: ~Copyable {
    let raw: OpaquePointer
    deinit { midland_surface_destroy(raw) }

    /// El frame vive sólo dentro del closure: Swift no lo deja escapar.
    public mutating func withFrame<R>(_ body: (inout Frame) throws -> R) rethrows -> R
}

public struct Frame: ~Copyable {
    let raw: OpaquePointer
    public consuming func present(_ rendered: consuming SyncFile, damage: Damage)
}
```

**Lo que Swift todavía no expresa** es que un `Frame` presta su `Surface`: hace falta una
dependencia de vida, `~Escapable` con `@lifetime`, todavía experimental. Hasta que se estabilice,
el préstamo se modela con un closure (`withFrame`), que es seguro con el Swift de hoy. Rust lo
revisa igual en runtime.

*A verificar con un spike de Swift:*

- importar tipos C directamente como `~Copyable` con `swift_attr`;
- que el patrón aguante un árbol de vistas con closures que capturan recursos (pregunta abierta
  del doc 08).

No se depende de ninguna de las dos.

### 6. `no_std` + `alloc` sobre un target propio; las syscalls salen del kernel

**Target: `x86_64-unknown-linux-midland`**, un JSON en `generator/targets/`. Es la spec de
`x86_64-unknown-linux-none` (Linux sin libc) con cuatro cambios: enlaza con `ld.lld`, no es PIE,
no hay linking dinámico ni rpath. Conserva el ABI de x86_64 con SSE. Medido (doc 12):

- `RUSTC_BOOTSTRAP=1 cargo build -Zjson-target-spec -Zbuild-std=core,alloc --target <json>`
  compila `core`, `alloc` y `compiler_builtins` desde `rust-src`, sin red, en 25 s;
- el `staticlib` resultante se enlaza estático con C sobre nuestra libc y corre;
- un `f64` cruza a C en `xmm0` (`mulsd %xmm1, %xmm0`): no es soft-float.

El spike anterior (rustix sobre `linux-none`) ya había medido el resto: binario sin `PT_INTERP`,
un `eventfd` creado en Rust que cruza a C como fd dueño, `panic = "abort"`.

Lo que el código de Rust le pide a la libc es poco y ya lo tenemos:

- `aligned_alloc` y `free` (el allocator);
- `abort` y `write` (el panic);
- `memcpy`, `memmove`, `memset`, `memcmp` y `strlen`;
- `fma`.

Los demás targets se descartaron, medido:

| Target | Por qué no |
|---|---|
| `x86_64-unknown-none` (tier 2, trae `core` compilado) | Es para kernels: `rustc-abi: softfloat`, `-sse`, `code-model: kernel`. Los `f32` cruzarían a C en registros enteros. Era el target de `generator/test-rust`; ya no. |
| `x86_64-unknown-linux-none` tal cual | Sirve (es la base), pero enlaza con `rust-lld` y como PIE dinámico; el JSON propio fija lo que la pila necesita y le pone nombre al target que algún día tendrá `std`. |
| `x86_64-unknown-linux-gnu` con `#![no_std]` | Rompe la regla de no usar targets `-gnu` (`just check`), y su `std` enlaza glibc. |
| `x86_64-unknown-linux-musl` con `std` | Su `std` asume el ABI de musl (`pthread_t`, `struct stat`…), y nuestra libc es otra. Sería la clase de falla silenciosa que ya conocemos de LLVM libc. |

**El costo.** Un target JSON es inestable en `rustc` ("custom targets are unstable") y en `cargo`
(`-Zjson-target-spec`), y no trae `core` compilado (`-Zbuild-std`). Sin `RUSTC_BOOTSTRAP=1`, el
Rust estable rechaza las dos cosas. Si eso se hace con el estable más `RUSTC_BOOTSTRAP` o con un
nightly fijado es la pregunta abierta 1; los flags son los mismos en los dos casos, y quedan
aislados en las recetas del `justfile` y en `.cargo/config.toml` (`[unstable] build-std`,
`json-target-spec`).

**Allocator: el `malloc` de la libc (Scudo).** Un `GlobalAlloc` que llama a la libc deja un solo
heap para Rust, C, Mesa y Swift. **Trampa medida en el spike:** el `aligned_alloc` de Scudo
rechaza, con `EINVAL`, un tamaño que no sea múltiplo de la alineación (la regla de C11; C17 la
aflojó). El `GlobalAlloc` redondea el tamaño hacia arriba; sin eso, `Vec` falla con "memory
allocation of 20 bytes failed".

**Syscalls, ioctls y layouts: del generador de UAPI, no de rustix.** rustix es la caja negra que
el ADR 0001 descartó: escribe a mano las firmas que el kernel ya tiene, sin `__user` ni la
semántica de los cuerpos. La pila usa `midland-uapi`, el crate que genera `generator/` (caja
blanca: libclang sobre el kernel fijado, con los flags de Kbuild):

- **El mecanismo es general.** El extractor lee cualquier `#define` entero, decodifica cualquier
  `_IO`/`_IOR`/`_IOW`/`_IOWR`/`_IOC` (dirección, familia, número, tipo del argumento) con un
  evaluador propio, y los que tienen parámetro (`EVIOCGNAME(len)`, `EVIOCGBIT(ev, len)`) salen
  como `const fn`. La codificación de `_IOC` no está escrita en el generador: sale de las
  constantes de `asm-generic/ioctl.h`.
- **La salida la acota un manifiesto**, `generator/manifest/midland-ui.manifest`: lo que MidlandUI
  usa del kernel. Hoy, `openat`, `close`, `read`, `write`, `ioctl`, `getdents64`, `epoll_*`,
  `inotify_*`, `clock_gettime` y `clock_nanosleep`, de 7 archivos del kernel, y los headers de input, uinput,
  `fcntl`, `eventpoll`, `inotify`, `time` y errno, sin force feedback. Si MidlandUI necesita algo
  más del kernel, se agrega al manifiesto; no se escribe a mano.
- **Incremental.** Si el manifiesto, el commit del kernel y el extractor no cambiaron, no se
  re-extrae nada; si cambiaron, se compilan sólo los `.o` del kernel que el manifiesto nombra.
- **La vista del kernel.** Los headers se leen con los flags de Kbuild, como los ve el kernel. Por
  eso `struct input_event` sale con `__sec`/`__usec` (`__kernel_ulong_t`) y no con la
  `struct timeval` de userspace, que depende de la libc.
- **Procedencia, el cimiento de `@available`.** El IR guarda el commit del kernel, el hash del
  manifiesto y el `header:línea` de cada constante, ioctl y tipo. `@available` no está
  implementado.
- **Validación contra dos oráculos.** (a) Cada constante y cada número de ioctl generado es igual a
  lo que da clang evaluando la macro C contra los headers instalados. (b) Las pruebas con `uinput`
  y `input_probe` corren sobre la versión en Rust, contra el kernel real.

Lo generado es crudo (`unsafe fn`, números, `repr(C)`). Lo que se escribe a mano son los tipos con
dueño de §1 encima: `InputDevice`, `Grab<'_>`, `Epoll`. Es la "frontera del diseño a mano" del
doc 07.

Rust no pasa por la libc para las syscalls. Es coherente con "sólo el kernel", y la libc sigue
siendo la de C, C++, Mesa y Swift.

**Threads.** La capa Rust no crea threads; los crean el runtime de Swift y Mesa, con la libc. Los
tipos declaran `Send` y `Sync` según el recurso. `InputDevice` es `Send` y no `Sync`, porque leer
pide `&mut`.

**El camino a `std`.** El target ya tiene el nombre que tendría con `std`. Darle `std` sobre
nuestra libc pide soporte en el crate `libc` y en el `std/sys` de Rust; no está evaluado. Si
llega, los tipos de §1 no cambian: `OwnedFd` es nuestro, de `midland-uapi`, y se puede convertir
al de `std` en el borde.

### 7. Los crates

| Crate | Qué tiene | Lo usa |
|---|---|---|
| `midland-uapi` | **Generado** por `generator/` desde el kernel fijado y el manifiesto: syscalls crudas, constantes, números de ioctl, structs `repr(C)` con asserts de layout, `OwnedFd`/`BorrowedFd`. No se edita | `midland-kernel` |
| `midland-kernel` | Los tipos dueños de §1 (`InputDevice`, `RenderNode`, `DmaBuf`, `SyncFile`, `EventFd`, `Epoll`, `Mapping`) y sus ioctls; `no_std` sin `alloc` donde se pueda | la plataforma |
| `midland-platform` | Del lado de la app, los tipos de §4 (`App`, `Surface`, `Frame`, `Menu`), hoy sobre `DirectDisplay` y mañana como cliente del servidor del ADR 0004. Del lado de la plataforma, `Display` (KMS), la lectura y el ruteo del input | `midland-ffi` |
| `midland-ffi` | `extern "C"`, `midland.h` (cbindgen) y el `staticlib` | Swift, y los tests en C |

La API de la app, la de estilo SwiftUI, está en Swift, arriba de `midland-ffi`. Sólo ve `Surface`
y los eventos.

## Consecuencias

**A favor:**

- Las fallas de la tabla del contexto pasan a ser errores de compilación, en Rust y en Swift, o
  abortos con mensaje en el borde C. Ninguna queda silenciosa.
- Cambiar `DirectDisplay` por el servidor del ADR 0004 no toca las apps: la costura es `Surface`
  más eventos.
- La app tiene la GPU entera en su `Surface`, y la plataforma no necesita saber dibujar sus
  efectos: recibe imágenes terminadas.
- Dos heaps, en mundos separados: el malloc de Midland (`rust/midland-alloc`, RFC 0004 §0 y §6) para
  Rust, y el de la libc (Scudo) para Mesa, libc++ y Swift. Una sola libc en el proceso, y Rust no
  agrega dependencias de libc. *Corregido el 2026-11-21:* antes decía "Un solo heap", que William no
  aprobó ("un unico heap. es un pesimo diseno").
- Los tests en C (`tests/radv`, `tests/input`) siguen funcionando: usan la misma API C que Swift.

**En contra:**

- Hace falta `build-std` hasta que haya un target con `core` compilado. O se usa `RUSTC_BOOTSTRAP`,
  o un nightly fijado.
- En el borde C hay que mantener a mano el chequeo de estado en runtime: cada función exportada
  revisa lo que el tipo de Rust ya garantizaba.
- El préstamo de `Frame` en Swift se modela con un closure hasta que `~Escapable` sea estable.
- Los recursos de GPU con conteo de referencias y liberación diferida son la parte con más
  superficie para bugs. Se testean con validación de Vulkan cuando haya capas de validación
  compiladas por nosotros.
- La salida a Vulkan crudo (`RawFrame`) queda fuera del borrow checker en cuanto los handles
  cruzan a C o a Swift: que no se destruyan ni se usen después de `present` es una regla escrita.
  Es el mismo trato que da `CAMetalLayer`.

## Alternativas descartadas

- **Seguir con ints en C en toda la pila.** Es lo que hacen hoy `vk_display.c` y `evdev.c`, y es
  justamente lo que este ADR existe para dejar atrás. Esos archivos quedan como pruebas de la
  interfaz del kernel.
- **Handles de una tabla global (índice + generación) en el borde C, en vez de punteros opacos.**
  Detecta un handle viejo sin tocar memoria. Se descartó porque Swift ya impide ese mal uso de
  forma estática con `~Copyable`, y los usuarios del C son los tests propios. Se reconsidera si el
  ABI C pasa a ser público.
- **`Arc` (conteo de referencias) para todo.** Esconde quién es el dueño. Se reserva para lo que de
  verdad se comparte: los recursos de GPU en vuelo (§3).
- **Que la app abra la pantalla y el input**, como hacen hoy `vk_display` y `vk_input`. Rompe el
  servidor del ADR 0004, porque la app tendría que cambiar.
- **Que la app mande un árbol de capas**, como proponía el ADR 0004 antes del 2026-11-16.
  Descartado por el usuario: el árbol vive dentro de la plataforma, y la app entrega imágenes
  terminadas por su `Surface` (§4).
- **Un `next_frame` que bloquea hasta el vblank** (lo que proponía §4 hasta el 2026-11-16). Ata el
  thread de la app al ritmo de la pantalla y no la deja esperar el input al mismo tiempo. El
  `eventfd` va al mismo `epoll` que todo lo demás (§4).
- **Rust con `std` sobre `-musl` o `-gnu`:** ver §6.
- **rustix para las syscalls** (lo que proponía este ADR hasta el 2026-11-16). Es la caja negra
  que descartó el ADR 0001: firmas escritas a mano, sin `__user` ni la semántica de los cuerpos, y
  una dependencia de la que no somos dueños. El generador ya existía; ver §6.

## Preguntas abiertas, para cerrar con el usuario

1. **¿`RUSTC_BOOTSTRAP=1` sobre el Rust estable, o un nightly fijado?** Medido el 2026-11-16 con
   el target JSON propio (doc 12): el estable 1.98.1 (de rustup, con `rust-src`) compila con
   `RUSTC_BOOTSTRAP=1` más `-Zjson-target-spec -Zbuild-std=core,alloc`; sin `RUSTC_BOOTSTRAP` no
   acepta ninguno de los dos flags. Un nightly fijado pediría los mismos flags. Lo primero no
   agrega toolchains; lo segundo es más honesto con lo inestable.
2. ~~¿rustix como dependencia?~~ **Cerrada el 2026-11-16:** no. Las syscalls salen de
   `midland-uapi` (§6).
3. ~~¿El input le llega a la app sólo a través de la plataforma?~~ **Cerrada el 2026-11-16** con
   el contrato de la app: sí. La app nunca abre `/dev/input`; los eventos le llegan ya dirigidos
   (§4), por el canal del ADR 0004.
4. **Nombres de los crates** (§7).
