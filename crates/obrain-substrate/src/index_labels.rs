//! ── INDEX DE LABELS : label → slots porteurs (obrain#120, point 5) ─────────
//!
//! ## Le défaut qu'il ferme
//!
//! `nodes_by_label` balayait TOUTE la zone des nœuds (`1..next_node_id`) en
//! testant un bit de `label_bitset` : un `MATCH (n:Rare)` coûtait O(slots), pas
//! O(porteurs). Ce module tient, par bit de label, la liste des slots
//! candidats ; la requête ne lit plus que ceux-là.
//!
//! ## Le contrat : un SUR-ENSEMBLE, vérifié à la lecture
//!
//! La vérité reste la zone (`NodeRecord.label_bitset` + drapeaux + tenant).
//! L'index ne la remplace pas, il la DÉSIGNE. Son seul invariant :
//!
//! > pour tout slot de la zone dont le record porte le bit `b` et n'est PAS
//! > tombstoné, le slot figure dans la liste `b`.
//!
//! Les faux positifs (label retiré, nœud supprimé) sont permis : la requête
//! relit chaque candidat et applique EXACTEMENT le prédicat du balayage
//! (`est_visible_pour(portee)` puis le bit, borne `hw`). Le résultat est donc
//! celui du balayage, slot pour slot, dans le même ordre — l'index ne peut
//! qu'ignorer des slots qui n'auraient pas été rendus. Un retrait n'a rien à
//! maintenir ; seul un AJOUT de bit (ou une résurrection) doit être noté.
//!
//! ## Qui le tient à jour
//!
//! Le [`crate::writer::Writer`] : toute écriture de record de nœud d'un
//! processus passe par lui (`write_node`, `update_node`, `revive_node`,
//! `bulk_write`, et les deux permutations de slots). Les crochets sont donc
//! au point d'écriture, pas chez les appelants : création, `add_label`,
//! `remove_label`, suppression, rembobinage d'une transaction (qui rappelle
//! `add_label` / `remove_label` / `revive_node`) sont couverts sans qu'aucun
//! d'eux ne sache que l'index existe. Les permutations (`bulk_sort_by_hilbert`,
//! `compact_community`) et l'import en bloc (`bulk_write`) INVALIDENT l'index :
//! la requête suivante le reconstruit.
//!
//! ## Pourquoi en RAM, reconstruit paresseusement
//!
//! L'index n'est jamais persisté. Il naît au PREMIER `nodes_by_label` d'un
//! store, d'un seul passage sur la zone — donc APRÈS le rejeu du WAL, la
//! migration et tout ce que fait l'ouverture. Après un `kill -9`, il est
//! dérivé de la zone que le rejeu a restaurée : il ne peut pas la contredire,
//! et il n'ajoute ni format, ni fichier, ni ligne au rejeu.
//!
//! ## Quand d'autres processus écrivent
//!
//! En écriture partagée (`open_shared_write`) et en lecture seule (`open_read_only`), un autre
//! processus écrit la même zone sans passer par ce `Writer`. Mais il l'annonce au WAL, dans
//! cet ordre : la trame du nœud, le nœud, puis la fin de sa transaction. Le suivi des pairs
//! (`crate::suivi_pairs`) note donc ce que dit la trame, et relit les nœuds de la transaction
//! quand elle finit. Reste une trame suivie avant que l'index existe, dont le nœud s'écrit après
//! le passage qui le bâtit : les dernières trames sont gardées, et notées une fois bâti.
//!
//! Des trames manquées (segment vidé avant d'être lu) l'invalident. Et rien ne s'y compacte :
//! un candidat sans l'étiquette est peut-être un nœud annoncé qui n'est pas encore écrit.
//!
//! ## Verrous
//!
//! Un `RwLock` FEUILLE pour les crochets d'écriture : ils le prennent APRÈS
//! avoir relâché le verrou de zone. La construction et la compaction tiennent
//! l'index en écriture PUIS lisent la zone ; la requête tient l'index en
//! lecture PUIS lit la zone. Un seul ordre (index → zone), jamais l'inverse.
//! La construction tient l'index en écriture pendant tout son passage : un
//! crochet concurrent attend, et note son slot APRÈS — rien ne se perd entre
//! la lecture de la zone et la publication de l'index.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

use obrain_common::utils::hash::FxHashMap;
use parking_lot::{Mutex, RwLock, RwLockReadGuard, RwLockUpgradableReadGuard, RwLockWriteGuard};

use crate::etiquettes::{Etiquettes, ids_des_bits};
use crate::record::NodeRecord;

/// Combien de trames des pairs sont gardées tant que l'index n'est pas bâti.
const TRAMES_GARDEES: usize = 4096;

/// Combien d'étiquettes ont un bit du record.
pub(crate) const NB_BITS: usize = 64;

/// Au-delà de ce nombre d'ajouts hors ordre en attente, la liste est fusionnée
/// dès l'écriture (borne la mémoire d'un flot d'`add_label` jamais interrogé).
const SEUIL_FUSION_ECRITURE: usize = 1 << 16;

/// Une requête complète qui a lu plus de ce nombre de candidats périmés (et
/// plus de périmés que de porteurs) déclenche la compaction de la liste.
pub(crate) const SEUIL_COMPACTION: usize = 1024;

/// Slots candidats d'un bit de label.
#[derive(Default)]
struct Liste {
    /// Triée, sans doublon.
    tries: Vec<u32>,
    /// Ajouts arrivés hors ordre (slot ≤ dernier de `tries`), non triés.
    ajouts: Vec<u32>,
}

impl Liste {
    fn ajouter(&mut self, slot: u32) {
        match self.tries.last() {
            Some(&d) if d == slot => {}
            Some(&d) if d > slot => self.ajouts.push(slot),
            _ if !self.ajouts.is_empty() => self.ajouts.push(slot),
            _ => self.tries.push(slot),
        }
        if self.ajouts.len() > SEUIL_FUSION_ECRITURE && self.ajouts.len() * 4 > self.tries.len() {
            self.fusionner();
        }
    }

    fn fusionner(&mut self) {
        if self.ajouts.is_empty() {
            return;
        }
        let mut ajouts = std::mem::take(&mut self.ajouts);
        ajouts.sort_unstable();
        ajouts.dedup();
        let tries = std::mem::take(&mut self.tries);
        let mut out = Vec::with_capacity(tries.len() + ajouts.len());
        let (mut i, mut j) = (0, 0);
        while i < tries.len() && j < ajouts.len() {
            let (a, b) = (tries[i], ajouts[j]);
            if a < b {
                out.push(a);
                i += 1;
            } else if b < a {
                out.push(b);
                j += 1;
            } else {
                out.push(a);
                i += 1;
                j += 1;
            }
        }
        out.extend_from_slice(&tries[i..]);
        out.extend_from_slice(&ajouts[j..]);
        self.tries = out;
    }

    fn octets(&self) -> usize {
        (self.tries.capacity() + self.ajouts.capacity()) * std::mem::size_of::<u32>()
    }
}

/// L'index construit : une liste par bit.
pub(crate) struct Etat {
    listes: Vec<Liste>,
    /// (obrain#594) Slots par ensemble d'étiquettes sans bit.
    ensembles: FxHashMap<u32, Liste>,
}

/// Une liste de l'index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cle {
    Bit(u16),
    Ensemble(u32),
}

impl Cle {
    /// Le record appartient-il à la liste ?
    #[inline]
    pub(crate) fn designe(self, rec: &NodeRecord) -> bool {
        match self {
            Self::Bit(bit) => rec.label_bitset & (1 << bit) != 0,
            Self::Ensemble(ensemble) => rec.ensemble == ensemble,
        }
    }
}

impl Etat {
    fn vide() -> Self {
        Self {
            listes: (0..NB_BITS).map(|_| Liste::default()).collect(),
            ensembles: FxHashMap::default(),
        }
    }

    fn noter(&mut self, slot: u32, etiquettes: Etiquettes) {
        for bit in ids_des_bits(etiquettes.bits) {
            self.listes[usize::from(bit)].ajouter(slot);
        }
        if etiquettes.ensemble != 0 {
            (self.ensembles.entry(etiquettes.ensemble).or_default()).ajouter(slot);
        }
    }

    fn toutes(&self) -> impl Iterator<Item = &Liste> {
        self.listes.iter().chain(self.ensembles.values())
    }

    fn liste_mut(&mut self, cle: Cle) -> &mut Liste {
        match cle {
            Cle::Bit(bit) => &mut self.listes[usize::from(bit)],
            Cle::Ensemble(ensemble) => self.ensembles.entry(ensemble).or_default(),
        }
    }

    fn liste(&self, cle: Cle) -> Option<&Liste> {
        match cle {
            Cle::Bit(bit) => self.listes.get(usize::from(bit)),
            Cle::Ensemble(ensemble) => self.ensembles.get(&ensemble),
        }
    }

    /// Candidats triés du bit `bit`. Appelé seulement après
    /// [`IndexLabels::lecture_prete`], qui a fusionné la liste.
    pub(crate) fn candidats(&self, cle: Cle) -> &[u32] {
        self.liste(cle).map_or(&[], |liste| {
            debug_assert!(liste.ajouts.is_empty());
            &liste.tries
        })
    }
}

/// Instantané de diagnostic de l'index (tests, mesures).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiagnosticIndexLabels {
    /// Est-il construit en ce moment ?
    pub construit: bool,
    /// Constructions depuis l'ouverture (1re requête + une par invalidation).
    pub constructions: u64,
    /// Requêtes servies par l'index.
    pub requetes: u64,
    /// Compactions de listes.
    pub compactions: u64,
    /// Entrées tenues (somme des listes, ajouts compris).
    pub entrees: u64,
    /// Octets réservés par les listes.
    pub octets: u64,
}

/// L'index label → slots d'un `Writer`.
pub(crate) struct IndexLabels {
    /// D'autres processus écrivent la même zone.
    partage: bool,
    /// Ce que les pairs ont annoncé quand l'index n'était pas bâti.
    annoncees: Mutex<VecDeque<(u32, Etiquettes)>>,
    etat: RwLock<Option<Etat>>,
    constructions: AtomicU64,
    requetes: AtomicU64,
    compactions: AtomicU64,
}

impl IndexLabels {
    pub(crate) fn new(partage: bool) -> Self {
        Self {
            partage,
            annoncees: Mutex::default(),
            etat: RwLock::new(None),
            constructions: AtomicU64::new(0),
            requetes: AtomicU64::new(0),
            compactions: AtomicU64::new(0),
        }
    }

    pub(crate) fn partage(&self) -> bool {
        self.partage
    }

    /// Crochet d'écriture : `bits` vient d'apparaître (ou de revivre) au slot
    /// `slot`. À appeler APRÈS l'écriture de la zone, verrou de zone relâché.
    /// Sans effet tant que l'index n'est pas construit : la construction lira
    /// la zone, écriture comprise.
    pub(crate) fn noter(&self, slot: u32, etiquettes: Etiquettes) {
        if etiquettes == Etiquettes::default() {
            return;
        }
        if let Some(e) = self.etat.write().as_mut() {
            e.noter(slot, etiquettes);
        }
    }

    /// Un pair écrit, ou va écrire, ces étiquettes au slot `slot`.
    pub(crate) fn annoncer(&self, slot: u32, etiquettes: Etiquettes) {
        if etiquettes == Etiquettes::default() {
            return;
        }
        let mut etat = self.etat.write();
        if let Some(e) = etat.as_mut() {
            e.noter(slot, etiquettes);
            return;
        }
        let mut annoncees = self.annoncees.lock();
        if annoncees.len() == TRAMES_GARDEES {
            annoncees.pop_front();
        }
        annoncees.push_back((slot, etiquettes));
    }

    /// Oublie l'index : la prochaine requête le reconstruit depuis la zone.
    pub(crate) fn invalider(&self) {
        *self.etat.write() = None;
    }

    /// Garde qui invalide l'index à sa destruction (y compris sur `?`).
    pub(crate) fn garde_invalidation(&self) -> GardeInvalidation<'_> {
        self.invalider();
        GardeInvalidation(self)
    }

    /// Rend l'index en LECTURE, construit et la liste `bit` fusionnée.
    ///
    /// `batir` reçoit un collecteur `(slot, label_bitset)` et doit lui passer
    /// chaque record NON tombstoné de toute la zone (tous, en écriture partagée : un pair
    /// qui annule sa suppression n'en dit pas les étiquettes sans bit) ; il rend `false` en cas
    /// d'échec (l'index reste alors non construit et l'appelant balaie). Il est
    /// appelé index tenu en ÉCRITURE : il peut lire la zone, pas reprendre
    /// l'index.
    pub(crate) fn lecture_prete(
        &self,
        cle: Cle,
        batir: impl FnOnce(&mut dyn FnMut(u32, Etiquettes)) -> bool,
    ) -> Option<RwLockReadGuard<'_, Option<Etat>>> {
        let g = self.etat.upgradable_read();
        if (g.as_ref()).is_some_and(|e| e.liste(cle).is_none_or(|l| l.ajouts.is_empty())) {
            self.requetes.fetch_add(1, Ordering::Relaxed);
            return Some(RwLockUpgradableReadGuard::downgrade(g));
        }
        let mut w = RwLockUpgradableReadGuard::upgrade(g);
        if w.is_none() {
            let mut e = Etat::vide();
            if !batir(&mut |slot, etiquettes| e.noter(slot, etiquettes)) {
                return None;
            }
            for (slot, etiquettes) in self.annoncees.lock().drain(..) {
                e.noter(slot, etiquettes);
            }
            // La croissance par doublement réserve jusqu'à 2× : 32 Mo pour
            // 5 M d'entrées mesurées, 20 Mo utiles.
            for l in e.listes.iter_mut().chain(e.ensembles.values_mut()) {
                l.tries.shrink_to_fit();
            }
            *w = Some(e);
            self.constructions.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(e) = w.as_mut() {
            e.liste_mut(cle).fusionner();
        }
        self.requetes.fetch_add(1, Ordering::Relaxed);
        Some(RwLockWriteGuard::downgrade(w))
    }

    /// Compacte la liste `bit` : ne garde que les slots pour lesquels
    /// `garder(slot)` est vrai. `filtrer` reçoit la liste et rend les slots à
    /// garder ; il est appelé index tenu en ÉCRITURE (même ordre de verrous que
    /// la construction).
    pub(crate) fn compacter(&self, cle: Cle, filtrer: impl FnOnce(&[u32]) -> Option<Vec<u32>>) {
        if self.partage {
            return;
        }
        let mut w = self.etat.write();
        let Some(e) = w.as_mut() else {
            return;
        };
        let liste = e.liste_mut(cle);
        liste.fusionner();
        if let Some(gardes) = filtrer(&liste.tries) {
            liste.tries = gardes;
            self.compactions.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn diagnostic(&self) -> DiagnosticIndexLabels {
        let g = self.etat.read();
        let (construit, entrees, octets) = match g.as_ref() {
            Some(e) => (
                true,
                (e.toutes())
                    .map(|l| (l.tries.len() + l.ajouts.len()) as u64)
                    .sum(),
                e.toutes().map(|l| l.octets() as u64).sum(),
            ),
            None => (false, 0, 0),
        };
        DiagnosticIndexLabels {
            construit,
            constructions: self.constructions.load(Ordering::Relaxed),
            requetes: self.requetes.load(Ordering::Relaxed),
            compactions: self.compactions.load(Ordering::Relaxed),
            entrees,
            octets,
        }
    }
}

/// Voir [`IndexLabels::garde_invalidation`].
pub(crate) struct GardeInvalidation<'a>(&'a IndexLabels);

impl Drop for GardeInvalidation<'_> {
    fn drop(&mut self) {
        self.0.invalider();
    }
}

/// Bits que l'écriture de `nouveau` par-dessus `ancien` doit noter.
///
/// Un record vivant (non tombstoné) qui portait déjà un bit figure déjà dans sa
/// liste (invariant) : seuls les bits NOUVEAUX sont à noter. Un record
/// tombstoné a pu être compacté hors de toutes ses listes : s'il revit, tous
/// ses bits sont à noter.
pub(crate) fn a_noter(ancien: Etiquettes, ancien_tombstone: bool, neuf: Etiquettes) -> Etiquettes {
    if ancien_tombstone {
        return neuf;
    }
    Etiquettes {
        bits: neuf.bits & !ancien.bits,
        ensemble: if neuf.ensemble == ancien.ensemble {
            0
        } else {
            neuf.ensemble
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn liste_fusion_triee_sans_doublon() {
        let mut l = Liste::default();
        for s in [1, 3, 5, 5, 2, 9, 3, 4, 10] {
            l.ajouter(s);
        }
        l.fusionner();
        assert_eq!(l.tries, vec![1, 2, 3, 4, 5, 9, 10]);
        assert!(l.ajouts.is_empty());
    }

    #[test]
    fn seul_ce_qui_est_neuf_est_note_sauf_pour_un_revenant() {
        let e = |bits, ensemble| Etiquettes { bits, ensemble };
        assert_eq!(a_noter(e(0b011, 0), false, e(0b110, 0)), e(0b100, 0));
        assert_eq!(a_noter(e(0b011, 7), true, e(0b011, 7)), e(0b011, 7));
        assert_eq!(a_noter(e(0b011, 7), false, e(0b001, 7)), e(0, 0));
        assert_eq!(a_noter(e(0b011, 7), false, e(0b011, 8)), e(0, 8));
    }
}
