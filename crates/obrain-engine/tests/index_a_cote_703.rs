//! Un index que l'usage réclame ne fait pas attendre la requête qui passe le seuil
//! (obrain-db/obrain#703).
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// Assez pour qu'un index se bâtisse à côté : au-delà de 50 000 nœuds.
const NOEUDS: i64 = 60_000;
const CIBLES: i64 = 6_000;

fn base(db: &ObrainDB) {
    let jouer = |requete: String| db.session().execute_cypher(&requete).unwrap();
    jouer(format!(
        "UNWIND range(1, {}) AS i CREATE (:Autre {{cle: -i}})",
        NOEUDS - CIBLES
    ));
    jouer(format!(
        "UNWIND range(1, {CIBLES}) AS i CREATE (:Cible {{cle: i}})"
    ));
}

fn chercher(db: &ObrainDB, cle: i64) -> Vec<Vec<Value>> {
    let requete = format!("MATCH (c:Cible {{cle: {cle}}}) RETURN c.cle");
    db.session().execute_cypher(&requete).unwrap().rows.clone()
}

/// Cherche jusqu'à ce que l'index soit réclamé, en vérifiant chaque réponse. Rend le nombre de
/// recherches.
fn reclamer(db: &ObrainDB) -> i64 {
    for cle in 1..200 {
        assert_eq!(chercher(db, cle), [[Value::Int64(cle)]]);
        if db.attendre_preparation_index() {
            return cle;
        }
    }
    panic!("aucun index réclamé");
}

#[test]
fn l_index_se_batit_a_cote_et_sert_ensuite() {
    let db = ObrainDB::new_in_memory();
    base(&db);
    let store = db.substrate_handle().unwrap().clone();
    assert!(!db.has_property_index("cle"));
    let recherches = reclamer(&db);
    // Relu deux fois la base, 6 000 nœuds à la fois.
    assert!((15..=30).contains(&recherches), "{recherches} recherches");
    assert_eq!(store.passes_de_construction_index(), 1);
    assert!(db.has_property_index("cle"));
    db.session()
        .execute_cypher("CREATE (:Cible {cle: 7})")
        .unwrap();
    assert_eq!(chercher(&db, 7).len(), 2, "il suit les écritures");
    assert_eq!(chercher(&db, -7).len(), 0);
    assert!(!db.attendre_preparation_index(), "bâti une fois");
}

/// Ce qui s'écrit pendant qu'il se bâtit s'y trouve, et les réponses restent justes.
#[test]
fn les_ecritures_pendant_la_construction_y_sont() {
    let db = ObrainDB::new_in_memory();
    base(&db);
    for tour in 0..40i64 {
        let cle = 1_000_000 + tour;
        let creer = format!("CREATE (:Cible {{cle: {cle}}})");
        db.session().execute_cypher(&creer).unwrap();
        for lue in [cle, 1 + tour] {
            assert_eq!(chercher(&db, lue), [[Value::Int64(lue)]], "tour {tour}");
        }
        let changer = format!("MATCH (c:Cible {{cle: {cle}}}) SET c.cle = {}", -cle);
        db.session().execute_cypher(&changer).unwrap();
        assert_eq!(chercher(&db, cle).len(), 0, "tour {tour}");
    }
    db.attendre_preparation_index();
    assert!(db.has_property_index("cle"));
    for tour in 0..40i64 {
        assert_eq!(chercher(&db, 1_000_000 + tour).len(), 0);
        assert_eq!(chercher(&db, -1_000_000 - tour).len(), 1);
    }
}

/// Fermer pendant la construction ne l'attend pas jusqu'au bout, et la base se rouvre.
#[test]
fn fermer_pendant_la_construction() {
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("base");
    let db = ObrainDB::open(&chemin).unwrap();
    base(&db);
    for cle in 1..30 {
        assert_eq!(chercher(&db, cle), [[Value::Int64(cle)]]);
    }
    db.close().unwrap();
    drop(db);
    let db = ObrainDB::open(&chemin).unwrap();
    assert_eq!(chercher(&db, 5), [[Value::Int64(5)]]);
}
