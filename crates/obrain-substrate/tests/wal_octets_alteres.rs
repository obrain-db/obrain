//! Un `substrate.wal` aux octets altérés : une erreur ou un préfixe, jamais une panique, une
//! boucle ni une valeur inventée.
//!
//! Les altérations sont tirées d'une graine fixe : un échec se rejoue à l'identique, et le
//! message donne de quoi le retrouver.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

use obrain_common::types::{PropertyKey, Value};
use obrain_core::graph::{GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;
use obrain_substrate::wal::{WalPayload, WalRecord};
use obrain_substrate::wal_io::WalReader;

/// Longueur (4), nature, drapeaux, réservé (2), LSN (8), horodatage (8), CRC (4).
const ENTETE: usize = 28;

/// Suite pseudo-aléatoire de Marsaglia (xorshift64).
struct Hasard(u64);

impl Hasard {
    fn suivant(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn sous(&mut self, borne: usize) -> usize {
        usize::try_from(self.suivant() % borne as u64).unwrap()
    }
}

/// Une altération, décrite pour le message d'échec.
fn alterer(octets: &mut Vec<u8>, hasard: &mut Hasard) -> String {
    let position = hasard.sous(octets.len());
    let longueur = 1 + hasard.sous(64);
    let fin = (position + longueur).min(octets.len());
    match hasard.sous(6) {
        0 => {
            let bit = hasard.sous(8);
            octets[position] ^= 1 << bit;
            format!("bit {bit} de l'octet {position} inversé")
        }
        1 => {
            octets.truncate(position);
            format!("coupé à {position}")
        }
        2 => {
            octets[position..fin].fill(0);
            format!("{position}..{fin} mis à zéro")
        }
        3 => {
            for octet in &mut octets[position..fin] {
                *octet = hasard.suivant().to_le_bytes()[0];
            }
            format!("{position}..{fin} tiré au hasard")
        }
        4 => {
            octets.drain(position..fin);
            format!("{position}..{fin} retiré")
        }
        _ => {
            let bloc = octets[position..fin].to_vec();
            octets.splice(fin..fin, bloc);
            format!("{position}..{fin} doublé")
        }
    }
}

/// Une trame de chaque forme qui porte une longueur, et quelques fixes.
fn trames() -> Vec<Vec<u8>> {
    let cle = || "nom".to_string();
    let charges = [
        WalPayload::NodeInsert {
            node_id: 7,
            label_bitset: 3,
        },
        WalPayload::EdgeInsert {
            edge_id: 9,
            src: 1,
            dst: 2,
            edge_type: 4,
            weight_u16: 5,
        },
        WalPayload::StringIntern {
            page_id: 1,
            offset: 2,
            bytes: vec![1, 2, 3],
        },
        WalPayload::LabelIntern {
            label_id: 1,
            name: "Étiquette".into(),
        },
        WalPayload::CentralityUpdate {
            updates: vec![(1, 2), (3, 4)],
        },
        WalPayload::HilbertRepermuteV2 {
            permutation: vec![2, 1, 0],
            epoch: 1,
            engram_members: vec![(1, vec![1, 2]), (2, vec![3])],
            engram_bitsets: vec![(1, 2)],
        },
        WalPayload::PropSetInline {
            node_id: 7,
            key: cle(),
            value_bincode: vec![0; 40],
        },
        WalPayload::ExternalEdgeInsert {
            edge_id: 1,
            src: 2,
            edge_type: "T".into(),
            to_host: Some("hote".into()),
            to_store: "base".into(),
            to_key: cle(),
        },
        WalPayload::SimplexSet {
            simplex_id: 1,
            kind: 2,
            flags: 0,
            type_id: 3,
            members: vec![1, 2, 3],
            props: vec![4, 5],
        },
        WalPayload::BlobColumnWrite {
            entity_kind: 0,
            slot: 1,
            key: cle(),
            tagged: vec![6; 300],
        },
        WalPayload::VecColumnSet {
            entity_kind: 0,
            slot: 1,
            key: cle(),
            vector: vec![0.5; 16],
        },
        WalPayload::TxCommit { tx: 12 },
    ];
    (charges.into_iter().zip(1..))
        .map(|(payload, lsn)| {
            let trame = WalRecord {
                lsn,
                timestamp: 1_700_000_000_000_000,
                flags: 0,
                payload,
            };
            let mut octets = Vec::new();
            trame.encode_into(&mut octets).expect("encodage");
            octets
        })
        .collect()
}

/// Rend à une trame altérée une longueur et un CRC justes : le décodeur va alors jusqu'au
/// contenu.
fn resceller(trame: &mut [u8]) {
    let longueur = u32::try_from(trame.len() - ENTETE).unwrap();
    trame[..4].copy_from_slice(&longueur.to_le_bytes());
    trame[6..8].fill(0);
    let mut crc = crc32fast::Hasher::new();
    crc.update(&trame[..24]);
    crc.update(&trame[ENTETE..]);
    trame[24..28].copy_from_slice(&crc.finalize().to_le_bytes());
}

#[test]
fn une_trame_alteree_ne_se_decode_pas() {
    let trames = trames();
    let mut hasard = Hasard(0x5EED_0001);
    for tour in 0..60_000 {
        let origine = &trames[hasard.sous(trames.len())];
        let mut trame = origine.clone();
        let quoi = alterer(&mut trame, &mut hasard);
        // Un octet mis à zéro qui l'était déjà, ou une suite après la trame, ne changent rien.
        if trame.starts_with(origine) {
            continue;
        }
        let lue = catch_unwind(|| WalRecord::decode(&trame).is_ok());
        assert_eq!(
            lue.ok(),
            Some(false),
            "tour {tour} : {quoi} dans {origine:02x?}"
        );
    }
}

/// Le CRC arrête une corruption ; il n'arrête pas un binaire fautif ni un fichier fabriqué.
/// Une longueur absurde dans le contenu ne doit pas faire réserver des gigaoctets.
#[test]
fn un_contenu_au_hasard_sous_un_crc_juste_rend_une_erreur() {
    let trames = trames();
    let mut hasard = Hasard(0x5EED_0002);
    let mut lues = 0;
    for tour in 0..60_000 {
        let origine = &trames[hasard.sous(trames.len())];
        let mut contenu = origine[ENTETE..].to_vec();
        let quoi = alterer(&mut contenu, &mut hasard);
        let mut trame = origine[..ENTETE].to_vec();
        trame.extend(contenu);
        resceller(&mut trame);
        match catch_unwind(|| WalRecord::decode(&trame).is_ok()) {
            Ok(bien) => lues += usize::from(bien),
            Err(_) => panic!("tour {tour} : {quoi} dans le contenu de {origine:02x?}"),
        }
    }
    assert!(lues > 0, "aucun contenu altéré n'est resté lisible");
}

#[test]
fn la_lecture_d_un_journal_altere_finit() {
    let journal: Vec<u8> = trames().concat();
    let entieres = trames().len();
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("substrate.wal");
    let mut hasard = Hasard(0x5EED_0003);
    for tour in 0..4_000 {
        let mut octets = journal.clone();
        let mut quoi = alterer(&mut octets, &mut hasard);
        if !octets.is_empty() && hasard.sous(2) == 0 {
            quoi = format!("{quoi}, {}", alterer(&mut octets, &mut hasard));
        }
        std::fs::write(&chemin, &octets).unwrap();
        let lues = catch_unwind(|| {
            let lecteur = WalReader::open(&chemin).expect("ouverture");
            // Deux blocs doublés ajoutent au plus deux trames.
            (lecteur.iter_from(0).take(entieres + 10).count()) <= entieres + 2
        });
        assert_eq!(lues.ok(), Some(true), "tour {tour} : {quoi}");
    }
}

fn copier(de: &Path, vers: &Path) {
    std::fs::create_dir_all(vers).unwrap();
    for entree in std::fs::read_dir(de).unwrap() {
        let entree = entree.unwrap();
        let cible = vers.join(entree.file_name());
        if entree.file_type().unwrap().is_dir() {
            copier(&entree.path(), &cible);
        } else {
            std::fs::copy(entree.path(), cible).unwrap();
        }
    }
}

/// Le texte que porte le nœud `i` de `etiquette` : assez long pour une colonne à part.
fn texte(etiquette: &str, i: i64) -> String {
    format!("{etiquette}{i}").repeat(400)
}

/// Combien de nœuds de `etiquette` ont leurs deux valeurs. Une valeur présente est juste.
fn complets(store: &SubstrateStore, etiquette: &str) -> usize {
    (store.nodes_by_label(etiquette).into_iter())
        .filter(|&id| {
            let i = store.get_node_property(id, &PropertyKey::new("i"));
            let t = store.get_node_property(id, &PropertyKey::new("texte"));
            let attendus = (0..PAR_ETIQUETTE).map(|i| (i, texte(etiquette, i)));
            for (nom, valeur) in [("i", &i), ("texte", &t)] {
                let juste = match valeur {
                    None => true,
                    Some(Value::Int64(i)) => (0..PAR_ETIQUETTE).contains(i),
                    Some(Value::String(t)) => attendus.clone().any(|(_, a)| a == t.as_str()),
                    Some(_) => false,
                };
                assert!(juste, "`{nom}` de {etiquette} {id:?} vaut {valeur:?}");
            }
            match (i, t) {
                (Some(Value::Int64(i)), Some(Value::String(t))) => {
                    assert_eq!(t.as_str(), texte(etiquette, i), "{etiquette} {i}");
                    true
                }
                _ => false,
            }
        })
        .count()
}

const PAR_ETIQUETTE: i64 = 12;

/// Une base dont le journal est altéré : l'ouverture la refuse, ou en rend un préfixe. Ce que
/// le dernier checkpoint tenait n'en dépend pas, et aucune valeur n'est inventée.
#[test]
fn une_base_au_journal_altere_garde_ce_que_le_checkpoint_tenait() {
    let dossier = tempfile::tempdir().unwrap();
    let (vivante, modele) = (
        dossier.path().join("vivante"),
        dossier.path().join("modele"),
    );
    {
        let store = SubstrateStore::create(&vivante).expect("création");
        store.definir_seuil_checkpoint(0);
        let peupler = |etiquette: &str| {
            for i in 0..PAR_ETIQUETTE {
                let id = store.create_node(&[etiquette]);
                store.set_node_property(id, "i", Value::Int64(i));
                let texte = texte(etiquette, i);
                store.set_node_property(id, "texte", Value::from(texte.as_str()));
            }
        };
        peupler("Avant");
        // Un nom neuf va aussitôt au dictionnaire, pas au journal.
        store.create_node(&["Apres"]);
        store.checkpoint().expect("checkpoint");
        copier(&vivante, &modele);
        peupler("Apres");
        // Les zones du checkpoint et le journal d'après, avant que la fermeture le solde :
        // c'est le rejeu qui rend la suite.
        std::fs::copy(vivante.join("substrate.wal"), modele.join("substrate.wal")).unwrap();
    }
    let journal = std::fs::read(modele.join("substrate.wal")).unwrap();

    let mut hasard = Hasard(0x5EED_0004);
    let (mut refus, mut rejoues) = (0, 0);
    for tour in 0..120 {
        let base = dossier.path().join(format!("base{tour}"));
        copier(&modele, &base);
        let mut octets = journal.clone();
        let quoi = alterer(&mut octets, &mut hasard);
        std::fs::write(base.join("substrate.wal"), &octets).unwrap();
        let lue = catch_unwind(AssertUnwindSafe(|| {
            let store = SubstrateStore::open(&base).ok()?;
            complets(&store, "Apres");
            Some((
                complets(&store, "Avant"),
                store.nodes_by_label("Apres").len(),
            ))
        }));
        match lue {
            Err(_) => panic!("tour {tour} : {quoi}"),
            Ok(None) => refus += 1,
            Ok(Some((avant, apres))) => {
                assert_eq!(avant, 12, "tour {tour} : {quoi}");
                assert!(
                    (1..=13).contains(&apres),
                    "tour {tour} : {quoi}, {apres} nœuds"
                );
                rejoues += usize::from(apres > 1);
            }
        }
        std::fs::remove_dir_all(&base).unwrap();
    }
    assert!(rejoues > 60, "{rejoues} journaux rejoués, {refus} refusés");
}
