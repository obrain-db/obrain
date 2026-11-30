//! #181 — activation EXPLICITE des carriers dans le lot de nœuds.
//!
//! `OBRAIN_PROPS_SLOTS_512=1` : le lot de nœuds pose des carriers packés.
//! Variable absente ou `0` : le lot garde ses pages de 4 Kio. Le chemin
//! unitaire, lui, garde son défaut (`slots_512_actifs` : actif si absente).
//!
//! Chaque cellule {absente, `0`, `1`} × {lot, unitaire} tourne dans un
//! PROCESSUS ENFANT : le parent ne modifie jamais la variable de son propre
//! processus, il la pose ou la retire sur la commande de l'enfant. Aucune
//! concurrence de variable dans le runner.
//!
//! Oracles, par cellule : égalité d'ensembles typés avant fermeture et après
//! réouverture en lecture seule ; empreinte de la disposition (octets bruts
//! de `substrate.props.v2`) ; nombre de carriers ; genre de tête des nœuds.
//! Ce témoin ne dit rien du seuil de 400 o, de la lecture par un autre
//! binaire, ni du comportement après une panne.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::Path;

use obrain_common::types::{NodeId, PropertyKey, Value};
use obrain_core::graph::traits::{GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;
use obrain_substrate::unite::{UniteAddr, decode_unite};

const VAR: &str = "OBRAIN_PROPS_SLOTS_512";
const ENV_ENFANT: &str = "OBRAIN_181_ENFANT_DIR";
const ENV_CHEMIN: &str = "OBRAIN_181_ENFANT_CHEMIN";
const ENV_CELLULE: &str = "OBRAIN_181_ENFANT_CELLULE";
const PAGE: usize = 4096;
const MAGIC_CARRIER: u32 = 0xC5A2_50C8;
const MAGIC_NOEUD: u32 = 0xF507_5FA6;
/// 70 nœuds courts (6 propriétés) et 70 riches (61), entrelacés.
const NB: usize = 140;

fn proprietes(i: usize) -> Vec<(String, Value)> {
    let s = |v: String| Value::String(v.into());
    if i.is_multiple_of(2) {
        vec![
            ("id".into(), s(format!("e{i:06}"))),
            ("session_id".into(), s(format!("s{}", i % 7))),
            ("seq".into(), Value::Int64(i as i64)),
            ("event_type".into(), s("message".into())),
            (
                "created_at".into(),
                s(format!("2026-11-28T10:{:02}:00Z", i % 60)),
            ),
            ("data".into(), s("{}".into())),
        ]
    } else {
        (0..61)
            .map(|k| (format!("champ_{k:02}"), s(format!("v{i}_{k}"))))
            .collect()
    }
}

fn verifier(s: &SubstrateStore, ids: &[NodeId], quand: &str) {
    let lots = s.get_nodes_properties_batch(ids);
    for (i, (id, lu)) in ids.iter().zip(lots.iter()).enumerate() {
        let attendu: BTreeMap<String, String> = proprietes(i)
            .into_iter()
            .map(|(k, v)| (k, format!("{v:?}")))
            .collect();
        let relu: BTreeMap<String, String> = lu
            .iter()
            .map(|(k, v)| (k.as_str().to_string(), format!("{v:?}")))
            .collect();
        assert_eq!(relu, attendu, "{quand} : nœud {i}");
        for (k, v) in proprietes(i) {
            assert_eq!(
                s.get_node_property(*id, &PropertyKey::new(k.as_str())),
                Some(v),
                "{quand} : nœud {i}, clé {k}"
            );
        }
    }
}

/// (empreinte, carriers, têtes en slot) lus en octets bruts et par le store.
fn relever(dir: &Path, ids: &[NodeId]) -> (u64, usize, usize) {
    let octets = std::fs::read(dir.join("substrate.props.v2")).expect("props.v2");
    let mut traces: Vec<(u32, u32, u16)> = Vec::new();
    let mut carriers = 0;
    for page in octets.as_chunks::<PAGE>().0 {
        let magic = u32::from_le_bytes(page[..4].try_into().expect("4 o"));
        if magic == MAGIC_CARRIER {
            carriers += 1;
            for u in 1..8 {
                let slot = &page[u * 512..(u + 1) * 512];
                if u32::from_le_bytes(slot[..4].try_into().expect("4 o")) == MAGIC_NOEUD {
                    let owner = u32::from_le_bytes(slot[4..8].try_into().expect("4 o"));
                    traces.push((owner, 1, u16::from_le_bytes([slot[20], slot[21]])));
                }
            }
        } else if magic == MAGIC_NOEUD {
            let owner = u32::from_le_bytes(page[4..8].try_into().expect("4 o"));
            traces.push((owner, 0, u16::from_le_bytes([page[20], page[21]])));
        }
    }
    traces.sort_unstable();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    traces.hash(&mut h);
    let s = SubstrateStore::open_read_only(dir).expect("réouverture RO");
    let en_slot = ids
        .iter()
        .filter(|id| {
            let tete = s
                .writer()
                .read_node(id.0 as u32)
                .ok()
                .flatten()
                .map(|r| r.first_prop_off.to_u64())
                .unwrap_or(0);
            matches!(decode_unite(tete), UniteAddr::Slot { .. })
        })
        .count();
    (h.finish(), carriers, en_slot)
}

/// ENFANT : joue une cellule. Sans `ENV_ENFANT`, ne fait rien (c'est le
/// parent qui l'appelle, jamais le runner directement).
#[test]
fn enfant_joue_une_cellule() {
    let Ok(dir) = std::env::var(ENV_ENFANT) else {
        return;
    };
    let chemin = std::env::var(ENV_CHEMIN).expect("chemin transmis");
    let cellule = std::env::var(ENV_CELLULE).expect("cellule transmise");
    // La cellule est bien celle que le parent a demandée.
    match cellule.as_str() {
        "absente" => assert!(std::env::var_os(VAR).is_none(), "variable présente"),
        v => assert_eq!(
            std::env::var(VAR).as_deref(),
            Ok(v),
            "valeur de la variable"
        ),
    }
    let dir = Path::new(&dir).join("kb");
    let ids: Vec<NodeId>;
    {
        let s = SubstrateStore::create(&dir).expect("création");
        ids = (0..NB).map(|_| s.create_node(&["N"])).collect();
        if chemin == "lot" {
            let tout: Vec<Vec<(String, Value)>> = (0..NB).map(proprietes).collect();
            let paquet: Vec<Vec<(&str, Value)>> = tout
                .iter()
                .map(|l| l.iter().map(|(k, v)| (k.as_str(), v.clone())).collect())
                .collect();
            s.bulk_import_node_props(ids[0].0 as u32, &paquet)
                .expect("bulk_import_node_props");
        } else {
            for (i, id) in ids.iter().enumerate() {
                for (k, v) in proprietes(i) {
                    s.set_node_property(*id, &k, v);
                }
            }
        }
        verifier(&s, &ids, "avant fermeture");
        s.checkpoint().expect("checkpoint");
    }
    verifier(
        &SubstrateStore::open_read_only(&dir).expect("RO"),
        &ids,
        "après réouverture",
    );
    let (empreinte, carriers, en_slot) = relever(&dir, &ids);
    std::fs::write(
        Path::new(&std::env::var(ENV_ENFANT).expect("dir")).join("resultat"),
        format!("{empreinte:016x} {carriers} {en_slot}"),
    )
    .expect("écrire le résultat");
}

/// Lance l'enfant pour (chemin, cellule) et rend (empreinte, carriers, têtes
/// en slot).
fn jouer(chemin: &str, cellule: &str) -> (String, usize, usize) {
    let td = tempfile::tempdir().expect("tempdir");
    let mut cmd = std::process::Command::new(std::env::current_exe().expect("binaire"));
    cmd.args(["enfant_joue_une_cellule", "--exact", "--nocapture"])
        .env(ENV_ENFANT, td.path())
        .env(ENV_CHEMIN, chemin)
        .env(ENV_CELLULE, cellule);
    if cellule == "absente" {
        cmd.env_remove(VAR);
    } else {
        cmd.env(VAR, cellule);
    }
    let sortie = cmd.output().expect("lancer l'enfant");
    assert!(
        sortie.status.success(),
        "enfant {chemin} × {cellule} en échec : {}",
        String::from_utf8_lossy(&sortie.stdout)
    );
    let r = std::fs::read_to_string(td.path().join("resultat")).expect("résultat de l'enfant");
    let mut it = r.split_whitespace();
    let e = it.next().expect("empreinte").to_string();
    let c = it.next().expect("carriers").parse().expect("entier");
    let s = it.next().expect("têtes").parse().expect("entier");
    eprintln!("── {chemin} × {cellule} : empreinte {e}, carriers {c}, têtes en slot {s}");
    (e, c, s)
}

/// Le lot de nœuds ne packe que sur `1` ; l'unitaire garde son défaut.
#[test]
fn le_lot_de_noeuds_ne_packe_que_sur_activation_explicite() {
    if std::env::var(ENV_ENFANT).is_ok() {
        return;
    }
    let courts = NB / 2;
    let lot_absente = jouer("lot", "absente");
    let lot_0 = jouer("lot", "0");
    let lot_1 = jouer("lot", "1");
    let uni_absente = jouer("unitaire", "absente");
    let uni_0 = jouer("unitaire", "0");
    let uni_1 = jouer("unitaire", "1");

    // Lot : absente = 0 = pages legacy, aucun carrier, aucune tête en slot.
    assert_eq!(
        lot_absente, lot_0,
        "lot : variable absente = `0` (voie legacy)"
    );
    assert_eq!((lot_0.1, lot_0.2), (0, 0), "lot `0` : aucun carrier");
    // Lot `1` : carriers pour les nœuds courts, les riches restent en pages.
    assert_eq!(lot_1.2, courts, "lot `1` : une tête en slot par nœud court");
    assert_eq!(
        lot_1.1,
        courts.div_ceil(7),
        "lot `1` : ceil(courts / 7) carriers"
    );
    assert_ne!(
        lot_1.0, lot_0.0,
        "lot `1` : disposition différente de la legacy"
    );
    // La voie legacy du lot est celle de l'unitaire désactivé.
    assert_eq!(lot_0.0, uni_0.0, "lot `0` = unitaire `0`");

    // Unitaire : défaut intact, absente = `1`.
    assert_eq!(
        uni_absente, uni_1,
        "unitaire : variable absente = `1` (défaut #265)"
    );
    assert!(uni_1.1 > 0 && uni_1.2 > 0, "unitaire `1` : carriers posés");
    assert_eq!((uni_0.1, uni_0.2), (0, 0), "unitaire `0` : aucun carrier");
}
