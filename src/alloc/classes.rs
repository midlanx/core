//! Las clases de tamaño: de 16 a 4096 B, con pasos de 16 hasta 128 y después ~25 % (como las de
//! TCMalloc, más pocas). Un span de 64 KiB tiene bloques de una sola clase, puestos a múltiplos de su
//! tamaño desde el comienzo del span: un bloque de una clase potencia de dos queda alineado a su tamaño.
//!
//! Doc 31: la clase sale de una tabla (como `SizeMap` de TCMalloc), no de recorrer `SIZES`, y el índice
//! de un bloque dentro de su span sale de multiplicar por el recíproco, no de dividir (medido: la
//! división del malloc costaba ~9 ciclos por par).

pub const SIZES: [u32; 28] = [
    16, 32, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 640, 768, 896, 1024, 1280, 1536, 1792,
    2048, 2560, 3072, 3584, 4096,
];
pub const NCLASSES: usize = SIZES.len();
pub const MAX_SMALL: usize = 4096;

/// La clase más chica que entra `n` (1 ≤ n ≤ 4096), recorriendo: sólo para armar las tablas.
const fn find(n: usize) -> u8 {
    let mut i = 0;
    while (SIZES[i] as usize) < n {
        i += 1;
    }
    i as u8
}
/// Hasta 1024 B, por pasos de 16: `PEQ[(n + 15) / 16]`.
const PEQ: [u8; 65] = {
    let mut t = [0u8; 65];
    let mut k = 0;
    while k < 65 {
        t[k] = find(if k == 0 { 1 } else { k * 16 });
        k += 1;
    }
    t
};
/// De 1025 a 4096 B, por pasos de 128: `GRA[(n + 127) / 128]`. Todas las clases de ese rango son
/// múltiplos de 128 (1280, 1536…), así que el paso no pierde ninguna.
const GRA: [u8; 33] = {
    let mut t = [0u8; 33];
    let mut k = 9;
    while k < 33 {
        t[k] = find(k * 128);
        k += 1;
    }
    t
};
const _: () = {
    // Las tablas dan lo mismo que recorrer, para todo n de 1 a 4096.
    let mut n = 1;
    while n <= MAX_SMALL {
        let t = if n <= 1024 {
            PEQ[n.div_ceil(16)]
        } else {
            GRA[n.div_ceil(128)]
        };
        assert!(t == find(n));
        n += 1;
    }
};

/// La clase de `n` bytes (n ≤ 4096), o None.
#[inline(always)]
pub fn class_of(n: usize) -> Option<usize> {
    if n <= 1024 {
        Some(PEQ[(n + 15) >> 4] as usize)
    } else if n <= MAX_SMALL {
        Some(GRA[(n + 127) >> 7] as usize)
    } else {
        None
    }
}

/// La clase más chica con tamaño ≥ n y múltiplo de `al` (al potencia de dos ≤ 4096): las potencias de
/// dos siempre sirven, así que existe.
pub fn class_aligned(n: usize, al: usize) -> Option<usize> {
    if n > MAX_SMALL || al > MAX_SMALL {
        return None;
    }
    SIZES
        .iter()
        .position(|&c| c as usize >= n.max(1) && (c as usize).is_multiple_of(al))
}

/// `RECIP[c] = ⌈2³² / SIZES[c]⌉`. Para `off < 2¹⁶` (dentro de un span), `(off · RECIP[c]) >> 32` es
/// exactamente `off / SIZES[c]`: con `d = SIZES[c]` y `e = RECIP[c] · d − 2³² ∈ [0, d)`, el producto es
/// `off/d + off·e/(d·2³²)`, y el segundo término es menor que `2¹⁶/2³² = 2⁻¹⁶`; la parte fraccionaria de
/// `off/d` es a lo sumo `1 − 1/d ≤ 1 − 2⁻¹²`, así que sumarle menos de `2⁻¹⁶` no cruza un entero.
pub const RECIP: [u64; NCLASSES] = {
    let mut t = [0u64; NCLASSES];
    let mut c = 0;
    while c < NCLASSES {
        t[c] = (1u64 << 32).div_ceil(SIZES[c] as u64);
        c += 1;
    }
    t
};
const _: () = {
    // La cuenta de arriba, verificada en los bordes de cada bloque (k·d − 1 y k·d), que es donde fallaría.
    let mut c = 0;
    while c < NCLASSES {
        let d = SIZES[c] as u64;
        let mut k = 1;
        while k * d <= 1 << 16 {
            let (a, b) = (k * d - 1, k * d);
            assert!((a * RECIP[c]) >> 32 == k - 1);
            assert!(b == 1 << 16 || (b * RECIP[c]) >> 32 == k);
            k += 1;
        }
        c += 1;
    }
};

/// El índice del bloque que empieza en `off` (o que contiene `off`) dentro de un span de la clase `c`.
#[inline(always)]
pub fn block_index(off: usize, c: usize) -> usize {
    ((off as u64 * RECIP[c]) >> 32) as usize
}
