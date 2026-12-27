//! Le rôle d'un nœud, lu dans la seule forme du graphe.
//!
//! Quatorze degrés, en logarithme : ceux du nœud (sortant, entrant), leur moyenne chez les nœuds
//! qu'il désigne et chez ceux qui le désignent, puis la moyenne de ces moyennes. Ni étiquette, ni
//! propriété, ni type de relation : deux nœuds de contenus différents ont le même rôle s'ils sont
//! reliés de la même façon à des nœuds reliés de la même façon.
//!
//! Mesuré sur un graphe de 3,8 millions de nœuds reliés et 6 millions de relations (#296), par
//! `examples/mesure_roles.rs` : parmi les dix nœuds de rôle le plus proche, la part de ceux qui
//! portent la même étiquette, en moyenne sur 40 étiquettes.
//!
//! | descripteur | part |
//! |---|---:|
//! | au hasard | 0,03 |
//! | noyau de chaleur, trois échelles (avant) | 0,15 |
//! | noyau de chaleur du laplacien magnétique, q = 1/4 | 0,23 |
//! | degrés du nœud | 0,19 |
//! | degrés du nœud et de ses voisins | 0,67 |
//! | ces quatorze degrés | 0,81 |

use crate::geometric::CsrAdjacency;

/// Les quatorze degrés d'un nœud, `ln(1 + d)` par seizièmes : un octet va jusqu'à 8 millions de voisins.
pub type Role = [u8; 14];

/// Seizièmes par unité de logarithme.
const PAS: f32 = 16.0;

/// Les relations du graphe, une par couple : deux relations de même sens entre deux nœuds n'en
/// font qu'une, et une boucle n'en est pas une.
struct Liens {
    debuts: Vec<u32>,
    cibles: Vec<u32>,
}

impl Liens {
    fn lire(csr: &CsrAdjacency) -> Self {
        let places = csr.slot_high_water as usize;
        let mut debuts = Vec::with_capacity(places + 1);
        let mut cibles = Vec::with_capacity(csr.edges.len());
        let mut ligne: Vec<u32> = Vec::new();
        for (u, bornes) in csr.row_offsets.windows(2).enumerate() {
            debuts.push(cibles.len() as u32);
            let voisins = &csr.edges[bornes[0] as usize..bornes[1] as usize];
            ligne.clear();
            ligne.extend((voisins.iter()).filter_map(|&(v, _)| {
                (v != 0 && v as usize != u && (v as usize) < places).then_some(v)
            }));
            ligne.sort_unstable();
            ligne.dedup();
            cibles.extend_from_slice(&ligne);
        }
        debuts.push(cibles.len() as u32);
        Self { debuts, cibles }
    }

    fn pour_chacun(&self, mut f: impl FnMut(usize, usize)) {
        for (u, bornes) in self.debuts.windows(2).enumerate() {
            for &v in &self.cibles[bornes[0] as usize..bornes[1] as usize] {
                f(u, v as usize);
            }
        }
    }

    /// Pour chaque nœud, le nombre de ceux qu'il désigne, puis de ceux qui le désignent.
    fn degres(&self) -> Vec<f32> {
        let mut degres = vec![0.0; 2 * (self.debuts.len() - 1)];
        self.pour_chacun(|u, v| {
            degres[2 * u] += 1.0;
            degres[2 * v + 1] += 1.0;
        });
        degres
    }

    /// Pour chaque nœud, la moyenne des `k` valeurs de ceux qu'il désigne, puis de celles de
    /// ceux qui le désignent. Zéro où il n'y en a pas.
    fn moyennes(&self, degres: &[f32], valeurs: &[f32], k: usize) -> Vec<f32> {
        let mut moyennes = vec![0.0; 2 * valeurs.len()];
        self.pour_chacun(|u, v| {
            for i in 0..k {
                moyennes[2 * k * u + i] += valeurs[k * v + i];
                moyennes[2 * k * v + k + i] += valeurs[k * u + i];
            }
        });
        for (cote, degre) in moyennes.chunks_exact_mut(k).zip(degres) {
            for valeur in cote {
                *valeur /= degre.max(1.0);
            }
        }
        moyennes
    }
}

/// Le rôle de chaque nœud, à sa place. Trois parcours des relations, sans hasard : un même graphe
/// rend toujours les mêmes.
#[must_use]
pub fn roles(csr: &CsrAdjacency) -> Vec<Role> {
    let liens = Liens::lire(csr);
    let degres = liens.degres();
    let siens: Vec<f32> = degres.iter().map(|d| d.ln_1p()).collect();
    let voisins = liens.moyennes(&degres, &siens, 2);
    let au_dela = liens.moyennes(&degres, &voisins, 4);
    let siens = siens.as_chunks::<2>().0.iter();
    let voisins = voisins.as_chunks::<4>().0.iter();
    let au_dela = au_dela.as_chunks::<8>().0.iter();
    (siens.zip(voisins).zip(au_dela))
        .map(|((siens, voisins), au_dela)| {
            let mut role = Role::default();
            let valeurs = siens.iter().chain(voisins).chain(au_dela);
            for (octet, valeur) in role.iter_mut().zip(valeurs) {
                // Une valeur de plus de 255 seizièmes s'arrête à 255.
                *octet = (valeur * PAS).round() as u8;
            }
            role
        })
        .collect()
}

/// L'écart entre deux rôles, en unités de logarithme : 0 pour un même rôle.
#[must_use]
pub fn distance(a: &Role, b: &Role) -> f32 {
    let carres = |(a, b): (&u8, &u8)| u32::from(a.abs_diff(*b)).pow(2);
    (a.iter().zip(b).map(carres).sum::<u32>() as f32).sqrt() / PAS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graphe(places: u32, relations: &[(u32, u32)]) -> CsrAdjacency {
        let mut row_offsets = vec![0];
        let mut edges = Vec::new();
        for u in 0..places {
            edges.extend(relations.iter().filter(|r| r.0 == u).map(|r| (r.1, 0)));
            row_offsets.push(edges.len() as u32);
        }
        CsrAdjacency {
            row_offsets,
            edges,
            slot_high_water: places,
        }
    }

    /// Une étoile de `feuilles`, son centre en `centre`.
    fn etoile(centre: u32, feuilles: u32) -> Vec<(u32, u32)> {
        (1..=feuilles).map(|f| (centre, centre + f)).collect()
    }

    #[test]
    fn deux_formes_egales_ont_les_memes_roles() {
        let r = roles(&graphe(12, &[etoile(1, 4), etoile(6, 4)].concat()));
        assert_eq!(r[1], r[6]);
        assert_eq!(distance(&r[1], &r[6]), 0.0);
        assert!((3..=5).chain(7..=10).all(|f| r[f] == r[2]));
        assert!(distance(&r[1], &r[2]) > 1.0);
        assert_eq!(r[11], Role::default(), "sans relation");
    }

    /// Le noyau de chaleur ne les séparait pas : il ne voit pas l'échelle du degré.
    #[test]
    fn le_centre_de_huit_feuilles_n_a_pas_le_role_de_celui_de_deux_cents() {
        let r = roles(&graphe(220, &[etoile(1, 8), etoile(10, 200)].concat()));
        assert!(distance(&r[1], &r[10]) > 2.0);
        assert!(distance(&r[2], &r[11]) > 2.0, "ni leurs feuilles");
    }

    /// Le noyau de chaleur ne voyait pas le sens.
    #[test]
    fn le_sens_des_relations_compte() {
        let entrante: Vec<_> = etoile(6, 4).iter().map(|&(a, b)| (b, a)).collect();
        let r = roles(&graphe(11, &[etoile(1, 4), entrante].concat()));
        assert!(distance(&r[1], &r[6]) > 1.0);
        assert!(distance(&r[2], &r[7]) > 0.5);
    }

    /// Deux sauts plus loin : a → b → c, où c a zéro ou quatre autres voisins.
    #[test]
    fn ce_qui_est_a_deux_sauts_compte() {
        let r = roles(&graphe(
            12,
            &[vec![(1, 2), (2, 3), (4, 5), (5, 6)], etoile(6, 4)].concat(),
        ));
        assert_eq!(r[1][..6], r[4][..6]);
        assert!(distance(&r[1], &r[4]) > 0.5);
    }

    #[test]
    fn une_relation_repetee_une_boucle_et_un_bout_absent_ne_comptent_pas() {
        let simple = roles(&graphe(4, &[(1, 2), (1, 3)]));
        assert_eq!(
            roles(&graphe(
                4,
                &[(1, 2), (1, 2), (1, 1), (1, 9), (1, 0), (1, 3)]
            )),
            simple
        );
    }

    #[test]
    fn un_graphe_vide_n_a_pas_de_roles() {
        assert!(roles(&graphe(0, &[])).is_empty());
    }
}
