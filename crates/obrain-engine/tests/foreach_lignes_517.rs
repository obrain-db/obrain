//! `FOREACH` joue ses écritures et rend chaque ligne telle quelle, une fois
//! (obrain-db/obrain#517).
//!
//! Il se comportait comme un `UNWIND` : une liste de *n* éléments répétait la ligne
//! *n* fois, et une liste vide la faisait disparaître avec toutes les écritures de la
//! suite. C'est la forme de l'écriture conditionnelle usuelle,
//! `FOREACH (_ IN CASE WHEN … THEN [1] ELSE [] END | …)`.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher --test foreach_lignes_517
//! ```
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const DEUX: &[&str] = &["cypher", "gql"];
const CYPHER: &[&str] = &["cypher"];

/// `(a)-[:R {c: 1 | 2 | 3}]->(b | c | d)`.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (a:X {k: 'a'})-[:R {c: 1}]->(:X {k: 'b'}), \
                    (a)-[:R {c: 2}]->(:X {k: 'c'}), \
                    (a)-[:R {c: 3}]->(:X {k: 'd'})",
        )
        .unwrap();
    db
}

/// Les lignes, chacune en texte, triées.
fn lignes(db: &ObrainDB, langage: &str, requete: &str) -> Vec<String> {
    let r = db
        .session()
        .execute_language(requete, langage, None)
        .unwrap_or_else(|e| panic!("{langage} : {requete}\n{e}"));
    let texte = |v: &Value| match v {
        Value::String(s) => s.to_string(),
        autre => format!("{autre}"),
    };
    let mut sortie: Vec<String> = r
        .rows
        .iter()
        .map(|l| l.iter().map(texte).collect::<Vec<_>>().join(" "))
        .collect();
    sortie.sort();
    sortie
}

/// Joue `requete` sur une base neuve, puis compare ce qu'elle rend et ce qu'elle a
/// écrit. Sans `RETURN`, elle n'a pas de lignes à comparer : `rendues` est vide.
#[track_caller]
fn joue(langages: &[&str], requete: &str, rendues: &[&str], relecture: &str, ecrites: &[&str]) {
    for langage in langages {
        let db = base();
        let obtenues = lignes(&db, langage, requete);
        if requete.contains("RETURN") {
            assert_eq!(obtenues, rendues, "{langage} : lignes de {requete}");
        }
        assert_eq!(
            lignes(&db, "cypher", relecture),
            ecrites,
            "{langage} : écritures de {requete}"
        );
    }
}

/// Les nœuds `X` qui portent `t`, avec sa valeur.
const T: &str = "MATCH (n:X) WHERE n.t IS NOT NULL RETURN n.k, n.t";
/// Les nœuds créés, par `i`.
const Y: &str = "MATCH (y:Y) RETURN y.i";

#[test]
fn chaque_ligne_ressort_une_fois() {
    for liste in ["[]", "null", "[1]", "[1, 2, 3]"] {
        joue(
            DEUX,
            &format!("MATCH (n:X) FOREACH (x IN {liste} | SET n.a = x) RETURN n.k"),
            &["a", "b", "c", "d"],
            "MATCH (n:X) RETURN count(n)",
            &["4"],
        );
    }
    joue(
        DEUX,
        "MATCH (n:X) FOREACH (x IN [1, 2, 3] | SET n.t = x) RETURN count(*), sum(n.t)",
        &["4 12"],
        T,
        &["a 3", "b 3", "c 3", "d 3"],
    );
}

#[test]
fn une_liste_vide_n_annule_pas_la_suite() {
    let tous = ["a 1", "b 1", "c 1", "d 1"];
    joue(
        DEUX,
        "MATCH (n:X) FOREACH (x IN [] | SET n.a = 1) SET n.t = 1",
        &[],
        T,
        &tous,
    );
    joue(
        DEUX,
        "MATCH (n:X) FOREACH (x IN null | SET n.a = 1) SET n.t = 1",
        &[],
        T,
        &tous,
    );
    // L'écriture conditionnelle usuelle : seul `a` est écrit, les autres lignes restent.
    joue(
        DEUX,
        "MATCH (n:X) FOREACH (x IN CASE WHEN n.k = 'a' THEN [1] ELSE [] END | SET n.t = 1) \
         RETURN count(*)",
        &["4"],
        T,
        &["a 1"],
    );
}

#[test]
fn deux_foreach_sont_independants() {
    joue(
        DEUX,
        "FOREACH (x IN [1, 2] | CREATE (:Y {i: x})) FOREACH (y IN [3, 4] | CREATE (:Y {i: y}))",
        &[],
        Y,
        &["1", "2", "3", "4"],
    );
    joue(
        DEUX,
        "FOREACH (x IN [] | CREATE (:Y {i: x})) CREATE (:Y {i: 0})",
        &[],
        Y,
        &["0"],
    );
    joue(
        DEUX,
        "MATCH (n:X) FOREACH (x IN [1, 2] | SET n.a = x) FOREACH (x IN [] | SET n.a = 0) \
         SET n.t = n.a",
        &[],
        T,
        &["a 2", "b 2", "c 2", "d 2"],
    );
}

#[test]
fn foreach_imbriques() {
    joue(
        DEUX,
        "MATCH (n:X {k: 'a'}) \
         FOREACH (x IN [1, 2] | FOREACH (y IN [10, 20] | CREATE (:Y {i: x + y}))) SET n.t = 1",
        &[],
        "MATCH (y:Y) RETURN y.i UNION ALL MATCH (n:X) WHERE n.t = 1 RETURN n.k",
        &["11", "12", "21", "22", "a"],
    );
    // La suite du corps externe voit chaque `x` une fois, et le nœud importé.
    joue(
        DEUX,
        "MATCH (n:X {k: 'a'}) \
         FOREACH (x IN [1, 2] | FOREACH (y IN [] | CREATE (:Y {i: y})) CREATE (:Y {i: x}) SET n.t = x)",
        &[],
        "MATCH (y:Y) RETURN y.i UNION ALL MATCH (n:X) WHERE n.t = 2 RETURN n.k",
        &["1", "2", "a"],
    );
}

/// Un sous-plan corrélé en contient un autre : après lui, la ligne importée par le
/// premier se lit encore, ici par la seconde branche de l'`UNION`. C'était une
/// erreur interne (« ParameterScan without correlated Apply context »).
#[test]
fn deux_sous_plans_correles_emboites() {
    joue(
        CYPHER,
        "MATCH (n:X {k: 'a'}) CALL { \
           WITH n MATCH (n)-[:R]->(m:X) RETURN size([(m)<-[:R]-(z:X) | z.k]) AS t \
           UNION ALL WITH n RETURN size([(n)-[:R]->(z:X) | z.k]) AS t \
         } RETURN t",
        &["1", "1", "1", "3"],
        T,
        &[],
    );
}

/// Sans `RETURN`, une requête rend les colonnes de sa dernière clause : `FOREACH`
/// n'y ajoute rien.
#[test]
fn aucune_colonne_interne_ne_sort() {
    let db = base();
    for langage in DEUX {
        let r = db
            .session()
            .execute_language(
                "MATCH (n:X) FOREACH (x IN [1, 2] | SET n.t = x)",
                langage,
                None,
            )
            .unwrap();
        // GQL n'en nomme aucune sans `RETURN`.
        let attendues: &[&str] = if langage == &"gql" { &[] } else { &["n"] };
        assert_eq!(r.columns, attendues, "{langage}");
    }
}

#[test]
fn le_corps_ecrit_sur_ce_que_la_liste_contient() {
    const MARQUEES: &str = "MATCH ()-[r]->() WHERE r.t = 1 RETURN r.c";
    joue(
        DEUX,
        "MATCH (:X)-[r:R]->(:X) WITH collect(r) AS rs FOREACH (q IN rs | SET q.t = 1) \
         RETURN size(rs)",
        &["3"],
        MARQUEES,
        &["1", "2", "3"],
    );
    joue(
        DEUX,
        "MATCH (:X)-[r:R]->(:X) WITH collect(r) AS rs FOREACH (q IN rs | DELETE q) RETURN size(rs)",
        &["3"],
        "MATCH (n:X) OPTIONAL MATCH (n)-[r]->() RETURN count(DISTINCT n), count(r)",
        &["4 0"],
    );
    joue(
        CYPHER,
        "MATCH p = (:X {k: 'a'})-[:R]->(:X {k: 'b'}) FOREACH (n IN nodes(p) | SET n.t = 1) \
         RETURN length(p)",
        &["1"],
        T,
        &["a 1", "b 1"],
    );
    joue(
        DEUX,
        "MATCH (n:X {k: 'a'}) FOREACH (x IN [1, 2] | CREATE (n)-[:S {i: x}]->(:Y {i: x}))",
        &[],
        "MATCH (:X {k: 'a'})-[s:S]->(y:Y) RETURN s.i, y.i",
        &["1 1", "2 2"],
    );
}

/// GQL ne traduisait que `SET q.p = v` : une carte ou une étiquette était ignorée.
#[test]
fn toutes_les_formes_de_set_dans_le_corps() {
    joue(
        DEUX,
        "MATCH (n:X) FOREACH (x IN [1] | SET n += {t: 7})",
        &[],
        T,
        &["a 7", "b 7", "c 7", "d 7"],
    );
    joue(
        DEUX,
        "MATCH (n:X {k: 'a'}) FOREACH (x IN [1] | SET n = {k: 'z', t: 7})",
        &[],
        T,
        &["z 7"],
    );
    joue(
        DEUX,
        "MATCH (n:X) WITH collect(n) AS ns FOREACH (q IN ns | SET q:Vu)",
        &[],
        "MATCH (n:Vu) RETURN n.k",
        &["a", "b", "c", "d"],
    );
}

/// Plus d'un lot de lignes, et plus d'un lot d'éléments.
#[test]
fn au_dela_d_un_lot() {
    for langage in DEUX {
        let db = ObrainDB::new_in_memory();
        assert_eq!(
            lignes(
                &db,
                langage,
                "UNWIND range(1, 2500) AS i CREATE (n:X {i: i}) \
                 FOREACH (x IN CASE WHEN i % 2 = 0 THEN [1] ELSE [] END | SET n.t = x) \
                 RETURN count(*), count(n.t)"
            ),
            ["2500 1250"],
            "{langage}"
        );
        assert_eq!(
            lignes(
                &db,
                langage,
                "MATCH (n:X {i: 1}) FOREACH (x IN range(1, 2500) | CREATE (:Y {i: x})) \
                 RETURN count(*)"
            ),
            ["1"],
            "{langage}"
        );
        assert_eq!(
            lignes(&db, "cypher", "MATCH (y:Y) RETURN count(y), sum(y.i)"),
            ["2500 3126250"],
            "{langage}"
        );
    }
}
