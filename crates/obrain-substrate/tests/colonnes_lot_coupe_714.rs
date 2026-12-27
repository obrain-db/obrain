//! (obrain#714) Un import en lot écrit ses vecteurs et ses valeurs longues dans leurs colonnes, avec
//! une seule trame de journal par clé : l'en-tête et la déclaration de la colonne attendaient le
//! checkpoint. Tué avant, l'import laissait des colonnes pleines qui se lisaient vides, et
//! l'ouverture suivante vidait le journal sans rien dire.
#![cfg(unix)]

use std::path::Path;
use std::process::Command;

use obrain_common::types::{NodeId, PropertyKey, Value};
use obrain_core::graph::{GraphStore as _, GraphStoreMut as _};
use obrain_substrate::SubstrateStore;

const BASE: &str = "OBRAIN_TEST_714";
const NOEUDS: usize = 1_000;
const DIMENSION: usize = 16;

fn vecteur(i: usize) -> Value {
    Value::Vector(vec![i as f32 + 1.0; DIMENSION].into())
}

fn texte(i: usize) -> Value {
    Value::from("é".repeat(300 + i).as_str())
}

/// Importe en lot les nœuds, et rend le magasin sans checkpoint.
fn importer(dossier: &Path) -> SubstrateStore {
    let store = SubstrateStore::create(dossier).unwrap();
    let ids: Vec<NodeId> = (0..NOEUDS).map(|_| store.create_node(&["Doc"])).collect();
    // Le dernier nœud n'a ni vecteur ni texte : la colonne s'arrête avant lui.
    let props: Vec<Vec<(&str, Value)>> = (0..NOEUDS - 1)
        .map(|i| {
            vec![
                ("n", Value::Int64(i as i64)),
                ("v", vecteur(i)),
                ("t", texte(i)),
            ]
        })
        .collect();
    let premier = u32::try_from(ids[0].0).unwrap();
    store.bulk_import_node_props(premier, &props).unwrap();
    store
}

fn noeuds(store: &SubstrateStore) -> Vec<NodeId> {
    let mut ids = store.nodes_by_label("Doc");
    ids.sort_unstable();
    ids
}

/// Chaque valeur du lot est là, et le dernier nœud n'en a pas.
fn verifier(store: &SubstrateStore, quand: &str) {
    let lire = |id: NodeId, cle: &str| store.get_node_property(id, &PropertyKey::new(cle));
    let ids = noeuds(store);
    assert_eq!(ids.len(), NOEUDS, "{quand}");
    let (dernier, autres) = ids.split_last().unwrap();
    for (i, id) in autres.iter().enumerate() {
        assert_eq!(
            lire(*id, "n"),
            Some(Value::Int64(i as i64)),
            "{quand} : n {i}"
        );
        assert_eq!(lire(*id, "v"), Some(vecteur(i)), "{quand} : v {i}");
        assert_eq!(lire(*id, "t"), Some(texte(i)), "{quand} : t {i}");
    }
    assert_eq!(lire(*dernier, "v"), None, "{quand}");
    assert_eq!(lire(*dernier, "t"), None, "{quand}");
}

#[test]
fn un_import_en_lot_tue_garde_ses_colonnes() {
    if let Ok(dossier) = std::env::var(BASE) {
        let _store = importer(Path::new(&dossier));
        std::process::abort();
    }
    let racine = tempfile::tempdir().unwrap();
    let dossier = racine.path().join("base");
    let fin = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "un_import_en_lot_tue_garde_ses_colonnes"])
        .env(BASE, &dossier)
        .output()
        .unwrap();
    assert!(!fin.status.success(), "l'enfant devait mourir");

    verifier(
        &SubstrateStore::open_read_only(&dossier).unwrap(),
        "en lecture seule",
    );
    let store = SubstrateStore::open(&dossier).unwrap();
    verifier(&store, "à la reprise");
    assert_eq!(store.colonnes_incompletes().unwrap(), []);
    store.close().unwrap();
    drop(store);
    // Le journal est vide : seules les colonnes et leur déclaration parlent.
    verifier(
        &SubstrateStore::open(&dossier).unwrap(),
        "après un checkpoint",
    );
}

/// L'état que laissait une reprise d'avant le correctif : les fichiers des colonnes sont là, leur
/// en-tête est vide, et la base ne les déclare pas.
fn base_aux_colonnes_oubliees(racine: &Path) -> std::path::PathBuf {
    let (pleine, base) = (racine.join("pleine"), racine.join("base"));
    let store = importer(&pleine);
    store.close().unwrap();
    drop(store);

    let store = SubstrateStore::create(&base).unwrap();
    for i in 0..NOEUDS {
        let id = store.create_node(&["Doc"]);
        if i + 1 < NOEUDS {
            // Les mêmes clés, dans le même ordre : les mêmes numéros.
            for cle in ["n", "v", "t"] {
                store.set_node_property(id, cle, Value::Int64(i as i64));
            }
            store.remove_node_property(id, "v");
            store.remove_node_property(id, "t");
        }
    }
    store.close().unwrap();
    drop(store);
    for fichier in std::fs::read_dir(&pleine).unwrap() {
        let fichier = fichier.unwrap();
        let nom = fichier.file_name().into_string().unwrap();
        if nom.starts_with("substrate.veccol.") || nom.starts_with("substrate.blobcol.") {
            let mut octets = std::fs::read(fichier.path()).unwrap();
            // L'arène d'une colonne de textes n'a pas d'en-tête.
            if !nom.ends_with(".dat") {
                octets[..64].fill(0);
            }
            std::fs::write(base.join(nom), octets).unwrap();
        }
    }
    base
}

#[test]
fn une_colonne_oubliee_se_complete() {
    let racine = tempfile::tempdir().unwrap();
    let base = base_aux_colonnes_oubliees(racine.path());

    let lecteur = SubstrateStore::open_read_only(&base).unwrap();
    let cles: Vec<String> = (lecteur.colonnes_incompletes().unwrap().into_iter())
        .map(|(_, cle)| cle)
        .collect();
    assert_eq!(cles, ["t", "v"]);
    let id = noeuds(&lecteur)[0];
    assert_eq!(lecteur.get_node_property(id, &PropertyKey::new("v")), None);
    assert!(lecteur.completer_les_colonnes().is_err(), "lecture seule");
    drop(lecteur);

    let store = SubstrateStore::open(&base).unwrap();
    assert_eq!(store.completer_les_colonnes().unwrap().len(), 2);
    verifier(&store, "complétée");
    assert_eq!(store.completer_les_colonnes().unwrap(), []);
    drop(store);
    verifier(&SubstrateStore::open(&base).unwrap(), "rouverte");
}

/// Une écriture sous la clé d'une colonne inconnue la déclare, mais seulement jusqu'à son nœud.
#[test]
fn une_colonne_reprise_en_partie_se_complete() {
    let racine = tempfile::tempdir().unwrap();
    let base = base_aux_colonnes_oubliees(racine.path());
    let store = SubstrateStore::open(&base).unwrap();
    let ids = noeuds(&store);
    store.set_node_property(ids[9], "v", vecteur(9));
    store.close().unwrap();
    drop(store);

    let store = SubstrateStore::open(&base).unwrap();
    let vu = |i: usize| (store.get_node_property(ids[i], &PropertyKey::new("v"))).is_some();
    assert!(vu(3) && !vu(10));
    assert_eq!(store.completer_les_colonnes().unwrap().len(), 2);
    verifier(&store, "complétée");
}

/// Les nœuds ont changé de numéro sans que la colonne inconnue suive : la compléter donnerait à
/// l'un la valeur d'un autre.
#[test]
fn une_base_renumerotee_garde_ses_colonnes_inconnues() {
    let racine = tempfile::tempdir().unwrap();
    let base = base_aux_colonnes_oubliees(racine.path());
    let store = SubstrateStore::open(&base).unwrap();
    store.repermuter_par_hilbert(6, 32).unwrap();
    assert_eq!(store.completer_les_colonnes().unwrap(), []);
    assert_eq!(store.colonnes_incompletes().unwrap().len(), 2);
}

#[test]
fn deux_dimensions_pour_une_cle_ne_se_choisissent_pas() {
    let racine = tempfile::tempdir().unwrap();
    let base = base_aux_colonnes_oubliees(racine.path());
    let colonne = (std::fs::read_dir(&base).unwrap())
        .map(|f| f.unwrap().path())
        .find(|p| p.to_str().unwrap().contains("substrate.veccol."))
        .unwrap();
    let autre = colonne.to_str().unwrap().replace(".16", ".8");
    assert_ne!(autre, colonne.to_str().unwrap());
    std::fs::copy(&colonne, autre).unwrap();

    let store = SubstrateStore::open(&base).unwrap();
    let completees = store.completer_les_colonnes().unwrap();
    assert_eq!(completees.len(), 1, "{completees:?}");
    assert_eq!(completees[0].1, "t");
    assert_eq!(store.colonnes_incompletes().unwrap().len(), 2);
}
