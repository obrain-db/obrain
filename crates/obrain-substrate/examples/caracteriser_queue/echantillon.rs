//! Choix des nœuds requêtes : couverture SYSTÉMATIQUE de toute la séquence éligible.
//!
//! Règle : avec `m = min(k, N)`, la i-ème position retenue est `floor(i * N / m)`
//! (extrémité gauche de la i-ème strate), `i = 0..m`, dans l'ordre d'itération existant.
//! C'est une couverture déterministe du cadre, PAS un tirage aléatoire uniforme ni un
//! échantillon représentatif ; des cohortes mesurées avec l'ancienne règle peuvent différer.
//! Quand `m` divise `N`, les positions sont celles de l'ancien pas entier `N / m`.

/// Refuse une demande nulle, AVANT toute ouverture de la base.
pub(super) fn valider_demande(k: usize) -> Result<(), String> {
    if k == 0 {
        Err("le nombre de requêtes doit être >= 1 (0 refusé avant ouverture de la base)".into())
    } else {
        Ok(())
    }
}

/// Itérateur O(m), sans allocation ; arithmétique en u128 (i*N < 2^128 pour tout usize).
pub(super) struct Positions {
    n: u128,
    m: u128,
    i: u128,
}

pub(super) fn positions(n: usize, k: usize) -> Positions {
    Positions {
        n: n as u128,
        m: n.min(k) as u128,
        i: 0,
    }
}

impl Iterator for Positions {
    type Item = usize;
    fn next(&mut self) -> Option<usize> {
        if self.i >= self.m {
            return None;
        }
        let p = self.i * self.n / self.m; // < n <= usize::MAX
        self.i += 1;
        Some(p as usize)
    }
    // Jump to a stratum without walking the intervening positions. In
    // particular, boundary checks must also be bounded in debug builds.
    fn nth(&mut self, n: usize) -> Option<usize> {
        self.i += (n as u128).min(self.m - self.i);
        self.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let r = (self.m - self.i) as usize; // m <= usize::MAX
        (r, Some(r))
    }
}

/// Sélection des éléments de `tous` aux positions systématiques : aucune lecture
/// supplémentaire, aucun tri et aucune copie intermédiaire de la liste des ids.
pub(super) fn choisir<T: Copy>(
    tous: &[T],
    k: usize,
) -> Result<impl Iterator<Item = T> + '_, String> {
    valider_demande(k)?;
    Ok(positions(tous.len(), k).map(|p| tous[p]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Oracle indépendant : plus grand p tel que p*m <= j*n (recherche linéaire, sans division).
    fn oracle(n: u128, m: u128) -> Vec<u128> {
        (0..m)
            .map(|j| {
                let mut p = 0u128;
                while (p + 1) * m <= j * n {
                    p += 1;
                }
                p
            })
            .collect()
    }

    #[test]
    fn contre_exemple_999_500() {
        let p: Vec<usize> = positions(999, 500).collect();
        assert_eq!(p.len(), 500);
        assert!(p.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(p[0], 0);
        // ancienne règle : pas=1, positions 0..499 ; dernière position corrigée dans la dernière strate
        let ancien: Vec<usize> = (0..999).step_by(1).take(500).collect();
        assert_eq!(*ancien.last().unwrap(), 499);
        assert_eq!(*p.last().unwrap(), 499 * 999 / 500);
        assert_eq!(*p.last().unwrap(), 997);
        assert_ne!(p, ancien);
        // exactement un indice par strate j : floor(j*999/500) <= p < floor((j+1)*999/500) pour j<499 ; dernière: [997,999)
        for (j, &x) in p.iter().enumerate() {
            let lo = j * 999 / 500;
            let hi = if j + 1 < 500 {
                (j + 1) * 999 / 500
            } else {
                999
            };
            assert!(lo <= x && x < hi, "strate {j}");
        }
    }

    #[test]
    fn divisible_inchange() {
        for (n, k) in [
            (1000usize, 500usize),
            (999, 333),
            (10, 5),
            (12, 4),
            (7, 7),
            (8, 1),
        ] {
            let m = n.min(k);
            if n % m == 0 {
                let pas = (n / k).max(1);
                let ancien: Vec<usize> = (0..n).step_by(pas).take(k).collect();
                let nouveau: Vec<usize> = positions(n, k).collect();
                assert_eq!(nouveau, ancien, "n={n} k={k}");
            }
        }
    }

    #[test]
    fn semantique_bords() {
        assert!(valider_demande(0).is_err());
        assert!(valider_demande(1).is_ok());
        assert_eq!(positions(0, 5).count(), 0);
        assert_eq!(positions(5, 5).collect::<Vec<_>>(), [0, 1, 2, 3, 4]);
        assert_eq!(positions(5, 99).collect::<Vec<_>>(), [0, 1, 2, 3, 4]);
        assert_eq!(positions(1, 1).collect::<Vec<_>>(), [0]);
        assert_eq!(positions(1000, 1).collect::<Vec<_>>(), [0]);
        assert_eq!(positions(7, 3).collect::<Vec<_>>(), [0, 2, 4]);
        assert!(choisir::<u32>(&[1, 2], 0).is_err());
        assert_eq!(choisir::<u32>(&[], 3).unwrap().next(), None);
        assert_eq!(
            choisir(&[10u32, 20, 30], 1).unwrap().collect::<Vec<_>>(),
            [10]
        );
    }

    #[test]
    fn oracle_exhaustif_petits() {
        for n in 0u128..=60 {
            for k in 1u128..=70 {
                let m = n.min(k);
                let got: Vec<u128> = positions(n as usize, k as usize)
                    .map(|x| x as u128)
                    .collect();
                if n == 0 {
                    assert!(got.is_empty());
                    continue;
                }
                assert_eq!(got, oracle(n, m), "n={n} k={k}");
                assert_eq!(got.len() as u128, m);
                assert!(got.windows(2).all(|w| w[0] < w[1]));
                assert!(*got.last().unwrap() < n);
            }
        }
    }

    #[test]
    fn skipping_strata_respects_remaining_length() {
        let mut it = positions(17, 7);
        assert_eq!(it.nth(1), Some(2));
        assert_eq!(it.size_hint(), (5, Some(5)));
        assert_eq!(it.nth(2), Some(9));
        assert_eq!(it.next(), Some(12));
        assert_eq!(it.nth(usize::MAX), None);
        assert_eq!(it.size_hint(), (0, Some(0)));
        assert_eq!(it.next(), None);
    }

    #[test]
    fn bornes_entieres_sans_allocation() {
        let n = usize::MAX;
        let mut it = positions(n, 3);
        assert_eq!(it.size_hint(), (3, Some(3)));
        assert_eq!(it.next(), Some(0));
        assert_eq!(it.next(), Some((n as u128 / 3) as usize));
        assert_eq!(it.next(), Some((2 * n as u128 / 3) as usize));
        assert_eq!(it.next(), None);
        // m = N = usize::MAX : on ne consomme que les 3 premières et dernière positions
        let mut it = positions(n, n);
        assert_eq!(it.next(), Some(0));
        assert_eq!(it.next(), Some(1));
        let (lo, _) = it.size_hint();
        assert_eq!(lo, n - 2);
        // dernière strate pour grand N, k=2
        assert_eq!(positions(n, 2).collect::<Vec<_>>(), [0, n / 2]);
        // k = usize::MAX, N = 10 : tout, sans débordement
        assert_eq!(positions(10, usize::MAX).count(), 10);
        // dernier indice de (usize::MAX, usize::MAX-1)
        let mut it = positions(n, n - 1);
        assert_eq!(
            it.nth(n - 2),
            Some((((n - 2) as u128) * n as u128 / (n - 1) as u128) as usize)
        );
    }
}
