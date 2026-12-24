//! Un `DELETE` de GQL écrit seul, sans `MATCH`, est refusé (obrain#602).
//!
//! Sa cible n'est liée à rien. Le traducteur posait sous son nom un balayage de tous les
//! nœuds : `DETACH DELETE a` rendait une ligne par nœud de la base et les supprimait tous.
//! Cypher, dans le même moteur, refusait déjà la même instruction.

use obrain_engine::ObrainDB;

/// Trois nœuds, une relation.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute("CREATE (:A {id: 1})-[:R]->(:B {id: 10}), (:A {id: 2})")
        .unwrap();
    db
}

fn inventaire(db: &ObrainDB) -> (usize, usize) {
    (db.node_count(), db.edge_count())
}

const SEULS: [&str; 6] = [
    "DELETE a",
    "DETACH DELETE a",
    "NODETACH DELETE a",
    "DELETE a, b",
    "DETACH DELETE a, b",
    "delete a",
];

#[test]
fn un_delete_seul_est_refuse_et_ne_supprime_rien() {
    for requete in SEULS {
        let db = base();
        let erreur = match db.session().execute(requete) {
            Ok(rendu) => panic!("{requete} : accepté, {} ligne(s)", rendu.rows.len()),
            Err(erreur) => erreur.to_string(),
        };
        assert!(
            erreur.contains("Standalone DELETE requires a preceding MATCH"),
            "{requete} : {erreur}"
        );
        assert_eq!(inventaire(&db), (3, 1), "{requete}");
    }
}

/// Le refus vient de la traduction : dans une transaction ouverte, rien n'est écrit, et la
/// transaction reste utilisable.
#[test]
fn le_refus_laisse_une_transaction_ouverte_intacte() {
    let db = base();
    let session = db.session();
    session.execute("START TRANSACTION").unwrap();
    session.execute("INSERT (:A {id: 3})").unwrap();
    for requete in SEULS {
        assert!(session.execute(requete).is_err(), "{requete}");
    }
    session.execute("COMMIT").unwrap();
    assert_eq!(inventaire(&db), (4, 1));
}

/// Ce que le refus ne touche pas : un `DELETE` qui suit un `MATCH` supprime ce que le `MATCH`
/// a lié, et rien d'autre.
#[test]
fn un_delete_apres_un_match_supprime_ce_que_le_match_a_lie() {
    let db = base();
    db.session()
        .execute("MATCH (a:A {id: 2}) DELETE a")
        .unwrap();
    assert_eq!(inventaire(&db), (2, 1));

    let db = base();
    db.session()
        .execute("MATCH (a:A {id: 1}) DETACH DELETE a")
        .unwrap();
    assert_eq!(inventaire(&db), (2, 0));

    // Un nœud qui a encore une relation ne part pas sans DETACH.
    let db = base();
    assert!(
        db.session()
            .execute("MATCH (a:A {id: 1}) DELETE a")
            .is_err()
    );
    assert_eq!(inventaire(&db), (3, 1));
}

/// Après `NEXT`, le `DELETE` lit les lignes de gauche (obrain#601) : il n'est pas « seul ».
#[test]
fn un_delete_apres_next_reste_accepte() {
    let db = base();
    db.session()
        .execute("MATCH (a:A {id: 1}) RETURN a NEXT DETACH DELETE a")
        .unwrap();
    assert_eq!(inventaire(&db), (2, 0));
}

/// Cypher refusait déjà : les deux langages répondent maintenant de la même façon.
#[cfg(feature = "cypher")]
#[test]
fn cypher_refuse_la_meme_instruction() {
    for requete in ["DELETE a", "DETACH DELETE a"] {
        let db = base();
        assert!(db.session().execute_cypher(requete).is_err(), "{requete}");
        assert_eq!(inventaire(&db), (3, 1), "{requete}");
    }
}
