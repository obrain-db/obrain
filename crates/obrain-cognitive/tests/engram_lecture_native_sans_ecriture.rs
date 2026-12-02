//! La lecture native d'un engramme n'ÉCRIT RIEN sur disque, y compris sur un
//! store ouvert en LECTURE-ÉCRITURE à qui il manque des zones d'engramme
//! (`substrate.engram_members`, `substrate.engram_weights`).
//!
//! Avant ce correctif, `Writer::engram_members` et `Writer::read_engram_state`
//! (donc `lire_etat_natif_vivant`) ouvraient leurs zones par `open_or_create` :
//! la lecture CRÉAIT un fichier de zone vide, contrairement à la promesse « n'écrit
//! rien » de `lire_etat_natif_vivant`. Une zone absente vaut désormais une zone
//! vide (`None`), comme en lecture seule.
//!
//! Chaque test vérifie d'abord sa propre précondition : s'il la trouve fausse, il
//! échoue en le disant (témoin non discriminant), il ne passe jamais par défaut.
//! L'inventaire (noms et tailles) est pris APRÈS l'ouverture : seul l'effet de la
//! LECTURE est mesuré.

#![cfg(all(feature = "engram", feature = "substrate"))]

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use obrain_cognitive::InMemoryVectorIndex;
use obrain_cognitive::engram::{
    EngramId, EngramManager, EngramManagerConfig, lire_etat_natif_vivant,
};
use obrain_common::types::NodeId;
use obrain_core::graph::GraphStoreMut;
use obrain_substrate::SubstrateStore;

const ZONE_MEMBRES: &str = "substrate.engram_members";
const ZONE_POIDS: &str = "substrate.engram_weights";
/// Slot qu'aucun `form` n'attribue : aucun engramme, aucune incarnation.
const SLOT_ABSENT: u16 = 7;

/// Inventaire du répertoire de la base : noms et tailles, trié.
fn inventaire(chemin: &Path) -> BTreeSet<(String, u64)> {
    std::fs::read_dir(chemin)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                e.metadata().unwrap().len(),
            )
        })
        .collect()
}

fn present(chemin: &Path, nom: &str) -> bool {
    chemin.join(nom).exists()
}

fn manager() -> EngramManager {
    EngramManager::new(
        EngramManagerConfig::default(),
        Arc::new(InMemoryVectorIndex::new()),
    )
}

/// Base fermée SANS aucun engramme : des nœuds seulement, puis les fichiers de zone
/// d'engramme retirés (forme antérieure à la colonne d'engrammes).
fn base_sans_zones(chemin: &Path) {
    let st = SubstrateStore::create(chemin).unwrap();
    for _ in 0..2 {
        st.create_node(&["membre"]);
    }
    st.flush().unwrap();
    st.close().unwrap();
    drop(st);
    for zone in [ZONE_MEMBRES, ZONE_POIDS] {
        let _ = std::fs::remove_file(chemin.join(zone));
    }
}

/// Base fermée avec UN engramme AUTHENTIQUE (formé par le chemin public, donc
/// incarnation attestée) puis la zone des poids retirée : membres présents, poids
/// absents (forme legacy). Rend l'identifiant de l'engramme et les identifiants
/// (triés) des DEUX nœuds créés qui en sont les membres.
fn base_membres_sans_poids(chemin: &Path) -> (EngramId, Vec<u32>) {
    let (id, membres) = {
        let store = Arc::new(SubstrateStore::create(chemin).unwrap());
        let noeuds: Vec<NodeId> = (0..4).map(|_| store.create_node(&["membre"])).collect();
        let m = manager();
        m.attach_substrate_natif(store.clone());
        let id = m.store().form(&[noeuds[0], noeuds[1]]).unwrap();
        store.flush().unwrap();
        store.close().unwrap();
        let mut membres = vec![noeuds[0].0 as u32, noeuds[1].0 as u32];
        membres.sort_unstable();
        (id, membres)
    };
    std::fs::remove_file(chemin.join(ZONE_POIDS)).expect("la zone des poids existait après form");
    (id, membres)
}

#[test]
fn rw_sans_zones_la_lecture_ne_cree_aucun_fichier() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");
    base_sans_zones(&chemin);

    let st = SubstrateStore::open(&chemin).unwrap();
    assert!(
        !st.est_lecture_seule(),
        "précondition : poignée en écriture"
    );
    assert!(
        !present(&chemin, ZONE_MEMBRES) && !present(&chemin, ZONE_POIDS),
        "précondition fausse : l'ouverture a déjà matérialisé les zones (témoin non discriminant)"
    );
    let avant = inventaire(&chemin);

    // Le chemin d'un préfiltre (lecture directe du writer) puis la lecture native.
    assert_eq!(st.writer().engram_members(SLOT_ABSENT).unwrap(), None);
    assert_eq!(st.writer().engram_weights(SLOT_ABSENT).unwrap(), None);
    assert_eq!(st.writer().read_engram_state(SLOT_ABSENT).unwrap(), None);
    assert_eq!(
        lire_etat_natif_vivant(&st, u64::from(SLOT_ABSENT)).unwrap(),
        None
    );

    assert_eq!(
        avant,
        inventaire(&chemin),
        "la lecture a modifié le répertoire (avant le correctif : {ZONE_MEMBRES} créé vide)"
    );
}

#[test]
fn rw_membres_sans_poids_la_lecture_admise_ne_cree_pas_la_zone_des_poids() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");
    let (id, attendus) = base_membres_sans_poids(&chemin);

    let st = SubstrateStore::open(&chemin).unwrap();
    assert!(
        !st.est_lecture_seule(),
        "précondition : poignée en écriture"
    );
    assert!(
        present(&chemin, ZONE_MEMBRES) && !present(&chemin, ZONE_POIDS),
        "précondition fausse : membres absents ou poids déjà présents (témoin non discriminant)"
    );
    let avant = inventaire(&chemin);

    let etat = lire_etat_natif_vivant(&st, id.0)
        .unwrap()
        .expect("précondition fausse : l'incarnation authentique n'est pas admise (témoin non discriminant)");
    let mut lus = etat.membres.clone();
    lus.sort_unstable();
    assert_eq!(
        lus, attendus,
        "le snapshot des membres est conservé : les deux nœuds créés"
    );
    assert_eq!(etat.poids, None, "zone des poids absente : forme legacy");

    assert_eq!(
        avant,
        inventaire(&chemin),
        "la lecture admise a modifié le répertoire (avant le correctif : {ZONE_POIDS} créé vide)"
    );
}

#[test]
fn ro_membres_sans_poids_controle_meme_verdict_et_rien_n_est_cree() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");
    let (id, attendus) = base_membres_sans_poids(&chemin);

    let st = SubstrateStore::open_read_only(&chemin).unwrap();
    assert!(st.est_lecture_seule(), "précondition : lecture seule");
    assert!(
        present(&chemin, ZONE_MEMBRES) && !present(&chemin, ZONE_POIDS),
        "précondition fausse : membres absents ou poids déjà présents (témoin non discriminant)"
    );
    let avant = inventaire(&chemin);

    let etat = lire_etat_natif_vivant(&st, id.0)
        .unwrap()
        .expect("précondition fausse : l'incarnation authentique n'est pas admise (témoin non discriminant)");
    let mut lus = etat.membres.clone();
    lus.sort_unstable();
    assert_eq!(
        lus, attendus,
        "même verdict qu'en lecture-écriture : les deux nœuds créés"
    );
    assert_eq!(etat.poids, None, "même verdict qu'en lecture-écriture");

    assert_eq!(avant, inventaire(&chemin), "contrôle RO : rien n'est créé");
}

/// Une lecture qui trouve la zone ABSENTE ne doit pas mettre cette absence en
/// cache : une écriture ultérieure doit créer la zone et la lecture suivante la
/// voir. Protège le cache mutable des écritures d'une absence figée.
#[test]
fn rw_lecture_puis_ecriture_l_absence_n_est_pas_mise_en_cache() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");
    base_sans_zones(&chemin);

    let st = SubstrateStore::open(&chemin).unwrap();
    assert!(
        !present(&chemin, ZONE_MEMBRES) && !present(&chemin, ZONE_POIDS),
        "précondition fausse : l'ouverture a déjà matérialisé les zones (témoin non discriminant)"
    );
    assert_eq!(st.writer().read_engram_state(SLOT_ABSENT).unwrap(), None);
    assert_eq!(st.writer().engram_members(SLOT_ABSENT).unwrap(), None);
    assert!(
        !present(&chemin, ZONE_MEMBRES) && !present(&chemin, ZONE_POIDS),
        "la lecture a créé une zone"
    );

    st.writer()
        .set_engram_state(SLOT_ABSENT, vec![0, 1], vec![0.4, 0.6])
        .unwrap();
    assert!(
        present(&chemin, ZONE_MEMBRES) && present(&chemin, ZONE_POIDS),
        "l'écriture doit créer les deux zones"
    );
    assert_eq!(
        st.writer().read_engram_state(SLOT_ABSENT).unwrap(),
        Some((vec![0, 1], Some(vec![0.4, 0.6]))),
        "la lecture voit l'état écrit : l'absence n'était pas figée en cache"
    );
    assert_eq!(
        st.writer().engram_members(SLOT_ABSENT).unwrap(),
        Some(vec![0, 1])
    );
}

/// Même contrat en MÉMOIRE, MESURÉ : une lecture ne doit pas enregistrer de zone
/// vide dans le registre RAM (que l'instantané emporte), donc l'inventaire des
/// zones est strictement identique avant et après ; une écriture ultérieure doit
/// rester visible et enregistrer les zones.
#[test]
fn memoire_lecture_puis_ecriture_l_absence_n_est_pas_mise_en_cache() {
    let st = SubstrateStore::open_memory().unwrap();
    let noms = |st: &SubstrateStore| {
        let mut v = st.writer().substrate().lock().zone_names().unwrap();
        v.sort();
        v
    };

    let avant = noms(&st);
    assert!(
        !avant.iter().any(|n| n == ZONE_POIDS),
        "précondition fausse : la zone des poids est déjà enregistrée en mémoire (membres et bitset le sont dès open_memory) : {avant:?}"
    );
    assert_eq!(st.writer().read_engram_state(SLOT_ABSENT).unwrap(), None);
    assert_eq!(st.writer().engram_members(SLOT_ABSENT).unwrap(), None);
    assert_eq!(st.writer().engram_weights(SLOT_ABSENT).unwrap(), None);
    assert_eq!(
        avant,
        noms(&st),
        "la lecture a enregistré une zone dans le registre mémoire"
    );

    st.writer()
        .set_engram_state(SLOT_ABSENT, vec![0, 1], vec![0.4, 0.6])
        .unwrap();
    let apres = noms(&st);
    assert!(
        apres.iter().any(|n| n == ZONE_MEMBRES) && apres.iter().any(|n| n == ZONE_POIDS),
        "l'écriture doit enregistrer les deux zones : {apres:?}"
    );
    assert_eq!(
        st.writer().read_engram_state(SLOT_ABSENT).unwrap(),
        Some((vec![0, 1], Some(vec![0.4, 0.6]))),
        "la lecture voit l'état écrit : l'absence n'était pas figée en cache"
    );
}
