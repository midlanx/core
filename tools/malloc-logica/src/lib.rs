//! La lógica pura del malloc de Midland, compilada para el host desde el mismo fuente que usa el allocator
//! (`src/alloc/{queue,runs}.rs`), para probarla con Miri y loom (RFC 0004 §6, paso 4).
//!
//! Lo que estas herramientas no pueden probar (las secciones de rseq en `asm!` y las syscalls) lo prueba
//! `malloc_midland` contra el kernel real.

#[path = "../../../src/alloc/queue.rs"]
pub mod queue;
#[path = "../../../src/alloc/runs.rs"]
pub mod runs;

#[cfg(all(test, not(loom)))]
#[allow(clippy::needless_range_loop)] // el índice es el número de span: con iteradores se lee peor
mod pruebas {
    use super::queue::Queue;
    use super::runs::{Meta, NONE, Runs, TAG_END, TAG_START};
    use std::sync::Arc;
    use std::sync::atomic::Ordering::Relaxed;

    // ── La cola ──

    #[test]
    fn cola_un_hilo() {
        let q: Queue<4> = Queue::new();
        assert_eq!(q.pop(), None);
        for v in 1..=4 {
            assert!(q.try_push(v));
        }
        assert!(!q.try_push(5), "llena: try_push tiene que dar false");
        for v in 1..=4 {
            assert_eq!(q.pop(), Some(v));
        }
        assert_eq!(q.pop(), None);
        // La vuelta: las casillas se reusan muchas veces.
        for v in 0..100 {
            assert!(q.try_push(v));
            assert_eq!(q.pop(), Some(v));
        }
    }

    #[test]
    fn cola_hilos() {
        let n = if cfg!(miri) { 50 } else { 20_000 };
        let q: Arc<Queue<64>> = Arc::new(Queue::new());
        let hs: Vec<_> = (0..4)
            .map(|t| {
                let q = q.clone();
                std::thread::spawn(move || {
                    for i in 0..n {
                        while !q.try_push(t * n + i + 1) {
                            std::thread::yield_now();
                        }
                    }
                })
            })
            .collect();
        let mut vistos = vec![false; 4 * n + 1];
        let mut k = 0;
        while k < 4 * n {
            if let Some(v) = q.pop() {
                assert!(!vistos[v], "el valor {v} salió dos veces");
                vistos[v] = true;
                k += 1;
            } else {
                std::thread::yield_now();
            }
        }
        for h in hs {
            h.join().unwrap();
        }
        assert!(vistos[1..].iter().all(|&x| x), "falta algún valor");
        assert_eq!(q.pop(), None);
    }

    /// `fork` con un productor a mitad de `try_push`: reservó la casilla y en el hijo no existe para publicarla.
    #[test]
    fn cola_despues_de_fork() {
        let armar = || {
            let q: Queue<8> = Queue::new();
            // Que las posiciones hayan dado la vuelta.
            for v in 0..20 {
                assert!(q.try_push(v));
                assert_eq!(q.pop(), Some(v));
            }
            assert!(q.try_push(1));
            q.reserve_unpublished();
            assert!(q.try_push(2));
            q
        };
        let q = armar();
        let mut v = Vec::new();
        assert_eq!(
            q.reset_after_fork(|x| v.push(x)),
            1,
            "la casilla sin publicar se saltea"
        );
        assert_eq!(v, [1, 2], "lo publicado sale todo, en orden");
        for v in 0..100 {
            assert!(q.try_push(v));
            assert_eq!(q.pop(), Some(v));
        }
        // El control: sin arreglarla, la cola queda detenida en la casilla que nadie va a publicar.
        let q = armar();
        assert_eq!(q.pop(), Some(1));
        assert_eq!(q.pop(), None, "el 2 está atrás y no sale nunca");
    }

    // ── Las corridas de la arena, contra un modelo ──

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    /// Las invariantes: las listas y la máscara son coherentes, cada corrida tiene sus etiquetas, las
    /// corridas libres son exactamente los spans libres del modelo, y no hay dos libres vecinas.
    fn verificar(r: &Runs, m: &[Meta], usado: &[bool]) {
        let bump = r.bump();
        let mut libre = vec![false; bump];
        let mut corridas: Vec<(usize, usize)> = Vec::new();
        r.for_each(m, |s| {
            let len = m[s].count.load(Relaxed) as usize;
            assert!(
                len >= 1 && s + len <= bump,
                "corrida {s}+{len} fuera de la arena ({bump})"
            );
            assert!(
                m[s].tag.load(Relaxed) & TAG_START != 0,
                "la corrida {s} no tiene TAG_START"
            );
            let e = s + len - 1;
            assert!(
                m[e].tag.load(Relaxed) & TAG_END != 0,
                "la corrida {s} no tiene TAG_END en {e}"
            );
            assert_eq!(
                m[e].count.load(Relaxed) as usize,
                len,
                "el largo del final de {s} no coincide"
            );
            let next = m[s].next.load(Relaxed);
            if next != NONE {
                assert_eq!(
                    m[next as usize].prev.load(Relaxed) as usize,
                    s,
                    "lista doble rota en {s}"
                );
            }
            for k in s..s + len {
                assert!(!libre[k], "el span {k} está en dos corridas");
                libre[k] = true;
            }
            corridas.push((s, len));
            true
        });
        for k in 0..bump {
            assert_eq!(
                libre[k], !usado[k],
                "el span {k}: libre en las corridas = {}, usado en el modelo = {}",
                libre[k], usado[k]
            );
        }
        corridas.sort();
        for w in corridas.windows(2) {
            assert!(
                w[0].0 + w[0].1 < w[1].0,
                "dos corridas libres vecinas sin juntar: {:?} y {:?}",
                w[0],
                w[1]
            );
        }
    }

    /// El control: si una etiqueta de borde se rompe, `verificar` lo tiene que ver.
    #[test]
    #[should_panic(expected = "TAG_END")]
    fn control_etiqueta_rota() {
        let m: Vec<Meta> = (0..64).map(|_| Meta::new()).collect();
        let r = Runs::new(64);
        let a = r.take(&m, 5).unwrap();
        let _b = r.take(&m, 3).unwrap();
        r.give(&m, a, 5, 0);
        m[a + 4].tag.store(0, Relaxed); // se rompe el final de la corrida libre
        let mut usado = vec![false; r.bump()];
        for k in 5..8 {
            usado[k] = true;
        }
        verificar(&r, &m, &usado);
    }

    /// El control: dos corridas libres vecinas sin juntar se detectan.
    #[test]
    #[should_panic(expected = "vecinas sin juntar")]
    fn control_vecinas_sin_juntar() {
        let m: Vec<Meta> = (0..64).map(|_| Meta::new()).collect();
        let r = Runs::new(64);
        let a = r.take(&m, 4).unwrap();
        let b = r.take(&m, 4).unwrap();
        let _c = r.take(&m, 2).unwrap();
        // Se insertan a mano, sin `give` (que las juntaría).
        r.insert(&m, a, 4);
        r.insert(&m, b, 4);
        let mut usado = vec![false; r.bump()];
        for k in 8..10 {
            usado[k] = true;
        }
        verificar(&r, &m, &usado);
    }

    #[test]
    fn corridas_contra_modelo() {
        const LIMIT: usize = 4096;
        let m: Vec<Meta> = (0..LIMIT).map(|_| Meta::new()).collect();
        let r = Runs::new(LIMIT);
        let mut usado = vec![false; LIMIT];
        let mut vivos: Vec<(usize, usize)> = Vec::new();
        let mut rng = Rng(0x1d872b41);
        let ops = if cfg!(miri) { 300 } else { 200_000 };
        for i in 0..ops {
            if vivos.len() < 60 && rng.next().is_multiple_of(2) {
                let n = 1 + (rng.next() % if rng.next().is_multiple_of(8) { 120 } else { 16 }) as usize;
                if let Some(s) = r.take(&m, n) {
                    for k in s..s + n {
                        assert!(!usado[k], "take({n}) dio {s}: el span {k} ya estaba usado");
                        usado[k] = true;
                    }
                    vivos.push((s, n));
                }
            } else if !vivos.is_empty() {
                let (s, n) = vivos.swap_remove((rng.next() % vivos.len() as u64) as usize);
                for k in s..s + n {
                    usado[k] = false;
                }
                r.give(&m, s, n, i as u32);
            }
            if cfg!(miri) || i % 97 == 0 {
                verificar(
                    &r,
                    &m,
                    &usado[..r.bump().max(1)]
                        .to_vec()
                        .iter()
                        .chain(std::iter::repeat(&false))
                        .take(r.bump())
                        .copied()
                        .collect::<Vec<_>>(),
                );
            }
        }
        for (s, n) in vivos.drain(..) {
            for k in s..s + n {
                usado[k] = false;
            }
            r.give(&m, s, n, 0);
        }
        // Con todo devuelto, una sola corrida libre: la arena entera usada hasta `bump`.
        let mut n = 0;
        r.for_each(&m, |_| {
            n += 1;
            true
        });
        assert_eq!(
            n, 1,
            "con todo devuelto tiene que quedar una sola corrida (quedaron {n})"
        );
        assert!(r.bump() < LIMIT, "la arena se llenó: no reusa");
    }
}

#[cfg(all(test, loom))]
mod loom_pruebas {
    use super::queue::Queue;
    use loom::sync::Arc;

    /// Dos productores y el dueño: en TODAS las intercalaciones, cada valor sale exactamente una vez.
    #[test]
    fn cola_dos_productores() {
        loom::model(|| {
            let q: Arc<Queue<4>> = Arc::new(Queue::new());
            let hs: Vec<_> = (0..2)
                .map(|t| {
                    let q = q.clone();
                    loom::thread::spawn(move || assert!(q.try_push(t + 1)))
                })
                .collect();
            for h in hs {
                h.join().unwrap();
            }
            let mut vistos = [false; 3];
            while let Some(v) = q.pop() {
                assert!(!vistos[v], "el valor {v} salió dos veces");
                vistos[v] = true;
            }
            assert!(vistos[1] && vistos[2], "se perdió un valor: {vistos:?}");
        });
    }

    /// El control de loom: una cola con un error a propósito (el productor publica la casilla ANTES de
    /// escribir el valor). loom tiene que encontrar la intercalación en que el dueño lee el valor viejo.
    #[test]
    #[should_panic(expected = "valor sin escribir")]
    fn control_cola_rota() {
        use loom::sync::atomic::{AtomicUsize, Ordering::*};
        loom::model(|| {
            let seq = Arc::new(AtomicUsize::new(0));
            let val = Arc::new(AtomicUsize::new(0));
            let (s2, v2) = (seq.clone(), val.clone());
            let p = loom::thread::spawn(move || {
                s2.store(1, Release); // el error: publica primero
                v2.store(42, Relaxed);
            });
            if seq.load(Acquire) == 1 {
                assert_eq!(val.load(Relaxed), 42, "valor sin escribir");
            }
            p.join().unwrap();
        });
    }

    /// La cola llena: el productor que no entra recibe `false` (y aplica el bloque él mismo); los que
    /// entraron salen exactamente una vez, con el dueño desencolando al mismo tiempo.
    #[test]
    fn cola_llena_y_dueno_a_la_vez() {
        loom::model(|| {
            let q: Arc<Queue<2>> = Arc::new(Queue::new());
            assert!(q.try_push(10));
            let q2 = q.clone();
            let p = loom::thread::spawn(move || {
                let a = q2.try_push(20);
                let b = q2.try_push(30);
                (a, b)
            });
            let mut salieron = Vec::new();
            if let Some(v) = q.pop() {
                salieron.push(v);
            }
            let (a, b) = p.join().unwrap();
            while let Some(v) = q.pop() {
                salieron.push(v);
            }
            salieron.sort();
            let mut esperado = vec![10];
            if a {
                esperado.push(20);
            }
            if b {
                esperado.push(30);
            }
            esperado.sort();
            assert_eq!(salieron, esperado, "lo que entró (a={a}, b={b}) no es lo que salió");
        });
    }
}
