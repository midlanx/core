//! El vDSO: leer el reloj sin entrar al kernel, sin libc (P1 del RAID del PoC).
//!
//! El kernel mapea en cada proceso una imagen ELF chica, el vDSO, con funciones que leen el reloj
//! desde una página de datos que el kernel mantiene al día. En un binario con glibc el cargador
//! dinámico la enlaza sola; nuestros binarios son estáticos y nadie lo hace, así que cada lectura
//! del reloj era la syscall `clock_gettime` (~313 ns medidos en el PoC C1, por bpftrace).
//!
//! Acá se hace a mano, como `linux/tools/testing/selftests/vDSO/parse_vdso.c`:
//!  1. la dirección del vDSO es `AT_SYSINFO_EHDR` del vector auxiliar, leído de `/proc/self/auxv`
//!     con las syscalls de `midland-uapi` (una vez);
//!  2. del ELF en memoria: el primer `PT_LOAD` da el sesgo de carga y `PT_DYNAMIC` la sección
//!     dinámica, de donde salen `DT_SYMTAB`, `DT_STRTAB`, `DT_HASH`/`DT_GNU_HASH`, `DT_VERSYM` y
//!     `DT_VERDEF`;
//!  3. se busca `__vdso_clock_gettime` con la versión `LINUX_2.6` por la tabla hash.
//!
//! La búsqueda es perezosa y segura entre hilos: un `AtomicUsize` guarda 0 (no buscado), [`NONE`]
//! (no hay vDSO o no tiene el símbolo) o la dirección de la función. Dos hilos que buscan a la vez
//! llegan al mismo valor. Sin vDSO, [`clock_gettime`] cae a la syscall: un kernel sin vDSO (o un
//! proceso sin `/proc`) sigue funcionando, y [`source`] dice cuál se eligió.

use core::sync::atomic::{AtomicUsize, Ordering};
use midland_uapi::consts::{
    AT_FDCWD, AT_NULL, AT_SYSINFO_EHDR, DT_GNU_HASH, DT_HASH, DT_NULL, DT_STRTAB, DT_SYMTAB, DT_VERDEF, DT_VERSYM,
    EI_CLASS, EINTR, ELFCLASS64, ELFMAG0, ELFMAG1, ELFMAG2, ELFMAG3, O_CLOEXEC, O_RDONLY, PT_DYNAMIC, PT_LOAD,
    STB_GLOBAL, STB_WEAK, STT_FUNC, VER_FLG_BASE,
};
use midland_uapi::types::{
    __kernel_timespec, Elf64_Dyn, Elf64_Verdaux, Elf64_Verdef, elf64_hdr, elf64_phdr, elf64_sym,
};
use midland_uapi::{owned, raw};

/// La firma de `__vdso_clock_gettime`: como la syscall, devuelve 0 o `-errno` (el vDSO de x86_64
/// hace la syscall por dentro cuando no puede resolver el reloj en espacio de usuario).
type ClockGettime = unsafe extern "C" fn(i32, *mut __kernel_timespec) -> i32;

/// Centinela de [`VDSO_CLOCK_GETTIME`]: se buscó y no hay vDSO o no tiene el símbolo. Ninguna
/// función vive en la dirección 1.
const NONE: usize = 1;

/// 0 = no buscado; [`NONE`]; o la dirección de `__vdso_clock_gettime`.
static VDSO_CLOCK_GETTIME: AtomicUsize = AtomicUsize::new(0);

/// De dónde sale el reloj.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// `__vdso_clock_gettime`, en esta dirección.
    Vdso(usize),
    /// La syscall `clock_gettime`: no se encontró el vDSO o el símbolo.
    Syscall,
}

/// De dónde lee el reloj [`clock_gettime`] (busca el vDSO si no se buscó todavía).
pub fn source() -> Source {
    match resolve() {
        NONE => Source::Syscall,
        f => Source::Vdso(f),
    }
}

/// `clock_gettime` por el vDSO, o por la syscall si no hay vDSO. Devuelve 0 o `-errno`.
#[inline]
pub fn clock_gettime(clock: i32, ts: &mut __kernel_timespec) -> isize {
    let f = match VDSO_CLOCK_GETTIME.load(Ordering::Acquire) {
        0 => resolve(),
        f => f,
    };
    if f == NONE {
        return clock_gettime_syscall(clock, ts);
    }
    // SAFETY: `f` es la dirección de `__vdso_clock_gettime@LINUX_2.6` dentro del vDSO, que el kernel
    // mapea ejecutable durante toda la vida del proceso; su ABI es la de C, con la firma del
    // `clock_gettime` de la syscall, y `ts` es un `__kernel_timespec` válido y escribible.
    let g: ClockGettime = unsafe { core::mem::transmute::<usize, ClockGettime>(f) };
    unsafe { g(clock, ts) as isize }
}

/// La syscall `clock_gettime`, siempre (el control de la prueba y el respaldo sin vDSO).
#[inline]
pub fn clock_gettime_syscall(clock: i32, ts: &mut __kernel_timespec) -> isize {
    // SAFETY: `ts` es un puntero válido a un `__kernel_timespec` escribible.
    unsafe { raw::clock_gettime(clock, ts) }
}

/// Busca el vDSO y guarda el resultado. Idempotente: si dos hilos lo hacen a la vez, los dos
/// llegan al mismo valor (el vDSO no cambia de lugar mientras vive el proceso).
#[cold]
fn resolve() -> usize {
    let cur = VDSO_CLOCK_GETTIME.load(Ordering::Acquire);
    if cur != 0 {
        return cur;
    }
    let f = sysinfo_ehdr()
        // SAFETY: la dirección viene de AT_SYSINFO_EHDR: el kernel mapeó ahí la imagen ELF del vDSO.
        .and_then(|base| unsafe { lookup(base, b"LINUX_2.6", b"__vdso_clock_gettime") })
        .unwrap_or(NONE);
    VDSO_CLOCK_GETTIME.store(f, Ordering::Release);
    f
}

/// `AT_SYSINFO_EHDR` de `/proc/self/auxv`, o `None` si no se puede leer o no está.
fn sysinfo_ehdr() -> Option<usize> {
    let fd = owned::openat(AT_FDCWD, c"/proc/self/auxv", (O_RDONLY | O_CLOEXEC) as i32, 0).ok()?;
    // El auxv de x86_64 son ~25 pares de u64 (400 bytes); 4 KiB sobra. Se lee hasta EOF.
    let mut buf = [0u64; 512];
    let cap = core::mem::size_of_val(&buf);
    let mut len = 0usize;
    loop {
        // SAFETY: se escribe dentro de `buf`, desde `len` hasta `cap`.
        let n = unsafe {
            raw::read(
                fd.as_raw() as u32,
                (buf.as_mut_ptr() as *mut u8).add(len),
                (cap - len) as u64,
            )
        };
        if n == -(EINTR as isize) {
            continue;
        }
        if n < 0 {
            return None;
        }
        if n == 0 || len + n as usize == cap {
            len += n as usize;
            break;
        }
        len += n as usize;
    }
    buf[..len / 8]
        .as_chunks::<2>()
        .0
        .iter()
        .take_while(|p| p[0] != AT_NULL as u64)
        .find(|p| p[0] == AT_SYSINFO_EHDR as u64)
        .map(|p| p[1] as usize)
        .filter(|&a| a != 0)
}

/// El hash de SysV (`DT_HASH` y `vd_hash`), el de `elf_hash` en parse_vdso.c.
fn elf_hash(name: &[u8]) -> u32 {
    let mut h: u32 = 0;
    for &c in name {
        h = (h << 4).wrapping_add(c as u32);
        let g = h & 0xf000_0000;
        if g != 0 {
            h ^= g >> 24;
        }
        h &= !g;
    }
    h
}

/// El hash de GNU (`DT_GNU_HASH`): djb2.
fn gnu_hash(name: &[u8]) -> u32 {
    name.iter()
        .fold(5381u32, |h, &c| h.wrapping_mul(33).wrapping_add(c as u32))
}

/// La cadena terminada en 0 que empieza en `p`, ¿es exactamente `want`?
///
/// # Safety
/// `p` apunta a una cadena terminada en 0, legible.
unsafe fn cstr_eq(p: *const u8, want: &[u8]) -> bool {
    for (i, &c) in want.iter().enumerate() {
        // SAFETY: si los i bytes anteriores coincidieron con `want` (ninguno 0), el byte i sigue
        // dentro de la cadena o es su 0 final.
        if unsafe { *p.add(i) } != c {
            return false;
        }
    }
    // SAFETY: igual que arriba: los `want.len()` bytes coincidieron y no tienen 0.
    unsafe { *p.add(want.len()) == 0 }
}

/// Lo que hace falta del ELF del vDSO para buscar un símbolo.
struct Image {
    load_offset: usize,
    symtab: *const elf64_sym,
    strtab: *const u8,
    hash: *const u32,
    gnu_hash: *const u32,
    versym: *const u16,
    verdef: *const Elf64_Verdef,
}

/// Busca `name@version` (una función global o débil) en el vDSO cargado en `base`.
///
/// # Safety
/// `base` es la dirección de una imagen ELF64 cargada y legible entera (la del vDSO, que el kernel
/// mapea y no cambia).
unsafe fn lookup(base: usize, version: &[u8], name: &[u8]) -> Option<usize> {
    // SAFETY: (de la función) `base` es la cabecera ELF del vDSO.
    let img = unsafe { parse(base)? };
    let ver_hash = elf_hash(version);
    // SAFETY: los punteros de `img` salen de la sección dinámica del vDSO, ya corregidos por el
    // sesgo de carga, y las tablas hash indexan dentro de la tabla de símbolos (así las arma el
    // enlazador del kernel).
    unsafe {
        let check = |i: u32| -> Option<usize> {
            let sym = &*img.symtab.add(i as usize);
            let (typ, bind) = (sym.st_info & 0xf, sym.st_info >> 4);
            if typ as u32 != STT_FUNC || (bind as u32 != STB_GLOBAL && bind as u32 != STB_WEAK) {
                return None;
            }
            if !cstr_eq(img.strtab.add(sym.st_name as usize), name) {
                return None;
            }
            if !img.versym.is_null() && !match_version(&img, *img.versym.add(i as usize), version, ver_hash) {
                return None;
            }
            Some(img.load_offset.wrapping_add(sym.st_value as usize))
        };
        if !img.gnu_hash.is_null() {
            // Cabecera: nbuckets, symoffset, bloom_size, bloom_shift; después el filtro de bloom
            // (bloom_size palabras de 64 bits), los buckets y la cadena de hashes.
            let gh = img.gnu_hash;
            let (nbucket, symoffset, bloom_size) = (*gh, *gh.add(1), *gh.add(2));
            if nbucket == 0 {
                return None;
            }
            let buckets = gh.add(4 + 2 * bloom_size as usize);
            let chain = buckets.add(nbucket as usize);
            let h1 = gnu_hash(name);
            let mut i = *buckets.add((h1 % nbucket) as usize);
            if i == 0 || i < symoffset {
                return None;
            }
            loop {
                let h2 = *chain.add((i - symoffset) as usize);
                if (h1 | 1) == (h2 | 1)
                    && let Some(a) = check(i)
                {
                    return Some(a);
                }
                if h2 & 1 != 0 {
                    return None; // fin de la cadena
                }
                i += 1;
            }
        } else {
            let (nbucket, nchain) = (*img.hash, *img.hash.add(1));
            if nbucket == 0 {
                return None;
            }
            let bucket = img.hash.add(2);
            let chain = bucket.add(nbucket as usize);
            let mut i = *bucket.add((elf_hash(name) % nbucket) as usize);
            while i != 0 && i < nchain {
                if let Some(a) = check(i) {
                    return Some(a);
                }
                i = *chain.add(i as usize);
            }
            None
        }
    }
}

/// La cabecera, los program headers y la sección dinámica del vDSO.
///
/// # Safety
/// Igual que [`lookup`].
unsafe fn parse(base: usize) -> Option<Image> {
    // SAFETY: (de la función) `base` es una cabecera ELF legible.
    let hdr = unsafe { &*(base as *const elf64_hdr) };
    let magic = [ELFMAG0 as u8, ELFMAG1 as u8, ELFMAG2 as u8, ELFMAG3 as u8];
    if hdr.e_ident[..4] != magic || hdr.e_ident[EI_CLASS as usize] != ELFCLASS64 as u8 {
        return None;
    }
    if hdr.e_phentsize as usize != core::mem::size_of::<elf64_phdr>() {
        return None;
    }
    // SAFETY: e_phoff y e_phnum describen la tabla de program headers, dentro de la imagen.
    let phdrs = unsafe {
        core::slice::from_raw_parts((base + hdr.e_phoff as usize) as *const elf64_phdr, hdr.e_phnum as usize)
    };
    let load = phdrs.iter().find(|p| p.p_type == PT_LOAD)?;
    let load_offset = base
        .wrapping_add(load.p_offset as usize)
        .wrapping_sub(load.p_vaddr as usize);
    let dynamic = phdrs.iter().find(|p| p.p_type == PT_DYNAMIC)?;
    let mut dyn_ = (base + dynamic.p_offset as usize) as *const Elf64_Dyn;
    let mut img = Image {
        load_offset,
        symtab: core::ptr::null(),
        strtab: core::ptr::null(),
        hash: core::ptr::null(),
        gnu_hash: core::ptr::null(),
        versym: core::ptr::null(),
        verdef: core::ptr::null(),
    };
    loop {
        // SAFETY: la sección dinámica es un arreglo de Elf64_Dyn que termina en DT_NULL.
        let d = unsafe { &*dyn_ };
        let tag = d.d_tag;
        if tag == DT_NULL as i64 {
            break;
        }
        // SAFETY: d_un es un u64 en todas sus variantes (d_val, d_ptr).
        let p = load_offset.wrapping_add(unsafe { d.d_un.d_ptr } as usize);
        match tag {
            t if t == DT_SYMTAB as i64 => img.symtab = p as *const elf64_sym,
            t if t == DT_STRTAB as i64 => img.strtab = p as *const u8,
            t if t == DT_HASH as i64 => img.hash = p as *const u32,
            t if t == DT_GNU_HASH as i64 => img.gnu_hash = p as *const u32,
            t if t == DT_VERSYM as i64 => img.versym = p as *const u16,
            t if t == DT_VERDEF as i64 => img.verdef = p as *const Elf64_Verdef,
            _ => {}
        }
        // SAFETY: todavía no se llegó a DT_NULL, así que la entrada siguiente existe.
        dyn_ = unsafe { dyn_.add(1) };
    }
    if img.symtab.is_null() || img.strtab.is_null() || (img.hash.is_null() && img.gnu_hash.is_null()) {
        return None;
    }
    if img.verdef.is_null() {
        img.versym = core::ptr::null();
    }
    Some(img)
}

/// ¿La versión de índice `ver` se llama `version` (con hash `ver_hash`)?
///
/// # Safety
/// `img.verdef` no es nulo y apunta a la tabla de definiciones de versión del vDSO.
unsafe fn match_version(img: &Image, ver: u16, version: &[u8], ver_hash: u32) -> bool {
    let ver = ver & 0x7fff; // el bit 15 es "oculto"
    let mut def = img.verdef;
    // SAFETY: (de la función) las entradas se encadenan por vd_next dentro de la tabla, y vd_aux
    // lleva a su Verdaux, cuyo vda_name indexa la tabla de cadenas.
    unsafe {
        loop {
            let d = &*def;
            if d.vd_flags as u32 & VER_FLG_BASE == 0 && d.vd_ndx & 0x7fff == ver {
                let aux = &*((def as *const u8).add(d.vd_aux as usize) as *const Elf64_Verdaux);
                return d.vd_hash == ver_hash && cstr_eq(img.strtab.add(aux.vda_name as usize), version);
            }
            if d.vd_next == 0 {
                return false;
            }
            def = (def as *const u8).add(d.vd_next as usize) as *const Elf64_Verdef;
        }
    }
}
