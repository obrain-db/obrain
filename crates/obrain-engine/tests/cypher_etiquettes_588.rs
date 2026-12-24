//! Expressions d'étiquettes de nœuds en Cypher (#588).
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (s:Struct {v: 1}), (t:Trait {v: 2}), (e:Enum {v: 3}), \
         (i:Impl:Struct {v: 4}), (p:Projet {v: 5}), (u {v: 6}), \
         (p)-[:CONTIENT]->(s), (p)-[:CONTIENT]->(t), (p)-[:CONTIENT]->(u)",
        )
        .unwrap();
    db
}

fn verifier(db: &ObrainDB, lecture: &str, valeurs: &[i64]) {
    let requete = format!("{lecture} RETURN n.v AS v ORDER BY v");
    let r = db
        .session()
        .execute_language(&requete, "cypher", None)
        .unwrap_or_else(|e| panic!("{requete} : {e}"));
    let attendu: Vec<_> = valeurs.iter().map(|&v| vec![Value::Int64(v)]).collect();
    assert_eq!(r.rows, attendu, "{requete}");
}

#[test]
fn une_disjonction_garde_chaque_noeud_une_seule_fois() {
    let db = base();
    verifier(&db, "MATCH (n:Struct|Trait|Enum)", &[1, 2, 3, 4]);
    verifier(&db, "MATCH (n:Impl|Struct)", &[1, 4]);
    verifier(&db, "MATCH (n) WHERE n:Impl|Struct", &[1, 4]);
    verifier(&db, "MATCH (n:Struct|Enum {v: 3})", &[3]);
}

#[test]
fn negation_et_conjonction_precedent_la_disjonction() {
    let db = base();
    verifier(&db, "MATCH (n:!Struct)", &[2, 3, 5, 6]);
    verifier(&db, "MATCH (n:Struct&Impl)", &[4]);
    verifier(&db, "MATCH (n:Struct:Impl)", &[4]);
    verifier(&db, "MATCH (n:Trait|Struct&!Impl)", &[1, 2]);
    verifier(&db, "MATCH (n) WHERE n:Trait|Struct&!Impl", &[1, 2]);
    verifier(&db, "MATCH (n:!(Struct|Trait))", &[3, 5, 6]);
}

#[test]
fn la_contrainte_s_applique_aux_bouts_du_chemin_meme_deja_lies() {
    let db = base();
    verifier(
        &db,
        "MATCH (:Projet)-[:CONTIENT]->(n:Struct|Trait)",
        &[1, 2],
    );
    verifier(
        &db,
        "MATCH (n:Struct|Trait)<-[:CONTIENT]-(:Projet)",
        &[1, 2],
    );
    verifier(&db, "MATCH (n) WITH n MATCH (n:Struct|Enum)", &[1, 3, 4]);
    verifier(
        &db,
        "MATCH (p:Projet) MATCH (n:Trait|Enum)<-[:CONTIENT]-(p)",
        &[2],
    );
    verifier(&db, "MATCH (n:Projet)-[:CONTIENT]->(:Struct|Enum)", &[5]);
}

#[test]
fn les_noms_proteges_et_le_separateur_de_liste_gardent_leur_sens() {
    let db = base();
    db.session()
        .execute_cypher("CREATE (:`Struct|Trait` {v: 7})")
        .unwrap();
    verifier(&db, "MATCH (n:`Struct|Trait`)", &[7]);
    verifier(&db, "MATCH (n:Struct|Trait)", &[1, 2, 4]);
    let r = db
        .session()
        .execute_cypher("MATCH (n:Struct {v: 1}) RETURN [x IN [n] WHERE x:Struct | x.v] AS valeurs")
        .unwrap();
    assert_eq!(r.rows, [[Value::from(vec![1_i64])]]);
}

#[test]
fn une_ecriture_ne_peut_pas_inventer_une_etiquette() {
    let db = ObrainDB::new_in_memory();
    for q in [
        "CREATE (n:A|B)",
        "MERGE (n:!A)",
        "CREATE (:A)-[:R]->(:B|C)",
        "MERGE (:A|B)-[:R]->(:C)",
    ] {
        assert!(db.session().execute_cypher(q).is_err(), "{q}");
        assert_eq!((db.node_count(), db.edge_count()), (0, 0), "{q}");
    }
}

#[test]
fn le_predicat_lit_le_noeud_local_et_non_un_homonyme_ou_un_entier() {
    let db = base();
    let r = db
        .session()
        .execute_cypher(
            "MATCH (x:Projet)-[:CONTIENT]->(n:Trait) \
         RETURN [x IN [n] WHERE x:(Struct|Trait) | x.v], \
                [x IN [id(n)] WHERE x:Trait | x], \
                any(y IN [x, n] WHERE y:Trait|Enum), \
                reduce(s = false, y IN [n] | s OR y:Trait)",
        )
        .unwrap();
    assert_eq!(
        r.rows,
        [[
            Value::from(vec![2_i64]),
            Value::from(Vec::<i64>::new()),
            Value::Bool(true),
            Value::Bool(true)
        ]]
    );
}
