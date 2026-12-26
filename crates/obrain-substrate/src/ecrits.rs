//! Ce qu'une écriture a changé dans les pages de propriétés, pour le WAL (obrain#674).
//!
//! Les pages sont projetées en mémoire : le noyau les garde quand le processus meurt, pas
//! quand le courant est coupé. Le WAL porte donc les octets changés, et où. Le rejeu les
//! repose dans l'ordre, quel que soit le mélange de pages anciennes et neuves resté sur le
//! disque.
//!
//! Un morceau : la position dans son fichier (6 octets, bit de poids fort pour le tas), la
//! longueur (2 octets), les octets.
//!
//! Une page se remplit par ajouts : un en-tête, dont la fin de ce qui est écrit, puis les
//! entrées. Le journal porte toujours l'en-tête entier et toute l'entrée ajoutée, jamais ce
//! qui les borde. Un écrivain tué entre sa page et sa trame laisse en effet une entrée dont le
//! WAL ne sait rien : une trame qui déborderait dessus la couperait au rejeu, et la chaîne du
//! nœud avec elle.

use crate::error::{SubstrateError, SubstrateResult};

const ENTETE: usize = 8;
/// La marque et le propriétaire ouvrent toute page.
const IDENTITE: usize = 8;
const DU_TAS: u64 = 1 << 47;

/// Un morceau relu : `(du tas, position, octets)`.
pub(crate) type Morceau<'a> = (bool, u64, &'a [u8]);

/// La forme d'une page, d'un emplacement ou d'un contrôle de carrier : la taille de son en-tête,
/// et où il dit la fin de ce qui est écrit, comptée après lui.
struct Forme {
    entete: usize,
    fin: Option<usize>,
}

impl Forme {
    fn de(du_tas: bool, taille: usize) -> Self {
        use crate::{heap::HeapPageHeader, page::PropertyPageHeader, unite::CarrierControl};
        use std::mem::{offset_of, size_of};
        if du_tas {
            return Self {
                entete: size_of::<HeapPageHeader>(),
                fin: Some(offset_of!(HeapPageHeader, free_offset)),
            };
        }
        if taille == size_of::<CarrierControl>() {
            return Self {
                entete: taille,
                fin: None,
            };
        }
        Self {
            entete: size_of::<PropertyPageHeader>(),
            fin: Some(offset_of!(PropertyPageHeader, free_offset)),
        }
    }

    /// Où s'arrête ce qui est écrit dans `page`.
    fn fin(&self, page: &[u8]) -> usize {
        self.fin.map_or(self.entete, |place| {
            let ecrits = u16::from_le_bytes([page[place], page[place + 1]]);
            (self.entete + usize::from(ecrits)).min(page.len())
        })
    }
}

/// Efface ce qui suit la fin de ce qui est écrit : le reste d'une entrée que le WAL ne connaît
/// pas, ou d'une vie antérieure de la page.
pub(crate) fn effacer_la_suite(du_tas: bool, page: &mut [u8]) {
    let fin = Forme::de(du_tas, page.len()).fin(page);
    if page[fin..].iter().any(|o| *o != 0) {
        page[fin..].fill(0);
    }
}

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

    /// Ce qui passe de `avant` à `apres` à `position`. `entiere` : tout ce qui y est écrit, parce
    /// que le WAL ne connaît peut-être pas `avant`.
    pub(crate) fn noter(
        &mut self,
        du_tas: bool,
        position: u64,
        avant: &[u8],
        apres: &[u8],
        entiere: bool,
    ) {
        debug_assert_eq!(avant.len(), apres.len());
        if avant == apres && !entiere {
            return;
        }
        let forme = Forme::de(du_tas, apres.len());
        let fin = forme.fin(apres);
        // La même page, à qui l'on ajoute : le journal en a déjà le début.
        let ajoute = !entiere && avant[..IDENTITE] == apres[..IDENTITE] && forme.fin(avant) <= fin;
        let connu = if ajoute {
            forme.fin(avant)
        } else {
            forme.entete
        };
        if connu == forme.entete {
            self.pousser(du_tas, position, &apres[..fin]);
            return;
        }
        self.pousser(du_tas, position, &apres[..forme.entete]);
        if avant[forme.entete..connu] != apres[forme.entete..connu] {
            self.corriger(du_tas, position, avant, apres, forme.entete..connu);
        }
        if fin > connu {
            self.pousser(du_tas, position + connu as u64, &apres[connu..fin]);
        }
    }

    /// Des entrées d'avant, corrigées sur place.
    fn corriger(
        &mut self,
        du_tas: bool,
        position: u64,
        avant: &[u8],
        apres: &[u8],
        connues: std::ops::Range<usize>,
    ) {
        let mut debut = None;
        for i in connues.start..=connues.end {
            let differe = i < connues.end && avant[i] != apres[i];
            match debut {
                None if differe => debut = Some(i),
                Some(d) if !differe => {
                    self.pousser(du_tas, position + d as u64, &apres[d..i]);
                    debut = None;
                }
                _ => {}
            }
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

    fn au_hasard(mut graine: u64) -> impl FnMut(usize) -> usize {
        move |borne| {
            graine ^= graine << 13;
            graine ^= graine >> 7;
            graine ^= graine << 17;
            usize::try_from(graine % borne as u64).unwrap()
        }
    }

    /// Ajoute une entrée à une page, comme un écrivain : l'en-tête compte, puis scelle.
    fn ajouter(du_tas: bool, page: &mut [u8], suivant: &mut impl FnMut(usize) -> usize) -> bool {
        let forme = Forme::de(du_tas, page.len());
        let (debut, n) = (forme.fin(page), 1 + suivant(60));
        if debut + n > page.len() {
            return false;
        }
        // Des zéros aussi : ils ne se distinguent pas de ce qui n'est pas écrit.
        page[debut..debut + n].fill_with(|| suivant(3) as u8);
        let place = forme.fin.unwrap();
        let fin = u16::try_from(debut + n - forme.entete).unwrap();
        page[place..place + 2].copy_from_slice(&fin.to_le_bytes());
        page[8] = suivant(256) as u8;
        true
    }

    /// Des écrivains se suivent sur une page ; certains meurent entre elle et leur trame. Quelle
    /// que soit la version que le disque en garde, le rejeu rend ce que le dernier y a laissé.
    #[test]
    fn le_rejeu_rend_la_page_malgre_les_morts() {
        let mut suivant = au_hasard(0x5EED_0674);
        for (du_tas, taille) in [(false, 512), (false, 4096), (true, 4096)] {
            for _ in 0..200 {
                let mut page = vec![0u8; taille];
                let mut versions = vec![page.clone()];
                let mut journal = Ecrits::default();
                // Le journal ne connaît pas la page : celle du dernier checkpoint.
                page[..4].copy_from_slice(&[7, 7, 7, 7]);
                for _ in 0..suivant(5) {
                    ajouter(du_tas, &mut page, &mut suivant);
                }
                // Ce que le dernier écrivain à porter sa trame a laissé.
                let mut journalisee = page.clone();
                let mut entiere = false;
                if suivant(2) == 0 {
                    versions = vec![page.clone()];
                } else {
                    journal.noter(du_tas, 8192, &versions[0], &page, false);
                    versions.push(page.clone());
                }
                // Un mort ne laisse un reste qu'à l'écrivain d'après : lui journalise tout.
                for _ in 0..suivant(40) {
                    let avant = page.clone();
                    let corrige = suivant(6) == 0;
                    if corrige {
                        let i = Forme::de(du_tas, taille).entete;
                        page[i] ^= 1;
                    } else if !ajouter(du_tas, &mut page, &mut suivant) {
                        break;
                    }
                    if !corrige && suivant(5) == 0 {
                        entiere = true;
                    } else {
                        journal.noter(du_tas, 8192, &avant, &page, entiere);
                        entiere = false;
                        journalisee.clone_from(&page);
                    }
                    versions.push(page.clone());
                }
                let trame = journal.into_octets();
                if trame.is_empty() {
                    continue;
                }
                let derniere = versions.len() - 1;
                for sur_le_disque in versions.iter().skip(derniere.saturating_sub(12)) {
                    let mut rejouee = sur_le_disque.clone();
                    for morceau in morceaux(&trame) {
                        let (tas, position, octets) = morceau.unwrap();
                        assert_eq!(tas, du_tas);
                        let debut = usize::try_from(position - 8192).unwrap();
                        rejouee[debut..debut + octets.len()].copy_from_slice(octets);
                    }
                    effacer_la_suite(du_tas, &mut rejouee);
                    // L'ajout d'un mort que personne n'a suivi peut se perdre.
                    assert_eq!(rejouee, journalisee);
                }
            }
        }
    }

    #[test]
    fn une_trame_coupee_rend_une_erreur_et_finit() {
        let mut ecrits = Ecrits::default();
        ecrits.noter(false, 0, &[0; 16], &[1; 16], false);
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
