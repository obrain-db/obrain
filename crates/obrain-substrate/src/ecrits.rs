//! Ce qu'une écriture a changé dans les pages de propriétés, pour le WAL (obrain#674).
//!
//! Les pages sont projetées en mémoire : le noyau les garde quand le processus meurt, pas
//! quand le courant est coupé. Le WAL porte donc les octets changés, et où. Le rejeu les
//! repose dans l'ordre, quel que soit le mélange de pages anciennes et neuves resté sur le
//! disque.
//!
//! Un morceau : la position dans son fichier (6 octets, bit de poids fort pour le tas), la
//! longueur (2 octets), les octets.

use crate::error::{SubstrateError, SubstrateResult};

const ENTETE: usize = 8;
const DU_TAS: u64 = 1 << 47;

/// Un morceau relu : `(du tas, position, octets)`.
pub(crate) type Morceau<'a> = (bool, u64, &'a [u8]);

/// Les morceaux d'une écriture, dans l'ordre où elle les a faits.
#[derive(Default)]
pub(crate) struct Ecrits(Vec<u8>);

impl Ecrits {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn into_octets(self) -> Vec<u8> {
        self.0
    }

    /// Ce qui passe de `avant` à `apres` à `position`. Une page se réécrit en entier pour une
    /// entrée de quelques octets : seuls les mots changés sont retenus.
    pub(crate) fn noter(&mut self, du_tas: bool, position: u64, avant: &[u8], apres: &[u8]) {
        debug_assert_eq!(avant.len(), apres.len());
        const LIGNE: usize = 64;
        const MOT: usize = 8;
        let n = apres.len();
        let differe = |i: usize| avant[i..(i + MOT).min(n)] != apres[i..(i + MOT).min(n)];
        // Le début et la fin du morceau en cours.
        let mut morceau: Option<(usize, usize)> = None;
        let mut i = 0;
        while i < n {
            let fin = (i + LIGNE).min(n);
            if i % LIGNE == 0 && avant[i..fin] == apres[i..fin] {
                i = fin;
                continue;
            }
            if differe(i) {
                let fin = (i + MOT).min(n);
                morceau = Some(match morceau {
                    // Un trou plus court qu'un en-tête coûte moins qu'un morceau de plus.
                    Some((debut, precedente)) if i - precedente <= ENTETE => (debut, fin),
                    Some((debut, precedente)) => {
                        self.pousser(du_tas, position + debut as u64, &apres[debut..precedente]);
                        (i, fin)
                    }
                    None => (i, fin),
                });
            }
            i += MOT;
        }
        if let Some((debut, fin)) = morceau {
            self.pousser(du_tas, position + debut as u64, &apres[debut..fin]);
        }
    }

    fn pousser(&mut self, du_tas: bool, position: u64, octets: &[u8]) {
        let ou = position | if du_tas { DU_TAS } else { 0 };
        self.0.extend_from_slice(&ou.to_le_bytes()[..6]);
        let longueur = u16::try_from(octets.len()).expect("un morceau tient dans une page");
        self.0.extend_from_slice(&longueur.to_le_bytes());
        self.0.extend_from_slice(octets);
    }
}

/// Les morceaux d'une trame relue.
pub(crate) fn morceaux(mut octets: &[u8]) -> impl Iterator<Item = SubstrateResult<Morceau<'_>>> {
    std::iter::from_fn(move || {
        if octets.is_empty() {
            return None;
        }
        let lu = (|| {
            let (entete, suite) = octets.split_at_checked(ENTETE)?;
            let mut ou = [0u8; 8];
            ou[..6].copy_from_slice(&entete[..6]);
            let ou = u64::from_le_bytes(ou);
            let longueur = usize::from(u16::from_le_bytes([entete[6], entete[7]]));
            let (morceau, suite) = suite.split_at_checked(longueur)?;
            octets = suite;
            Some((ou & DU_TAS != 0, ou & !DU_TAS, morceau))
        })();
        if lu.is_none() {
            octets = &[];
        }
        Some(lu.ok_or_else(|| {
            SubstrateError::WalBadFrame("écriture de propriétés coupée dans sa trame".into())
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rejouer les morceaux sur l'état d'avant rend l'état d'après, à l'octet près.
    #[test]
    fn les_morceaux_rendent_la_page() {
        let mut graine = 0x5EED_0674_u64;
        let mut suivant = |borne: usize| {
            graine ^= graine << 13;
            graine ^= graine >> 7;
            graine ^= graine << 17;
            usize::try_from(graine % borne as u64).unwrap()
        };
        for taille in [64, 512, 4096] {
            for _ in 0..300 {
                let avant: Vec<u8> = (0..taille).map(|_| suivant(4) as u8).collect();
                let mut apres = avant.clone();
                for _ in 0..suivant(6) {
                    let debut = suivant(taille);
                    let fin = (debut + 1 + suivant(40)).min(taille);
                    apres[debut..fin].fill(suivant(256) as u8);
                }
                let mut ecrits = Ecrits::default();
                ecrits.noter(true, 8192, &avant, &apres);
                assert_eq!(ecrits.is_empty(), avant == apres);
                let trame = ecrits.into_octets();
                let mut rejouee = avant;
                for morceau in morceaux(&trame) {
                    let (du_tas, position, octets) = morceau.unwrap();
                    assert!(du_tas);
                    let debut = usize::try_from(position - 8192).unwrap();
                    rejouee[debut..debut + octets.len()].copy_from_slice(octets);
                }
                assert_eq!(rejouee, apres);
            }
        }
    }

    #[test]
    fn une_trame_coupee_rend_une_erreur_et_finit() {
        let mut ecrits = Ecrits::default();
        ecrits.noter(false, 0, &[0; 64], &[1; 64]);
        let trame = ecrits.into_octets();
        for coupe in 1..trame.len() {
            let lus: Vec<_> = morceaux(&trame[..coupe]).collect();
            assert!(
                lus.last().unwrap().is_err() && lus.len() == 1,
                "coupée à {coupe}"
            );
        }
    }
}
