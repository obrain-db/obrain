//! Mesure du rappel après exclusion du nœud échantillonné, et non du premier voisin.

pub(super) fn offset_de(id: u64) -> Result<u32, String> {
    u32::try_from(id).map_err(|_| format!("NodeId {id} non représentable en NodeOffset (u32)"))
}

/// Résultat d'une requête. Une référence courte n'est PAS un mauvais rappel :
/// si l'index ne contient que cinq voisins hors le nœud interrogé et que les
/// cinq sont retrouvés, aucun voisin disponible n'a été raté. Compter 5/10 ici
/// alimenterait la queue de #347 avec des lignes qui ne mesurent rien.
#[derive(Debug, PartialEq)]
pub(super) enum Mesure {
    /// La référence compte exactement `k` voisins : rappel@k au sens strict.
    Complete { rappel: f64, cos1: f32, cos_k: f32 },
    /// Moins de `k` voisins disponibles après exclusion : la ligne est à
    /// signaler et à écarter de l'agrégat, pas à compter comme un rappel bas.
    ReferenceIncomplete { disponibles: usize },
}

/// Filtre en place les deux listes classées ; les vecteurs retournés par l'index
/// sont réutilisés. Deux voisins de même score restent distincts par identité.
///
/// Seule la référence décide de la complétude. Une liste MESURÉE plus courte
/// que `k` face à une référence complète pénalise bien le rappel.
pub(super) fn evaluer(
    reference: &mut Vec<(u32, f32)>,
    obtenu: &mut Vec<(u32, f32)>,
    soi: u32,
    k: usize,
) -> Mesure {
    for v in [&mut *reference, &mut *obtenu] {
        v.retain(|(id, _)| *id != soi);
        v.truncate(k);
    }
    if reference.len() < k {
        return Mesure::ReferenceIncomplete {
            disponibles: reference.len(),
        };
    }
    let communs = obtenu
        .iter()
        .filter(|(id, _)| reference.iter().any(|(voisin, _)| voisin == id))
        .count();
    let cos1 = reference.first().map_or(0.0, |p| p.1);
    let cos_k = reference.last().map_or(0.0, |p| p.1);
    Mesure::Complete {
        rappel: communs as f64 / k as f64,
        cos1,
        cos_k,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete(rappel: f64, cos1: f32, cos_k: f32) -> Mesure {
        Mesure::Complete {
            rappel,
            cos1,
            cos_k,
        }
    }

    #[test]
    fn premier_ex_aequo_soi_en_seconde_position() {
        let mut oracle = vec![(9, 1.0), (10, 1.0), (20, 0.8)];
        let mut mesure = vec![(9, 1.0), (20, 0.8), (30, 0.7)];
        assert_eq!(
            evaluer(&mut oracle, &mut mesure, 10, 2),
            complete(1.0, 1.0, 0.8)
        );
        assert_eq!(oracle, [(9, 1.0), (20, 0.8)]);
        assert_eq!(mesure, oracle);
    }

    #[test]
    fn soi_absent_conserve_le_premier_voisin() {
        let mut oracle = vec![(1, 0.9), (2, 0.8), (3, 0.7)];
        let mut mesure = vec![(1, 0.9), (4, 0.75), (5, 0.5)];
        assert_eq!(
            evaluer(&mut oracle, &mut mesure, 99, 2),
            complete(0.5, 0.9, 0.8)
        );
        assert_eq!(oracle, [(1, 0.9), (2, 0.8)]);
        assert_eq!(mesure, [(1, 0.9), (4, 0.75)]);
    }

    #[test]
    fn soi_en_tete_des_deux_listes() {
        let mut oracle = vec![(10, 1.0), (1, 0.9), (2, 0.8)];
        let mut mesure = vec![(10, 1.0), (1, 0.9), (3, 0.7)];
        assert_eq!(
            evaluer(&mut oracle, &mut mesure, 10, 2),
            complete(0.5, 0.9, 0.8)
        );
        assert_eq!(mesure, [(1, 0.9), (3, 0.7)]);
    }

    /// Index de six nœuds dont le nœud interrogé : cinq voisins disponibles,
    /// tous retrouvés. Ce n'est pas un rappel de 0,5 avec le cosinus du 5e
    /// voisin en colonne `cos10` ; la référence est incomplète.
    #[test]
    fn cinq_voisins_disponibles_tous_retrouves() {
        let voisins = [(1, 0.9), (2, 0.8), (3, 0.7), (4, 0.6), (5, 0.5)];
        let mut oracle = vec![(10, 1.0)];
        oracle.extend(voisins);
        let mut mesure = oracle.clone();
        assert_eq!(
            evaluer(&mut oracle, &mut mesure, 10, 10),
            Mesure::ReferenceIncomplete { disponibles: 5 }
        );
        assert_eq!(oracle, voisins);
        assert_eq!(mesure, voisins);
    }

    /// Référence complète, liste mesurée trop courte : le rappel est pénalisé.
    #[test]
    fn mesure_courte_face_a_une_reference_complete_penalise() {
        let mut oracle = vec![(1, 0.9), (2, 0.8), (3, 0.7)];
        let mut mesure = vec![(1, 0.9)];
        assert_eq!(
            evaluer(&mut oracle, &mut mesure, 99, 3),
            complete(1.0 / 3.0, 0.9, 0.7)
        );
    }

    /// Référence incomplète sans le nœud interrogé : même verdict, et la
    /// taille rapportée est celle qui reste réellement disponible.
    #[test]
    fn reference_incomplete_sans_soi() {
        let mut oracle = vec![(1, 0.9)];
        let mut mesure = vec![(1, 0.9), (2, 0.8)];
        assert_eq!(
            evaluer(&mut oracle, &mut mesure, 99, 2),
            Mesure::ReferenceIncomplete { disponibles: 1 }
        );
    }

    #[test]
    fn conversion_sans_troncature() {
        assert_eq!(offset_de(u64::from(u32::MAX)), Ok(u32::MAX));
        assert!(offset_de(u64::from(u32::MAX) + 1).is_err());
        assert!(offset_de(u64::MAX).is_err());
    }
}
