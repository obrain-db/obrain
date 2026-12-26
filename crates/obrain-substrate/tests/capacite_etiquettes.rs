//! #594. Une base porte plus de 64 étiquettes ; les 64 premières ont un bit du record, les
//! autres sont désignées par un ensemble. Et le contrôle avant import dit encore ce qui tient.
use std::collections::BTreeSet;

use obrain_core::graph::{GraphStore as _, GraphStoreMut as _};
use obrain_substrate::{DictSnapshot, SubstrateStore};

/// Combien d'étiquettes et de combinaisons une base neuve accepte.
const PLACES: usize = u16::MAX as usize;

fn etiquettes(s: &SubstrateStore, id: obrain_common::types::NodeId) -> BTreeSet<String> {
    (s.get_node_labels(id).unwrap().iter())
        .map(|l| l.to_string())
        .collect()
}

fn noms(de: usize, a: usize) -> Vec<String> {
    (de..a).map(|i| format!("L{i}")).collect()
}

/// Tout ce qui se lit par étiquette, sur une base de 100 étiquettes dont le nœud `i` porte
/// `L{i}`, `Commune` et, un sur dix, `Dizaine`.
fn verifier(s: &SubstrateStore, quand: &str) {
    let mut toutes = noms(0, 100);
    toutes.extend(["Commune".to_string(), "Dizaine".to_string()]);
    toutes.sort_unstable();
    let mut lues = s.all_labels();
    lues.sort_unstable();
    assert_eq!(lues, toutes, "{quand}");
    assert_eq!(s.node_count(), 100, "{quand}");
    for (nom, attendu) in [("L3", 1), ("L99", 1), ("Commune", 100), ("Dizaine", 10)] {
        assert_eq!(s.node_count_by_label(nom), attendu, "{quand} : {nom}");
        let par_index = s.nodes_by_label(nom);
        assert_eq!(par_index.len(), attendu, "{quand} : {nom}");
        assert_eq!(par_index, s.nodes_by_label_balayage(nom), "{quand} : {nom}");
        assert_eq!(s.nodes_by_label_capped(nom, 1).len(), 1, "{quand} : {nom}");
    }
    let vingtieme = s.nodes_by_label("L20")[0];
    let attendues = ["L20", "Commune", "Dizaine"].map(String::from);
    assert_eq!(etiquettes(s, vingtieme), attendues.into(), "{quand}");
    assert_eq!(s.node_has_label(vingtieme, "Dizaine"), Some(true));
    assert_eq!(s.node_has_label(vingtieme, "L99"), Some(false));
    let une_de = |l: &[&str]| s.node_has_any_label(vingtieme, l);
    assert_eq!(une_de(&["L98", "Dizaine"]), Some(true), "{quand}");
    assert_eq!(une_de(&["L98", "L97"]), Some(false), "{quand}");
    let premieres = s.node_counts_by_first_label().unwrap();
    assert_eq!(premieres.iter().map(|(_, n)| n).sum::<usize>(), 100);
    // `Commune` et `Dizaine`, nées après les autres, ne sont jamais les premières.
    assert_eq!(premieres.len(), 100, "{quand} : {premieres:?}");
    // Une estimation, que rien ne refait après un arrêt brutal.
    if !quand.contains("arrêt") {
        let attendues = ["L99", "Commune"].map(String::from);
        assert_eq!(s.edge_target_labels("LIEN"), attendues.into(), "{quand}");
    }
}

fn peupler(s: &SubstrateStore) {
    for nom in noms(0, 100) {
        s.create_node(&[&nom]);
    }
    for (i, id) in s.node_ids().into_iter().enumerate() {
        assert!(s.add_label(id, "Commune"));
        assert!(!s.add_label(id, "Commune"));
        if i % 10 == 0 {
            assert!(s.add_label(id, "Dizaine"));
        }
    }
    let ids = s.node_ids();
    s.create_edge(ids[0], ids[99], "LIEN");
}

#[test]
fn plus_de_64_etiquettes_se_lisent_et_survivent() {
    let td = tempfile::tempdir().unwrap();
    let vivante = td.path().join("vivante");
    let s = SubstrateStore::create(&vivante).unwrap();
    peupler(&s);
    verifier(&s, "vivante");
    // Un arrêt sans fermeture : le WAL seul dit les ensembles.
    let tuee = td.path().join("tuee");
    std::fs::create_dir(&tuee).unwrap();
    for f in std::fs::read_dir(&vivante).unwrap() {
        let f = f.unwrap();
        if f.file_type().unwrap().is_file() {
            std::fs::copy(f.path(), tuee.join(f.file_name())).unwrap();
        }
    }
    verifier(
        &SubstrateStore::open_read_only(&tuee).unwrap(),
        "lue après un arrêt",
    );
    verifier(
        &SubstrateStore::open(&tuee).unwrap(),
        "rouverte après un arrêt",
    );
    s.close().unwrap();
    verifier(&SubstrateStore::open(&vivante).unwrap(), "rouverte");
    verifier(
        &SubstrateStore::open_read_only(&vivante).unwrap(),
        "en lecture seule",
    );
}

#[test]
fn retirer_la_derniere_etiquette_sans_bit_rend_le_noeud_a_ses_bits() {
    let td = tempfile::tempdir().unwrap();
    let s = SubstrateStore::create(td.path()).unwrap();
    peupler(&s);
    let id = s.nodes_by_label("L5")[0];
    assert!(s.remove_label(id, "Commune"));
    assert_eq!(etiquettes(&s, id), ["L5".to_string()].into());
    assert_eq!(s.node_count_by_label("Commune"), 99);
    assert!(s.nodes_by_label("Commune").iter().all(|n| *n != id));
    assert!(s.recount_live_counters().unwrap().is_empty());
    assert!(s.delete_node(s.nodes_by_label("L99")[0]));
    assert_eq!(s.node_count_by_label("Commune"), 98);
    assert!(s.recount_live_counters().unwrap().is_empty());
}

#[test]
fn un_import_en_masse_de_plus_de_64_etiquettes() {
    let td = tempfile::tempdir().unwrap();
    let s = SubstrateStore::create(td.path()).unwrap();
    let mut lot = vec!["Autre".to_string(); 128];
    lot.extend(noms(0, 100));
    let lot: Vec<&str> = lot.iter().map(String::as_str).collect();
    s.bulk_import_labels_edges(&lot, &[(1, 228, "LIEN")])
        .unwrap();
    s.checkpoint().unwrap();
    drop(s);
    let s = SubstrateStore::open_read_only(td.path()).unwrap();
    assert_eq!(s.node_count(), lot.len());
    for (nom, n) in [("Autre", 128), ("L62", 1), ("L99", 1)] {
        assert_eq!(s.node_count_by_label(nom), n, "{nom}");
        assert_eq!(s.nodes_by_label(nom).len(), n, "{nom}");
    }
}

/// Une base de 64 étiquettes ou moins garde un dictionnaire qu'un binaire d'avant relit ; au-delà,
/// il annonce la version que ce binaire refuse.
#[test]
fn le_dictionnaire_ne_change_de_version_qu_a_la_65e_etiquette() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("substrate.dict");
    let version = || {
        let octets = std::fs::read(&chemin).unwrap();
        u32::from_le_bytes(octets[4..8].try_into().unwrap())
    };
    let s = SubstrateStore::create(td.path()).unwrap();
    for nom in noms(0, 64) {
        s.create_node(&[&nom]);
    }
    s.checkpoint().unwrap();
    assert!(version() <= 8);
    s.create_node(&["Neuve"]);
    s.checkpoint().unwrap();
    assert_eq!(version(), 10);
}

#[test]
fn un_noeud_porte_au_plus_1_365_etiquettes_sans_bit() {
    const SANS_BIT: usize = 1_365;
    let td = tempfile::tempdir().unwrap();
    let s = SubstrateStore::create(td.path()).unwrap();
    for nom in noms(0, 64) {
        s.create_node(&[&nom]);
    }
    let hors = noms(64, 64 + SANS_BIT + 1);
    let hors: Vec<&str> = hors.iter().map(String::as_str).collect();
    assert!(s.valider_etiquettes(&hors).is_err());
    s.valider_etiquettes(&hors[..SANS_BIT]).unwrap();
    let id = s.create_node(&hors[..SANS_BIT]);
    assert_eq!(etiquettes(&s, id).len(), SANS_BIT);
    let trop = s.valider_etiquettes_du_noeud(id, &hors[SANS_BIT..]);
    let erreur = trop.unwrap_err();
    assert!(erreur.contains("1365"), "{erreur}");
    s.valider_etiquettes_du_noeud(id, &["L0", hors[3]]).unwrap();
    // Rien n'a été inscrit par ces contrôles.
    assert_eq!(s.etiquettes_restantes(), PLACES - 64 - SANS_BIT - 1);
}

#[test]
fn le_lecteur_compte_aussi_les_identifiants_reserves_sans_nom() {
    use obrain_substrate::registres_partages::{Espace, RegistresPartages};
    let td = tempfile::tempdir().unwrap();
    SubstrateStore::create(td.path()).unwrap().close().unwrap();
    let table = RegistresPartages::ouvrir(td.path()).unwrap();
    table.relever_base(Espace::Labels, PLACES as u64);
    drop(table);

    let s = SubstrateStore::open_read_only(td.path()).unwrap();
    assert!(s.all_labels().is_empty());
    assert_eq!(s.etiquettes_restantes(), 0);
    assert!(s.valider_etiquettes(&["Neuf"]).is_err());
}

#[test]
fn un_trou_ne_libere_pas_de_place() {
    let td = tempfile::tempdir().unwrap();
    SubstrateStore::create(td.path()).unwrap().close().unwrap();
    let chemin = td.path().join("substrate.dict");
    let mut dict = DictSnapshot::load(&chemin).unwrap();
    dict.labels = vec![String::new(); 64];
    dict.labels[63] = "Dernier".to_owned();
    dict.persist(&chemin).unwrap();
    let s = SubstrateStore::open_read_only(td.path()).unwrap();
    assert_eq!(s.all_labels(), ["Dernier"]);
    assert_eq!(s.etiquettes_restantes(), PLACES - 64);
}

#[test]
fn un_nom_impossible_ne_reserve_pas_les_precedents() {
    let td = tempfile::tempdir().unwrap();
    let s = SubstrateStore::create(td.path()).unwrap();
    let trop_long = "é".repeat(2_049);
    for nom in ["", &trop_long, "\u{1}000"] {
        assert!(s.bulk_import_labels_edges(&["Valide", nom], &[]).is_err());
        assert_eq!(s.etiquettes_restantes(), PLACES);
    }
    let limite = format!("{}ab", "é".repeat(2_047));
    s.bulk_import_labels_edges(&[&limite], &[]).unwrap();
    assert_eq!(s.node_count_by_label(&limite), 1);
}

#[test]
fn retirer_une_etiquette_ne_rend_pas_sa_place() {
    let td = tempfile::tempdir().unwrap();
    {
        let s = SubstrateStore::create(td.path()).unwrap();
        let id = s.create_node(&["Historique"]);
        assert!(s.remove_label(id, "Historique"));
        s.close().unwrap();
    }
    let s = SubstrateStore::open_read_only(td.path()).unwrap();
    assert_eq!(s.node_count_by_label("Historique"), 0);
    assert_eq!(s.all_labels(), ["Historique"]);
    assert_eq!(s.etiquettes_restantes(), PLACES - 1);
}
