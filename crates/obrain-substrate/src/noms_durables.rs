//! Les noms d'étiquettes, de types et de clés, à une seule adresse pour tout le processus.
//!
//! Chaque nœud lu copie les noms de ses étiquettes et de ses clés. Un `ArcStr` se copie en
//! comptant ses porteurs, et ce compteur est le même pour tous les fils : à deux, ils se le
//! disputaient à chaque propriété. Un nom que rien ne libère n'a pas de compteur à tenir.
//!
//! Ces noms vivent déjà aussi longtemps que la base qui les porte ; ici, aussi longtemps que le
//! processus, une fois chacun quel que soit le nombre de bases ouvertes.

use std::collections::HashSet;
use std::sync::OnceLock;

use obrain_common::types::ArcStr;
use parking_lot::RwLock;

/// Au-delà, un nom reste un `ArcStr` ordinaire : un processus qui en verrait défiler sans fin ne
/// doit pas les garder tous.
const PLAFOND: usize = 1 << 17;

pub(crate) fn nom(nom: &str) -> ArcStr {
    static NOMS: OnceLock<RwLock<HashSet<ArcStr>>> = OnceLock::new();
    let noms = NOMS.get_or_init(RwLock::default);
    if let Some(connu) = noms.read().get(nom) {
        return connu.clone();
    }
    let mut noms = noms.write();
    if let Some(connu) = noms.get(nom) {
        return connu.clone();
    }
    let neuf = ArcStr::from(nom);
    if noms.len() < PLAFOND {
        neuf.leak();
        noms.insert(neuf.clone());
    }
    neuf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn un_nom_n_a_qu_une_adresse_et_pas_de_compteur() {
        let (a, b) = (nom("une clé de ce test"), nom("une clé de ce test"));
        assert_eq!(a, "une clé de ce test");
        assert!(ArcStr::ptr_eq(&a, &b));
        assert!(ArcStr::is_static(&a));
        assert_ne!(a, nom("une autre clé de ce test"));
        assert_eq!(nom(""), "");
    }
}
