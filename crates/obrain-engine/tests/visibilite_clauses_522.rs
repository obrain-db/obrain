//! Une clause lit le graphe tel que les clauses PRÉCÉDENTES l'ont laissé, et sans les
//! écritures des SUIVANTES (obrain-db/obrain#522).
//!
//! L'exécution est tirée par le haut, lot par lot (2 048 lignes) : sans barrière entre deux
//! clauses, un lot est lu, écrit, puis le lot suivant est lu dans un graphe déjà modifié ;
//! et une jointure évalue sa droite (la lecture qui suit) avant de tirer sa gauche (l'écriture).
//!
//! Chaque requête part d'une base neuve ; on relit ensuite le CONTENU FINAL par des
//! lectures simples. NE PAS ajouter ici les deux reproductions à croissance sans fin de #522
//! (`MATCH (x:X) MATCH (a:P {k:1})-[:R]->(b) CREATE (a)-[:R]->(:Neuf)` et sa variante
//! `(b)<-[:R]-(:P)`) : elles n'ont pas de fin tant que la boucle n'est pas fermée.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher,gql --test visibilite_clauses_522
//! ```
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const DEUX: &[&str] = &["cypher", "gql"];
const CYPHER: &[&str] = &["cypher"];

/// 3 nœuds `:P {k, v: 0, c: 0}`, 2 100 nœuds `:X`, chacun relié à un `:P` par `:S`.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let s = db.session();
    s.execute_cypher("UNWIND [0, 1, 2] AS i CREATE (:P {k: i, v: 0, c: 0})")
        .unwrap();
    s.execute_cypher(
        "UNWIND range(0, 2099) AS i MATCH (p:P {k: i % 3}) CREATE (:X {k: i})-[:S]->(p)",
    )
    .unwrap();
    assert_eq!(n(&db, "MATCH (p:P) RETURN count(*)"), 3, "montage P");
    assert_eq!(
        n(&db, "MATCH (x:X)-[:S]->(:P) RETURN count(*)"),
        2100,
        "montage S"
    );
    db
}

fn n(db: &ObrainDB, q: &str) -> i64 {
    match db.session().execute_cypher(q).unwrap().rows[0][0].clone() {
        Value::Int64(i) => i,
        autre => panic!("{q} : {autre:?}"),
    }
}

fn lancer(langage: &str, db: &ObrainDB, q: &str) -> Vec<Vec<Value>> {
    db.session()
        .execute_language(q, langage, None)
        .unwrap_or_else(|e| panic!("[{langage}] {q}\n{e}"))
        .rows
}

fn entier(rows: &[Vec<Value>], q: &str) -> i64 {
    match &rows[0][0] {
        Value::Int64(i) => *i,
        autre => panic!("{q} : {autre:?}"),
    }
}

/// Requête de lecture qui suit une écriture : on compare la valeur RENDUE.
fn rendu(langages: &[&str], q: &str, attendu: i64) {
    for l in langages {
        let db = base();
        // 3 :P de base suffisent, mais on enlève les 2 100 X pour garder les comptes de l'énoncé.
        db.session()
            .execute_cypher("MATCH (x:X) DETACH DELETE x")
            .unwrap();
        let rows = lancer(l, &db, q);
        assert_eq!(entier(&rows, q), attendu, "[{l}] {q}");
    }
}

#[test]
fn une_lecture_apres_une_ecriture_la_voit() {
    rendu(DEUX, "CREATE (a:P) WITH a MATCH (b:P) RETURN count(b)", 4);
    rendu(
        DEUX,
        "MATCH (n:P) DETACH DELETE n WITH count(*) AS c MATCH (m:P) RETURN count(m)",
        0,
    );
    rendu(
        DEUX,
        "MATCH (n:P) SET n.t = 1 WITH count(*) AS c MATCH (m:P {t: 1}) RETURN count(*)",
        3,
    );
    rendu(
        DEUX,
        "MATCH (n:P) SET n.t = 1 WITH n MATCH (m:P) WHERE m.t = 1 RETURN count(*)",
        9,
    );
    rendu(
        DEUX,
        "UNWIND [7, 8] AS i MERGE (:P {k: i}) WITH i MATCH (b:P) RETURN count(b)",
        10,
    );
    rendu(
        DEUX,
        "MATCH (n:P) SET n:Q WITH n MATCH (m:Q) RETURN count(*)",
        9,
    );
}

#[test]
fn le_where_est_evalue_avant_toute_ecriture_de_la_clause_suivante_au_dela_de_2048_lignes() {
    for l in DEUX {
        let db = base();
        lancer(
            l,
            &db,
            "MATCH (x:X)-[:S]->(b:P) WHERE b.v = 0 SET b.v = 1, b.c = b.c + 1",
        );
        assert_eq!(
            n(&db, "MATCH (p:P) RETURN sum(p.c)"),
            2100,
            "[{l}] lignes écrites"
        );
        assert_eq!(
            n(&db, "MATCH (p:P) WHERE p.v = 1 RETURN count(*)"),
            3,
            "[{l}]"
        );
        assert_eq!(
            n(&db, "MATCH (p:P) WHERE p.c = 700 RETURN count(*)"),
            3,
            "[{l}]"
        );
    }
}

#[test]
fn un_predicat_compose_lit_ses_proprietes_avant_l_ecriture() {
    // La propriété lue (`v`, `c`) est dans un prédicat composé (AND / OR / NOT / comparaison),
    // pas dans une égalité simple : la barrière doit quand même la voir.
    for l in DEUX {
        let db = base();
        lancer(
            l,
            &db,
            "MATCH (x:X)-[:S]->(b:P) WHERE (b.v = 0 AND b.k >= 0) OR (NOT b.c < 0 AND b.v < 0) \
             SET b.v = 1, b.c = b.c + 1",
        );
        assert_eq!(
            n(&db, "MATCH (p:P) RETURN sum(p.c)"),
            2100,
            "[{l}] lignes écrites"
        );
        assert_eq!(
            n(&db, "MATCH (p:P) WHERE p.v = 1 RETURN count(*)"),
            3,
            "[{l}]"
        );
    }
}

#[test]
fn not_pattern_est_evalue_avant_le_create_pour_les_2100_lignes() {
    for l in DEUX {
        let db = base();
        lancer(
            l,
            &db,
            "MATCH (x:X)-[:S]->(b:P) WHERE NOT (b)-[:T]->() CREATE (b)-[:T]->(:Neuf)",
        );
        assert_eq!(
            n(&db, "MATCH (n:Neuf) RETURN count(*)"),
            2100,
            "[{l}] nœuds créés"
        );
        assert_eq!(
            n(&db, "MATCH ()-[t:T]->() RETURN count(*)"),
            2100,
            "[{l}] arêtes"
        );
    }
}

#[test]
fn deux_ecritures_successives_ne_s_entremelent_pas() {
    for l in DEUX {
        let db = ObrainDB::new_in_memory();
        lancer(
            l,
            &db,
            "UNWIND range(10001, 15000) AS i CREATE (:M {k: i}) MERGE (:M {k: i + 1})",
        );
        assert_eq!(n(&db, "MATCH (m:M) RETURN count(*)"), 5001, "[{l}] nœuds");
        assert_eq!(
            n(&db, "MATCH (m:M) RETURN count(DISTINCT m.k)"),
            5001,
            "[{l}] doublons"
        );
    }
    for l in CYPHER {
        let db = ObrainDB::new_in_memory();
        lancer(
            l,
            &db,
            "UNWIND range(10001, 15000) AS i MERGE (a:M {k: i}) ON CREATE SET a.c = 'a' \
             MERGE (b:M {k: i + 1}) ON CREATE SET b.c = 'b'",
        );
        assert_eq!(
            n(&db, "MATCH (m:M) WHERE m.c = 'b' RETURN count(*)"),
            1,
            "[{l}] b"
        );
        assert_eq!(n(&db, "MATCH (m:M) RETURN count(*)"), 5001, "[{l}]");
    }
}

#[test]
fn delete_s_delete_b_supprime_la_relation_puis_le_noeud() {
    for l in DEUX {
        let db = base();
        lancer(l, &db, "MATCH (x:X)-[s:S]->(b:P) DELETE s DELETE b");
        assert_eq!(n(&db, "MATCH (p:P) RETURN count(*)"), 0, "[{l}] P restants");
        assert_eq!(
            n(&db, "MATCH ()-[s:S]->() RETURN count(*)"),
            0,
            "[{l}] S restantes"
        );
        assert_eq!(
            n(&db, "MATCH (x:X) RETURN count(*)"),
            2100,
            "[{l}] X intacts"
        );
    }
}
