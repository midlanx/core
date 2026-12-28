# midlanx/core — command runner (https://github.com/casey/just)
#
#   just              lista las recetas
#   just ci           lo que corre el CI en cada PR (.github/workflows/ci.yml llama a estas mismas recetas)
#
# midlanx-core: los recursos del kernel con dueño (ADR 0003 §1), el malloc de Midland y el runtime mínimo de Rust,
# sobre midland-uapi. Son tres workspaces de Cargo:
#   - la raíz: el crate y las pruebas de tests/ (staticlib), que se enlazan con la libc de Midland (su SDK, abajo);
#   - tests/alloc: las pruebas del malloc, binarios sin libc que corren contra el kernel;
#   - tools/malloc-logica: la lógica pura del malloc con Miri y loom, una herramienta del host.
#
# Una prueba que no puede correr en el entorno sale con 77 (SKIP), nunca con 0.
#
# Regla: acá no hay scripts .sh sueltos. Todo comando del proyecto vive en este justfile.

set shell := ["bash", "-uc"]

root := justfile_directory()

# El target propio es un JSON y build-std compila core y alloc: las dos cosas son inestables en el rustc estable.
export RUSTC_BOOTSTRAP := "1"

[private]
default:
    @just --list --unsorted

# ─────────────────────────────────────────────────────────────
# Compilar, formato y clippy
# ─────────────────────────────────────────────────────────────

[doc("Compila midlanx-core y las pruebas de tests/ (staticlib) para el target propio")]
build:
    cd "{{root}}" && cargo build --release --workspace --locked

[doc("Compila las pruebas del malloc (tests/alloc) y comprueba que sus binarios no necesiten nada de afuera")]
build-alloc:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}/tests/alloc"
    cargo build --release --workspace --locked
    d="$PWD/target/x86_64-unknown-linux-midland/release"
    just check-estatico "$d/malloc_midland" "$d/alloc_dueno" "$d/c_abi" "$d/features"
    just check-indefinidos "$d/malloc_midland" "$d/alloc_dueno" "$d/c_abi" "$d/features"

[doc("Que cada binario sea estático: sin intérprete y sin sección dinámica")]
check-estatico +binarios:
    #!/usr/bin/env bash
    set -euo pipefail
    for b in {{binarios}}; do
      [[ -f "$b" ]] || { echo "FALLA: no existe $b" >&2; exit 1; }
      # La salida se guarda antes de filtrarla: si readelf falla, falla el check y no pasa en vacío (abajo, igual con nm).
      seg=$(readelf -lW "$b")
      if grep -E 'INTERP|DYNAMIC' <<< "$seg" >&2; then echo "FALLA: $b no es estático" >&2; exit 1; fi
      echo "==> $(basename "$b"): $(stat -c %s "$b") bytes, estático"
    done

# Para los binarios sin libc. Los débiles (`w`) valen: son los ganchos opcionales que pone la libc cuando está
# (midland_guest_thread_exit, pthread_key_create). No sirve para los que se enlazan con la libc: lld deja en la tabla
# símbolos que ya no usa nadie (`__tls_get_addr`, después de relajar el TLS), y si faltara uno de verdad no enlazaría.
[doc("Que cada binario sin libc no tenga símbolos indefinidos")]
check-indefinidos +binarios:
    #!/usr/bin/env bash
    set -euo pipefail
    for b in {{binarios}}; do
      sim=$(nm "$b"); ind=$(nm -u "$b")
      [[ -n "$sim" ]] || { echo "FALLA: $b no tiene tabla de símbolos: no se puede verificar" >&2; exit 1; }
      fuertes=$(grep -v ' w ' <<< "$ind" | grep . || true)
      [[ -z "$fuertes" ]] || { echo "FALLA: $b tiene símbolos indefinidos:" >&2; echo "$fuertes" >&2; exit 1; }
      echo "==> $(basename "$b"): sin símbolos indefinidos"
    done

[doc("cargo fmt en los tres workspaces")]
fmt *args:
    cd "{{root}}" && cargo fmt --all {{args}}
    cd "{{root}}/tests/alloc" && cargo fmt --all {{args}}
    cd "{{root}}" && cargo fmt --all --manifest-path tools/malloc-logica/Cargo.toml {{args}}

[doc("Que los tres workspaces estén formateados")]
fmt-check: (fmt "--check")

# Sin --all-targets en los dos workspaces de Midland: el harness de `cargo test` pide std, y el target propio no tiene.
[doc("clippy con -D warnings: el crate con cada feature, las pruebas y la herramienta del host")]
clippy:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}"
    features=$(sed -n '/^\[features\]/,/^\[/{s/^\([A-Za-z0-9_-]*\) *=.*/\1/p}' Cargo.toml)
    [[ -n "$features" ]] || { echo "FALLA: no leí ninguna feature de Cargo.toml" >&2; exit 1; }
    echo "==> midlanx-core sin features"; cargo clippy --release --locked -p midlanx-core -- -D warnings
    for f in $features; do
      echo "==> midlanx-core con $f"; cargo clippy --release --locked -p midlanx-core --features "$f" -- -D warnings
    done
    echo "==> el workspace, con todas las features"; cargo clippy --release --locked --workspace --all-features -- -D warnings
    echo "==> tests/alloc"; (cd tests/alloc && cargo clippy --release --locked --workspace -- -D warnings)
    echo "==> tools/malloc-logica (host)"
    canal=$(sed -n 's/^channel = "\(.*\)"/\1/p' rust-toolchain.toml)
    # Desde `/`: adentro del repo, .cargo/config.toml la compilaría para el target propio.
    cd / && CARGO_TARGET_DIR="{{root}}/build/malloc-logica-clippy" cargo "+$canal" clippy \
      --manifest-path "{{root}}/tools/malloc-logica/Cargo.toml" --locked --all-targets -- -D warnings

# ─────────────────────────────────────────────────────────────
# El malloc, sin libc: contra el kernel real, y su lógica pura en el host
# ─────────────────────────────────────────────────────────────

# RFC 0004 §6: el malloc de Midland (src/alloc) como #[global_allocator] de un binario sin libc. Las garantías con su
# control: la firma de cada bloque, los free remotos por la cola del dueño, 8 y 40 hilos (más que CPUs: el modo de
# mm_cid por CPU), lo que tiene que abortar en un hijo, y las guardas y el sello. Pide un kernel >= 6.13
# (MADV_GUARD_INSTALL; mseal es de 6.10) y que ningún seccomp tape clone3. Con `--medir`, también las medidas.
[doc("El malloc de Midland como #[global_allocator], sin libc, contra el kernel real y con sus controles")]
malloc-midland-test *args: build-alloc
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}"
    b=tests/alloc/target/x86_64-unknown-linux-midland/release/malloc_midland
    echo "==> kernel $(uname -r) · $(nproc) CPU · carga $(cut -d' ' -f1-3 /proc/loadavg)"
    rc=0; timeout 600 "$b" {{args}} || rc=$?
    (( rc == 0 )) || { echo "FALLA: malloc_midland salió $rc" >&2; exit 1; }

# Lo que usa la libc de Midland para montarse sobre este crate (feature c-abi, src/c_abi.rs), llamado por su nombre como
# desde C: liberar sólo con el puntero, los threads con join, exit y detach, y fork con otros threads pidiendo memoria.
[doc("Las funciones midlanx_* con ABI de C, sin libc, contra el kernel real y con sus controles")]
c-abi-test: build-alloc
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}"
    b=tests/alloc/target/x86_64-unknown-linux-midland/release/c_abi
    echo "==> kernel $(uname -r) · $(nproc) CPU · carga $(cut -d' ' -f1-3 /proc/loadavg)"
    rc=0; timeout 600 "$b" || rc=$?
    (( rc == 0 )) || { echo "FALLA: c_abi salió $rc" >&2; exit 1; }

# Each feature against the real kernel; again without the futex calls of Linux 6.7, hidden with seccomp; and the walk of
# this repository against `find`.
[doc("The features fs, users, recursive-mutex and executor, without a libc and against the real kernel")]
features-test: build-alloc
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}"
    b=tests/alloc/target/x86_64-unknown-linux-midland/release/features
    echo "==> kernel $(uname -r) · $(nproc) CPU · load $(cut -d' ' -f1-3 /proc/loadavg)"
    mkdir -p build
    d=$(mktemp -d -p build); trap 'rm -rf "$d"' EXIT
    timeout 300 "$b" "$d"
    timeout 300 "$b" "$d" old
    "$b" src walk | sort > "$d/walk"
    find src | sort > "$d/find"
    cmp "$d/walk" "$d/find"
    echo "ok    walk visits the same as find"

# El reloj del mantenimiento del malloc (CLOCK_MONOTONIC_COARSE) va por el vDSO: malloc_midland no hace ninguna
# syscall clock_gettime (228). Antes del vDSO eran 3302 (bpftrace, 2026-12-01). SKIP sin el grupo midland-perf.
[doc("Control con bpftrace: el malloc de Midland no hace ninguna syscall clock_gettime")]
malloc-reloj-test: build-alloc
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}"
    b="$PWD/tests/alloc/target/x86_64-unknown-linux-midland/release/malloc_midland"
    rc=0; out=$(just perf-syscalls "$b" 2>&1) || rc=$?
    if (( rc == 77 )); then echo "$out" | tail -1; exit 77; fi
    (( rc == 0 )) || { echo "$out" >&2; echo "FALLA: perf-syscalls sobre malloc_midland salió $rc" >&2; exit 1; }
    grep -q '^@cantidad\[' <<< "$out" || { echo "$out" >&2; echo "FALLA: bpftrace no contó ninguna syscall" >&2; exit 1; }
    ct=$(awk -F': ' '/^@cantidad\[228\]/ { c = $2 } END { print c + 0 }' <<< "$out")
    echo "control del reloj: $ct syscalls clock_gettime en malloc_midland (bpftrace)"
    (( ct == 0 )) || { echo "FALLA: se esperaban 0 clock_gettime por la syscall (va por el vDSO)" >&2; exit 1; }

# RFC 0004, PoC del allocator con dueño único: el free doble secuencial, remoto y simultáneo, la zona cruzada y la
# protection key, con sus controles, y las medidas. Fija hilos a las CPU 0 a 7: con menos de 8 no puede correr.
# Medido en un Ryzen de 16 hilos: 7,5 s.
[doc("El allocator con dueño único (PoC): sus controles y sus medidas; SKIP con menos de 8 CPU")]
alloc-dueno-test: build-alloc
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}"
    for c in {0..7}; do
      taskset -c "$c" true 2>/dev/null || { echo "SKIP: alloc_dueno fija hilos a las CPU 0 a 7 y acá no se puede usar la $c"; exit 77; }
    done
    b=tests/alloc/target/x86_64-unknown-linux-midland/release/alloc_dueno
    echo "==> kernel $(uname -r) · $(nproc) CPU · $(grep -ow -m1 pku /proc/cpuinfo || echo 'sin pku') · carga $(cut -d' ' -f1-3 /proc/loadavg)"
    rc=0; timeout 900 "$b" || rc=$?
    (( rc == 0 )) || { echo "FALLA: alloc_dueno salió $rc" >&2; exit 1; }

# RFC 0004 §6, paso 4: la cola MPSC de los free remotos y las corridas de la arena (src/alloc/{queue,runs}.rs) en el
# host, con Miri (comportamiento indefinido, con hilos) y loom (todas las intercalaciones de la cola), cada una con su
# control que tiene que fallar. Lo que no pueden probar (rseq en asm! y las syscalls) lo prueba malloc-midland-test.
# Miri pide nightly: fijado por fecha. Para usar otro ya instalado: `MALLOC_NIGHTLY=nightly just malloc-logica`.
malloc_nightly := env("MALLOC_NIGHTLY", "nightly-2026-12-01")

[doc("Miri y loom sobre la lógica pura del malloc de Midland (herramienta del host)")]
malloc-logica:
    #!/usr/bin/env bash
    set -euo pipefail
    n="{{malloc_nightly}}"
    if ! rustup run "$n" cargo miri --version >/dev/null 2>&1; then
      echo "SKIP: falta el toolchain $n con Miri: rustup toolchain install $n --profile minimal --component miri,rust-src"; exit 77
    fi
    # Desde `/`: adentro del repo, .cargo/config.toml la compilaría para el target propio.
    cd /
    t="{{root}}/build/malloc-logica"; mkdir -p "$t"
    paso() {  # paso <nombre> <target dir> <cargo args…>: corre y exige que haya pasado al menos una prueba
      local nombre=$1 dir=$2; shift 2
      echo "==> $nombre"
      CARGO_TARGET_DIR="$dir" cargo "+$n" "$@" --manifest-path "{{root}}/tools/malloc-logica/Cargo.toml" --locked --lib 2>&1 | tee "$t/salida.txt"
      grep -qE '^test result: ok\. [1-9][0-9]* passed' "$t/salida.txt" || { echo "FALLA: $nombre no corrió ninguna prueba" >&2; exit 1; }
    }
    paso "las pruebas en el host" "$t" test --release
    paso "Miri" "$t" miri test
    RUSTFLAGS="--cfg loom" paso "loom" "$t-loom" test --release
    echo "malloc-logica: OK"

# ─────────────────────────────────────────────────────────────
# El SDK de la libc de Midland (midlanx/libc): el sysroot, libmidland-c.a y los headers. Lo piden las pruebas que se
# enlazan con C: las de la raíz de tests/ y las de tests/c.
#
# TODAVÍA NO TIENE RELEASE. Para enchufarlo cuando lo tenga: fijar acá abajo la versión y el sha256 del tarball, y
# escribir la descarga en `sdk-bajar`. Con eso el CI prende solo el job `pruebas-libc`. Mientras tanto, en local:
#   MIDLANX_SDK=<dir>/midlanx-sdk-<versión>-x86_64-linux just test
# ─────────────────────────────────────────────────────────────

sdk_version := ""
sdk_sha256 := ""
sdk_nombre := "midlanx-sdk-" + sdk_version + "-x86_64-linux"
sdk_dir := env("MIDLANX_SDK", root / "build" / "sdk" / sdk_nombre)

[doc("Baja el SDK fijado y lo instala en build/sdk (falla: todavía no tiene release)")]
sdk-bajar:
    #!/usr/bin/env bash
    set -euo pipefail
    [[ -n "{{sdk_version}}" && -n "{{sdk_sha256}}" ]] || { echo "FALLA: el SDK de midlanx/libc todavía no tiene release: faltan sdk_version y sdk_sha256 en el justfile" >&2; exit 1; }
    # Acá va la descarga de {{sdk_nombre}}.tar.zst a build/sdk/, y después:
    #   just sdk-instalar build/sdk/{{sdk_nombre}}.tar.zst
    echo "FALLA: el SDK está fijado en {{sdk_version}} pero nadie escribió su descarga (receta sdk-bajar)" >&2; exit 1

[doc("Verifica un tarball del SDK contra sdk_sha256 y lo desempaqueta en build/sdk")]
sdk-instalar tarball:
    #!/usr/bin/env bash
    set -euo pipefail
    [[ -n "{{sdk_version}}" && -n "{{sdk_sha256}}" ]] || { echo "FALLA: faltan sdk_version y sdk_sha256 en el justfile: no hay contra qué verificar" >&2; exit 1; }
    echo "{{sdk_sha256}}  {{tarball}}" | sha256sum -c -
    mkdir -p "{{root}}/build/sdk"
    tar --zstd -xf "{{tarball}}" -C "{{root}}/build/sdk"
    [[ -d "{{root}}/build/sdk/{{sdk_nombre}}/sysroot" ]] || { echo "FALLA: el tarball no trae {{sdk_nombre}}/sysroot" >&2; exit 1; }
    echo "==> SDK en build/sdk/{{sdk_nombre}}"

# `necesita_sdk`, con S=<el SDK>: deja s (el sysroot) y las funciones `cc` (C23 contra los headers del SDK) y `enlazar
# <salida> <objetos…>` (estático, en el orden de enlace de la isla: libmidland-c.a antes que libc.a). Si falta el SDK,
# falla y dice qué hacer; nunca se saltea en silencio. clang 23 con la versión en el nombre, como lo pide el SDK.
_sdk_fn := '''
necesita_sdk() {
  s="$S/sysroot"
  local f
  for f in "$s/lib/crt1.o" "$s/lib/libc.a" "$s/lib/libmidland-c.a" "$s/lib/libclang_rt.builtins-x86_64.a" "$S/overlays"; do
    [[ -e "$f" ]] || { echo "FALLA: falta $f: el SDK de midlanx/libc todavía no tiene release; apuntá MIDLANX_SDK a uno armado con 'just sdk' en ese repo" >&2; exit 1; }
  done
  command -v clang-23 >/dev/null || { echo "FALLA: falta clang-23 (lo pide el SDK)" >&2; exit 1; }
}
cc() {
  clang-23 --target=x86_64-unknown-linux-llvm -std=c23 -O2 -Wall -Wextra -Werror -nostdlibinc \
    -I"$S/overlays" -isystem"$s/include" "$@"
}
enlazar() {
  local out=$1; shift
  clang-23 --target=x86_64-unknown-linux-llvm -fuse-ld=lld -static -nostdlib -o "$out" \
    "$s/lib/crt1.o" "$s/lib/crti.o" "$@" "$s/lib/libmidland-c.a" "$s/lib/libc.a" "$s/lib/libm.a" \
    "$s/lib/libclang_rt.builtins-x86_64.a" "$s/lib/crtn.o"
  just check-estatico "$out"
}
'''

# Varias pruebas de una vez, sin cortar en la primera: `varias <receta> <nombre>…` corre `just <receta> <nombre>`
# de cada una y sale 1 si alguna falla, 77 si ninguna falla y alguna no pudo correr (SKIP), 0 si pasan todas.
_varias_fn := '''
varias() {
  local r=$1 n rc fallas=0 skips=0; shift
  for n in "$@"; do
    rc=0; just "$r" "$n" || rc=$?
    if (( rc == 77 )); then skips=$((skips + 1)); elif (( rc != 0 )); then fallas=$((fallas + 1)); fi
  done
  echo "==> $r: $(( $# - fallas - skips )) OK, $skips SKIP, $fallas FALLA"
  (( fallas == 0 )) || exit 1
  (( skips == 0 )) || exit 77
  exit 0
}
'''

# ─────────────────────────────────────────────────────────────
# Las pruebas enlazadas con la libc de Midland, contra el kernel real. Input (fase 4): teclado y mouse directo de
# evdev (/dev/input/event*), sin libinput, sin libevdev, sin udev: en C23 (tests/c/input) y en Rust con midlanx-core
# (tests/input_*, el oráculo b). Los tipos de DRM con dueño (kms_types_*), el bucle de eventos (event_loop), los
# sockets SOCK_SEQPACKET (seqpacket) y el reloj por el vDSO (vdso_clock). Resultados en docs/12.
# ─────────────────────────────────────────────────────────────

# Compila tests/c/input/<name>.c junto con evdev.c, estático contra la libc de Midland, y lo corre: input_decode,
# input_uinput, input_probe o loop_bench. Sale 77 (SKIP) cuando no ve dispositivos o no tiene permiso.
[doc("Compila y corre una prueba de input en C23 (tests/c/input/<name>.c) sobre la libc de Midland")]
input-test name *args:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}"
    {{_sdk_fn}}
    S="{{sdk_dir}}"; necesita_sdk
    out="$PWD/build/input-tests"; mkdir -p "$out"
    cc -c tests/c/input/evdev.c -o "$out/evdev.o"
    cc -c "tests/c/input/{{name}}.c" -o "$out/{{name}}.o"
    enlazar "$out/{{name}}" "$out/{{name}}.o" "$out/evdev.o"
    rc=0; "$out/{{name}}" {{args}} || rc=$?
    # SKIP es 77 hasta el final: quien llama decide; nunca se informa como OK.
    if (( rc == 77 )); then echo "    SKIP (77): el motivo está en la línea de arriba"; fi
    exit $rc

# La decodificación (sin dispositivos), el ida y vuelta por un dispositivo virtual de uinput (pide /dev/uinput) y el
# listado de dispositivos reales.
[doc("Pruebas de input en C23: decodificación, ida y vuelta por uinput y listado de dispositivos")]
input-check:
    #!/usr/bin/env bash
    set -uo pipefail
    {{_varias_fn}}
    varias input-test input_decode input_uinput input_probe

# Compila el crate tests/<name> (staticlib, miembro del workspace), lo enlaza estático con la libc de Midland y lo
# corre: input_decode, input_uinput, input_probe, kms_types_mem, kms_types_card0, event_loop, seqpacket o vdso_clock.
# Sale 77 (SKIP) si la prueba no pudo correr en el entorno (sin dispositivos, sin card0).
[doc("Una prueba de midlanx-core (tests/<name>) enlazada con la libc de Midland, contra el kernel real")]
rust-input-test name *args:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}"
    {{_sdk_fn}}
    S="{{sdk_dir}}"; necesita_sdk
    cargo build --release --locked -p "{{name}}"
    out="$PWD/build/rust-input-tests"; mkdir -p "$out"
    enlazar "$out/{{name}}" "$PWD/target/x86_64-unknown-linux-midland/release/lib{{name}}.a"
    rc=0; "$out/{{name}}" {{args}} || rc=$?
    # SKIP es 77 hasta el final: quien llama decide; nunca se informa como OK.
    if (( rc == 77 )); then echo "    SKIP (77): el motivo está en la línea de arriba"; fi
    exit $rc

[doc("Pruebas de input en Rust (oráculo b): las tres de input-check")]
rust-input-check:
    #!/usr/bin/env bash
    set -uo pipefail
    {{_varias_fn}}
    varias rust-input-test input_decode input_uinput input_probe

# P1 del RAID del PoC: CLOCK_MONOTONIC por el vDSO, sin libc (src/vdso.rs), contra el kernel
# real (tests/vdso_clock). Tres partes:
#  1. la prueba: el vDSO se encontró, 100.000 lecturas intercaladas con la syscall son monótonas, y el costo
#     por llamada en ns (mediana de 15 lotes);
#  2. el control con bpftrace (perf-syscalls): 1.000.000 de lecturas por el vDSO hacen ~0 syscalls
#     clock_gettime (número 228), y 1.000.000 por la syscall hacen 1.000.000;
#  3. los ciclos por llamada (perf-stat, :u + :k), mediana de 7 corridas, menos una corrida de 0 lecturas.
# Sin el grupo midland-perf, las partes 2 y 3 no corren y la receta sale 77 (SKIP), aunque la 1 pase.
# MEDIR_CPU fija el núcleo (5 por defecto; elegí uno con el hermano SMT libre).
[doc("El reloj por el vDSO: la prueba, el control de syscalls con bpftrace y los ciclos por llamada")]
vdso-clock-test:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}"
    just rust-input-test vdso_clock
    bin="$PWD/build/rust-input-tests/vdso_clock"
    cpu="${MEDIR_CPU:-5}"
    n=1000000
    echo "==> control (bpftrace): syscalls clock_gettime (228) en $n lecturas por cada camino, en la CPU $cpu"
    cuenta() {  # cuenta <camino>: las clock_gettime que hizo el proceso
      local out rc=0
      out=$(just perf-syscalls "taskset -c $cpu $bin loop $1 $n" 2>&1) || rc=$?
      (( rc == 77 )) && { echo "$out" | tail -1 >&2; return 77; }
      (( rc == 0 )) || { echo "$out" >&2; return 1; }
      echo "$out" | awk -F': ' '/^@cantidad\[228\]/ { c = $2 } END { print c + 0 }'
    }
    rc=0; cv=$(cuenta vdso) || rc=$?
    if (( rc == 77 )); then echo "    SKIP del control y de los ciclos: sin el grupo midland-perf"; exit 77; fi
    (( rc == 0 )) || exit 1
    cs=$(cuenta syscall); ccv=$(cuenta coarse); ccs=$(cuenta coarse-syscall)
    echo "    MONOTONIC: vDSO $cv · syscall $cs  |  MONOTONIC_COARSE: vDSO $ccv · syscall $ccs"
    (( cv <= 10 )) || { echo "FALLA: el vDSO hizo $cv syscalls clock_gettime (se esperaba ~0)" >&2; exit 1; }
    (( cs >= n )) || { echo "FALLA: la syscall hizo $cs clock_gettime (se esperaban $n)" >&2; exit 1; }
    (( ccv <= 10 )) || { echo "FALLA: el COARSE por el vDSO hizo $ccv syscalls clock_gettime (se esperaba ~0)" >&2; exit 1; }
    (( ccs >= n )) || { echo "FALLA: el COARSE por la syscall hizo $ccs clock_gettime (se esperaban $n)" >&2; exit 1; }
    echo "==> ciclos por llamada (perf stat, cycles:u + cycles:k e instrucciones), mediana de 7, CPU $cpu"
    ciclos() {  # ciclos <camino> <n>: ciclos e instrucciones totales de una corrida
      MEDIR_CORRIDAS=1 MEDIR_EVENTOS=cycles:u,cycles:k,instructions:u,instructions:k \
        just perf-stat taskset -c "$cpu" "$bin" loop "$1" "$2" 2>&1 \
        | awk '/ cycles:[uk]/ { gsub(",", "", $1); c += $1 } / instructions:[uk]/ { gsub(",", "", $1); i += $1 }
               END { print c, i }'
    }
    mediana() { sort -n | awk '{ v[NR] = $1 } END { print v[int((NR + 1) / 2)] }'; }
    for camino in vdso syscall thread thread-syscall coarse coarse-syscall; do
      cpl=(); ipl=()
      for _ in 1 2 3 4 5 6 7; do
        read -r c0 i0 < <(ciclos "$camino" 0)
        read -r c1 i1 < <(ciclos "$camino" "$n")
        cpl+=("$(awk -v a="$c1" -v b="$c0" -v n="$n" 'BEGIN { printf "%.1f", (a - b) / n }')")
        ipl+=("$(awk -v a="$i1" -v b="$i0" -v n="$n" 'BEGIN { printf "%.1f", (a - b) / n }')")
      done
      printf '    %-16s %8s ciclos/llamada (min %s, max %s) · %s instrucciones/llamada\n' "$camino" \
        "$(printf '%s\n' "${cpl[@]}" | mediana)" "$(printf '%s\n' "${cpl[@]}" | sort -n | head -1)" \
        "$(printf '%s\n' "${cpl[@]}" | sort -n | tail -1)" "$(printf '%s\n' "${ipl[@]}" | mediana)"
    done
    echo "OK"

# Las pruebas en Rust que no piden intervención: input, los tipos de KMS (kms_types_card0 sale 77 sin --card0), el
# bucle de eventos, seqpacket y el reloj. 1 si alguna falla, 77 si ninguna falla y alguna no pudo correr.
[doc("Las 8 pruebas de tests/ en Rust, con la libc de Midland (las que no pueden correr salen SKIP)")]
test:
    #!/usr/bin/env bash
    set -uo pipefail
    {{_varias_fn}}
    varias rust-input-test input_decode input_uinput input_probe kms_types_mem kms_types_card0 event_loop seqpacket vdso_clock

# ─────────────────────────────────────────────────────────────
# Todo junto
# ─────────────────────────────────────────────────────────────

# Para el CI: corre `just <receta>` y, si sale 77, lo deja a la vista como SKIP (un aviso y una línea en el resumen
# del job) sin cortar el job. Cualquier otro error corta. En local, llamar a la receta directo.
[doc("Para el CI: corre una receta que puede salir 77 y muestra el SKIP como SKIP")]
ci-prueba +receta:
    #!/usr/bin/env bash
    set -euo pipefail
    salida=$(mktemp); trap 'rm -f "$salida"' EXIT
    rc=0; just {{receta}} 2>&1 | tee "$salida" || rc=$?
    case $rc in
      0) estado=OK motivo="" ;;
      77) estado=SKIP; motivo=$(grep -m1 SKIP "$salida" || echo "la receta salió 77 sin decir por qué") ;;
      *) estado=FALLA motivo="rc $rc" ;;
    esac
    if [[ "$estado" == SKIP ]]; then echo "::warning title=SKIP {{receta}}::no corrió: $motivo"; fi
    echo "######## $estado {{receta}} $motivo"
    if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then echo "- **$estado** \`just {{receta}}\` $motivo" >> "$GITHUB_STEP_SUMMARY"; fi
    [[ "$estado" != FALLA ]] || exit "$rc"

# Una por una con ci-prueba, para que el resumen del job diga cuál corrió y cuál quedó SKIP. Pide el SDK (arriba).
[doc("Para el CI: las pruebas enlazadas con la libc de Midland, en Rust y en C23, cada una con su resultado")]
ci-pruebas-libc:
    #!/usr/bin/env bash
    set -uo pipefail
    fallas=0; skips=0
    out=$(mktemp); trap 'rm -f "$out"' EXIT
    run() {  # ci-prueba exits 0 on a SKIP: it is read from its last line
      just ci-prueba "$@" 2>&1 | tee "$out" || fallas=$((fallas + 1))
      if grep -q '^######## SKIP ' "$out"; then skips=$((skips + 1)); fi
    }
    for n in input_decode input_uinput input_probe kms_types_mem kms_types_card0 event_loop seqpacket vdso_clock; do
      run rust-input-test "$n"
    done
    for n in input_decode input_uinput input_probe; do run input-test "$n"; done
    (( fallas == 0 )) || { echo "FALLA: $fallas pruebas" >&2; exit 1; }
    (( skips == 0 )) || { echo "SKIP: $skips pruebas no corrieron"; exit 77; }

# Corre los pasos sin cortar en el primero: `paso <nombre> <comando…>`, y al final `resumen` (1 si algo falló, 77 si algo no corrió).
_pasos_fn := '''
lineas=(); fallas=0; skips=0
paso() {
  local n=$1 rc=0; shift
  echo; echo "######## $n"
  "$@" || rc=$?
  echo "######## $n: rc=$rc"
  if (( rc == 0 )); then lineas+=("OK     $n")
  elif (( rc == 77 )); then lineas+=("SKIP   $n"); skips=$((skips + 1))
  else lineas+=("FALLA  $n (rc $rc)"); fallas=$((fallas + 1)); fi
}
resumen() {
  echo; echo "######## resumen"
  printf '%s\n' "${lineas[@]}"
  echo "######## $fallas fallas, $skips sin correr"
  (( fallas == 0 )) || return 1
  (( skips == 0 )) || return 77
}
'''

[doc("Lo que corre el CI en cada PR, en local y con un resumen al final")]
ci:
    #!/usr/bin/env bash
    set -uo pipefail
    {{_pasos_fn}}
    for r in fmt-check clippy check build malloc-midland-test c-abi-test features-test alloc-dueno-test malloc-logica; do paso "$r" just "$r"; done
    resumen

[doc("Todo: lo del CI, las pruebas enlazadas con la libc de Midland y los controles con bpftrace (build/suite.txt)")]
suite:
    #!/usr/bin/env bash
    set -uo pipefail
    cd "{{root}}"
    mkdir -p build
    exec > >(tee build/suite.txt) 2>&1
    {{_pasos_fn}}
    echo "# just suite, $(date -Is), HEAD $(git rev-parse --short HEAD)"
    for r in fmt-check clippy check build malloc-midland-test malloc-reloj-test c-abi-test features-test alloc-dueno-test malloc-logica; do paso "$r" just "$r"; done
    for n in input_decode input_uinput input_probe kms_types_mem kms_types_card0 event_loop seqpacket; do
      paso "rust-input-test $n" just rust-input-test "$n"
    done
    paso "vdso-clock-test (el reloj por el vDSO, con su control de syscalls)" just vdso-clock-test
    for n in input_decode input_uinput input_probe; do paso "input-test $n (C23)" just input-test "$n"; done
    resumen

# ─────────────────────────────────────────────────────────────
# Las reglas duras
# ─────────────────────────────────────────────────────────────

[doc("Las reglas duras: ninguna libc entre las dependencias y ningún target -gnu")]
check: check-no-libc check-no-gnu-target
    @echo "==> reglas duras OK"

# Ninguna dependencia de Midland puede arrastrar una libc, ni transitivamente, con ninguna feature ni target. Audita
# cada workspace del repo. tools/malloc-logica es la excepción, por ser una herramienta del host: loom arrastra el
# crate libc del host (aprobado por William, 2026-11-20: "desde que gnu no entre al binario estoy ok"). Por eso también
# se comprueba que ningún otro workspace dependa de ella.
[doc("Que ningún workspace de Midland dependa de una libc")]
check-no-libc:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}"
    host=tools/malloc-logica
    lista=$(git ls-files -co --exclude-standard -- '*Cargo.toml')
    [[ -n "$lista" ]] || { echo "FALLA: git no dio ningún Cargo.toml: no se pudo auditar" >&2; exit 1; }
    declare -A raices=()
    while read -r m; do
      r=$(cd "$(dirname "$m")" && cargo locate-project --workspace --message-format plain)
      raices["$(dirname "$r")"]=1
    done <<< "$lista"
    fallas=0; vista=0
    for w in $(printf '%s\n' "${!raices[@]}" | sort); do
      rel=$(realpath --relative-to=. "$w")
      # Si cargo falla, el check falla: un chequeo que no corre no aprueba.
      arbol=$(cd "$w" && cargo tree --locked --workspace --all-features --target all -e normal,build --prefix none)
      crates=$(awk 'NF { print $1 }' <<< "$arbol" | sort -u)
      libcs=$(grep -xE 'libc|glibc|musl|relibc' <<< "$crates" | tr '\n' ' ' || true)
      if [[ "$rel" == "$host" ]]; then vista=1; echo "==> $rel: herramienta del host, no entra en ningún binario de Midland (arrastra: ${libcs:-nada})"; continue; fi
      if [[ -n "$libcs" ]]; then echo "FALLA: $rel arrastra $libcs" >&2; fallas=$((fallas + 1)); fi
      if grep -qx "$(basename "$host")" <<< "$crates"; then echo "FALLA: $rel depende de $host, que es del host" >&2; fallas=$((fallas + 1)); fi
      echo "==> $rel: $(wc -l <<< "$crates") crates auditados"
    done
    (( vista )) || { echo "FALLA: $host no está entre los workspaces auditados" >&2; exit 1; }
    (( fallas == 0 ))

[doc("Que ningún archivo de configuración nombre un target -gnu")]
check-no-gnu-target:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}"
    lista=$(git ls-files -co --exclude-standard -- '*.toml' '*.json' 'justfile' '*.yml' '*.yaml' '*.build')
    [[ -n "$lista" ]] || { echo "FALLA: git no dio ningún archivo: no se pudo auditar" >&2; exit 1; }
    mapfile -t archivos <<< "$lista"
    # El patrón se arma en dos partes para que esta receta no se encuentre a sí misma.
    pat="-linux-"; pat+="gnu"
    # grep: 0 = hay match, 1 = limpio, 2 = no pudo leer algo. Un archivo ilegible no es un archivo limpio.
    rc=0; hits=$(grep -Hn -e "$pat" -- "${archivos[@]}") || rc=$?
    (( rc != 2 )) || { echo "FALLA: no se pudieron leer todos los archivos; no se pudo auditar" >&2; exit 1; }
    [[ -z "$hits" ]] || { echo "FALLA: aparece un target -gnu:" >&2; echo "$hits" >&2; exit 1; }
    echo "==> ningún target -gnu en ${#archivos[@]} archivos"

[doc("Instala el hook de git que corre las reglas duras antes de cada commit")]
install-hooks:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}"
    hook="$(git rev-parse --git-path hooks)/pre-commit"
    printf '#!/usr/bin/env bash\nexec just check\n' > "$hook"
    chmod +x "$hook"
    echo "==> instalado $hook"

# ─────────────────────────────────────────────────────────────
# Medir (plan del PoC, "Cómo se mide": Systems Performance, de Brendan Gregg). perf y bpftrace son las
# copias con capacidades de /usr/local/libexec/midland-perf/ (grupo midland-perf; las arma
# /usr/local/sbin/midland-perf-setup): miden el kernel y el espacio de usuario sin bajar
# perf_event_paranoid. Sin ellas, cada receta sale SKIP (77) con el motivo. Herramientas del host: no
# entran en ningún binario de Midland.
# ─────────────────────────────────────────────────────────────

perf_dir := "/usr/local/libexec/midland-perf"

# El entorno antes de medir (benchmarking activo, cap. 12): el gobernador y la preferencia de energía de la
# CPU, el SMT, la carga y las herramientas. Informa; avisa lo que vuelve ruidosa una medición.
[doc("El entorno antes de medir: gobernador de CPU, carga, SMT y las herramientas de medición")]
medir-entorno:
    #!/usr/bin/env bash
    set -uo pipefail
    c=/sys/devices/system/cpu
    gov=$(cat $c/cpu0/cpufreq/scaling_governor 2>/dev/null || echo "?")
    epp=$(cat $c/cpu0/cpufreq/energy_performance_preference 2>/dev/null || echo "?")
    echo "CPU: $(nproc) hilos, SMT $(cat $c/smt/active 2>/dev/null || echo ?), gobernador $gov, preferencia de energía $epp"
    echo "frecuencia: $(cat $c/cpu0/cpufreq/scaling_min_freq) a $(cat $c/cpu0/cpufreq/scaling_max_freq) kHz (cpu0)"
    echo "carga: $(cut -d' ' -f1-3 /proc/loadavg)"
    echo "kernel: $(uname -r), perf_event_paranoid $(cat /proc/sys/kernel/perf_event_paranoid)"
    if ! getent group midland-perf | grep -qw "$(id -un)"; then
      echo "perf y bpftrace: $(id -un) no está en el grupo midland-perf (sudo /usr/local/sbin/midland-perf-setup)"
    else
      # El directorio es sólo del grupo: se mira con el grupo activo (sg, si esta sesión arrancó antes).
      g() { if id -Gn | grep -qw midland-perf; then bash -c "$1"; else sg midland-perf -c "$1"; fi; }  # (sin `medir`: sólo prueba)
      for t in perf bpftrace; do
        g "test -x {{perf_dir}}/$t" && echo "$t: {{perf_dir}}/$t ($(g "getcap {{perf_dir}}/$t" | cut -d' ' -f2-))" \
          || echo "$t: falta en {{perf_dir}} (sudo /usr/local/sbin/midland-perf-setup)"
      done
    fi
    [[ "$gov" == performance ]] || echo "AVISO: el gobernador es '$gov': la frecuencia cambia con la carga y mueve los números entre corridas. Para medir fino: sudo cpupower frequency-set -g performance (y volver a powersave al terminar)."
    awk '{exit !($1 >= 1.0)}' /proc/loadavg && echo "AVISO: la carga es >= 1: otra cosa está corriendo."
    true

# `medir <perf|bpftrace> <args…>`: corre la copia con capacidades, directo si el grupo midland-perf está activo en
# esta sesión y si no con sg (no pide contraseña a un miembro). Sin el grupo, SKIP (77).
_medir_fn := '''
medir() {
  local t="/usr/local/libexec/midland-perf/$1"; shift  # = perf_dir (just no interpola dentro de una variable)
  if ! getent group midland-perf | grep -qw "$(id -un)"; then
    echo "SKIP: $(id -un) no está en el grupo midland-perf (sudo /usr/local/sbin/midland-perf-setup)"; exit 77
  fi
  if id -Gn | grep -qw midland-perf; then "$t" "$@"; else sg midland-perf -c "$(printf '%q ' "$t" "$@")"; fi
}
'''

# Los contadores de hardware de un comando, del espacio de usuario (:u) y del kernel (:k), con MEDIR_CORRIDAS
# corridas (5 por defecto: media y dispersión), cap. 6. El procesador cuenta pocos eventos a la vez: con más, los
# reparte por turnos (el % entre paréntesis). MEDIR_EVENTOS elige otros (de a 4 a 6 para que no se repartan).
[doc("perf stat de un comando: ciclos, instrucciones, caché y saltos, del usuario y del kernel")]
perf-stat +cmd:
    #!/usr/bin/env bash
    set -euo pipefail
    {{_medir_fn}}
    ev="${MEDIR_EVENTOS:-task-clock,context-switches,cpu-migrations,page-faults,cycles:u,cycles:k,instructions:u,instructions:k,cache-references,cache-misses,branches,branch-misses}"
    medir perf stat -r "${MEDIR_CORRIDAS:-5}" -e "$ev" -- {{cmd}}

# Dónde se va el tiempo de un comando: perf record con la pila (dwarf: los binarios estáticos de Midland no
# garantizan frame pointers) y el reporte en texto; si está la plantilla de d3-flame-graph, también el flame
# graph en HTML. Queda en build/perf/<nombre>.
[doc("perf record de un comando: el reporte de dónde se va el tiempo (y el flame graph si hay plantilla)")]
perf-record nombre +cmd:
    #!/usr/bin/env bash
    set -euo pipefail
    {{_medir_fn}}
    cd "{{root}}"
    out="$PWD/build/perf/{{nombre}}"; mkdir -p "$out"
    rc=0; medir perf record -F 999 -g --call-graph dwarf,16384 -o "$out/perf.data" -- {{cmd}} > "$out/salida.txt" 2>&1 || rc=$?
    (( rc == 77 )) && { tail -1 "$out/salida.txt"; exit 77; }
    (( rc == 0 )) || { tail -5 "$out/salida.txt" >&2; exit $rc; }
    medir perf report -i "$out/perf.data" --stdio --no-children --percent-limit 1 > "$out/reporte.txt" 2>/dev/null
    echo "==> $out/reporte.txt (las funciones con >= 1 % de las muestras):"
    grep -E '^ +[0-9]+\.[0-9]+%' "$out/reporte.txt" | head -25
    if [[ -f /usr/share/d3-flame-graph/d3-flamegraph-base.html ]]; then
      (cd "$out" && medir perf script -i "$out/perf.data" report flamegraph -o "$out/flamegraph.html" >/dev/null 2>&1) \
        && echo "==> flame graph: $out/flamegraph.html"
    else
      echo "(sin flame graph en HTML: falta la plantilla, sudo dnf install js-d3-flame-graph)"
    fi

# Las syscalls de un comando: cuántas y cuánto tardan (total y promedio, por número de syscall). Con bpftrace,
# que corre el comando (-c): perf trace pide BPF y tracefs, que la copia de perf no tiene a propósito. Los
# números de syscall están en linux/arch/x86/entry/syscalls/syscall_64.tbl.
[doc("Las syscalls de un comando: cantidad y latencia total y promedio (bpftrace)")]
perf-syscalls +cmd:
    #!/usr/bin/env bash
    set -euo pipefail
    {{_medir_fn}}
    prog='tracepoint:raw_syscalls:sys_enter /pid == cpid/ { @t[tid] = nsecs; }
      tracepoint:raw_syscalls:sys_exit /pid == cpid && @t[tid]/ { $d = nsecs - @t[tid];
        @cantidad[args->id] = count(); @ns_total[args->id] = sum($d); @ns_promedio[args->id] = avg($d); delete(@t[tid]); }
      END { clear(@t); }'
    # Before the filter, which would drop the reason of a SKIP and its 77.
    rc=0; out=$(medir bpftrace -q -c {{quote(cmd)}} -e "$prog") || rc=$?
    if (( rc != 0 )); then echo "$out"; exit "$rc"; fi
    grep -E '^@|^$' <<< "$out"

# La latencia de las syscalls de un proceso que ya corre, por nombre, en histogramas (cap. 15), durante
# `segundos`.
[doc("bpftrace: histogramas de latencia de cada syscall de un proceso por nombre")]
bpf-syscalls proceso segundos="10":
    #!/usr/bin/env bash
    set -euo pipefail
    {{_medir_fn}}
    prog='tracepoint:raw_syscalls:sys_enter /comm == "{{proceso}}"/ { @t[tid] = nsecs; }
      tracepoint:raw_syscalls:sys_exit /@t[tid]/ { @ns[args->id] = hist(nsecs - @t[tid]); delete(@t[tid]); }
      interval:s:{{segundos}} { exit(); } END { clear(@t); }'
    medir bpftrace -q -e "$prog"
