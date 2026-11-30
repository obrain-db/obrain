//! Une transaction en cours ou annulée ne constitue pas un signal cognitif.
#![cfg(feature = "cognitive")]

use std::time::Duration;

use obrain_common::types::{NodeId, PropertyKey, Value};
use obrain_engine::ObrainDB;

fn attendre(db: &ObrainDB) {
    assert!(db.cognitive_quiesce(Duration::from_secs(5)));
    assert_eq!(db.cognitive_events_lost(), 0);
}

fn synapses(db: &ObrainDB) -> usize {
    db.cognitive_engine()
        .unwrap()
        .synapse_store()
        .unwrap()
        .len()
}

fn paire_apprise(db: &ObrainDB, label: &str) -> bool {
    let rows = db
        .session()
        .execute(&format!("MATCH (n:{label}) RETURN id(n)"))
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 2);
    let a = NodeId(rows[0][0].to_string().parse().unwrap());
    let b = NodeId(rows[1][0].to_string().parse().unwrap());
    let engine = db.cognitive_engine().unwrap();
    let store = engine.synapse_store().unwrap();
    store.get_synapse(a, b).is_some() || store.get_synapse(b, a).is_some()
}

#[test]
fn rollback_ne_laisse_aucun_signal_meme_apres_reouverture() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("base");
    let db = ObrainDB::open_substrate_observed(&path).unwrap();
    let mut session = db.session();
    session.begin_transaction().unwrap();
    session
        .execute("CREATE (:Rejete {nom:'a'})-[:CONCERNE]->(:Rejete {nom:'b'})")
        .unwrap();
    attendre(&db);
    let avant_annulation = db.cognitive_events_published();
    session.rollback().unwrap();
    attendre(&db);
    let apres_annulation = db.cognitive_events_published();
    drop(session);
    db.close().unwrap();
    drop(db);

    let reouverte = ObrainDB::open_substrate(&path).unwrap();
    let objet_rejete = reouverte
        .session()
        .execute("MATCH (n:Rejete) RETURN n")
        .unwrap();
    assert_eq!(objet_rejete.row_count(), 0);
    assert_eq!(synapses(&reouverte), 0, "synapse d'une paire annulée");
    assert_eq!((avant_annulation, apres_annulation), (0, 0));
}

#[test]
fn merge_de_relais_n_apprend_qu_apres_le_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("base");
    let db = ObrainDB::open_substrate_observed(&path).unwrap();
    let mut session = db.session();
    session
        .execute("CREATE (:Chantier {nom:'c'}), (:Relais {nom:'r'})")
        .unwrap();
    attendre(&db);
    let initial = db.cognitive_events_published();
    let merge =
        "MATCH (c:Chantier), (r:Relais) MERGE (c)-[l:A_RELAIS {source:'tx'}]->(r) RETURN id(l)";
    let liens = "MATCH (:Chantier)-[l:A_RELAIS]->(:Relais) RETURN l.source";

    session.begin_transaction().unwrap();
    session.execute("MERGE (:Temp {nom:'annule'})").unwrap();
    let premier = session.execute(merge).unwrap().rows;
    assert_eq!(premier.len(), 1);
    assert_eq!(session.execute(merge).unwrap().rows, premier);
    attendre(&db);
    assert_eq!(db.cognitive_events_published(), initial);
    assert_eq!(synapses(&db), 0);
    session.rollback().unwrap();
    attendre(&db);
    assert_eq!(session.execute(liens).unwrap().row_count(), 0);
    assert_eq!(
        session
            .execute("MATCH (n:Temp) RETURN n")
            .unwrap()
            .row_count(),
        0
    );
    assert_eq!(db.cognitive_events_published(), initial);
    assert_eq!(synapses(&db), 0);

    session.begin_transaction().unwrap();
    session.execute(merge).unwrap();
    session.commit().unwrap();
    attendre(&db);
    assert_eq!(db.cognitive_events_published() - initial, 1);
    assert_eq!(synapses(&db), 1);
    drop(session);
    db.close().unwrap();
    drop(db);

    let reouverte = ObrainDB::open_substrate(&path).unwrap();
    assert_eq!(
        reouverte.session().execute(liens).unwrap().rows,
        vec![vec![Value::from("tx")]]
    );
    assert_eq!(
        reouverte
            .session()
            .execute("MATCH (n:Temp) RETURN n")
            .unwrap()
            .row_count(),
        0
    );
    assert_eq!(synapses(&reouverte), 1);
}

#[test]
fn un_merge_ne_reutilise_pas_le_relais_en_attente_d_une_autre_transaction() {
    let db = ObrainDB::new_in_memory_observed();
    let mut premier = db.session();
    let mut second = db.session();
    premier.execute("CREATE (:Chantier), (:Relais)").unwrap();
    attendre(&db);
    let initial = db.cognitive_events_published();
    let merge = "MATCH (c:Chantier), (r:Relais) MERGE (c)-[l:A_RELAIS]->(r) RETURN id(l)";

    premier.begin_transaction().unwrap();
    premier.execute(merge).unwrap();
    second.begin_transaction().unwrap();
    let e = second.execute(merge).unwrap_err().to_string();
    assert!(e.contains("OBRAIN-T001"), "{e}");
    attendre(&db);
    assert_eq!(db.cognitive_events_published(), initial);
    second.rollback().unwrap();
    premier.rollback().unwrap();

    assert_eq!(second.execute(merge).unwrap().row_count(), 1);
    attendre(&db);
    assert_eq!(db.cognitive_events_published() - initial, 1);
    assert_eq!(synapses(&db), 1);
}

#[test]
fn savepoint_ne_publie_que_la_paire_et_les_proprietes_validees() {
    let db = ObrainDB::new_in_memory_observed();
    let mut session = db.session();
    session.begin_transaction().unwrap();
    session
        .execute("CREATE (:Retenu {nom:'a'})-[:CONCERNE]->(:Retenu {nom:'b'})")
        .unwrap();
    session.savepoint("avant_essai").unwrap();
    session
        .execute("MATCH (n:Retenu {nom:'a'}) SET n.nom = 'temporaire'")
        .unwrap();
    session
        .execute("CREATE (:Annule {nom:'c'})-[:CONCERNE]->(:Annule {nom:'d'})")
        .unwrap();
    attendre(&db);
    assert_eq!(db.cognitive_events_published(), 0);
    session.rollback_to_savepoint("avant_essai").unwrap();
    session.commit().unwrap();
    attendre(&db);

    assert_eq!(db.cognitive_events_published(), 5);
    assert_eq!(synapses(&db), 1);
    assert!(paire_apprise(&db, "Retenu"));
    let retenu = session
        .execute("MATCH (n:Retenu {nom:'a'}) RETURN n")
        .unwrap();
    assert_eq!(retenu.row_count(), 1);
}

#[test]
fn un_conflit_ne_melange_pas_les_observations_de_deux_sessions() {
    let db = ObrainDB::new_in_memory_observed();
    db.session().execute("CREATE (:X {p: 0})").unwrap();
    attendre(&db);
    let avant = db.cognitive_events_published();
    let mut refusee = db.session();
    refusee.begin_transaction().unwrap();
    refusee
        .execute("CREATE (:Rejete {nom:'a'})-[:CONCERNE]->(:Rejete {nom:'b'})")
        .unwrap();

    let validee = db.session();
    validee.execute("MATCH (x:X) SET x.p = 2").unwrap();
    validee
        .execute("CREATE (:Valide {nom:'a'})-[:CONCERNE]->(:Valide {nom:'b'})")
        .unwrap();
    attendre(&db);
    let publies = db.cognitive_events_published();
    assert_eq!(publies - avant, 6);
    assert!(paire_apprise(&db, "Valide"));

    refusee.execute("MATCH (x:X) SET x.p = 1").unwrap();
    assert!(refusee.commit().is_err());
    attendre(&db);
    assert_eq!(db.cognitive_events_published(), publies);
    assert_eq!(synapses(&db), 1);
}

#[test]
fn un_objet_transitoire_ne_depose_pas_de_signal_au_commit() {
    let db = ObrainDB::new_in_memory_observed();
    let mut session = db.session();
    session.begin_transaction().unwrap();
    session
        .execute("CREATE (:Temp {nom:'a'})-[:CONCERNE]->(:Temp {nom:'b'})")
        .unwrap();
    session.execute("MATCH (n:Temp) DETACH DELETE n").unwrap();
    session.commit().unwrap();
    attendre(&db);
    assert_eq!(db.cognitive_events_published(), 0);
    assert_eq!(synapses(&db), 0);
}

#[test]
fn les_mutations_directes_restent_observees() {
    let db = ObrainDB::new_in_memory_observed();
    let store = db.graph_store_mut();
    let a =
        store.create_node_with_props(&["Direct"], &[(PropertyKey::new("nom"), Value::from("a"))]);
    let b = store.create_node(&["Direct"]);
    store.create_edge(a, b, "CONCERNE");
    attendre(&db);
    assert_eq!(db.cognitive_events_published(), 4);
    assert!(paire_apprise(&db, "Direct"));
}

#[test]
fn les_suppressions_et_proprietes_sont_observees() {
    let db = ObrainDB::new_in_memory_observed();
    let store = db.graph_store_mut();
    let a = store.create_node(&["M"]);
    attendre(&db);
    let base = db.cognitive_events_published();
    store.set_node_property(a, "nom", Value::from("b"));
    let _ = store.remove_node_property(a, "nom");
    let _ = store.delete_node(a);
    attendre(&db);
    assert_eq!(db.cognitive_events_published() - base, 3);
}

#[test]
fn un_merge_transactionnel_exerce_les_chemins_versionnes() {
    let db = ObrainDB::new_in_memory_observed();
    let mut session = db.session();
    session
        .execute("CREATE (:Chantier {nom:'c'}), (:Relais {nom:'r'})")
        .unwrap();
    attendre(&db);

    session.begin_transaction().unwrap();
    // MERGE nœud qui CRÉE → create_node_with_props_versioned + record_node_write.
    session.execute("MERGE (:Nouveau {nom:'n'})").unwrap();
    // MERGE arête qui CRÉE avec propriété → create_edge_versioned + set_edge_property_versioned.
    session
        .execute("MATCH (c:Chantier), (r:Relais) MERGE (c)-[l:A_RELAIS {source:'tx'}]->(r)")
        .unwrap();
    // MERGE arête qui MATCHE avec ON MATCH SET → apply_on_match_edge + edge_created_by_other_transaction.
    session
        .execute(
            "MATCH (c:Chantier), (r:Relais) MERGE (c)-[l:A_RELAIS]->(r) ON MATCH SET l.poids = 1",
        )
        .unwrap();
    session.commit().unwrap();
    attendre(&db);
    assert!(db.cognitive_events_published() > 0);
}

/// La suppression d'une arête DÉJÀ validée, faite dans une transaction, n'est
/// un signal cognitif qu'AU COMMIT : rien avant, exactement un événement après,
/// et rien du tout si la transaction est annulée.
#[test]
fn la_suppression_d_une_arete_validee_n_est_observee_qu_au_commit() {
    let db = ObrainDB::new_in_memory_observed();
    let mut session = db.session();
    session
        .execute("CREATE (:Lien {nom:'a'})-[:CONCERNE]->(:Lien {nom:'b'})")
        .unwrap();
    attendre(&db);
    let base = db.cognitive_events_published();

    // Annulée : le signal ne part jamais.
    session.begin_transaction().unwrap();
    session
        .execute("MATCH (:Lien)-[r:CONCERNE]->(:Lien) DELETE r")
        .unwrap();
    attendre(&db);
    assert_eq!(
        db.cognitive_events_published() - base,
        0,
        "dans la transaction, rien n'est encore publié"
    );
    session.rollback().unwrap();
    attendre(&db);
    assert_eq!(
        db.cognitive_events_published() - base,
        0,
        "annulée : la suppression ne laisse aucun signal"
    );
    let restantes = session
        .execute("MATCH (:Lien)-[r:CONCERNE]->(:Lien) RETURN id(r)")
        .unwrap()
        .rows
        .len();
    assert_eq!(restantes, 1, "l'annulation a rendu l'arête");

    // Validée : un seul événement, celui de la suppression.
    session.begin_transaction().unwrap();
    session
        .execute("MATCH (:Lien)-[r:CONCERNE]->(:Lien) DELETE r")
        .unwrap();
    attendre(&db);
    assert_eq!(db.cognitive_events_published() - base, 0);
    session.commit().unwrap();
    attendre(&db);
    assert_eq!(
        db.cognitive_events_published() - base,
        1,
        "au commit : exactement la suppression de l'arête"
    );
}
