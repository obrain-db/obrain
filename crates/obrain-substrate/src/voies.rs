//! Produits scalaires en voies indépendantes.
//!
//! Une seule somme de flottants ne se vectorise pas : l'ordre de ses termes compte, le
//! compilateur doit le respecter. Avec un nombre de voies fixé, il se vectorise, et l'arrondi
//! reste le même sur toute machine.

const VOIES: usize = 8;

/// `a·b`, sur ce qu'ils ont en commun.
#[inline(never)]
pub(crate) fn produit(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    let ((a, reste_a), (b, reste_b)) = (a[..n].as_chunks::<VOIES>(), b[..n].as_chunks::<VOIES>());
    let mut sommes = [0f32; VOIES];
    for (x, y) in a.iter().zip(b) {
        for i in 0..VOIES {
            sommes[i] += x[i] * y[i];
        }
    }
    let reste: f32 = reste_a.iter().zip(reste_b).map(|(x, y)| x * y).sum();
    sommes.iter().sum::<f32>() + reste
}

/// `signes·b`, les `signes` valant -1 ou 1.
#[inline(never)]
pub(crate) fn produit_signes(signes: &[i8], b: &[f32]) -> f32 {
    let n = signes.len().min(b.len());
    let ((s, reste_s), (b, reste_b)) = (
        signes[..n].as_chunks::<VOIES>(),
        b[..n].as_chunks::<VOIES>(),
    );
    let mut sommes = [0f32; VOIES];
    for (x, y) in s.iter().zip(b) {
        let mut facteurs = [0f32; VOIES];
        for i in 0..VOIES {
            facteurs[i] = f32::from(x[i]);
        }
        for i in 0..VOIES {
            sommes[i] += facteurs[i] * y[i];
        }
    }
    let reste: f32 = (reste_s.iter().zip(reste_b))
        .map(|(x, y)| f32::from(*x) * y)
        .sum();
    sommes.iter().sum::<f32>() + reste
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn les_voies_donnent_la_somme_a_toute_longueur() {
        for n in 0..40u8 {
            let a: Vec<f32> = (0..n).map(|i| f32::from(i) - 7.0).collect();
            let b: Vec<f32> = (0..n).map(|i| f32::from(i % 5)).collect();
            let signes: Vec<i8> = (0..n).map(|i| if i % 3 == 0 { -1 } else { 1 }).collect();
            // Des entiers : aucune somme n'est arrondie.
            let attendu: f32 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
            assert_eq!(produit(&a, &b), attendu, "n = {n}");
            let attendu: f32 = (signes.iter().zip(&b))
                .map(|(x, y)| f32::from(*x) * y)
                .sum();
            assert_eq!(produit_signes(&signes, &b), attendu, "n = {n}");
        }
        assert_eq!(produit(&[1.0; 20], &[1.0; 3]), 3.0, "la partie commune");
    }
}
