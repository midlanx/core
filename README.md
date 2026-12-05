# midland2/core/kernel

`midland-kernel`: los recursos del kernel de Linux con dueño, en Rust `no_std` y sin libc, sobre `midland-uapi`:
DRM/KMS, dma-buf y sync_file, epoll y eventfd, evdev y uinput, hilos sobre `clone3`, `futex` y `rseq`, y el reloj
por el vDSO. Con sus pruebas contra el kernel real.

```toml
midland-kernel = { git = "https://gitlab.com/midland2/core/kernel.git", branch = "feat/poc" }
```

```bash
just test       # las pruebas en Rust (pide lo compilado de core/libc en el árbol); sin hardware, SKIP (77)
just suite      # las de Rust y C, el reloj por el vDSO y check
just check      # reglas duras y toolchain igual al del árbol
```

Ver `CLAUDE.md`: el árbol `~/midland2`, las reglas y los docs.
