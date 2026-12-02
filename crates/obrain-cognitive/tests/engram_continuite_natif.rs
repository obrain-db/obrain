//! Comparaison EXPLICITE chemin générique vs chemin natif, sur la filiation.
//!
//! Le témoin `engram_continuite_provenance.rs` (crate obrain-engine) exerce le
//! chemin GÉNÉRIQUE (`open_substrate_observed` sans `attach_substrate_natif`) :
//! `Engram::revision` y avance en mémoire mais relit 0 après réouverture, et
//! `structural_key` relit None. Ce fichier exerce le chemin NATIF
//! (`attach_substrate_natif`, #441) : la révision d'OBSERVATION y EST persistée,
//! portée par le nœud d'incarnation.
//!
//! Le point qui importe pour la filiation est commun aux deux chemins : deux
//! engrammes IMBRIQUÉS formés indépendamment restent deux `EngramId` distincts,
//! sans lien orienté — la révision d'observation durable d'une incarnation
//! n'établit AUCUNE relation entre deux engrams.
#![cfg(all(feature = "engram", feature = "substrate"))]

use std::path::Path;
use std::sync::Arc;

use obrain_cognitive::InMemoryVectorIndex;
use obrain_cognitive::engram::{
    EngramManager, EngramManagerConfig, ObservationId, ObservationOutcome, SourceRevision,
};
use obrain_common::types::NodeId;
use obrain_core::graph::GraphStoreMut;
use obrain_substrate::SubstrateStore;

fn manager_natif(store: &Arc<SubstrateStore>) -> EngramManager {
    let m = EngramManager::new(
        EngramManagerConfig::default(),
        Arc::new(InMemoryVectorIndex::new()),
    );
    m.attach_substrate_natif(Arc::clone(store));
    m
}

fn ouvrir(chemin: &Path) -> Arc<SubstrateStore> {
    Arc::new(SubstrateStore::open(chemin).unwrap())
}

fn obs(n: u128) -> ObservationId {
    ObservationId::from_u128(0xE000_0000_0000_0000 + n)
}

/// Deux engrammes imbriqués, deux incarnations, révision d'observation durable
/// SURVIT à la réouverture SANS relier les deux engrams.
#[test]
fn deux_engrammes_imbriques_restent_distincts_et_revision_observee_persiste() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");

    let (id_ab, id_abc) = {
        let store = Arc::new(SubstrateStore::create(&chemin).unwrap());
        let a = store.create_node(&["membre"]);
        let b = store.create_node(&["membre"]);
        let c = store.create_node(&["membre"]);
        let m = manager_natif(&store);

        // Deux formations indépendantes, imbriquées : {a,b} et {a,b,c}.
        let id_ab = m.store().form(&[a, b]).expect("former {a,b}");
        let id_abc = m.store().form(&[a, b, c]).expect("former {a,b,c}");
        assert_ne!(id_ab, id_abc, "deux incarnations distinctes");

        // Révision d'observation sur la SEULE première incarnation.
        assert_eq!(m.observation_revision(id_ab).unwrap(), 0);
        assert_eq!(m.observation_revision(id_abc).unwrap(), 0);
        let (outcome, _) = m
            .revise_with_id(obs(1), id_ab, &[a, b], 0.5, SourceRevision(0))
            .expect("révision {a,b}");
        assert!(
            matches!(outcome, ObservationOutcome::Applied { revision: 1, .. }),
            "{outcome:?}"
        );
        // La révision d'observation est PAR INCARNATION : l'autre engramme reste à 0.
        assert_eq!(m.observation_revision(id_ab).unwrap(), 1);
        assert_eq!(m.observation_revision(id_abc).unwrap(), 0);

        store.flush().unwrap();
        store.close().unwrap();
        (id_ab, id_abc)
    };

    // Réouverture : la révision d'observation SURVIT, et les deux engrams
    // restent deux incarnations distinctes SANS lien.
    let store = ouvrir(&chemin);
    let m = manager_natif(&store);
    assert_eq!(m.store().count(), 2, "les deux engrams sont rechargés");
    assert_eq!(
        m.observation_revision(id_ab).unwrap(),
        1,
        "révision d'observation durable (chemin natif), contrairement à Engram::revision"
    );
    assert_eq!(m.observation_revision(id_abc).unwrap(), 0);

    let ens_ab: Vec<NodeId> = m.store().get(id_ab).expect("ab").node_ids();
    let ens_abc: Vec<NodeId> = m.store().get(id_abc).expect("abc").node_ids();
    assert!(
        ens_ab.iter().all(|n| ens_abc.contains(n)),
        "{{a,b}} est imbriqué dans {{a,b,c}}"
    );
    // Aucun lien orienté : deux EngramId distincts, deux révisions d'observation
    // indépendantes, et aucune API/ champ ne relie l'un à l'autre.
    assert_ne!(id_ab, id_abc, "toujours deux incarnations, sans filiation");
}
