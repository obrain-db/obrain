//! Fermeture d'une base OBSERVÉE : l'observateur est fermé, le vidage arrêté,
//! le drain attendu, et aucun événement publié n'est perdu à la fermeture.
//!
//! Des témoins ouvrent déjà des bases observées (`cognitive_commit_test`,
//! `banc_formes_cognitives_etat_451`, `engram_continuite_provenance`) et les
//! ferment parfois, mais aucun n'affirme le CONTRAT de fermeture observée :
//! `close()` rend `Ok` si et seulement si `traites == publies`. Ces deux
//! témoins le vérifient explicitement, en mode synchrone (observateur direct,
//! aucune tâche de vidage) comme avec un runtime (vidage tamponné + drain).
#![cfg(feature = "cognitive")]

use std::time::Duration;

use obrain_engine::ObrainDB;

/// Base en mémoire OBSERVÉE, construite hors de tout runtime tokio.
///
/// `Handle::try_current()` est alors `None` : l'observateur retombe en mode
/// direct et aucune tâche de vidage n'est lancée. La fermeture doit rendre
/// `Ok` et laisser des compteurs cohérents.
#[test]
fn une_base_observee_en_memoire_se_ferme_en_contexte_synchrone() {
    let db = ObrainDB::new_in_memory_observed();
    assert!(
        db.cognitive_engine().is_some(),
        "la cognition observée construit bien un moteur"
    );

    db.close()
        .expect("fermeture d'une base observée sans runtime courant");

    assert_eq!(
        db.cognitive_events_dispatched(),
        db.cognitive_events_published(),
        "la fermeture compare publiés et traités : l'égalité est le contrat"
    );
}

/// Base observée sur substrat, écrite puis drainée AVANT fermeture.
///
/// La quiescence est BLOQUANTE (sondage) : elle vit sur le pool de
/// `spawn_blocking`, pas sur un worker async. Un seul événement perdu ferait
/// échouer `close` (compteurs publiés ≠ traités).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn une_base_observee_en_substrat_se_ferme_apres_le_drain() {
    let td = tempfile::tempdir().expect("tempdir");
    let db = ObrainDB::open_substrate_observed(td.path().join("kb")).expect("ouverture observée");

    db.session()
        .execute("CREATE (:Observe {n:1})-[:OBSERVE]->(:Observe {n:2})")
        .expect("écriture observée");

    let db = std::sync::Arc::new(db);
    let a_fermer = std::sync::Arc::clone(&db);
    tokio::task::spawn_blocking(move || {
        assert!(
            a_fermer.cognitive_quiesce(Duration::from_secs(10)),
            "les événements de l'écriture doivent être drainés avant la fermeture"
        );
        a_fermer.close().expect("fermeture observée après drain");
    })
    .await
    .expect("tâche de fermeture");

    assert!(
        db.cognitive_events_published() > 0,
        "l'observateur publie les mutations de la session"
    );
    assert_eq!(
        db.cognitive_events_dispatched(),
        db.cognitive_events_published(),
        "aucun événement publié ne reste non traité après la fermeture"
    );
}
