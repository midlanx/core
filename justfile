# midland2/core/kernel — command runner (https://github.com/casey/just)
#
#   just              lista las recetas
#
# midland-kernel: los recursos del kernel con dueño (ADR 0003 §1) sobre midland-uapi, y sus pruebas contra el
# kernel real (tests/). Las pruebas staticlib (input_*, kms_types_*, event_loop, seqpacket, vdso_clock) se
# enlazan con C y la libc: toman lo compilado de core/libc por la ruta del árbol (`just libc` allá).
#
# Este repo vive en el árbol de Midland, ~/midland2, con las mismas rutas que el grupo midland2 de GitLab
# (core/{uapi,kernel,alloc,rt,libc}, frameworks/…, platform/…, apps/…). Lo de los otros repos se toma por Cargo
# (git a GitLab, y en local el [patch] de ~/midland2/.cargo/config.toml a la carpeta) o, si es compilado
# (el sysroot de core/libc, radv de video), por la ruta del árbol: `arbol` abajo. Nada de submódulos de otros
# repos de midland2.
#
# Regla: acá no hay scripts .sh sueltos. Todo comando del proyecto vive en un justfile.

set shell := ["bash", "-uc"]

root  := justfile_directory()
# La raíz del árbol ~/midland2 (este repo está en <árbol>/core/kernel).
arbol := root / ".." / ".."

[private]
default:
    @just --list --unsorted

# ─────────────────────────────────────────────────────────────
# Lo compilado de core/libc, por la ruta del árbol: el sysroot (LLVM libc, Scudo, builtins, libc++ y los headers
# del kernel) y libmidland-c.a. Las pruebas que se enlazan con C (binario mixto) lo necesitan. Si no está, la
# receta falla y dice qué correr en core/libc; nunca se saltea en silencio.
# ─────────────────────────────────────────────────────────────

libc_dir := arbol / "core" / "libc"

# `necesita_libc [cxx]`, con L=core/libc: deja s (el sysroot), mc (libmidland-c.a) e inc (los overlays de
# libc/include). Con `cxx`, pide también libc++ (just no interpola dentro de una variable: L la pone la receta).
_libc_fn := '''
necesita_libc() {
  [[ -d "$L/libc/include" ]] || { echo "FALLA: no está core/libc en el árbol ($L): clonalo (git clone https://gitlab.com/midland2/core/libc.git, rama feat/poc)" >&2; exit 1; }
  L=$(realpath "$L"); s="$L/build/sysroot"; mc="$L/build/libc/libmidland-c.a"; inc="$L/libc/include"
  local f
  for f in "$s/lib/crt1.o" "$s/lib/libc.a" "$s/lib/libclang_rt.builtins-x86_64.a"; do
    [[ -f "$f" ]] || { echo "FALLA: falta $f: corré 'just llvm-libc' en core/libc" >&2; exit 1; }
  done
  if [[ "${1:-}" == cxx && ! -f "$s/lib/libc++.a" ]]; then echo "FALLA: falta $s/lib/libc++.a: corré 'just libcxx' en core/libc" >&2; exit 1; fi
  [[ -f "$mc" ]] || { echo "FALLA: falta $mc: corré 'just libc' en core/libc" >&2; exit 1; }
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
# Compilar
# ─────────────────────────────────────────────────────────────

[doc("Compila midland-kernel y sus pruebas (staticlib) para el target propio")]
build:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}"
    export PATH="$HOME/.cargo/bin:$PATH"
    RUSTC_BOOTSTRAP=1 cargo build --release --workspace

# ─────────────────────────────────────────────────────────────
# Las pruebas contra el kernel real. Input (fase 4): teclado y mouse directo de evdev (/dev/input/event*), sin
# libinput, sin libevdev, sin udev: en C23 (tests/c/input) y en Rust con midland-kernel (tests/input_*, el
# oráculo b). Los tipos de DRM con dueño (kms_types_*), el bucle de eventos (event_loop), los sockets
# SOCK_SEQPACKET (seqpacket) y el reloj por el vDSO (vdso_clock). Resultados en docs/12.
# ─────────────────────────────────────────────────────────────
# Compila tests/c/input/<name>.c junto con evdev.c, estático contra la libc de core/libc (sin radv),
# y lo corre. Sale 77 (SKIP) cuando no ve dispositivos o no tiene permiso: en el sandbox de Claude
# Code y por SSH, /dev/input no es accesible.
[doc("Compila y corre una prueba de input (tests/c/input/<name>.c) sobre la libc de core/libc")]
input-test name *args:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}"
    {{_libc_fn}}
    L="{{libc_dir}}"; necesita_libc
    out="$PWD/build/input-tests"
    mkdir -p "$out"
    cflags=(--target=x86_64-unknown-linux-llvm -std=c23 -O2 -Wall -Wextra -Werror
      -nostdinc -I"$inc" -isystem"$s/include" -idirafter"$(clang -print-resource-dir)/include")
    clang "${cflags[@]}" -c tests/c/input/evdev.c -o "$out/evdev.o"
    clang "${cflags[@]}" -c "tests/c/input/{{name}}.c" -o "$out/{{name}}.o"
    clang --target=x86_64-unknown-linux-llvm -fuse-ld=lld -static -nostdlib -o "$out/{{name}}" \
      "$s/lib/crt1.o" "$s/lib/crti.o" "$out/{{name}}.o" "$out/evdev.o" \
      "$mc" "$s/lib/libc.a" "$s/lib/libm.a" \
      "$s/lib/libclang_rt.builtins-x86_64.a" "$s/lib/crtn.o"
    bin="$out/{{name}}"
    readelf -lW "$bin" | grep -qE 'INTERP|DYNAMIC' && { echo "FALLA: el binario es dinámico" >&2; exit 1; }
    echo "==> $bin: $(stat -c %s "$bin") bytes, estático"
    rc=0; "$bin" {{args}} || rc=$?
    # SKIP es 77 hasta el final (regla 5): quien llama decide; nunca se informa como OK.
    if (( rc == 77 )); then echo "    SKIP (77): el motivo está en la línea de arriba"; fi
    exit $rc

# Las pruebas de input sin intervención: la decodificación (sin dispositivos), el ida y vuelta por
# un dispositivo virtual de uinput (pide /dev/uinput) y el listado de dispositivos reales. Corre las tres:
# sale 1 si alguna falla, 77 si ninguna falla y alguna no pudo correr, 0 si pasan todas.
[doc("Pruebas de input: decodificación, ida y vuelta por uinput y listado de dispositivos")]
input-check:
    #!/usr/bin/env bash
    set -uo pipefail
    {{_varias_fn}}
    varias input-test input_decode input_uinput input_probe

# Compila el crate tests/<name> (staticlib, miembro del workspace), lo enlaza estático con la libc de core/libc
# y lo corre: input_decode, input_uinput, input_probe, kms_types_mem, kms_types_card0, event_loop, seqpacket o
# vdso_clock. Sale 77 (SKIP) si la prueba no pudo correr en el entorno (sin dispositivos, sin card0).
[doc("Prueba de midland-kernel contra el kernel real (tests/<name>, staticlib) enlazada con la libc de core/libc")]
rust-input-test name *args:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}"
    export PATH="$HOME/.cargo/bin:$PATH"
    {{_libc_fn}}
    L="{{libc_dir}}"; necesita_libc
    # midland-uapi viene por git (core/uapi, feat/poc); en el árbol, el [patch] lo toma de la carpeta.
    RUSTC_BOOTSTRAP=1 cargo build --release -p "{{name}}"
    lib="$PWD/target/x86_64-unknown-linux-midland/release/lib{{name}}.a"
    [[ -f "$lib" ]] || { echo "FALLA: falta $lib" >&2; exit 1; }
    out="$PWD/build/rust-input-tests"
    mkdir -p "$out"
    clang --target=x86_64-unknown-linux-llvm -fuse-ld=lld -static -nostdlib -o "$out/{{name}}" \
      "$s/lib/crt1.o" "$s/lib/crti.o" "$lib" \
      "$mc" "$s/lib/libc.a" "$s/lib/libm.a" \
      "$s/lib/libclang_rt.builtins-x86_64.a" "$s/lib/crtn.o"
    bin="$out/{{name}}"
    readelf -lW "$bin" | grep -qE 'INTERP|DYNAMIC' && { echo "FALLA: el binario es dinámico" >&2; exit 1; }
    echo "==> $bin: $(stat -c %s "$bin") bytes, estático"
    rc=0; "$bin" {{args}} || rc=$?
    # SKIP es 77 hasta el final (regla 5): quien llama decide; nunca se informa como OK.
    if (( rc == 77 )); then echo "    SKIP (77): el motivo está en la línea de arriba"; fi
    exit $rc

# Las tres pruebas de input, en Rust: decodificación, ida y vuelta por uinput y listado de dispositivos.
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


# Las pruebas en Rust que no piden intervención: input, los tipos de KMS (kms_types_card0 sale 77 sin card0), el
# bucle de eventos y seqpacket. 1 si alguna falla, 77 si ninguna falla y alguna no pudo correr.
[doc("Todas las pruebas de midland-kernel en Rust (las que no pueden correr salen SKIP)")]
test:
    #!/usr/bin/env bash
    set -uo pipefail
    {{_varias_fn}}
    varias rust-input-test input_decode input_uinput input_probe kms_types_mem kms_types_card0 event_loop seqpacket vdso_clock

# La suite de core/kernel: las pruebas contra el kernel real, en C y en Rust, el reloj por el vDSO con su
# control y las reglas duras. Lo que no puede correr en el entorno sale SKIP (77), nunca OK.
[doc("La suite de core/kernel: input, KMS, eventos, seqpacket, vDSO y check (build/suite.txt)")]
suite:
    #!/usr/bin/env bash
    set -uo pipefail
    cd "{{ root }}"
    export PATH="$HOME/.cargo/bin:$PATH"
    mkdir -p build
    exec > >(tee build/suite.txt) 2>&1
    resumen=(); fallas=0
    paso() {
      local n=$1 rc=0; shift
      echo; echo "######## $n"
      "$@" || rc=$?
      echo "######## $n: rc=$rc"
      if (( rc == 0 )); then resumen+=("OK     $n")
      elif (( rc == 77 )); then resumen+=("SKIP   $n")
      else resumen+=("FALLA  $n (rc $rc)"); fallas=$((fallas + 1)); fi
    }
    echo "# just suite (core/kernel), $(date -Is), HEAD $(git rev-parse --short HEAD), $(whoami)"
    for n in input_decode input_uinput input_probe kms_types_mem kms_types_card0 event_loop seqpacket; do
      paso "rust-input-test $n" just rust-input-test "$n"
    done
    paso "vdso-clock-test (el reloj por el vDSO, con su control de syscalls)" just vdso-clock-test
    for n in input_decode input_uinput input_probe; do paso "input-test $n (C23)" just input-test "$n"; done
    paso "just check" just check
    echo; echo "######## resumen"
    printf '%s\n' "${resumen[@]}"
    echo "######## $fallas fallas · salida entera en build/suite.txt"
    (( fallas == 0 ))

# ─────────────────────────────────────────────────────────────
# Lo común a los repos de core: las reglas duras, el toolchain igual en todo el árbol y el Cargo.lock.
# ─────────────────────────────────────────────────────────────

# Corre todas las verificaciones de reglas duras, y que el toolchain y el target sean los de core/uapi.
check: check-no-libc check-no-gnu-target check-igual-al-arbol
    @echo "==> reglas duras OK"

# rust-toolchain.toml y el target propio (targets/x86_64-unknown-linux-midland.json) son copias en cada repo:
# un enlace a otro repo se rompe en silencio (el PoC de estructura vio a rustup caer a stable sin avisar). La
# fuente es core/uapi; esto falla si la copia de este repo es distinta. Fuera del árbol no puede comparar: falla.
[doc("Que rust-toolchain.toml y el target propio sean iguales a los de core/uapi")]
check-igual-al-arbol:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}"
    u="{{arbol}}/core/uapi"
    [[ -f "$u/rust-toolchain.toml" ]] || { echo "FALLA: no está core/uapi en el árbol ($u): no se pudo comparar el toolchain" >&2; exit 1; }
    fail=0
    for par in "rust-toolchain.toml rust-toolchain.toml" \
               "targets/x86_64-unknown-linux-midland.json generator/targets/x86_64-unknown-linux-midland.json"; do
      set -- $par
      if [[ "$(realpath "$1")" == "$(realpath "$u/$2")" ]]; then echo "    $1: es la fuente (core/uapi)"; continue; fi
      if cmp -s "$1" "$u/$2"; then echo "    $1: igual a core/uapi/$2"
      else echo "FALLA: $1 no es igual a core/uapi/$2" >&2; diff "$u/$2" "$1" >&2 || true; fail=1; fi
    done
    exit $fail

# El Cargo.lock que se commitea es el de GitLab. En el árbol, el [patch] de ~/midland2/.cargo/config.toml lo
# reescribe (saca las líneas `source` de los crates parchados): esto lo regenera con cargo corriendo desde
# `/`, fuera del árbol (cargo busca su config subiendo desde el directorio actual, no desde el manifiesto), así
# que resuelve contra https://gitlab.com/midland2/…, y después verifica que resuelva con --locked.
[doc("Regenera el Cargo.lock contra GitLab (sin el [patch] del árbol) y lo verifica con --locked")]
lock:
    #!/usr/bin/env bash
    set -euo pipefail
    export PATH="$HOME/.cargo/bin:$PATH" CARGO_NET_GIT_FETCH_WITH_CLI=true
    # Desde `/`, rustup no ve el rust-toolchain.toml del repo: se le pasa el canal explícito.
    export RUSTUP_TOOLCHAIN=$(sed -n 's/^channel = "\(.*\)"/\1/p' "{{root}}/rust-toolchain.toml")
    cd /
    for m in Cargo.toml; do
      man="{{root}}/$m"; lk="$(dirname "$man")/Cargo.lock"
      echo "==> $m"
      # Sólo se mueven los crates de midland2 (al último commit de su rama); lo de crates.io queda como está.
      git -C "{{root}}" checkout -q -- "${lk#{{root}}/}" 2>/dev/null || true
      ps=$(cargo metadata --manifest-path "$man" --format-version 1 2>/dev/null \
           | python3 -c 'import json,sys; print(" ".join(sorted({"-p "+p["name"] for p in json.load(sys.stdin)["packages"] if (p.get("source") or "").startswith("git+https://gitlab.com/midland2/")})))')
      if [[ -n "$ps" ]]; then cargo update --manifest-path "$man" --quiet $ps; else cargo generate-lockfile --manifest-path "$man" --quiet; fi
      cargo metadata --manifest-path "$man" --locked --format-version 1 >/dev/null
      grep -A2 '^name = "midland-' "$lk" | grep '^source = "git+https://gitlab.com/midland2/' | sort -u | sed 's/^/    /' \
        || echo "    (sin dependencias de midland2)"
    done

# Regla 1 — ninguna dependencia puede arrastrar libc, ni transitivamente.
check-no-libc:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{root}}"
    # Cada workspace de Cargo del repo (trackeado o no, sin build/), por su raíz real
    # (cargo locate-project). Antes miraba sólo un Cargo.toml en la raíz, que no existe, y
    # salía "skip" sin auditar nada: un falso OK (regla 5).
    mapfile -t manifests < <(git ls-files -co --exclude-standard -- '*Cargo.toml' | grep -v '^build/' || true)
    if (( ${#manifests[@]} == 0 )); then echo "SKIP: no hay ningún Cargo.toml en el repo; nada que auditar"; exit 0; fi
    export PATH="$HOME/.cargo/bin:$PATH"
    command -v cargo >/dev/null || { echo "FALLA: hay ${#manifests[@]} Cargo.toml y cargo no está: no se pudo auditar" >&2; exit 1; }
    declare -A roots=()
    for m in "${manifests[@]}"; do
      r=$(cd "$(dirname "$m")" && cargo locate-project --workspace --message-format plain 2>&1) \
        || { echo "FALLA: cargo locate-project en $m: $r" >&2; exit 1; }
      roots["$(dirname "$r")"]=1
    done
    banned='^(libc|glibc|musl|relibc)$'
    # Herramientas del host: corren en la máquina que compila, como clang, y su salida es código
    # fuente, no un binario de Midland. Pueden compilar para el target -gnu del host (CLAUDE.md: "El
    # host compila; el resultado no usa nada del host"). Cada una, con su porqué. El check la
    # imprime en cada corrida y verifica que ningún workspace de Midland dependa de ella.
    declare -A host_tools=(
      # El backend del generador de UAPI: lee el IR (JSON) y escribe el crate midland-uapi
      # (build/midland-ui/midland-uapi) y su oráculo. Lo generado es no_std y no depende de él.
      [generator/backend-rust]="genera midland-uapi (fuente Rust); corre en el host"
      # Las pruebas con Miri y loom de la lógica pura del malloc de Midland (RFC 0004 §6, paso 4;
      # aprobado por William, 2026-11-20: "si instala ambas herramientas. desde que gnu no entre al
      # binario estoy ok"). Compila los módulos de rust/midland-alloc para el host; loom arrastra el
      # crate libc del host. Nada de esto entra en un binario: el allocator no depende de este crate.
      [tools/malloc-logica]="prueba con Miri y loom la cola y las corridas del malloc; corre en el host"
    )
    fails=0
    declare -A trees=()
    for w in $(printf '%s\n' "${!roots[@]}" | sort); do
      rel=${w#"$PWD"/}
      # El target con el que compila: build.target de su .cargo/config.toml, o el host de rustc.
      # "is not set" = sin build.target (usa el host); cualquier otro error, falla.
      rc=0; cfg=$(cd "$w" && RUSTC_BOOTSTRAP=1 cargo config get build.target --format json-value \
                  -Z unstable-options 2>&1) || rc=$?
      if (( rc == 0 )); then tgt=$(echo "$cfg" | tr -d '"')
      elif [[ "$cfg" == *"is not set"* ]]; then tgt=$(rustc -vV | sed -n 's/^host: //p')
      else echo "FALLA: no se pudo leer build.target de $rel: $cfg" >&2; exit 1; fi
      echo "==> $rel (target: $(basename "$tgt" .json))"
      before=$fails
      # Si cargo falla, el check FALLA: un chequeo que no corre no aprueba. Sin --locked: en el árbol, el [patch]
      # de ~/midland2/.cargo/config.toml reescribe el Cargo.lock (lo audita lo local, que es lo que se va a
      # commitear), y el lock de GitLab lo verifica `just lock`.
      if ! tree=$(cd "$w" && RUSTC_BOOTSTRAP=1 cargo tree --offline --workspace -e normal,build --prefix none 2>&1); then
        echo "FALLA: cargo tree no pudo correr en $rel; no se pudo auditar:" >&2; echo "$tree" | sed 's/^/    /' >&2
        fails=$((fails + 1)); continue
      fi
      trees["$rel"]="$tree"
      hits=$(echo "$tree" | awk '{print $1}' | sort -u | grep -E "$banned" || true)
      if [[ -n "$hits" && -n "${host_tools[$rel]:-}" ]]; then
        echo "    excepción de herramienta del host: $rel arrastra $(echo $hits) del host, y no entra en ningún binario de Midland"
      elif [[ -n "$hits" ]]; then
        echo "FALLA: $rel arrastra $(echo $hits):" >&2
        for c in $hits; do (cd "$w" && RUSTC_BOOTSTRAP=1 cargo tree --offline --workspace -i "$c" -e normal,build 2>&1 | sed 's/^/    /' || true) >&2; done
        fails=$((fails + 1))
      fi
      pat="-linux-"; pat+="gnu"
      if [[ "$tgt" == *"$pat"* ]]; then
        if [[ -n "${host_tools[$rel]:-}" ]]; then
          echo "    excepción de herramienta del host: $rel, target $(basename "$tgt"), no entra en ningún binario de Midland (${host_tools[$rel]})"
        else
          echo "FALLA: $rel compila para $tgt (la std de Rust sobre el glibc del host)" >&2
          fails=$((fails + 1))
        fi
      fi
      (( fails > before )) || echo "    limpio: $(echo "$tree" | awk 'NF{print $1}' | sort -u | wc -l) crates"
    done
    # El agujero que deja la excepción: que algún workspace de Midland enlace un crate de una
    # herramienta del host. Sus paquetes no pueden aparecer en ningún otro árbol.
    for t in "${!host_tools[@]}"; do
      # El mapa es el mismo en los cinco repos de core: una herramienta que no es archivo de este repo se
      # audita en el suyo.
      if [[ -z "$(git ls-files -- "$t/Cargo.toml")" ]]; then
        echo "    $t: herramienta del host de otro repo de core, no de este (se audita allá)"; continue
      fi
      [[ -n "${trees[$t]:-}" ]] || { echo "FALLA: la herramienta del host $t no está entre los workspaces auditados" >&2; fails=$((fails + 1)); continue; }
      pkgs=$(cd "$t" && cargo metadata --offline --locked --no-deps --format-version 1 \
             | python3 -c 'import json,sys; print(" ".join(p["name"] for p in json.load(sys.stdin)["packages"]))')
      for w in "${!trees[@]}"; do
        [[ "$w" == "$t" ]] && continue
        for p in $pkgs; do
          if echo "${trees[$w]}" | awk '{print $1}' | grep -qx "$p"; then
            echo "FALLA: $w depende de $p, de la herramienta del host $t" >&2; fails=$((fails + 1))
          fi
        done
      done
      echo "==> $t ($pkgs): ningún otro workspace de este repo depende de él"
    done
    (( fails == 0 )) || { echo "FALLA: $fails problema(s) en los workspaces de Cargo" >&2; exit 1; }

# Regla 2 — nada de -gnu en los targets.
check-no-gnu-target:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "==> buscando targets -gnu"
    cd "{{root}}"
    # git ls-files: solo archivos del proyecto (respeta .gitignore y NO entra en
    # submódulos, así el kernel en linux/ queda afuera). Si git falla, falla el check.
    files=$(git ls-files -co --exclude-standard -- \
              '*.toml' '*.json' 'justfile' '*/justfile' '*.yml' '*.yaml' '*.build')
    # El patrón se arma en dos partes para que esta receta no se encuentre a sí misma.
    pat="-linux-"; pat+="gnu"
    hits=""
    if [[ -n "$files" ]]; then
      mapfile -t list <<< "$files"
      # grep: 0 = hay match, 1 = limpio, 2 = no pudo leer algo. Un archivo
      # ilegible NO es un archivo limpio: si no se pudo auditar, falla.
      rc=0; hits=$(grep -Hn -e "$pat" -- "${list[@]}") || rc=$?
      if (( rc == 2 )); then
        echo "FALLA: no se pudieron leer todos los archivos; no se pudo auditar." >&2; exit 1
      fi
    fi
    if [[ -n "$hits" ]]; then
      echo "FALLA: aparece un target -gnu:" >&2; echo "$hits" >&2; exit 1
    fi
    echo "    limpio"

# Instala los git hooks que hacen cumplir las reglas duras.
install-hooks:
    #!/usr/bin/env bash
    set -euo pipefail
    hook="{{root}}/.git/hooks/pre-commit"
    printf '#!/usr/bin/env bash\nexec just check\n' > "$hook"
    chmod +x "$hook"
    echo "==> instalado $hook"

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
    medir bpftrace -q -c {{quote(cmd)}} -e "$prog" | grep -E '^@|^$'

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
