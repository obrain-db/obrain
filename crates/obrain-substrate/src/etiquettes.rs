//! Les étiquettes des nœuds et leur registre (obrain#594).
//!
//! Les 64 premières étiquettes d'une base ont chacune un bit du record : les lire ou les filtrer
//! ne coûte qu'un « et ». Un nœud qui en porte d'autres désigne, dans un mot du record jusque-là
//! nul, l'ENSEMBLE de ces autres. Une base compte peu d'ensembles différents, quel que soit le
//! nombre de nœuds.
//!
//! Un ensemble est lui-même un nom du registre des étiquettes, écrit avec un préfixe qu'aucune
//! étiquette ne peut porter. Il suit donc le chemin des noms sans rien y ajouter : dictionnaire,
//! WAL, table partagée entre processus. Une base qui n'a pas de 65ᵉ étiquette n'en a aucun, et
//! ses octets sont ceux d'avant.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arcstr::ArcStr;
use dashmap::DashMap;
use obrain_common::utils::hash::FxHashMap;

use crate::error::{SubstrateError, SubstrateResult};
use crate::record::NodeRecord;

/// Combien d'étiquettes ont un bit du record.
pub(crate) const BITS: u16 = 64;

/// Ce qui distingue un ensemble d'une étiquette.
const PREFIXE: char = '\u{1}';

/// Lettres par membre dans le nom d'un ensemble : 64³ couvre les identifiants de 16 bits.
const LETTRES: usize = 3;

/// Combien d'étiquettes au-delà des 64 premières un même nœud peut porter : le nom de leur
/// ensemble tient dans une case de la table partagée.
pub(crate) const MAX_HORS_BITS: usize =
    (crate::registres_partages::MAX_OCTETS_NOM - PREFIXE.len_utf8()) / LETTRES;

/// Les étiquettes d'un nœud, telles que son record les porte.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Etiquettes {
    /// Celles qui ont un bit.
    pub(crate) bits: u64,
    /// L'ensemble des autres ; 0 : aucune autre.
    pub(crate) ensemble: u32,
}

impl NodeRecord {
    #[inline]
    pub(crate) fn etiquettes(&self) -> Etiquettes {
        Etiquettes {
            bits: self.label_bitset,
            ensemble: self.ensemble,
        }
    }

    #[inline]
    pub(crate) fn avec_etiquettes(self, etiquettes: Etiquettes) -> Self {
        Self {
            label_bitset: etiquettes.bits,
            ensemble: etiquettes.ensemble,
            ..self
        }
    }
}

/// « Porte au moins une de ces étiquettes », prêt à lire des records.
#[derive(Clone, Debug, Default)]
pub(crate) struct Filtre {
    bits: u64,
    /// Les ensembles qui contiennent une étiquette sans bit, triés.
    ensembles: Vec<u32>,
}

impl Filtre {
    #[inline]
    pub(crate) fn accepte(&self, rec: &NodeRecord) -> bool {
        rec.label_bitset & self.bits != 0
            || (rec.ensemble != 0
                && !self.ensembles.is_empty()
                && self.ensembles.binary_search(&rec.ensemble).is_ok())
    }

    pub(crate) fn ensembles(&self) -> &[u32] {
        &self.ensembles
    }
}

fn nom_d_ensemble(membres: &[u16]) -> String {
    let mut nom = String::with_capacity(1 + membres.len() * LETTRES);
    nom.push(PREFIXE);
    for &membre in membres {
        for rang in (0..LETTRES).rev() {
            let chiffre = (membre >> (6 * rang)) & 63;
            nom.push(char::from(b'0' + chiffre as u8));
        }
    }
    nom
}

/// Les membres d'un nom d'ensemble ; `None` : c'est une étiquette.
fn membres_du_nom(nom: &str) -> Option<Arc<[u16]>> {
    let chiffres = nom.strip_prefix(PREFIXE)?.as_bytes();
    Some(
        (chiffres.as_chunks::<LETTRES>().0.iter())
            .map(|c| {
                (c.iter()).fold(0u16, |id, l| {
                    (id << 6) | u16::from(l.wrapping_sub(b'0') & 63)
                })
            })
            .collect(),
    )
}

pub(crate) fn est_un_ensemble(nom: &str) -> bool {
    nom.starts_with(PREFIXE)
}

/// Nom ↔ identifiant des étiquettes et des ensembles.
///
/// L'identifiant vient d'un compteur partagé entre processus (`registres_partages`) : deux noms
/// qui se suivent chez l'un ne se suivent pas forcément dans la base.
#[derive(Default)]
pub(crate) struct LabelRegistry {
    ids: FxHashMap<ArcStr, u16>,
    /// À leur identifiant ; `None` : un trou.
    noms: Vec<Option<ArcStr>>,
    /// Les membres de chaque ensemble, triés.
    membres: FxHashMap<u32, Arc<[u16]>>,
    /// Les ensembles qui contiennent une étiquette, triés.
    ensembles_de: FxHashMap<u16, Vec<u32>>,
}

impl LabelRegistry {
    fn inserer(&mut self, id: u16, nom: &str) {
        let nom = crate::noms_durables::nom(nom);
        if let Some(membres) = membres_du_nom(&nom) {
            let ensemble = u32::from(id);
            for &membre in membres.iter() {
                let de = self.ensembles_de.entry(membre).or_default();
                if let Err(place) = de.binary_search(&ensemble) {
                    de.insert(place, ensemble);
                }
            }
            self.membres.insert(ensemble, membres);
        }
        self.ids.insert(nom.clone(), id);
        let place = usize::from(id);
        if self.noms.len() <= place {
            self.noms.resize(place + 1, None);
        }
        self.noms[place] = Some(nom);
    }

    /// Au-delà du plus haut identifiant porté, trous compris.
    pub(crate) fn prochain_id_libre(&self) -> usize {
        self.noms.len()
    }

    fn porteur(&self, id: u16) -> Option<&ArcStr> {
        self.noms.get(usize::from(id))?.as_ref()
    }

    /// Inscrit `nom` à l'identifiant donné par l'appelant, ou au suivant. Le même nom rend
    /// toujours le même identifiant.
    pub(crate) fn interner_a(&mut self, nom: &str, id: Option<u16>) -> SubstrateResult<u16> {
        if let Some(&id) = self.ids.get(nom) {
            return Ok(id);
        }
        let id = match id {
            Some(id) => id,
            None => u16::try_from(self.prochain_id_libre())
                .ok()
                .filter(|&id| id < u16::MAX)
                .ok_or_else(|| {
                    SubstrateError::Internal(format!("plus de place pour l'étiquette {nom:?}"))
                })?,
        };
        if let Some(present) = self.porteur(id) {
            // L'appelant vient de lire la table partagée : elle a été perdue.
            return Err(SubstrateError::Internal(format!(
                "LabelRegistry : l'identifiant {id} porte déjà {present:?}, on refuse d'y \
                 inscrire {nom:?} — deux étiquettes pour un identifiant seraient confondues"
            )));
        }
        self.inserer(id, nom);
        Ok(id)
    }

    pub(crate) fn id_de(&self, nom: &str) -> Option<u16> {
        self.ids.get(nom).copied()
    }

    pub(crate) fn nom_de(&self, id: u16) -> Option<ArcStr> {
        self.porteur(id).cloned()
    }

    /// Inscrit un nom lu dans la table partagée. Le registre d'ici l'emporte : il désigne déjà
    /// des données.
    pub(crate) fn poser_nom(&mut self, id: u16, nom: &str) {
        if self.porteur(id).is_none() && !self.ids.contains_key(nom) {
            self.inserer(id, nom);
        }
    }

    /// Rejoue un `LabelIntern` du WAL, dont l'identifiant peut laisser des trous. Jamais fatal.
    pub(crate) fn rejouer_intern(&mut self, id: u16, nom: &str) {
        if let Some(&connu) = self.ids.get(nom) {
            if connu != id {
                tracing::warn!(id, connu, recu = %nom,
                    "LabelIntern rejoué : le nom est connu à un AUTRE identifiant — ignoré");
            }
            return;
        }
        if let Some(present) = self.porteur(id) {
            tracing::warn!(id, recu = %nom, present = %present,
                "LabelIntern rejoué en conflit — ignoré");
            return;
        }
        self.inserer(id, nom);
    }

    /// Les noms à leur rang, ensembles compris, un nom vide pour un trou : ce que le
    /// dictionnaire garde.
    pub(crate) fn names(&self) -> Vec<String> {
        (self.noms.iter())
            .map(|nom| nom.as_ref().map_or_else(String::new, ArcStr::to_string))
            .collect()
    }

    /// Les étiquettes que l'utilisateur connaît, avec leur identifiant.
    pub(crate) fn etiquettes(&self) -> impl Iterator<Item = (u16, &ArcStr)> {
        (self.noms.iter().zip(0u16..))
            .filter_map(|(nom, id)| Some((id, nom.as_ref()?)))
            .filter(|(_, nom)| !est_un_ensemble(nom))
    }

    pub(crate) fn load_from(&mut self, noms: &[String]) -> SubstrateResult<()> {
        *self = Self::default();
        for (id, nom) in noms.iter().enumerate() {
            let id = u16::try_from(id).map_err(|_| {
                SubstrateError::Internal(format!("{} étiquettes au dictionnaire", noms.len()))
            })?;
            if !nom.is_empty() {
                self.inserer(id, nom);
            }
        }
        Ok(())
    }

    /// Les étiquettes sans bit d'un nœud ; `None` : l'ensemble n'est pas connu d'ici.
    pub(crate) fn hors_bits(&self, etiquettes: Etiquettes) -> Option<&[u16]> {
        match etiquettes.ensemble {
            0 => Some(&[]),
            ensemble => self.membres.get(&ensemble).map(|m| &**m),
        }
    }

    /// Les identifiants d'un nœud, dans l'ordre où `labels(n)` les rend.
    pub(crate) fn ids(&self, etiquettes: Etiquettes) -> impl Iterator<Item = u16> {
        let hors = self.hors_bits(etiquettes).unwrap_or_default();
        ids_des_bits(etiquettes.bits).chain(hors.iter().copied())
    }

    /// Ce nœud porte-t-il cette étiquette ? Sans allouer : posé à chaque ligne d'un parcours.
    #[inline]
    pub(crate) fn porte(&self, rec: &NodeRecord, id: u16) -> bool {
        if id < BITS {
            return rec.label_bitset & (1 << id) != 0;
        }
        rec.ensemble != 0
            && (self.ensembles_de.get(&id))
                .is_some_and(|de| de.binary_search(&rec.ensemble).is_ok())
    }

    /// Le nœud porte-t-il une de ces étiquettes ?
    pub(crate) fn filtre(&self, ids: impl IntoIterator<Item = u16>) -> Filtre {
        let mut filtre = Filtre::default();
        for id in ids {
            if id < BITS {
                filtre.bits |= 1 << id;
            } else if let Some(ensembles) = self.ensembles_de.get(&id) {
                filtre.ensembles.extend_from_slice(ensembles);
            }
        }
        filtre.ensembles.sort_unstable();
        filtre.ensembles.dedup();
        filtre
    }
}

/// Un compte par étiquette, celles qui ont un bit dans un tableau.
pub(crate) struct ParEtiquette {
    bits: [AtomicU64; BITS as usize],
    hors: DashMap<u16, AtomicU64>,
}

impl Default for ParEtiquette {
    fn default() -> Self {
        Self {
            bits: std::array::from_fn(|_| AtomicU64::new(0)),
            hors: DashMap::new(),
        }
    }
}

impl ParEtiquette {
    pub(crate) fn avec<R>(&self, id: u16, f: impl FnOnce(&AtomicU64) -> R) -> R {
        match self.bits.get(usize::from(id)) {
            Some(compte) => f(compte),
            None => f(&self.hors.entry(id).or_default()),
        }
    }

    pub(crate) fn lire(&self, id: u16) -> u64 {
        match self.bits.get(usize::from(id)) {
            Some(compte) => compte.load(Ordering::Relaxed),
            None => (self.hors.get(&id)).map_or(0, |compte| compte.load(Ordering::Relaxed)),
        }
    }

    /// Les comptes non nuls, par identifiant croissant.
    pub(crate) fn non_nuls(&self) -> Vec<(u16, u64)> {
        let mut comptes: Vec<(u16, u64)> = (0..BITS)
            .map(|id| (id, self.lire(id)))
            .chain(
                self.hors
                    .iter()
                    .map(|e| (*e.key(), e.value().load(Ordering::Relaxed))),
            )
            .filter(|&(_, n)| n != 0)
            .collect();
        comptes.sort_unstable();
        comptes
    }

    /// Remplace tous les comptes.
    pub(crate) fn remplacer(&self, comptes: impl IntoIterator<Item = (u16, u64)>) {
        for compte in &self.bits {
            compte.store(0, Ordering::Relaxed);
        }
        self.hors.clear();
        for (id, n) in comptes {
            self.avec(id, |compte| compte.store(n, Ordering::Relaxed));
        }
    }
}

/// Le nom de l'ensemble de ces étiquettes sans bit ; `None` : il n'y en a pas.
pub(crate) fn ensemble_de(mut hors: Vec<u16>) -> SubstrateResult<Option<String>> {
    hors.sort_unstable();
    hors.dedup();
    if hors.len() > MAX_HORS_BITS {
        return Err(SubstrateError::Internal(format!(
            "un nœud porte au plus {MAX_HORS_BITS} étiquettes au-delà des {BITS} premières de la \
             base ({} demandées)",
            hors.len()
        )));
    }
    Ok((!hors.is_empty()).then(|| nom_d_ensemble(&hors)))
}

pub(crate) fn ids_des_bits(mut bits: u64) -> impl Iterator<Item = u16> {
    std::iter::from_fn(move || {
        (bits != 0).then(|| {
            let bit = bits.trailing_zeros() as u16;
            bits &= bits - 1;
            bit
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn un_ensemble_se_relit_dans_son_nom() {
        for membres in [vec![64], vec![64, 65, 4096], vec![u16::MAX - 1]] {
            let nom = ensemble_de(membres.clone()).unwrap().unwrap();
            assert!(est_un_ensemble(&nom));
            assert_eq!(&*membres_du_nom(&nom).unwrap(), membres.as_slice());
        }
        assert_eq!(ensemble_de(vec![]).unwrap(), None);
        assert_eq!(
            ensemble_de(vec![70, 64, 70]).unwrap(),
            ensemble_de(vec![64, 70]).unwrap()
        );
        let trop = (64..).take(MAX_HORS_BITS + 1).collect();
        assert!(ensemble_de(trop).is_err());
        assert!(membres_du_nom("Personne").is_none());
    }

    #[test]
    fn un_filtre_trouve_les_etiquettes_avec_et_sans_bit() {
        let mut r = LabelRegistry::default();
        for i in 0..70 {
            assert_eq!(r.interner_a(&format!("E{i}"), None).unwrap(), i);
        }
        let interner = |r: &mut LabelRegistry, hors: Vec<u16>| {
            let nom = ensemble_de(hors).unwrap().unwrap();
            u32::from(r.interner_a(&nom, None).unwrap())
        };
        let (a, b) = (interner(&mut r, vec![64, 66]), interner(&mut r, vec![65]));
        let noeud =
            |bits, ensemble| NodeRecord::default().avec_etiquettes(Etiquettes { bits, ensemble });
        let f = r.filtre([3, 66]);
        assert!(f.accepte(&noeud(1 << 3, 0)) && f.accepte(&noeud(0, a)));
        assert!(!f.accepte(&noeud(1 << 4, b)) && !f.accepte(&noeud(0, 0)));
        assert!(!r.filtre([69]).accepte(&noeud(u64::MAX, a)));
        for id in 0..70 {
            for n in [noeud(0b101, a), noeud(1 << 63, b), noeud(u64::MAX, 0)] {
                assert_eq!(r.porte(&n, id), r.filtre([id]).accepte(&n), "{id}");
            }
        }
        assert_eq!(
            r.ids(noeud(0b101, a).etiquettes()).collect::<Vec<_>>(),
            [0, 2, 64, 66]
        );
        assert_eq!(r.etiquettes().count(), 70);

        let mut relu = LabelRegistry::default();
        relu.load_from(&r.names()).unwrap();
        assert_eq!(relu.names(), r.names());
        assert!(relu.filtre([64]).accepte(&noeud(0, a)));
    }
}
