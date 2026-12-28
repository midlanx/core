# midlanx/core

`midlanx-core`: los recursos del kernel de Linux con dueño, el malloc de Midland y el runtime mínimo de Rust, en
`no_std` y sin libc, sobre [`midland-uapi`](https://crates.io/crates/midland-uapi) (el crate que genera
[midlanx/core-generator](https://github.com/midlanx/core-generator) desde el kernel fijado).

- **Los recursos del kernel con dueño** (ADR 0003): DRM/KMS, dma-buf y sync_file, epoll, eventfd e inotify, evdev
  y uinput, hilos sobre `clone3`, `futex` y `rseq`, y el reloj por el vDSO. Cada fd, mapeo o hilo tiene un dueño
  que lo cierra exactamente una vez.
- **`alloc`**: el malloc de Midland (antes el repo `midland-alloc`).
- Una feature por funcionalidad, todas apagadas por omisión:
  - **`fs`**: `statx`, fechas, nombres temporales, atributos extendidos y recorrer carpetas
  - **`users`**: los usuarios y grupos del sistema
  - **`recursive-mutex`**: un mutex que su dueño puede volver a tomar
  - **`executor`**: correr tareas en varios threads, ya o después de un plazo, y una cola que también espera fds
  - **`c-abi`**: el malloc, los threads, `fork` y lo de las features prendidas, como funciones `midlanx_*` para C
- **`rt`**, detrás de la feature `rt`: el `#[global_allocator]` (el malloc de Midland) y el `#[panic_handler]`
  (antes el repo `midland-rt`). Lo prende sólo el binario final, nunca una librería.

```toml
midlanx-core = { git = "https://github.com/midlanx/core.git" }                      # una librería
midlanx-core = { git = "https://github.com/midlanx/core.git", features = ["rt"] }   # el binario final
```

Compila para el target propio `x86_64-unknown-linux-midland` (`targets/`, `.cargo/config.toml`) con `build-std`,
así que pide `RUSTC_BOOTSTRAP=1`. El toolchain está fijado en `rust-toolchain.toml`.

Los comandos viven en el `justfile` (`just` los lista), y el CI corre esas mismas recetas:

```bash
just build                # el crate y las pruebas de tests/
just malloc-midland-test  # el malloc contra el kernel real, sin libc (pide un kernel >= 6.13)
just c-abi-test           # las funciones midlanx_* que usa la libc de Midland: memoria, threads y fork
just features-test        # fs, users, recursive-mutex y executor contra el kernel real
just malloc-logica        # la lógica pura del malloc con Miri y loom, en el host
just ci                   # lo que corre el CI en cada PR: formato, clippy, reglas duras, compilar y lo de arriba
```

Sin `just`: `RUSTC_BOOTSTRAP=1 cargo build --release --workspace`, en la raíz y en `tests/alloc`.

## Las pruebas

Corren contra el kernel real. La que no puede correr en el entorno (sin dispositivos, sin permisos, con menos CPU de
las que fija) sale con 77 y se informa como SKIP, nunca como OK.

- **`tests/alloc`**: las del malloc, binarios sin libc.
- **La raíz de `tests/` y `tests/c`**: se enlazan con la libc de Midland, que sale del SDK de
  [midlanx/libc](https://github.com/midlanx/libc). El SDK todavía no tiene release: el CI compila las de Rust y no las
  corre (el job `pruebas-libc` queda en Skipped), y las de C no se compilan, porque piden sus headers. En local se
  corren con un SDK armado con `just sdk` en ese repo:

  ```bash
  export MIDLANX_SDK=<libc>/build/sdk/midlanx-sdk-<versión>-x86_64-linux
  just test         # las 8 en Rust
  just input-check  # las de input en C23
  ```

  Cuando haya release se enchufa en el `justfile`: `sdk_version`, `sdk_sha256` y la descarga en `sdk-bajar`.
- **`tools/malloc-logica`**: una herramienta del host, no entra en ningún binario de Midland.

`just suite` corre todo, con los controles que piden bpftrace.
