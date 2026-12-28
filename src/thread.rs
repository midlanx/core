//! Threads de Midland sobre `clone3`, sin la libc (RFC 0001 §10).
//!
//! Cada thread es una sola región de `mmap`, de abajo hacia arriba:
//!
//! ```text
//! [guarda PROT_NONE][pila ............][imagen TLS][Tcb][Packet: closure y resultado]
//!                                     ^ tope de la pila           ^ %fs apunta al Tcb
//! ```
//!
//! - **TLS según el ABI de ELF x86_64 (variante II):** `%fs` apunta al [`Tcb`], cuya primera
//!   palabra se apunta a sí misma (`%fs:0`). Todos los `thread_local` del binario (los de Rust y
//!   los de C: `errno`, el estado de Scudo, los de Mesa) viven justo debajo, en una copia del
//!   segmento `PT_TLS` (`.tdata` copiado, `.tbss` en cero), con el offset que lld les dio. En
//!   `%fs:0x28` va el canario de la pila, el mismo del thread que lanza (que es el del principal).
//!   Lo pone el kernel con `CLONE_SETTLS`; el del thread principal, [`init_main`] con
//!   `arch_prctl(ARCH_SET_FS)`.
//! - **Binario mixto:** si el proceso lo arrancó otro (el `crt1` de LLVM libc) no se llama a
//!   [`init_main`]; el `PT_TLS` se lee igual, la primera vez que hace falta (antes, sin `init_main`
//!   no se copiaba y los `thread_local` caían adentro de la pila del thread: RFC 0001 §11).
//! - **Fin del thread:** sobre el mismo thread, después de la closure y antes de que su TLS y su
//!   pila se liberen, se llama a `midland_guest_thread_exit()` si el binario la define (referencia
//!   débil). Es el gancho del runtime huésped (RFC 0001 §11, punto 3; contrato del gancho v2):
//!   `midlanx-core` no sabe qué hace. Si hay libc (`pthread_key_create` enlazada) y no hay gancho,
//!   aborta con un mensaje en vez de seguir.
//! - **La marca:** `%fs:0x10` = "MIDLAND!" ([`TCB_MAGIC`]), para que la isla sepa quién creó el
//!   thread sin leer nada privado de LLVM.
//! - **join:** `CLONE_PARENT_SETTID` escribe el tid en `Tcb::tid` antes de que `clone3` vuelva;
//!   `CLONE_CHILD_CLEARTID` hace que el kernel lo ponga en 0 y haga `FUTEX_WAKE` cuando el thread
//!   termina, después de su último uso de la pila. Quien hace join duerme en ese futex y recién
//!   entonces desmapea la región.
//! - **La puerta de C** ([`spawn_raw`], para la libc): la misma creación, con una función y un argumento de C, pila
//!   propia o dada por quien llama, y *detach*. Un thread de Rust no se puede soltar; uno de C sí, y entonces él mismo
//!   desmapea su región al terminar ([`unmap_self`]).
//! - **Sin heap:** la closure y el resultado van en el `Packet`, dentro de la misma región.

use crate::mem::{Mapping, PAGE};
use crate::{Result, check, errno};
use core::arch::asm;
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU32, Ordering};
use midland_uapi::consts::{
    ARCH_SET_FS, CLONE_CHILD_CLEARTID, CLONE_FILES, CLONE_FS, CLONE_PARENT_SETTID, CLONE_SETTLS, CLONE_SIGHAND,
    CLONE_SYSVSEM, CLONE_THREAD, CLONE_VM, EDEADLK, EINVAL, FUTEX_WAIT, MAP_STACK, PROT_NONE, SIG_BLOCK,
};
use midland_uapi::raw;
use midland_uapi::types::clone_args;

/// El bloque de control de cada thread. `%fs` apunta acá.
#[repr(C, align(64))]
pub struct Tcb {
    /// `%fs:0`: el propio Tcb (la ABI de TLS de x86_64 lo pide).
    self_ptr: *mut Tcb,
    /// El tid; 0 cuando el thread terminó (lo limpia el kernel).
    pub(crate) tid: AtomicU32,
    _pad0: u32,
    /// `%fs:0x10`: [`TCB_MAGIC`], la marca de un thread de Midland (contrato del gancho v2, G4). La
    /// isla de la libc la lee para saber quién creó el thread; en uno de LLVM, `0x08-0x27` vale 0.
    magic: u64,
    /// `%fs:0x18`: el [`RawThread`] si lo creó [`spawn_raw`]; nulo en los demás.
    raw: *mut RawThread,
    _pad1: u64,
    /// `%fs:0x28`: el canario de la pila. Lo leen los prólogos con `-fstack-protector` (C de la
    /// libc, de Mesa, el runtime de Swift); es el mismo en todos los threads y no comparte la
    /// palabra con nada.
    canary: u64,
    _pad2: [u64; 10],
    /// El área de `rseq` de este thread (32 bytes alineados a 32), en el offset 0x80. Antes estaba
    /// en 32 y su `rseq_cs` era el canario (auditoría s11, A1); en 0x40 pisaría el 0x48 de
    /// safe-stack (contrato v2, G6).
    pub(crate) rseq: crate::rseq::RseqArea,
}

/// "MIDLAND!" en ASCII, como u64 little-endian leído en `%fs:0x10`.
pub const TCB_MAGIC: u64 = 0x4d49_444c_414e_4421;

const _: () = assert!(core::mem::offset_of!(Tcb, tid) == 8);
const _: () = assert!(core::mem::offset_of!(Tcb, magic) == 0x10);
const _: () = assert!(core::mem::offset_of!(Tcb, canary) == 0x28);
const _: () = assert!(core::mem::offset_of!(Tcb, rseq) == 0x80);

/// El segmento `PT_TLS` del binario, leído una vez en [`init_main`].
#[derive(Clone, Copy)]
struct TlsImage {
    image: *const u8,
    filesz: usize,
    memsz: usize,
    align: usize,
    vaddr: usize,
}

struct Global(UnsafeCell<Option<TlsImage>>);
unsafe impl Sync for Global {}
static TLS: Global = Global(UnsafeCell::new(None));
/// 0: sin leer; 1: leyéndolo; 2: `TLS` listo (y no cambia más).
static TLS_STATE: AtomicU32 = AtomicU32::new(0);

/// El `PT_TLS` del binario. Se lee una sola vez, la primera vez que hace falta: en [`init_main`]
/// si el proceso es de Midland, o en el primer [`spawn`] si lo arrancó otro (binario mixto).
fn tls() -> Option<TlsImage> {
    if TLS_STATE.load(Ordering::Acquire) != 2 {
        match TLS_STATE.compare_exchange(0, 1, Ordering::Acquire, Ordering::Acquire) {
            Ok(_) => {
                unsafe { *TLS.0.get() = find_tls() };
                TLS_STATE.store(2, Ordering::Release);
            }
            Err(_) => {
                while TLS_STATE.load(Ordering::Acquire) != 2 {
                    unsafe { raw::sched_yield() };
                }
            }
        }
    }
    unsafe { *TLS.0.get() }
}

unsafe extern "C" {
    /// El encabezado ELF del propio binario (lo define el linker).
    static __ehdr_start: u8;
}

/// Lee `PT_TLS` de los program headers del binario.
fn find_tls() -> Option<TlsImage> {
    const PT_PHDR: u32 = 6;
    const PT_TLS: u32 = 7;
    unsafe {
        let eh = &raw const __ehdr_start;
        let phoff = (eh.add(32) as *const u64).read_unaligned() as usize;
        let phentsize = (eh.add(54) as *const u16).read_unaligned() as usize;
        let phnum = (eh.add(56) as *const u16).read_unaligned() as usize;
        let ph = eh.add(phoff);
        let field = |i: usize, off: usize| (ph.add(i * phentsize + off) as *const u64).read_unaligned() as usize;
        let ptype = |i: usize| (ph.add(i * phentsize) as *const u32).read_unaligned();
        // Corrimiento de carga: 0 en un ejecutable no PIE; si hay PT_PHDR, se calcula.
        let mut bias = 0usize;
        for i in 0..phnum {
            if ptype(i) == PT_PHDR {
                bias = (ph as usize).wrapping_sub(field(i, 16));
            }
        }
        for i in 0..phnum {
            if ptype(i) == PT_TLS {
                let vaddr = field(i, 16);
                return Some(TlsImage {
                    image: bias.wrapping_add(vaddr) as *const u8,
                    filesz: field(i, 32),
                    memsz: field(i, 40),
                    align: field(i, 48).max(1),
                    vaddr,
                });
            }
        }
        None
    }
}

/// Alineación del Tcb y, por lo tanto, de `%fs`.
fn tp_align() -> usize {
    tls().map_or(64, |t| t.align.max(64))
}

/// Bytes que hacen falta debajo del Tcb para la imagen TLS (con margen de alineación).
fn tls_span() -> usize {
    tls().map_or(0, |t| t.memsz + t.align)
}

/// Copia la imagen TLS debajo de `tp` (`.tbss` ya está en cero: la región es de `mmap`) y arma el
/// Tcb. El offset es el mismo que usa lld para local-exec en x86_64:
/// `tp - memsz - ((-vaddr - memsz) & (align - 1))`.
unsafe fn setup_tls(tp: *mut u8, canary: u64) -> *mut Tcb {
    if let Some(t) = tls() {
        let pad = (0usize.wrapping_sub(t.vaddr).wrapping_sub(t.memsz)) & (t.align - 1);
        let start = unsafe { tp.sub(t.memsz + pad) };
        unsafe { core::ptr::copy_nonoverlapping(t.image, start, t.filesz) };
    }
    let tcb = tp as *mut Tcb;
    unsafe {
        tcb.write(Tcb {
            self_ptr: tcb,
            tid: AtomicU32::new(0),
            _pad0: 0,
            magic: TCB_MAGIC,
            raw: core::ptr::null_mut(),
            _pad1: 0,
            canary,
            _pad2: [0; 10],
            rseq: crate::rseq::RseqArea::new(),
        })
    };
    tcb
}

/// Ya hay `%fs` en todo thread del proceso: lo puso [`init_main`] o una libc (binario mixto), y
/// los threads de [`spawn`] lo heredan armado. Evita una syscall (`arch_prctl`) por spawn.
static FS_READY: AtomicU32 = AtomicU32::new(0);

fn fs_ready() -> bool {
    if FS_READY.load(Ordering::Relaxed) != 0 {
        return true;
    }
    let ok = current_raw().is_some();
    if ok {
        FS_READY.store(1, Ordering::Relaxed);
    }
    ok
}

/// Un canario impredecible para el principal de un proceso de Midland puro (contrato v2, G7): de
/// `getrandom`. Si falla (kernel sin entropía todavía, o seccomp), `rdrand`; si la CPU no lo tiene,
/// una mezcla de `rdtsc` y direcciones con ASLR (más débil: se avisa por stderr). El byte bajo va en
/// 0, como en glibc, para que un `strcpy` desbordado no lo pueda reescribir entero.
fn new_canary(aslr: u64) -> u64 {
    let mut g: u64 = 0;
    let r = unsafe { raw::getrandom(&raw mut g as *mut u8, 8, midland_uapi::consts::GRND_NONBLOCK) };
    if r == 8 && g & !0xff != 0 {
        return g & !0xff;
    }
    let ecx: u32;
    unsafe {
        asm!("mov {t:r}, rbx", "cpuid", "mov rbx, {t:r}", t = out(reg) _, inlateout("eax") 1u32 => _,
             inlateout("ecx") 0u32 => ecx, out("edx") _, options(nostack, preserves_flags))
    };
    let mut v: u64 = 0;
    if ecx & (1 << 30) != 0 {
        for _ in 0..10 {
            let ok: u8;
            unsafe { asm!("rdrand {v}", "setc {ok}", v = out(reg) v, ok = out(reg_byte) ok, options(nomem, nostack)) };
            if ok != 0 {
                return v & !0xff;
            }
        }
    }
    // Último recurso, débil: se avisa (fallar ruidoso, no en silencio).
    let m = b"midland-kernel: sin getrandom ni rdrand: el canario sale de rdtsc y ASLR (debil)\n";
    unsafe { raw::write(2, m.as_ptr(), m.len() as u64) };
    let (lo, hi): (u32, u32);
    unsafe { asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags)) };
    let t = ((hi as u64) << 32) | lo as u64;
    let x = (t ^ aslr.rotate_left(17) ^ (new_canary as fn(u64) -> u64 as usize as u64).rotate_left(41))
        .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (x ^ (x >> 29)) & !0xff
}

/// En el primer spawn: si hay libc y falta el gancho, abortar YA (auditoría del paso 1). Un thread
/// que no termina nunca (el bucle de una app) no avisaría nunca, y uno que termina avisaría después
/// de haber hecho todo su trabajo.
fn check_guest_once() {
    static CHECKED: AtomicU32 = AtomicU32::new(0);
    if CHECKED.load(Ordering::Relaxed) != 0 {
        return;
    }
    if guest_thread_exit().is_none() && libc_present() {
        die(MSG_SIN_GANCHO);
    }
    CHECKED.store(1, Ordering::Relaxed);
}

/// `%fs:0x28` del thread actual: el canario que hay que heredar. Requiere `%fs` puesto.
fn current_canary() -> u64 {
    let c: u64;
    unsafe { asm!("mov {}, qword ptr fs:[0x28]", out(reg) c, options(nostack, readonly, preserves_flags)) };
    c
}

/// Prepara el thread principal: lee `PT_TLS`, le arma su TLS y su Tcb en una región propia y
/// pone `%fs` con `arch_prctl(ARCH_SET_FS)`. Una sola vez, al arrancar, antes de cualquier
/// `#[thread_local]` y de [`spawn`]. La región queda viva hasta el fin del proceso.
pub fn init_main() -> Result<()> {
    if current_raw().is_some() {
        return Err(errno(EINVAL));
    }
    let align = tp_align();
    let len = tls_span().next_multiple_of(align) + align + core::mem::size_of::<Tcb>();
    let m = Mapping::anon(len, 0)?;
    let base = m.leak();
    let tp = (base as usize + tls_span()).next_multiple_of(align) as *mut u8;
    // En un binario mixto el principal es de la libc (que puso su canario con getrandom) y esto no
    // corre. Acá el canario lo elige Midland: todos los threads lo heredan de este.
    let tcb = unsafe { setup_tls(tp, new_canary(base as u64)) };
    unsafe { (*tcb).tid.store(raw::gettid() as u32, Ordering::Relaxed) };
    check(unsafe { raw::arch_prctl(ARCH_SET_FS as i32, tcb as u64) })?;
    FS_READY.store(1, Ordering::Relaxed);
    Ok(())
}

/// `%fs:0`, o `None` si `%fs` todavía no está puesto (antes de [`init_main`]).
fn current_raw() -> Option<*mut Tcb> {
    // Con %fs en 0, leer %fs:0 sería leer la dirección 0: se mira la base con arch_prctl.
    const ARCH_GET_FS: i32 = 0x1003;
    let mut base: u64 = 0;
    unsafe { raw::arch_prctl(ARCH_GET_FS, &raw mut base as u64) };
    if base == 0 { None } else { Some(base as *mut Tcb) }
}

/// El Tcb del thread actual. Requiere [`init_main`].
#[inline]
pub fn current() -> *mut Tcb {
    let p: *mut Tcb;
    unsafe { asm!("mov {}, qword ptr fs:[0]", out(reg) p, options(nostack, readonly, preserves_flags)) };
    p
}

/// El tid del thread actual, sin syscall (lo dejó el kernel o [`init_main`] en el Tcb).
pub fn current_tid() -> u32 {
    unsafe { (*current()).tid.load(Ordering::Relaxed) }
}

/// La closure y su resultado, en la región del thread.
struct Packet<F, T> {
    f: Option<F>,
    result: Option<T>,
}

/// El gancho de fin de thread del runtime huésped, si el binario lo define. Referencia débil a
/// `midland_guest_thread_exit`: sin definición, el GOT tiene 0 y no se llama nada (lld en estático no
/// relaja ese `mov` del GOT a un `lea` cuando el símbolo es débil e indefinido: medido por midlandUI2).
///
/// Ojo con `.weak` en asm: cambia la vinculación del símbolo en TODA la unidad de compilación. Si este
/// crate definiera `midland_guest_thread_exit` o `pthread_key_create`, o si quedara en el mismo objeto
/// que sus definiciones (un `ld -r` con libc/rt), esas definiciones pasarían a ser débiles. Hoy
/// midlanx-core no define ninguna de las dos.
fn guest_thread_exit() -> Option<extern "C" fn()> {
    let p: usize;
    unsafe {
        asm!(
            ".weak midland_guest_thread_exit",
            "mov {}, qword ptr [rip + midland_guest_thread_exit@GOTPCREL]",
            out(reg) p,
            options(nostack, readonly, preserves_flags)
        )
    };
    if p == 0 {
        None
    } else {
        Some(unsafe { core::mem::transmute::<usize, extern "C" fn()>(p) })
    }
}

/// La entrada del thread hijo: corre en la pila nueva, con `%fs` ya puesto por el kernel. Al
/// entrar, `rsp + 8` está alineado a 16 (lo pide el ABI): `clone3` deja `rsp` en el tope de la
/// pila, alineado a página, y el `call` empuja la dirección de vuelta.
extern "C" fn entry<F: FnOnce() -> T, T>(packet: *mut u8) -> ! {
    let p = packet as *mut Packet<F, T>;
    unsafe {
        let f = (*p).f.take().unwrap_unchecked();
        let r = f();
        (*p).result = Some(r);
        finish_current()
    }
}

/// El final de todo thread de Midland, por cualquier camino: el gancho del huésped corre acá, en
/// este thread, con su TLS y su pila vivos. Nadie los libera antes: el join espera a que el kernel
/// limpie el tid (`CLONE_CHILD_CLEARTID`), y eso pasa recién en el `exit` de abajo; después el join
/// desmapea la región entera.
fn finish_current() -> ! {
    match guest_thread_exit() {
        Some(hook) => hook(),
        // Hay libc y no hay gancho: los TSD y los thread_local de C++ de este thread no correrían,
        // y liberar su TLS rompe el siguiente malloc (RFC 0001 §11). Contrato v2, G1: abortar
        // ruidoso. (spawn ya lo chequeó en el primer thread; esto queda por si el GOT cambiara.)
        None if libc_present() => die(MSG_SIN_GANCHO),
        None => {}
    }
    let r = current_raw_thread();
    if !r.is_null() {
        // Desde acá, quien haga join o detach espera a que el kernel limpie el tid y desmapea él. Si ya lo soltaron,
        // no hay nadie que lo haga: le toca a este thread.
        let state = unsafe { &(*r).state };
        if state
            .compare_exchange(JOINABLE, EXITING, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            unsafe { unmap_self((*r).map, (*r).map_len) }
        }
    }
    // Sólo este thread; el kernel limpia el tid y despierta al join.
    unsafe { raw::exit(0) }
}

/// El final de un thread soltado: desmapea la región donde están su pila y su TLS, y termina. No puede hacerlo otro,
/// porque nadie lo espera. Antes le saca al kernel todo lo que apunta ahí adentro:
/// - las señales: un manejador correría sobre la pila que ya no está;
/// - las áreas de rseq, que el kernel escribe cada vez que vuelve a correr el thread;
/// - la dirección del tid (`set_tid_address`), donde al terminar escribe un 0: si otro `mmap` tomó el lugar, el 0
///   caería en memoria ajena.
///
/// # Safety
/// Es el último paso del thread actual, y `map..map+len` es su región.
unsafe fn unmap_self(map: *mut u8, len: usize) -> ! {
    unsafe {
        let mut all = midland_uapi::types::sigset_t { sig: [u64::MAX] };
        raw::rt_sigprocmask(SIG_BLOCK as i32, &mut all, core::ptr::null_mut(), 8);
        crate::alloc::rseq::unregister();
        crate::rseq::unregister();
        // A mano: después del munmap no hay pila, así que no puede haber ni una llamada ni una variable en memoria.
        asm!(
            "xor edi, edi",
            "mov eax, 218", // __NR_set_tid_address
            "syscall",
            "mov rdi, r12",
            "mov rsi, r13",
            "mov eax, 11", // __NR_munmap
            "syscall",
            "test rax, rax",
            "jnz 2f",
            "xor edi, edi",
            "mov eax, 60", // __NR_exit
            "syscall",
            "2:",
            "ud2",
            in("r12") map,
            in("r13") len,
            options(noreturn, nostack)
        )
    }
}

const MSG_SIN_GANCHO: &[u8] = b"midland-kernel: hay libc (pthread_key_create) pero falta midland_guest_thread_exit: un thread de Midland no puede terminar sin el gancho de la isla\n";

/// ¿Está enlazada `pthread_key_create`? Referencia débil: no saca nada del archivo, sólo mira si
/// algo más la trajo. En un binario mixto siempre está: el `crt1.o` de LLVM pide fuerte su `exit`
/// (`_ZN19__llvm_libc_22_1_8_4exitEi`), que define `libc-rt.o`, y ese objeto (un solo `ld -r`)
/// trae entero `pthread_key_create` y el gancho (contrato v2.1, §1). En un binario sólo de Midland
/// no está. El mismo cuidado con `.weak` que en [`guest_thread_exit`].
fn libc_present() -> bool {
    let p: usize;
    unsafe {
        asm!(
            ".weak pthread_key_create",
            "mov {}, qword ptr [rip + pthread_key_create@GOTPCREL]",
            out(reg) p,
            options(nostack, readonly, preserves_flags)
        )
    };
    p != 0
}

/// Escribe el motivo en stderr y termina el proceso con SIGILL (`ud2`).
fn die(msg: &[u8]) -> ! {
    unsafe {
        raw::write(2, msg.as_ptr(), msg.len() as u64);
        asm!("ud2", options(nomem, nostack, noreturn))
    }
}

/// `clone3` para un thread: en el hijo (rax == 0) llama a `entry(arg)` sobre la pila nueva y no
/// vuelve. En el padre devuelve el tid o el `-errno`.
unsafe fn clone3_thread(args: *mut clone_args, entry: extern "C" fn(*mut u8) -> !, arg: *mut u8) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "syscall",
            "test rax, rax",
            "jnz 2f",
            // Hijo: rsp = stack + stack_size (alineado a 16), r12/r13 copiados del padre.
            "xor ebp, ebp",
            "mov rdi, r12",
            "call r13",
            "ud2",
            "2:",
            inlateout("rax") 435isize => ret, // __NR_clone3
            in("rdi") args,
            in("rsi") core::mem::size_of::<clone_args>(),
            in("r12") arg,
            in("r13") entry,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack)
        );
    }
    ret
}

/// Pone en marcha el thread de `tcb`: `entry(arg)` sobre la pila `[stack, stack + stack_size)`. Devuelve el tid.
///
/// # Safety
/// `tcb` lo armó [`setup_tls`], la pila es suya y termina alineada a 16, y todo vive hasta que el kernel limpie el tid.
unsafe fn start(
    tcb: *mut Tcb,
    stack: *mut u8,
    stack_size: usize,
    entry: extern "C" fn(*mut u8) -> !,
    arg: *mut u8,
) -> Result<u32> {
    let tid_ptr = unsafe { (*tcb).tid.as_ptr() } as u64;
    let mut args = clone_args {
        flags: (CLONE_VM
            | CLONE_FS
            | CLONE_FILES
            | CLONE_SIGHAND
            | CLONE_THREAD
            | CLONE_SYSVSEM
            | CLONE_SETTLS
            | CLONE_PARENT_SETTID
            | CLONE_CHILD_CLEARTID) as u64,
        pidfd: 0,
        child_tid: tid_ptr,
        parent_tid: tid_ptr,
        exit_signal: 0,
        stack: stack as u64,
        stack_size: stack_size as u64,
        tls: tcb as u64,
        set_tid: 0,
        set_tid_size: 0,
        cgroup: 0,
    };
    check(unsafe { clone3_thread(&mut args, entry, arg) }).map(|t| t as u32)
}

/// Espera a que el kernel limpie `tid`: el thread terminó y ya no usa su pila ni su TLS.
fn wait_tid(tid: &AtomicU32) {
    loop {
        let t = tid.load(Ordering::Acquire);
        if t == 0 {
            return;
        }
        // FUTEX_WAIT compartido, no privado: al limpiar el tid el kernel despierta con un
        // FUTEX_WAKE sin FUTEX_PRIVATE_FLAG (kernel/fork.c, mm_release), y en memoria anónima
        // la clave privada y la compartida son distintas: con la privada el join no despierta
        // nunca (medido: el PoC se colgaba).
        unsafe {
            raw::futex(
                tid.as_ptr(),
                FUTEX_WAIT as i32,
                t,
                core::ptr::null(),
                core::ptr::null_mut(),
                0,
            );
        }
    }
}

// ── La puerta de C ──

/// Los estados de un [`RawThread`]. Quien pierde el `compare_exchange` sabe qué hizo el otro.
const JOINABLE: u32 = 0;
/// Lo soltaron: al terminar desmapea su propia región.
const DETACHED: u32 = 1;
/// Terminó (o está terminando) sin que lo soltaran: desmapea quien haga join o detach.
const EXITING: u32 = 2;

/// Un thread con entrada de C. Vive en la región del thread, arriba de su Tcb.
#[repr(C)]
pub struct RawThread {
    /// [`RAW_MAGIC`]: así la libc reconoce el handle.
    magic: u64,
    tcb: *mut Tcb,
    f: extern "C" fn(*mut c_void) -> *mut c_void,
    arg: *mut c_void,
    ret: *mut c_void,
    state: AtomicU32,
    /// La región entera, para desmapearla. Con pila ajena no la incluye.
    map: *mut u8,
    map_len: usize,
    stack: *mut u8,
    stack_size: usize,
    guard_size: usize,
}

/// "MIDTHRD!" en ASCII, la primera palabra de un [`RawThread`].
pub const RAW_MAGIC: u64 = u64::from_be_bytes(*b"MIDTHRD!");

/// Con qué crear un [`RawThread`].
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RawAttr {
    /// La pila de quien llama (su dirección más baja), o nulo para que la ponga `spawn_raw`.
    pub stack: *mut c_void,
    pub stack_size: usize,
    /// Bytes de guarda debajo de la pila, además de `stack_size`. Con pila ajena no se usa.
    pub guard_size: usize,
    /// Distinto de 0: nace soltado.
    pub detached: i32,
}

/// Dónde está la pila de un thread de C.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RawInfo {
    pub attr: RawAttr,
    /// 0 si ya terminó.
    pub tid: u32,
}

/// Lo que cabe en el espacio de usuario de x86_64 (47 bits): un tamaño mayor es un error, y deja sin desborde las
/// cuentas de abajo.
const MAX_STACK: usize = 1 << 47;

/// Lanza un thread que corre `f(arg)`. El handle se escribe en `out` antes de que el thread arranque.
///
/// # Safety
/// `out` se puede escribir. Si `attr.stack` no es nulo, esa pila es sólo del thread hasta que termine.
pub unsafe fn spawn_raw(
    out: *mut *mut RawThread,
    attr: &RawAttr,
    f: extern "C" fn(*mut c_void) -> *mut c_void,
    arg: *mut c_void,
) -> Result<()> {
    if !fs_ready() || attr.stack_size == 0 || attr.stack_size > MAX_STACK || attr.guard_size > MAX_STACK {
        return Err(errno(EINVAL));
    }
    check_guest_once();
    let own = attr.stack.is_null();
    let guard = if own { attr.guard_size.next_multiple_of(PAGE) } else { 0 };
    let stack_size = if own {
        attr.stack_size.next_multiple_of(PAGE)
    } else {
        attr.stack_size
    };
    let tls_start = if own { guard + stack_size } else { 0 };
    let tp_off = (tls_start + tls_span()).next_multiple_of(tp_align());
    let raw_off = (tp_off + core::mem::size_of::<Tcb>()).next_multiple_of(core::mem::align_of::<RawThread>());

    let map = Mapping::anon(
        raw_off + core::mem::size_of::<RawThread>(),
        if own { MAP_STACK } else { 0 },
    )?;
    if guard != 0 {
        map.protect(0, guard, PROT_NONE)?;
    }
    let base = map.as_ptr();
    let stack = if own {
        unsafe { base.add(guard) }
    } else {
        attr.stack as *mut u8
    };
    // El tope, alineado a 16 como pide `clone3_thread`. Una pila propia ya termina en una página.
    let usable = ((stack as usize + stack_size) & !15).saturating_sub(stack as usize);
    if usable == 0 {
        return Err(errno(EINVAL));
    }
    unsafe {
        let tcb = setup_tls(base.add(tp_off), current_canary());
        let r = base.add(raw_off) as *mut RawThread;
        r.write(RawThread {
            magic: RAW_MAGIC,
            tcb,
            f,
            arg,
            ret: core::ptr::null_mut(),
            state: AtomicU32::new(if attr.detached != 0 { DETACHED } else { JOINABLE }),
            map: base,
            map_len: map.len(),
            stack,
            stack_size,
            guard_size: guard,
        });
        (*tcb).raw = r;
        *out = r;
        start(tcb, stack, usable, raw_entry, r as *mut u8)?;
    }
    // Desde acá la región es del thread: si nació soltado, puede que ya no exista.
    map.leak();
    Ok(())
}

extern "C" fn raw_entry(r: *mut u8) -> ! {
    let r = r as *mut RawThread;
    unsafe {
        let ret = ((*r).f)((*r).arg);
        exit_raw(ret)
    }
}

/// El [`RawThread`] actual, o nulo si a este thread no lo creó [`spawn_raw`].
pub fn current_raw_thread() -> *mut RawThread {
    if !fs_ready() {
        return core::ptr::null_mut();
    }
    let t = current();
    unsafe {
        if (*t).magic == TCB_MAGIC {
            (*t).raw
        } else {
            core::ptr::null_mut()
        }
    }
}

/// Termina el thread actual con `ret`, desde cualquier profundidad de su pila.
///
/// # Safety
/// El thread lo creó [`spawn_raw`] (si no, aborta), y lo que quede en su pila no necesita correr nada al irse.
pub unsafe fn exit_raw(ret: *mut c_void) -> ! {
    let r = current_raw_thread();
    if r.is_null() {
        die(b"midlanx-core: exit_raw en un thread que no creo spawn_raw\n");
    }
    unsafe { (*r).ret = ret };
    finish_current()
}

/// Espera a que `r` termine, libera su región y devuelve lo que devolvió. `EDEADLK` si es el thread actual y `EINVAL`
/// si está soltado.
///
/// # Safety
/// `r` lo dio [`spawn_raw`], nadie más le hizo join y no se usa después de un `Ok`.
pub unsafe fn join_raw(r: *mut RawThread) -> Result<*mut c_void> {
    if r == current_raw_thread() {
        return Err(errno(EDEADLK));
    }
    unsafe {
        if (*r).state.load(Ordering::Acquire) == DETACHED {
            return Err(errno(EINVAL));
        }
        wait_tid(&(*(*r).tcb).tid);
        let ret = (*r).ret;
        check(raw::munmap((*r).map as u64, (*r).map_len as u64))?;
        Ok(ret)
    }
}

/// Suelta `r`: su región se libera sola cuando termine. `EINVAL` si ya estaba soltado.
///
/// # Safety
/// `r` lo dio [`spawn_raw`], nadie le hizo join y no se usa después.
pub unsafe fn detach_raw(r: *mut RawThread) -> Result<()> {
    unsafe {
        match (*r)
            .state
            .compare_exchange(JOINABLE, DETACHED, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Ok(()),
            // Ya terminó, o le falta sólo la última syscall: la región queda para quien llama.
            Err(EXITING) => join_raw(r).map(|_| ()),
            Err(_) => Err(errno(EINVAL)),
        }
    }
}

/// La pila, la guarda, si está soltado y el tid de `r`.
///
/// # Safety
/// `r` lo dio [`spawn_raw`] y sigue vivo.
pub unsafe fn info_raw(r: *const RawThread) -> RawInfo {
    unsafe {
        RawInfo {
            attr: RawAttr {
                stack: (*r).stack as *mut c_void,
                stack_size: (*r).stack_size,
                guard_size: (*r).guard_size,
                detached: ((*r).state.load(Ordering::Acquire) == DETACHED) as i32,
            },
            tid: (*(*r).tcb).tid.load(Ordering::Acquire),
        }
    }
}

/// En el hijo de un `fork`: el thread es otro para el kernel, y su Tcb tiene el tid del padre.
pub fn fork_child() {
    // Not in midland-uapi.
    const SET_TID_ADDRESS: usize = 218;
    if !fs_ready() {
        return;
    }
    let t = current();
    unsafe {
        if (*t).magic == TCB_MAGIC {
            (*t).tid.store(raw::gettid() as u32, Ordering::Relaxed);
            // The kernel forgets the address on fork, and a join waits for it to be cleared.
            midland_uapi::arch::syscall1(SET_TID_ADDRESS, (*t).tid.as_ptr() as usize);
        }
    }
}

pub struct Builder {
    stack_size: usize,
}

impl Default for Builder {
    fn default() -> Builder {
        Builder::new()
    }
}

impl Builder {
    /// Pila de 2 MiB por omisión (la misma que `std::thread`), más una página de guarda.
    pub const fn new() -> Builder {
        Builder { stack_size: 2 << 20 }
    }

    pub const fn stack_size(mut self, n: usize) -> Builder {
        self.stack_size = n;
        self
    }

    pub fn spawn<F, T>(self, f: F) -> Result<JoinHandle<T>>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        if !fs_ready() {
            return Err(errno(EINVAL)); // ni init_main ni una libc pusieron %fs
        }
        check_guest_once();
        let stack = self.stack_size.next_multiple_of(PAGE);
        let align = tp_align().max(core::mem::align_of::<Packet<F, T>>());
        let tls_start = PAGE + stack;
        let tp_off = (tls_start + tls_span()).next_multiple_of(align);
        let packet_off = (tp_off + core::mem::size_of::<Tcb>()).next_multiple_of(core::mem::align_of::<Packet<F, T>>());
        let len = packet_off + core::mem::size_of::<Packet<F, T>>();

        let map = Mapping::anon(len, MAP_STACK)?;
        map.protect(0, PAGE, PROT_NONE)?;
        let base = map.as_ptr();
        let tcb = unsafe { setup_tls(base.add(tp_off), current_canary()) };
        let packet = unsafe { base.add(packet_off) as *mut Packet<F, T> };
        unsafe {
            packet.write(Packet {
                f: Some(f),
                result: None,
            })
        };

        let tid = unsafe { start(tcb, base.add(PAGE), stack, entry::<F, T>, packet as *mut u8) }.inspect_err(|_| {
            // El hijo no existe: soltar la closure acá.
            unsafe { core::ptr::drop_in_place(packet) }
        })?;
        Ok(JoinHandle {
            map: Some(map),
            tcb,
            tid,
            result: unsafe { &raw mut (*packet).result },
            _t: PhantomData,
        })
    }
}

/// Lanza un thread con la pila por omisión.
pub fn spawn<F, T>(f: F) -> Result<JoinHandle<T>>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    Builder::new().spawn(f)
}

/// Dueño de un thread en marcha. `join` espera y devuelve el resultado; soltarlo sin `join`
/// también espera (no hay threads sueltos: la región no se puede desmapear antes).
pub struct JoinHandle<T> {
    map: Option<Mapping>,
    tcb: *mut Tcb,
    tid: u32,
    result: *mut Option<T>,
    _t: PhantomData<T>,
}

unsafe impl<T: Send> Send for JoinHandle<T> {}

impl<T> JoinHandle<T> {
    /// El tid que dio `clone3` (el de `Tcb::tid` pasa a 0 cuando el thread termina).
    pub fn tid(&self) -> u32 {
        self.tid
    }

    fn wait(&self) {
        wait_tid(unsafe { &(*self.tcb).tid });
    }

    pub fn join(mut self) -> T {
        self.wait();
        let r = unsafe { (*self.result).take() };
        drop(self.map.take()); // munmap: pila, TLS, Tcb y Packet
        core::mem::forget(self);
        // El thread terminó con su closure entera: si no hay resultado, el hijo murió antes.
        r.expect("thread: terminó sin resultado")
    }
}

impl<T> Drop for JoinHandle<T> {
    fn drop(&mut self) {
        self.wait();
        unsafe { drop((*self.result).take()) };
    }
}
