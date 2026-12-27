//! Une base sur disque garde la configuration avec laquelle on l'ouvre (obrain-db/obrain#695).
#![cfg(feature = "cypher")]

use std::time::Duration;

use obrain_common::types::Value;
use obrain_engine::{Config, ObrainDB};

/// Lit tout, trie tout, et ne rend qu'une ligne : bien plus d'une milliseconde.
const LONGUE: &str = "MATCH (e:E) WHERE e.d <> 'z' WITH e ORDER BY e.d RETURN count(e)";

fn remplir(db: &ObrainDB) {
    for i in 0..60_000i64 {
        db.create_node_with_props(&["E"], [("d", Value::from(format!("donnée {i}")))]);
    }
}

#[test]
fn le_delai_vaut_sur_disque_comme_en_memoire() {
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("base");
    let court = |config: Config| config.with_query_timeout(Duration::from_millis(1));
    let refusee = |db: &ObrainDB| {
        let erreur = db.session().execute_cypher(LONGUE).unwrap_err().to_string();
        assert!(erreur.contains("timeout"), "{erreur}");
    };

    let memoire = ObrainDB::with_config(court(Config::in_memory())).unwrap();
    remplir(&memoire);
    refusee(&memoire);

    let disque = ObrainDB::with_config(court(Config::persistent(&chemin))).unwrap();
    remplir(&disque);
    refusee(&disque);
    disque.close().unwrap();
    drop(disque);

    let lecture = ObrainDB::with_config(court(Config::read_only(&chemin))).unwrap();
    assert!(lecture.is_read_only());
    refusee(&lecture);
    // Sans délai, elle rend son compte.
    let lecture = ObrainDB::with_config(Config::read_only(&chemin)).unwrap();
    let compte = lecture.session().execute_cypher(LONGUE).unwrap();
    assert_eq!(compte.rows, [[Value::Int64(60_000)]]);
}

#[test]
fn les_autres_reglages_restent_aussi() {
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("base");
    let regler = |config: Config| {
        let mut config = config.with_memory_limit(64 << 20).with_gc_interval(7);
        config.factorized_execution = false;
        config.adaptive.max_reoptimizations = 9;
        config
    };
    let ecrivain = ObrainDB::with_config(regler(Config::persistent(&chemin))).unwrap();
    let verifier = |db: &ObrainDB, lecture_seule: bool| {
        assert_eq!(db.memory_limit(), Some(64 << 20));
        assert_eq!(db.config().gc_interval, 7);
        assert!(!db.config().factorized_execution);
        assert_eq!(db.config().adaptive.max_reoptimizations, 9);
        assert_eq!(db.path(), Some(chemin.as_path()));
        assert_eq!(db.is_read_only(), lecture_seule);
    };
    verifier(&ecrivain, false);
    ecrivain.close().unwrap();
    drop(ecrivain);
    verifier(
        &ObrainDB::with_config(regler(Config::read_only(&chemin))).unwrap(),
        true,
    );
}
