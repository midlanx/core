# midlanx/core

`midlanx-core`: los recursos del kernel de Linux con dueño, el malloc de Midland y el runtime mínimo de Rust, en
`no_std` y sin libc, sobre [`midland-uapi`](https://crates.io/crates/midland-uapi) (el crate que genera
[midlanx/core-generator](https://github.com/midlanx/core-generator) desde el kernel fijado).

- **Los recursos del kernel con dueño** (ADR 0003): DRM/KMS, dma-buf y sync_file, epoll, eventfd e inotify, evdev
  y uinput, hilos sobre `clone3`, `futex` y `rseq`, y el reloj por el vDSO. Cada fd, mapeo o hilo tiene un dueño
  que lo cierra exactamente una vez.
- **`alloc`**: el malloc de Midland (antes el repo `midland-alloc`).
- **`rt`**, detrás de la feature `rt`: el `#[global_allocator]` (el malloc de Midland) y el `#[panic_handler]`
  (antes el repo `midland-rt`). Lo prende sólo el binario final, nunca una librería.

```toml
midlanx-core = { git = "https://github.com/midlanx/core.git" }                      # una librería
midlanx-core = { git = "https://github.com/midlanx/core.git", features = ["rt"] }   # el binario final
```

Compila para el target propio `x86_64-unknown-linux-midland` (`targets/`, `.cargo/config.toml`) con `build-std`,
así que pide `RUSTC_BOOTSTRAP=1`. El toolchain está fijado en `rust-toolchain.toml`.

```bash
RUSTC_BOOTSTRAP=1 cargo build --release --workspace                        # el crate y las pruebas de tests/
(cd tests/alloc && RUSTC_BOOTSTRAP=1 cargo build --release --workspace)    # las del malloc, en su propio workspace
```

Las pruebas corren contra el kernel real. Las de `tests/alloc` no usan libc. Las de la raíz de `tests/` y las de C
(`tests/c`) se enlazan con la libc compilada de Midland.

**Pendiente de la migración desde GitLab:** el `justfile` y el `CLAUDE.md` todavía describen el árbol `~/midland2`
y `midland-kernel`, y no hay CI todavía.
