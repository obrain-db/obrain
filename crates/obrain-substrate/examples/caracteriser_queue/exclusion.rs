//! Mesure du rappel après exclusion du nœud échantillonné, et non du premier voisin.

pub(super) fn offset_de(id: u64) -> Result<u32, String> {
    u32::try_from(id).map_err(|_| format!("NodeId {id} non représentable en NodeOffset (u32)"))
}

/// Filtre en place les deux listes classées ; les vecteurs retournés par l'index
/// sont réutilisés. Deux voisins de même score restent distincts par identité.
pub(super) fn evaluer(
    reference: &mut Vec<(u32, f32)>,
    obtenu: &mut Vec<(u32, f32)>,
    soi: u32,
    k: usize,
) -> (f64, f32, f32) {
    for v in [&mut *reference, &mut *obtenu] {
        v.retain(|(id, _)| *id != soi);
        v.truncate(k);
    }
    let communs = obtenu
        .iter()
        .filter(|(id, _)| reference.iter().any(|(voisin, _)| voisin == id))
        .count();
    let cos1 = reference.first().map_or(0.0, |p| p.1);
    let cos_k = reference.last().map_or(0.0, |p| p.1);
    (communs as f64 / k as f64, cos1, cos_k)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premier_ex_aequo_soi_en_seconde_position() {
        let mut oracle = vec![(9, 1.0), (10, 1.0), (20, 0.8)];
        let mut mesure = vec![(9, 1.0), (20, 0.8), (30, 0.7)];
        assert_eq!(evaluer(&mut oracle, &mut mesure, 10, 2), (1.0, 1.0, 0.8));
        assert_eq!(oracle, [(9, 1.0), (20, 0.8)]);
        assert_eq!(mesure, oracle);
    }

    #[test]
    fn soi_absent_conserve_le_premier_voisin() {
        let mut oracle = vec![(1, 0.9), (2, 0.8), (3, 0.7)];
        let mut mesure = vec![(1, 0.9), (4, 0.75), (5, 0.5)];
        assert_eq!(evaluer(&mut oracle, &mut mesure, 99, 2), (0.5, 0.9, 0.8));
        assert_eq!(oracle, [(1, 0.9), (2, 0.8)]);
        assert_eq!(mesure, [(1, 0.9), (4, 0.75)]);
    }

    #[test]
    fn soi_en_tete_des_deux_listes() {
        let mut oracle = vec![(10, 1.0), (1, 0.9), (2, 0.8)];
        let mut mesure = vec![(10, 1.0), (1, 0.9), (3, 0.7)];
        assert_eq!(evaluer(&mut oracle, &mut mesure, 10, 2), (0.5, 0.9, 0.8));
        assert_eq!(mesure, [(1, 0.9), (3, 0.7)]);
    }

    #[test]
    fn conversion_sans_troncature() {
        assert_eq!(offset_de(u64::from(u32::MAX)), Ok(u32::MAX));
        assert!(offset_de(u64::from(u32::MAX) + 1).is_err());
        assert!(offset_de(u64::MAX).is_err());
    }
}
