//! Cypher #588, la suite : `CALL (x) { … }`, `COLLECT { … }`, une sous-requête dans `SET` ou
//! `CREATE`, et un motif qui part d'un nœud tiré d'une carte.
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// 1 → 2 → 3, 1 → 4 ; `C` n'a pas de `v`.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    (db.session())
        .execute_cypher(
            "CREATE (a:A {id: 1})-[:R]->(b:B {id: 2, v: 20})-[:R]->(:C {id: 3}), \
             (a)-[:R]->(:C {id: 4}), (:A {id: 5})",
        )
        .unwrap();
    db
}

fn texte(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::String(s) => s.to_string(),
        Value::List(l) => format!("[{}]", l.iter().map(texte).collect::<Vec<_>>().join(",")),
        autre => autre.to_string(),
    }
}

fn dans(db: &ObrainDB, langage: &str, requete: &str) -> Result<Vec<String>, String> {
    let r = (db.session().execute_language(requete, langage, None)).map_err(|e| e.to_string())?;
    let mut lignes: Vec<String> = (r.rows.iter())
        .map(|l| l.iter().map(texte).collect::<Vec<_>>().join(" "))
        .collect();
    lignes.sort();
    Ok(lignes)
}

fn lignes(db: &ObrainDB, requete: &str) -> Vec<String> {
    dans(db, "cypher", requete).unwrap_or_else(|e| panic!("{requete} : {e}"))
}

fn erreur(db: &ObrainDB, requete: &str) -> String {
    dans(db, "cypher", requete).expect_err(requete)
}

fn verifier(cas: &[(&str, &[&str])]) {
    let db = base();
    for (requete, attendu) in cas {
        assert_eq!(lignes(&db, requete), *attendu, "{requete}");
    }
}

#[test]
fn call_ecrit_sa_portee() {
    verifier(&[
        (
            "MATCH (x:A) CALL (x) { MATCH (x)-[:R]->(y) RETURN y.id AS yi } RETURN x.id, yi",
            &["1 2", "1 4"],
        ),
        (
            "MATCH (x:A) CALL (*) { MATCH (x)-[:R]->(y) RETURN count(y) AS n } RETURN x.id, n",
            &["1 2", "5 0"],
        ),
        (
            "MATCH (x:A), (b:B) CALL (x, b) { RETURN x.id + b.id AS s } RETURN s",
            &["3", "7"],
        ),
        // Sans import, le corps ne dépend pas de la ligne.
        (
            "MATCH (x:A) CALL () { MATCH (c:C) RETURN count(c) AS n } RETURN x.id, n",
            &["1 2", "5 2"],
        ),
        (
            "MATCH (x:A) CALL () { WITH 7 AS k RETURN k } RETURN x.id, k",
            &["1 7", "5 7"],
        ),
        ("CALL () { RETURN 1 AS n } RETURN n", &["1"]),
        // Une variable importée reste lisible après un WITH du corps.
        (
            "MATCH (x:A) CALL (x) { MATCH (x)-[:R]->(y) WITH y ORDER BY y.id DESC LIMIT 1 \
             RETURN x.id * 10 + y.id AS k } RETURN k",
            &["14"],
        ),
        // Un WITH qui agrège garde sa ligne quand rien n'est trouvé.
        (
            "MATCH (x:A) CALL (x) { MATCH (x)-[:R]->(y) WITH count(y) AS n RETURN n } \
             RETURN x.id, n",
            &["1 2", "5 0"],
        ),
        (
            "MATCH (x:A) CALL (x) { MATCH (x)-[:R]->(b:B) RETURN b.id AS i UNION ALL \
             MATCH (x)-[:R]->(c:C) RETURN c.id AS i } RETURN x.id, i",
            &["1 2", "1 4"],
        ),
        // L'ancienne écriture ne change pas.
        (
            "MATCH (x:A) CALL { WITH x MATCH (x)-[:R]->(y) RETURN count(y) AS n } RETURN x.id, n",
            &["1 2", "5 0"],
        ),
    ]);
}

#[test]
fn call_refuse_ce_que_sa_portee_n_importe_pas() {
    let db = base();
    let e = erreur(&db, "MATCH (x:A) CALL (z) { RETURN 1 AS n } RETURN n");
    assert!(e.contains("'z'"), "{e}");
    let e = erreur(&db, "MATCH (x:A) CALL () { RETURN x.id AS n } RETURN n");
    assert!(e.contains('x'), "{e}");
    let e = erreur(&db, "MATCH (x:A) CALL (x, x) { RETURN 1 AS n } RETURN n");
    assert!(e.contains("twice"), "{e}");
    assert!(dans(&db, "cypher", "MATCH (x:A) CALL (x RETURN 1").is_err());
}

#[test]
fn collect_rend_la_liste_d_une_sous_requete() {
    verifier(&[
        (
            "MATCH (a:A) RETURN a.id, COLLECT { MATCH (a)-[:R]->(b) RETURN b.id ORDER BY b.id } AS l",
            &["1 [2,4]", "5 []"],
        ),
        // NULL y reste, à la différence de collect().
        (
            "MATCH (a:A {id: 1}) RETURN COLLECT { MATCH (a)-[:R]->(b) RETURN b.v ORDER BY b.id }",
            &["[20,NULL]"],
        ),
        (
            "MATCH (a:A {id: 1}) RETURN COLLECT { MATCH (a)-[:R]->(b) RETURN b.id AS i \
             ORDER BY i DESC LIMIT 1 } AS l",
            &["[4]"],
        ),
        (
            "MATCH (a:A {id: 1}) RETURN COLLECT { MATCH (a)-[:R]->(b) RETURN DISTINCT a.id }",
            &["[1]"],
        ),
        (
            "MATCH (a:A {id: 1}) RETURN size(COLLECT { MATCH (a)-[:R]->(b) RETURN b }) + 1",
            &["3"],
        ),
        (
            "MATCH (a:A) WHERE size(COLLECT { MATCH (a)-[:R]->(b) RETURN b.id }) > 1 RETURN a.id",
            &["1"],
        ),
        (
            "MATCH (a:A {id: 1}) UNWIND COLLECT { MATCH (a)-[:R]->(b) RETURN b.id } AS i RETURN i",
            &["2", "4"],
        ),
        (
            "MATCH (a:A) WITH a, COLLECT { MATCH (a)-[:R]->(b) RETURN b.id } AS l \
             WHERE l = [] RETURN a.id",
            &["5"],
        ),
        // La variable externe lue ailleurs que dans le motif.
        (
            "MATCH (a:A) RETURN a.id, COLLECT { MATCH (c:C) WHERE c.id > a.id RETURN c.id - a.id \
             ORDER BY c.id } AS l",
            &["1 [2,3]", "5 []"],
        ),
        // Un agrégat dans le corps.
        (
            "MATCH (a:A) RETURN a.id, COLLECT { MATCH (a)-[:R]->(b) RETURN count(b) } AS l",
            &["1 [2]", "5 [0]"],
        ),
        (
            "RETURN COLLECT { MATCH (c:C) RETURN c.id ORDER BY c.id } AS l",
            &["[3,4]"],
        ),
        // Les nœuds de la liste restent des nœuds.
        (
            "MATCH (a:A {id: 1}) WITH COLLECT { MATCH (a)-[:R]->(b) RETURN b ORDER BY b.id } AS l \
             RETURN [n IN l | n.id], head(l).id",
            &["[2,4] 2"],
        ),
        // La fonction garde son nom.
        ("MATCH (a:A) RETURN size(collect(a.id))", &["2"]),
    ]);
}

#[test]
fn collect_refuse_ce_qu_il_ne_sait_pas_rendre() {
    let db = base();
    for (corps, message) in [
        ("MATCH (a)-[:R]->(b)", "demande un RETURN"),
        ("MATCH (a)-[:R]->(b) RETURN a, b", "une seule colonne"),
        ("MATCH (a)-[:R]->(b) RETURN *", "une seule colonne"),
        ("CREATE (n:N) RETURN n", "n'écrit rien"),
    ] {
        let requete = format!("MATCH (a:A) RETURN COLLECT {{ {corps} }}");
        let e = erreur(&db, &requete);
        assert!(e.contains(message), "{requete} : {e}");
    }
    assert_eq!(lignes(&db, "MATCH (n:N) RETURN count(n)"), ["0"]);
}

#[test]
fn set_ecrit_ce_que_calcule_une_sous_requete() {
    for langage in ["cypher", "gql"] {
        for (valeur, attendu) in [
            ("COUNT { MATCH (a)-[:R]->()-[:R]->() }", ["1 1", "5 0"]),
            (
                "COUNT { MATCH (a)-[:R]->(b) WHERE b.id > 2 } + 1",
                ["1 2", "5 1"],
            ),
            (
                "EXISTS { MATCH (a)-[:R]->(b) WHERE b.id > 1 }",
                ["1 true", "5 false"],
            ),
            ("EXISTS { MATCH (a)-[:R*2]->() }", ["1 true", "5 false"]),
            ("COUNT { MATCH (c:C) WHERE c.id > a.id }", ["1 2", "5 0"]),
            // Le saut nu, comme avant.
            ("COUNT { MATCH (a)-[:R]->() }", ["1 2", "5 0"]),
            ("EXISTS { MATCH (a)-[:R]->() }", ["1 true", "5 false"]),
        ] {
            let db = base();
            let requete = format!("MATCH (a:A) SET a.n = {valeur} RETURN a.id, a.n");
            assert_eq!(
                dans(&db, langage, &requete).unwrap(),
                attendu,
                "{langage} : {requete}"
            );
            assert_eq!(
                lignes(&db, "MATCH (a:A) RETURN a.id, a.n"),
                attendu,
                "{langage} : {requete}"
            );
        }
    }
}

/// Une clause `SET` écrit dans l'ordre : ce que lit la deuxième valeur a été écrit par la
/// première. Et aucune ligne ne voit ce qu'écrit une autre, à moins qu'elle ne vienne avant.
#[test]
fn set_garde_l_ordre_de_ses_ecritures() {
    let db = base();
    assert_eq!(
        lignes(
            &db,
            "MATCH (a:A) SET a.k = 9, a.n = COUNT { MATCH (x:A) WHERE x.k = 9 } RETURN a.id, a.n"
        )
        .len(),
        2
    );
    let requete = "MATCH (a:A {id: 1}) SET a.k = 7, \
                   a.n = COUNT { MATCH (x:A) WHERE x.k = 7 } RETURN a.n";
    assert_eq!(lignes(&db, requete), ["1"]);
    let requete = "MATCH (a:A {id: 1}) SET a += {n: COUNT { MATCH (a)-[:R]->(:C) }}, a:Vu \
                   RETURN a.n, a:Vu";
    assert_eq!(lignes(&db, requete), ["1 true"]);
    let requete = "MATCH (a:A) FOREACH (i IN [1] | SET a.f = COUNT { MATCH (a)-[:R]->(:C) }) \
                   RETURN a.id, a.f";
    assert_eq!(lignes(&db, requete), ["1 1", "5 0"]);
}

#[test]
fn create_ecrit_ce_que_calcule_une_sous_requete() {
    let db = base();
    let requete = "MATCH (a:A) CREATE (z:Z {de: a.id, n: COUNT { MATCH (a)-[:R]->()-[:R]->() }}) \
                   RETURN z.de, z.n";
    assert_eq!(lignes(&db, requete), ["1 1", "5 0"]);
    assert_eq!(lignes(&db, "MATCH (z:Z) RETURN z.de, z.n"), ["1 1", "5 0"]);

    // Seule, et sur une relation.
    let requete = "CREATE (:Y {n: COUNT { MATCH (c:C) WHERE c.id > 3 }})\
                   -[r:S {l: COLLECT { MATCH (c:C) RETURN c.id ORDER BY c.id }}]->(:Y) RETURN r.l";
    assert_eq!(lignes(&db, requete), ["[3,4]"]);
    assert_eq!(lignes(&db, "MATCH (y:Y)-->() RETURN y.n"), ["1"]);

    // Aucune ne voit ce que la clause crée, pour cette ligne ou pour une autre.
    let requete = "MATCH (a:A) CREATE (:W {i: 0}), (w:W {i: 1, n: COUNT { MATCH (x:W) WHERE \
                   x.i >= 0 }}) RETURN w.n";
    assert_eq!(lignes(&db, requete), ["0", "0"]);

    // Lire dans une sous-requête un nœud de la même clause est refusé, sans rien créer.
    let e = erreur(
        &db,
        "CREATE (p:P), (q:Q {n: COUNT { MATCH (p)-[:R]->(:C) }})",
    );
    assert!(e.contains("cannot read 'p'"), "{e}");
    assert_eq!(lignes(&db, "MATCH (p:P) RETURN count(p)"), ["0"]);
}

#[test]
fn un_motif_part_d_un_noeud_tire_d_une_carte() {
    verifier(&[
        (
            "MATCH (a:A {id: 1}) WITH {a: a} AS m WITH m.a AS q MATCH (q)-[:R]->(x) RETURN x.id",
            &["2", "4"],
        ),
        (
            "MATCH (a:A) WITH {a: a, k: 3} AS m WITH m.a AS q, m.k AS k \
             OPTIONAL MATCH (q)-[:R]->(x:B) RETURN q.id, k, x.id",
            &["1 3 2", "5 3 NULL"],
        ),
        (
            "MATCH (:A)-[r:R]->(b:B) WITH {r: r} AS m WITH m.r AS s MATCH (x)-[s]->(y) RETURN x.id, y.id",
            &["1 2"],
        ),
    ]);
    // Une valeur reste refusée, quoi que la carte porte à côté.
    let db = base();
    for requete in [
        "MATCH (a:A {id: 1}) WITH {a: a, k: 3} AS m WITH m.k AS q MATCH (q)-[:R]->(x) RETURN x.id",
        "MATCH (a:A {id: 1}) WITH a.id AS q MATCH (q)-[:R]->(x) RETURN x.id",
        "WITH {k: 1} AS m WITH m.k AS q MATCH (q)-[:R]->(x) RETURN x.id",
        "UNWIND [{k: 1}] AS m WITH m.k AS q MATCH (q)-[:R]->(x) RETURN x.id",
    ] {
        let e = erreur(&db, requete);
        assert!(e.contains("'q'"), "{requete} : {e}");
    }
}

#[test]
fn gql_refuse_une_relation_sans_type() {
    let db = base();
    for requete in ["INSERT (:U)-[r]->(:U)", "INSERT (:U)-[]->(:U)"] {
        let e = dans(&db, "gql", requete).expect_err(requete);
        assert!(e.contains("requires a relationship type"), "{e}");
    }
    assert_eq!(lignes(&db, "MATCH (u:U) RETURN count(u)"), ["0"]);
}
