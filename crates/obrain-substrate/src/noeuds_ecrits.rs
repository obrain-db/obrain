//! ── LES NŒUDS ÉCRITS DEPUIS UNE DATE (obrain#731) ─────────────────────────────
//!
//! Un index gardé sur disque décrit la base à une date, une fin du WAL. Il lui manque ce que
//! des nœuds sont devenus depuis : le WAL les nomme, et l'index se complète en les relisant.
//! Mais un checkpoint tronque le WAL tous les 8 Mio, et l'index était alors à rebâtir en entier.
//!
//! Avant de partir, un segment laisse donc ici les nœuds qu'il nomme, tant que la base garde un
//! index : huit octets par nœud, son numéro et la dernière place où il est nommé. Un seul
//! fichier, au plus [`PLAFOND`] nœuds, les segments les plus vieux sortant les premiers.
//!
//! Un trou entre deux segments fait oublier ce qui le précède, et une date d'avant le plus vieux
//! segment n'a pas de réponse : l'index est alors rebâti. Rien n'est supposé.

use std::collections::VecDeque;
use std::io;
use std::path::Path;

use crate::vec_column::EntityKind;
use crate::wal::{WAL_HEADER_SIZE, WalPayload, WalRecord};

/// Le fichier, à côté du WAL.
const FICHIER: &str = "substrate.noeuds_ecrits";
const MAGIE: &[u8; 8] = b"OBNECR01";
/// Au-delà, compléter un index coûterait plus que de le rebâtir.
const PLAFOND: usize = 1 << 20;
const ENTETE: usize = 24;

/// Un nœud, et la dernière place où un segment le nomme ([`u32::MAX`] : au moins là).
type Mention = [u32; 2];

/// Les nœuds nommés entre deux fins du WAL.
#[derive(Debug, PartialEq)]
struct Segment {
    de: u64,
    a: u64,
    mentions: Vec<Mention>,
}

impl Segment {
    /// Ceux qui sont nommés à partir de `date`.
    fn depuis(&self, date: u64) -> impl Iterator<Item = u32> + '_ {
        let place = date.saturating_sub(self.de);
        (self.mentions.iter())
            .filter(move |[_, derniere]| u64::from(*derniere) >= place || *derniere == u32::MAX)
            .map(|[noeud, _]| *noeud)
    }
}

/// Un index que ces nœuds peuvent compléter est-il gardé dans `dossier` ?
fn un_index_est_garde(dossier: &Path) -> bool {
    use crate::file::zone;
    let prefixes = [
        zone::PREFIXE_INDEX_TEXTE.to_string(),
        zone::prefixe_de_palier(0),
        crate::props_trigram_index::FICHIER_PREFIXE.to_string(),
    ];
    let Ok(entrees) = std::fs::read_dir(dossier) else {
        return false;
    };
    (entrees.flatten()).any(|entree| {
        let nom = entree.file_name();
        let nom = nom.to_string_lossy();
        prefixes.iter().any(|prefixe| nom.starts_with(prefixe))
    })
}

/// À appeler avant de tronquer un segment, sous la même exclusion : ce que `lire` rend est tout
/// ce qu'il contient, de la date `de` à la date `a`.
///
/// Un échec n'empêche pas de tronquer : il laisse un trou.
pub(crate) fn retenir(
    dossier: &Path,
    (de, a): (u64, u64),
    lire: impl FnOnce() -> io::Result<Vec<u8>>,
) -> io::Result<()> {
    let es = crate::es::espace();
    let chemin = dossier.join(FICHIER);
    if !un_index_est_garde(dossier) {
        if es.existe(&chemin) {
            es.supprimer(&chemin)?;
        }
        return Ok(());
    }
    let mut segments = lire_segments(&chemin);
    // Une troncature qui a échoué après nous avoir appelés se refait, plus longue.
    if segments.back().is_some_and(|dernier| dernier.de == de) {
        segments.pop_back();
    }
    if segments.back().is_some_and(|dernier| dernier.a != de) {
        segments.clear();
    }
    match dans_le_wal(&lire()?) {
        Some(mentions) => segments.push_back(Segment { de, a, mentions }),
        None => segments.clear(),
    }
    while segments.iter().map(|s| s.mentions.len()).sum::<usize>() > PLAFOND {
        segments.pop_front();
    }
    let provisoire = chemin.with_extension("tmp");
    es.ecrire_synchronise(&provisoire, &en_octets(&segments))?;
    es.renommer(&provisoire, &chemin)?;
    es.synchroniser_repertoire(dossier)
}

/// Les nœuds écrits de `date` à `jusqu_a`, la fin du dernier segment tronqué. `None` : on ne les
/// connaît pas tous.
pub(crate) fn depuis(dossier: &Path, date: u64, jusqu_a: u64) -> Option<Vec<u32>> {
    let segments = lire_segments(&dossier.join(FICHIER));
    if segments.back()?.a != jusqu_a || segments.front()?.de > date {
        return None;
    }
    let voulus = segments.iter().filter(|s| s.a > date);
    Some(voulus.flat_map(|s| s.depuis(date)).collect())
}

fn en_octets(segments: &VecDeque<Segment>) -> Vec<u8> {
    let mut octets = MAGIE.to_vec();
    for segment in segments {
        let debut = octets.len();
        octets.extend(segment.de.to_le_bytes());
        octets.extend(segment.a.to_le_bytes());
        octets.extend((segment.mentions.len() as u32).to_le_bytes());
        octets.extend([0; 4]);
        let mots = segment.mentions.as_flattened();
        octets.extend(mots.iter().flat_map(|mot| mot.to_le_bytes()));
        let controle = crc32fast::hash(&octets[debut..]);
        octets[debut + 20..debut + 24].copy_from_slice(&controle.to_le_bytes());
    }
    octets
}

/// Ceux qui se suivent et sont intacts, depuis le premier.
fn lire_segments(chemin: &Path) -> VecDeque<Segment> {
    let mut segments = VecDeque::new();
    let octets = crate::es::espace().lire_tout(chemin).unwrap_or_default();
    let Some(mut reste) = octets.strip_prefix(MAGIE) else {
        return segments;
    };
    while let Some(segment) = lire_un_segment(&mut reste) {
        if (segments.back()).is_some_and(|dernier: &Segment| dernier.a != segment.de) {
            break;
        }
        segments.push_back(segment);
    }
    segments
}

fn lire_un_segment(reste: &mut &[u8]) -> Option<Segment> {
    let entete = reste.get(..ENTETE)?;
    let u64_a = |place: usize| u64::from_le_bytes(entete[place..place + 8].try_into().unwrap());
    let u32_a = |place: usize| u32::from_le_bytes(entete[place..place + 4].try_into().unwrap());
    let corps = reste.get(ENTETE..ENTETE + 8 * u32_a(16) as usize)?;
    let mut controle = crc32fast::Hasher::new();
    controle.update(&entete[..20]);
    controle.update(&[0; 4]);
    controle.update(corps);
    if controle.finalize() != u32_a(20) {
        return None;
    }
    let segment = Segment {
        de: u64_a(0),
        a: u64_a(8),
        mentions: (corps.as_chunks::<8>().0.iter())
            .map(|octets| {
                let (mots, _) = octets.as_chunks::<4>();
                [mots[0], mots[1]].map(u32::from_le_bytes)
            })
            .collect(),
    };
    *reste = &reste[ENTETE + corps.len()..];
    Some(segment)
}

/// Les nœuds que nomment des trames entières du WAL, chacun une fois : ceux dont une valeur,
/// une étiquette ou l'existence a pu changer. Les places se comptent depuis `octets`.
///
/// `None` : une trame ne se lit pas, ou des nœuds ont changé de numéro.
pub(crate) fn dans_le_wal(octets: &[u8]) -> Option<Vec<Mention>> {
    let mut mentions: Vec<Mention> = Vec::new();
    let mut rangs = obrain_common::utils::hash::FxHashMap::default();
    let mut reste = octets;
    while !reste.is_empty() {
        // Réservés nuls et trame dans les bornes, comme `merge_wal_inline_props` : on refuse,
        // on ne resynchronise pas.
        let entete = reste.get(..WAL_HEADER_SIZE)?;
        let longueur = u32::from_le_bytes(entete[..4].try_into().ok()?) as usize;
        if entete[6..8] != [0, 0] || WAL_HEADER_SIZE + longueur > reste.len() {
            return None;
        }
        let (trame, lus) = WalRecord::decode(reste).ok()?;
        if let Some(noeud) = noeud_nomme(&trame.payload).ok()? {
            let place = u32::try_from(octets.len() - reste.len()).unwrap_or(u32::MAX);
            let rang = *rangs.entry(noeud).or_insert(mentions.len());
            match mentions.get_mut(rang) {
                Some(mention) => mention[1] = place,
                None => mentions.push([noeud, place]),
            }
        }
        reste = &reste[lus..];
    }
    Some(mentions)
}

/// `Err` : des nœuds changent de numéro.
fn noeud_nomme(trame: &WalPayload) -> Result<Option<u32>, ()> {
    let du_noeud = |nature: u8, id: u64| (nature == EntityKind::Node as u8).then_some(id as u32);
    Ok(match trame {
        WalPayload::HilbertRepermute { .. }
        | WalPayload::HilbertRepermuteV2 { .. }
        | WalPayload::CompactCommunity { .. }
        | WalPayload::CompactCommunityV2 { .. } => return Err(()),
        WalPayload::NodeInsert { node_id, .. }
        | WalPayload::NodeInsertV3 { node_id, .. }
        | WalPayload::NodeUpdate { node_id, .. }
        | WalPayload::NodeUpdateV3 { node_id, .. }
        | WalPayload::NodeDelete { node_id }
        | WalPayload::NodePropHeadUpdate { node_id, .. }
        | WalPayload::PropSet { node_id, .. }
        | WalPayload::PropDelete { node_id, .. }
        | WalPayload::PropSetInline { node_id, .. }
        | WalPayload::PropSetVersioned { node_id, .. }
        | WalPayload::PropRemoveInline { node_id, .. }
        | WalPayload::EnsembleNoeud { node_id, .. }
        | WalPayload::TxNoeudEnAttente { node_id, .. }
        | WalPayload::TxPairEtiquettes { node_id, .. }
        | WalPayload::TxPairEnsemble { node_id, .. } => Some(*node_id),
        // Une valeur qui tient dans la page de tête de son nœud ne déplace pas cette tête : la
        // déclaration de l'écriture est tout ce qui le nomme (obrain#662).
        WalPayload::TxProprieteAvant {
            entity_kind, id, ..
        }
        | WalPayload::TxPairPropriete {
            entity_kind, id, ..
        }
        | WalPayload::TxPairSuppression {
            entity_kind, id, ..
        } => du_noeud(*entity_kind, *id),
        WalPayload::VecColumnWrite {
            entity_kind, slot, ..
        }
        | WalPayload::VecColumnSet {
            entity_kind, slot, ..
        }
        | WalPayload::BlobColumnWrite {
            entity_kind, slot, ..
        }
        | WalPayload::BlobColumnClear {
            entity_kind, slot, ..
        } => du_noeud(*entity_kind, u64::from(*slot)),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trame(payload: WalPayload) -> Vec<u8> {
        let trame = WalRecord {
            lsn: 1,
            timestamp: 0,
            flags: 0,
            payload,
        };
        trame.encode().unwrap()
    }

    fn supprime(noeuds: &[u32]) -> Vec<u8> {
        (noeuds.iter())
            .flat_map(|n| trame(WalPayload::NodeDelete { node_id: *n }))
            .collect()
    }

    /// Un dossier où un index est gardé.
    fn dossier() -> tempfile::TempDir {
        let dossier = tempfile::tempdir().unwrap();
        std::fs::write(dossier.path().join("substrate.textidx.doc.texte"), b"").unwrap();
        dossier
    }

    #[test]
    fn les_segments_qui_se_suivent_repondent_depuis_le_premier() {
        let d = dossier();
        let retenir = |de, a, noeuds: &[u32]| {
            retenir(d.path(), (de, a), || Ok(supprime(noeuds))).unwrap();
        };
        retenir(10, 20, &[1, 2, 1]);
        retenir(20, 35, &[3]);
        assert_eq!(depuis(d.path(), 10, 35), Some(vec![1, 2, 3]));
        assert_eq!(depuis(d.path(), 20, 35), Some(vec![3]));
        assert_eq!(depuis(d.path(), 9, 35), None, "avant le premier");
        assert_eq!(depuis(d.path(), 10, 36), None, "un segment a manqué");
        // La troncature a échoué : le même segment revient, plus long.
        retenir(20, 40, &[3, 4]);
        assert_eq!(depuis(d.path(), 10, 40), Some(vec![1, 2, 3, 4]));
        // Un trou : on ne sait plus rien d'avant.
        retenir(50, 60, &[5]);
        assert_eq!(depuis(d.path(), 40, 60), None);
        assert_eq!(depuis(d.path(), 50, 60), Some(vec![5]));
    }

    #[test]
    fn une_date_au_milieu_d_un_segment_n_en_prend_que_la_suite() {
        let d = dossier();
        let une = supprime(&[1]).len() as u64;
        let fin = 100 + 4 * une;
        retenir(d.path(), (100, fin), || Ok(supprime(&[1, 2, 1, 3]))).unwrap();
        let depuis = |rang: u64| depuis(d.path(), 100 + rang * une, fin).unwrap();
        assert_eq!(depuis(0), [1, 2, 3]);
        assert_eq!(depuis(1), [1, 2, 3], "1 est nommé deux fois");
        assert_eq!(depuis(2), [1, 3]);
        assert_eq!(depuis(3), [3]);
        assert_eq!(depuis(4), [0; 0]);
    }

    #[test]
    fn ce_qui_ne_se_lit_pas_n_a_pas_de_reponse() {
        let d = dossier();
        retenir(d.path(), (0, 10), || Ok(supprime(&[1]))).unwrap();
        let dechiree = supprime(&[2])[..20].to_vec();
        retenir(d.path(), (10, 30), || Ok(dechiree)).unwrap();
        assert_eq!(depuis(d.path(), 0, 30), None);
        retenir(d.path(), (30, 40), || Ok(supprime(&[3]))).unwrap();
        assert_eq!(depuis(d.path(), 30, 40), Some(vec![3]));

        let permutation = WalPayload::HilbertRepermute {
            permutation: vec![0, 2, 1],
        };
        retenir(d.path(), (40, 50), || Ok(trame(permutation))).unwrap();
        assert_eq!(depuis(d.path(), 30, 50), None);

        // Un octet changé dans le fichier.
        retenir(d.path(), (50, 60), || Ok(supprime(&[7]))).unwrap();
        let chemin = d.path().join(FICHIER);
        let mut octets = std::fs::read(&chemin).unwrap();
        *octets.last_mut().unwrap() ^= 1;
        std::fs::write(&chemin, octets).unwrap();
        assert_eq!(depuis(d.path(), 50, 60), None);
    }

    #[test]
    fn le_fichier_ne_grandit_pas_sans_fin_et_part_avec_le_dernier_index() {
        let d = dossier();
        let lot = |rang: u32| (rang * 400_000..(rang + 1) * 400_000).collect::<Vec<u32>>();
        for rang in 0..4u32 {
            let dates = (u64::from(rang), u64::from(rang) + 1);
            retenir(d.path(), dates, || Ok(supprime(&lot(rang)))).unwrap();
        }
        assert_eq!(depuis(d.path(), 1, 4), None, "sorti");
        assert_eq!(depuis(d.path(), 2, 4).unwrap().len(), 800_000);
        std::fs::remove_file(d.path().join("substrate.textidx.doc.texte")).unwrap();
        retenir(d.path(), (4, 5), || panic!("personne n'en a besoin")).unwrap();
        assert!(!d.path().join(FICHIER).exists());
    }
}
