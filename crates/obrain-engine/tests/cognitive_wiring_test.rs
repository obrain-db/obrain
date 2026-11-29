//! Câblage mutation → énergie / synapses par l'API PUBLIQUE (2026-11-12).
//!
//! Rouge sans le correctif (observateur substrat → `MutationBus`, runtime
//! dédié) : après un `CREATE` GQL, `energy_store()` et `synapse_store()`
//! restaient à zéro — les listeners étaient enregistrés sur un bus que
//! personne n'alimentait. Aucun câblage manuel ici : c'est exactement ce
//! qu'un utilisateur de `ObrainDB` obtient.
#![cfg(feature = "cognitive")]

use std::time::{Duration, Instant};

use obrain_common::types::NodeId;
use obrain_engine::ObrainDB;

const ATTENTE: Duration = Duration::from_secs(5);

fn ids_des_noeuds(session: &obrain_engine::Session, label: &str) -> Vec<NodeId> {
    session
        .execute(&format!("MATCH (n:{label}) RETURN id(n) ORDER BY id(n)"))
        .expect("ids")
        .rows
        .iter()
        .filter_map(|r| r.first())
        .map(|v| NodeId(v.to_string().parse::<u64>().expect("id entier")))
        .collect()
}

/// Un CREATE par GQL, puis l'énergie des nœuds touchés est > 0 et une
/// synapse existe entre les extrémités de l'arête — sans rien brancher.
fn verifie_energie_et_synapses(db: &ObrainDB) {
    let session = db.session();
    session
        .execute("CREATE (:Doc {name:'a'})-[:LINKS_TO]->(:Doc {name:'b'})")
        .expect("create");
    let ids = ids_des_noeuds(&session, "Doc");
    assert_eq!(ids.len(), 2, "deux nœuds créés");
    let (a, b) = (ids[0], ids[1]);

    assert!(
        db.cognitive_quiesce(ATTENTE),
        "les événements publiés doivent être dispatchés avant {ATTENTE:?} \
         (publiés={}, dispatchés={}, perdus={})",
        db.cognitive_events_published(),
        db.cognitive_events_dispatched(),
        db.cognitive_events_lost()
    );
    assert_eq!(db.cognitive_events_lost(), 0, "aucun événement perdu");

    // Anti-boucle : ce que la cognition écrit (arêtes SYNAPSE, propriétés
    // `_cog_*`) ne doit pas republier d'événement. Le compte des publiés
    // est STABLE une fois les listeners passés (délai de lot : 50 ms).
    let publies = db.cognitive_events_published();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        db.cognitive_events_published(),
        publies,
        "les écritures des listeners relancent la cognition (boucle)"
    );

    let engine = db.cognitive_engine().expect("moteur cognitif construit");
    let energy = engine.energy_store().expect("energy store");
    let synapses = engine.synapse_store().expect("synapse store");

    assert!(
        energy.get_energy(a) > 0.0,
        "énergie de a après CREATE : {}",
        energy.get_energy(a)
    );
    assert!(
        energy.get_energy(b) > 0.0,
        "énergie de b après CREATE : {}",
        energy.get_energy(b)
    );
    assert!(
        synapses.get_synapse(a, b).is_some() || synapses.get_synapse(b, a).is_some(),
        "une synapse entre les extrémités de l'arête (synapses={})",
        synapses.len()
    );
}

/// Chemin `with_config` (`new_in_memory`) : base tempfile substrat.
/// Fonction de test SYNCHRONE, sans runtime tokio : la base doit créer le sien.
#[test]
fn creation_gql_alimente_energie_et_synapses_sans_runtime_tokio() {
    let db = ObrainDB::new_in_memory_observed();
    verifie_energie_et_synapses(&db);
}

/// Chemin `open_substrate` (`with_substrate_store`) : base sur disque.
#[test]
fn creation_gql_alimente_energie_et_synapses_sur_substrat_fichier() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ObrainDB::open_substrate_observed(dir.path().join("base")).expect("open");
    verifie_energie_et_synapses(&db);
}

/// Dans un runtime Tokio déjà présent (cas du hub), le moteur observé
/// fonctionne et la fermeture peut attendre son worker indépendant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn creation_gql_alimente_energie_dans_un_runtime_tokio_existant() {
    let db = ObrainDB::new_in_memory_observed();
    verifie_energie_et_synapses(&db);
    drop(db);
}

fn fermeture_immediate_preserve_les_associations(fermer: impl FnOnce(ObrainDB)) {
    let dir = tempfile::tempdir().expect("tempdir");
    let chemin = dir.path().join("base");
    let db = ObrainDB::open_substrate_observed(&chemin).expect("open");
    let session = db.session();
    for indice in 0..8 {
        session
            .execute(&format!(
                "CREATE (:Chantier {{indice:{indice}}}), (:Relais {{indice:{indice}}})"
            ))
            .expect("créer chantier et relais");
        session
            .execute(&format!(
                "MATCH (c:Chantier {{indice:{indice}}}), (r:Relais {{indice:{indice}}}) \
                 MERGE (c)-[:A_RELAIS]->(r)"
            ))
            .expect("valider le relais");
    }
    drop(session);
    fermer(db);

    let lecture = ObrainDB::open_read_only(&chemin).expect("rouvrir en lecture seule");
    let session = lecture.session();
    let ids_chantiers = ids_des_noeuds(&session, "Chantier");
    let ids_relais = ids_des_noeuds(&session, "Relais");
    assert_eq!(
        session
            .execute("MATCH (:Chantier)-[l:A_RELAIS]->(:Relais) RETURN id(l)")
            .expect("relire les liens")
            .row_count(),
        8
    );
    let moteur = lecture.cognitive_engine().expect("moteur");
    let synapses = moteur.synapse_store().expect("synapses");
    assert_eq!(synapses.len(), 8);
    for (chantier, relais) in ids_chantiers.into_iter().zip(ids_relais) {
        assert!(synapses.get_synapse(chantier, relais).is_some());
    }
}

fn verifier_vidage(db: ObrainDB) {
    db.close().expect("vider et fermer la base immédiatement");
    assert_eq!(db.cognitive_events_published(), 40);
    assert_eq!(db.cognitive_events_dispatched(), 40);
    assert_eq!(db.cognitive_events_lost(), 0);
}

#[test]
fn ferme_et_retrouve_les_synapses_sans_attente_explicite() {
    fermeture_immediate_preserve_les_associations(verifier_vidage);
}

#[test]
fn la_configuration_persistante_observee_draine_a_la_fermeture() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = obrain_engine::Config::persistent(dir.path().join("base"));
    let db = ObrainDB::with_config_observed(config).expect("ouvrir la base observée");
    db.session()
        .execute("CREATE (:Doc)-[:CONCERNE]->(:Doc)")
        .unwrap();
    db.close().unwrap();
    assert_eq!(db.cognitive_events_dispatched(), 3);
}

#[tokio::test(flavor = "current_thread")]
async fn ferme_et_retrouve_les_synapses_dans_tokio_monothread() {
    fermeture_immediate_preserve_les_associations(verifier_vidage);
}

#[tokio::test(flavor = "current_thread")]
async fn drop_retrouve_les_synapses_dans_tokio_monothread() {
    fermeture_immediate_preserve_les_associations(drop);
}

#[test]
fn une_session_gardee_ouverte_ne_valide_plus_apres_la_fermeture() {
    let db = ObrainDB::new_in_memory_observed();
    let mut session = db.session();
    session.begin_transaction().unwrap();
    session
        .execute("CREATE (:Doc)-[:CONCERNE]->(:Doc)")
        .unwrap();
    db.close().unwrap();
    assert!(
        session
            .commit()
            .unwrap_err()
            .to_string()
            .contains("base observée fermée")
    );
    session.rollback().unwrap();
    assert!(session.execute("CREATE (:Doc)").is_err());
    assert_eq!(db.cognitive_events_published(), 0);
}

#[test]
fn un_commit_en_course_avec_la_fermeture_est_draine_ou_refuse() {
    for _ in 0..8 {
        let db = ObrainDB::new_in_memory_observed();
        let mut session = db.session();
        session.begin_transaction().unwrap();
        session
            .execute("CREATE (:Doc)-[:CONCERNE]->(:Doc)")
            .unwrap();
        let depart = std::sync::Barrier::new(2);
        let commit = std::thread::scope(|scope| {
            let depart_commit = &depart;
            let commit = scope.spawn(move || {
                depart_commit.wait();
                session.commit()
            });
            depart.wait();
            db.close().unwrap();
            commit.join().unwrap()
        });

        let attends = match commit {
            Ok(()) => 3,
            Err(e) => {
                assert!(e.to_string().contains("base observée fermée"));
                0
            }
        };
        assert_eq!(db.cognitive_events_published(), attends);
        assert_eq!(db.cognitive_events_dispatched(), attends);
    }
}

/// Le plan chaud n'attend jamais la cognition : 200 CREATE successifs ne
/// doivent pas coûter plus que quelques ms chacun en moyenne, listeners
/// enregistrés ou non. Borne large (50 ms/commit) : c'est un garde-fou
/// contre un dispatch synchrone, pas un bench.
#[test]
fn le_commit_n_attend_pas_le_dispatch_des_listeners() {
    let db = ObrainDB::new_in_memory_observed();
    let session = db.session();
    let debut = Instant::now();
    for i in 0..200 {
        session
            .execute(&format!("CREATE (:Doc {{name:'n{i}'}})"))
            .expect("create");
    }
    let par_commit = debut.elapsed() / 200;
    assert!(
        par_commit < Duration::from_millis(50),
        "commit moyen {par_commit:?} : le dispatch cognitif bloque le plan chaud"
    );
    assert!(db.cognitive_quiesce(ATTENTE), "quiesce après 200 créations");
    let engine = db.cognitive_engine().expect("moteur");
    assert_eq!(
        engine.energy_store().expect("energy").len(),
        200,
        "200 nœuds énergisés"
    );
}

/// Une base cognitive NON observée (`open_substrate`) a son moteur et son
/// runtime, mais ni observateur ni tâche de vidage : sa fermeture n'a rien à
/// fermer de ce côté, ne publie rien, et rend `Ok`.
#[test]
fn une_base_cognitive_non_observee_se_ferme_sans_observateur_ni_vidage() {
    let td = tempfile::tempdir().expect("tempdir");
    let db = ObrainDB::open_substrate(td.path().join("kb")).expect("ouverture non observée");
    assert!(
        db.cognitive_engine().is_some(),
        "le moteur cognitif existe aussi sans observation"
    );
    db.session()
        .execute("CREATE (:Fermee {nom:'a'})-[:LIEN]->(:Fermee {nom:'b'})")
        .expect("écriture");
    assert_eq!(
        db.cognitive_events_published(),
        0,
        "sans observateur, aucune mutation n'est publiée sur le bus"
    );
    db.close().expect("fermeture sans observateur ni vidage");
    assert_eq!(db.cognitive_events_dispatched(), 0, "rien à traiter");
}
