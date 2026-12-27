//! Ce qu'une lecture retient d'une ligne à l'autre.
//!
//! Des millions de chemins passent par quelques milliers de nœuds, et chaque ligne relisait
//! leurs propriétés : la même étiquette de statut, un million de fois. Une requête qui n'écrit
//! pas peut garder ce qu'elle a lu.

use std::cell::Cell;
use std::hash::Hash;

use obrain_common::types::Value;
use obrain_common::utils::hash::FxHashMap;

/// Au-delà, on ne retient plus rien de neuf : quelques mégaoctets par propriété.
const PLAFOND: usize = 65_536;
/// Une chaîne plus longue ne se retient pas : la garder coûterait plus que la relire.
const CHAINE_MAX: usize = 256;

thread_local! {
    static RESSERVIES: Cell<u64> = const { Cell::new(0) };
}

/// Lectures que les requêtes finies sur ce fil n'ont pas refaites. Observabilité des essais :
/// monotone, comparer deux relevés.
pub fn lectures_resservies() -> u64 {
    RESSERVIES.with(Cell::get)
}

/// Des valeurs déjà lues, par entité.
///
/// Rien à régler : plein sans avoir resservi, il se vide et se tait. Un balayage qui ne revoit
/// jamais un nœud ne paie donc que ses 65 536 premières lignes.
pub(super) struct Retenues<K, V> {
    valeurs: FxHashMap<K, V>,
    demandes: usize,
    servies: usize,
    eteintes: bool,
}

impl<K, V> Default for Retenues<K, V> {
    fn default() -> Self {
        Self {
            valeurs: FxHashMap::default(),
            demandes: 0,
            servies: 0,
            eteintes: false,
        }
    }
}

impl<K, V> Drop for Retenues<K, V> {
    fn drop(&mut self) {
        // Un opérateur peut mourir avec son fil.
        let _ = RESSERVIES.try_with(|c| c.set(c.get() + self.servies as u64));
    }
}

impl<K: Copy + Eq + Hash, V: Clone> Retenues<K, V> {
    /// Ce qui a été lu pour `cle`, `None` si rien ne l'a été.
    pub(super) fn deja_lu(&mut self, cle: K) -> Option<V> {
        if self.eteintes {
            return None;
        }
        self.demandes += 1;
        let lu = self.valeurs.get(&cle).cloned();
        self.servies += usize::from(lu.is_some());
        lu
    }

    pub(super) fn retenir(&mut self, cle: K, valeur: V) {
        if self.eteintes {
            return;
        }
        if self.valeurs.len() < PLAFOND {
            self.valeurs.insert(cle, valeur);
        } else if self.servies < self.demandes / 2 {
            self.eteintes = true;
            self.valeurs = FxHashMap::default();
        }
    }

    /// `cle`, lue au besoin par `lire`. `garder` dit si la valeur lue vaut d'être retenue.
    pub(super) fn obtenir(
        &mut self,
        cle: K,
        lire: impl FnOnce() -> V,
        garder: impl FnOnce(&V) -> bool,
    ) -> V {
        if let Some(lu) = self.deja_lu(cle) {
            return lu;
        }
        let valeur = lire();
        if garder(&valeur) {
            self.retenir(cle, valeur.clone());
        }
        valeur
    }
}

/// Une valeur de propriété vaut-elle d'être retenue ? Une valeur longue, non.
pub(super) fn legere(valeur: &Option<Value>) -> bool {
    match valeur {
        Some(Value::String(s)) => s.len() <= CHAINE_MAX,
        Some(
            Value::Bytes(_)
            | Value::List(_)
            | Value::Map(_)
            | Value::Vector(_)
            | Value::Path { .. },
        ) => false,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ce_qui_ressert_ne_se_relit_pas() {
        let mut retenues = Retenues::<u64, u64>::default();
        let mut lectures = 0;
        for tour in 0..10 {
            for cle in 0..1_000 {
                let lu = retenues.obtenir(cle, || (lectures += 1, cle * 3).1, |_| true);
                assert_eq!(lu, cle * 3, "tour {tour}");
            }
        }
        assert_eq!(lectures, 1_000);
    }

    /// Un balayage sans répétition s'arrête de retenir, et rend la mémoire.
    #[test]
    fn ce_qui_ne_ressert_pas_ne_se_retient_plus() {
        let mut retenues = Retenues::<u64, u64>::default();
        for cle in 0..200_000 {
            assert_eq!(retenues.obtenir(cle, || cle, |_| true), cle);
        }
        assert!(retenues.eteintes);
        assert_eq!(retenues.valeurs.capacity(), 0);
    }

    /// Plein, mais utile : il ne grossit plus, et sert encore ce qu'il a.
    #[test]
    fn plein_il_sert_encore() {
        let mut retenues = Retenues::<u64, u64>::default();
        let souvent = (0..200_000u64).map(|i| i % 1_000);
        for cle in souvent.chain(1_000..80_000) {
            retenues.obtenir(cle, || cle, |_| true);
        }
        assert_eq!(retenues.valeurs.len(), PLAFOND);
        assert_eq!(retenues.deja_lu(7), Some(7));
    }

    #[test]
    fn une_valeur_longue_n_est_pas_legere() {
        assert!(legere(&None));
        assert!(legere(&Some(Value::Int64(1))));
        assert!(legere(&Some(Value::from("court"))));
        assert!(!legere(&Some(Value::from("x".repeat(257)))));
        assert!(!legere(&Some(Value::Vector(vec![1.0; 4].into()))));
    }
}
