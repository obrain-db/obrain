//! Les agrégats de GRAPH_TABLE et ceux du SELECT portent sur deux ensembles de lignes (#591).
#![cfg(feature = "sql-pgq")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const TABLE: &str = "GRAPH_TABLE (MATCH (p:P)-[:K]->(q:Q) COLUMNS (p.g AS g, q.v AS v))";

fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    for (g, v) in [("a", 1), ("a", 2), ("a", 2), ("b", 4)] {
        let p = session.create_node_with_props(&["P"], [("g", Value::from(g))]);
        let q = session.create_node_with_props(&["Q"], [("v", Value::Int64(v))]);
        session.create_edge(p, q, "K");
    }
    db
}

#[test]
fn somme_par_groupe_et_tri_apres_agregation() {
    let db = base();
    let r = db
        .session()
        .execute_language(
            &format!("SELECT g, sum(v) AS s FROM {TABLE} GROUP BY g ORDER BY g"),
            "sql-pgq",
            None,
        )
        .unwrap();
    assert_eq!(r.columns, ["g", "s"]);
    assert_eq!(
        r.rows,
        [
            [Value::from("a"), Value::Int64(5)],
            [Value::from("b"), Value::Int64(4)]
        ]
    );
    let r = db.session().execute_sql(&format!(
        "SELECT SUM(t.v) AS total, t.g AS cle FROM {TABLE} AS t WHERE t.v > 1 GROUP BY t.g ORDER BY total DESC, cle LIMIT 1 OFFSET 1"
    )).unwrap();
    assert_eq!(r.columns, ["total", "cle"]);
    assert_eq!(r.rows, [[Value::Int64(4), Value::from("b")]]);
}

#[test]
fn columns_regroupe_avant_le_filtre_exterieur() {
    let db = base();
    let table = "GRAPH_TABLE (MATCH (p:P)-[:K]->(q:Q) COLUMNS (p.g AS g, sum(q.v) AS s))";
    let r = db
        .session()
        .execute_sql(&format!("SELECT * FROM {table} ORDER BY g"))
        .unwrap();
    assert_eq!(r.columns, ["g", "s"]);
    assert_eq!(
        r.rows,
        [
            [Value::from("a"), Value::Int64(5)],
            [Value::from("b"), Value::Int64(4)]
        ]
    );
    let r = db
        .session()
        .execute_sql(&format!(
            "SELECT COUNT(*) AS n FROM {table} AS t WHERE t.s > 4"
        ))
        .unwrap();
    assert_eq!(r.rows, [[Value::Int64(1)]]);
}

#[test]
fn limit_ne_reduit_pas_les_entrees_de_la_somme() {
    let db = base();
    let r = db
        .session()
        .execute_sql(&format!(
            "SELECT SUM(v) AS s, COUNT(DISTINCT v) AS n FROM {TABLE} LIMIT 1"
        ))
        .unwrap();
    assert_eq!(r.rows, [[Value::Int64(9), Value::Int64(3)]]);
    let r = db
        .session()
        .execute_sql(&format!(
            "SELECT SUM(v) AS s, COUNT(*) AS n FROM {TABLE} WHERE v > 4"
        ))
        .unwrap();
    assert_eq!(r.rows, [[Value::Null, Value::Int64(0)]]);
}

#[test]
fn le_groupe_peut_cacher_sa_cle_ou_se_passer_d_agregat() {
    let db = base();
    let r = db
        .session()
        .execute_sql(&format!(
            "SELECT COUNT(*) AS n FROM {TABLE} GROUP BY g ORDER BY n"
        ))
        .unwrap();
    assert_eq!(r.columns, ["n"]);
    assert_eq!(r.rows, [[Value::Int64(1)], [Value::Int64(3)]]);
    let r = db
        .session()
        .execute_sql(&format!("SELECT g FROM {TABLE} GROUP BY g ORDER BY g"))
        .unwrap();
    assert_eq!(r.rows, [[Value::from("a")], [Value::from("b")]]);
}

#[test]
fn une_cle_ou_un_agregat_invalide_est_refuse() {
    let db = base();
    for sql in [
        format!("SELECT v, sum(v) AS s FROM {TABLE} GROUP BY g"),
        format!("SELECT g FROM {TABLE} GROUP BY absente"),
        format!("SELECT SUM(*) AS s FROM {TABLE}"),
        format!("SELECT COUNT() AS s FROM {TABLE}"),
        format!("SELECT COUNT(DISTINCT *) AS s FROM {TABLE}"),
        format!("SELECT SUM(COUNT(*)) AS s FROM {TABLE}"),
        format!("SELECT SUM(v, g) AS s FROM {TABLE}"),
        format!("SELECT * FROM {TABLE} GROUP BY g"),
    ] {
        assert!(db.session().execute_sql(&sql).is_err(), "{sql}");
    }
}

#[test]
fn compter_les_valeurs_ignore_les_proprietes_absentes() {
    let db = base();
    let session = db.session();
    let p = session.create_node_with_props(&["P"], [("g", Value::from("a"))]);
    let q = session.create_node(&["Q"]);
    session.create_edge(p, q, "K");
    let r = session.execute_sql(&format!("SELECT COUNT(v) AS valeurs, COUNT(*) AS lignes, MIN(v) AS mini, MAX(v) AS maxi FROM {TABLE} WHERE g = 'a'")).unwrap();
    assert_eq!(
        r.rows,
        [[
            Value::Int64(3),
            Value::Int64(4),
            Value::Int64(1),
            Value::Int64(2)
        ]]
    );
}

#[test]
fn expression_agregee_et_cles_multiples() {
    let db = base();
    let r = db
        .session()
        .execute_sql(&format!(
            "SELECT g, v, SUM(v) + COUNT(*) AS s FROM {TABLE} t GROUP BY t.g, v ORDER BY g, v"
        ))
        .unwrap();
    assert_eq!(r.columns, ["g", "v", "s"]);
    assert_eq!(
        r.rows,
        [
            [Value::from("a"), Value::Int64(1), Value::Int64(2)],
            [Value::from("a"), Value::Int64(2), Value::Int64(6)],
            [Value::from("b"), Value::Int64(4), Value::Int64(5)],
        ]
    );
}

#[test]
fn le_tri_peut_lire_une_cle_non_projetee() {
    let db = base();
    let r = db
        .session()
        .execute_sql(&format!(
            "SELECT SUM(v) AS total FROM {TABLE} GROUP BY g ORDER BY g DESC"
        ))
        .unwrap();
    assert_eq!(r.columns, ["total"]);
    assert_eq!(r.rows, [[Value::Int64(4)], [Value::Int64(5)]]);
    let r = db
        .session()
        .execute_sql(&format!(
            "SELECT t.g AS cle FROM {TABLE} t ORDER BY t.v DESC LIMIT 1"
        ))
        .unwrap();
    assert_eq!(r.columns, ["cle"]);
    assert_eq!(r.rows, [[Value::from("b")]]);
}

#[test]
fn nom_de_cle_et_nom_interne_sont_distincts() {
    let db = base();
    let r = db
        .session()
        .execute_sql(
            r##"SELECT "#sql:0", SUM(v) AS s FROM GRAPH_TABLE (
           MATCH (p:P)-[:K]->(q:Q) COLUMNS (p.g AS "#sql:0", q.v AS v))
           GROUP BY "#sql:0" ORDER BY "#sql:0""##,
        )
        .unwrap();
    assert_eq!(r.columns, ["#sql:0", "s"]);
    assert_eq!(
        r.rows,
        [
            [Value::from("a"), Value::Int64(5)],
            [Value::from("b"), Value::Int64(4)]
        ]
    );
}

#[test]
fn trier_par_un_agregat_non_projete() {
    let db = base();
    let r = db
        .session()
        .execute_sql(&format!(
            "SELECT g FROM {TABLE} GROUP BY g ORDER BY SUM(v) DESC LIMIT 1"
        ))
        .unwrap();
    assert_eq!(r.columns, ["g"]);
    assert_eq!(r.rows, [[Value::from("a")]]);
}

#[test]
fn une_constante_ne_cree_pas_de_groupe_sur_une_entree_vide() {
    let db = base();
    let r = db
        .session()
        .execute_sql(&format!(
            "SELECT 1 AS c, 2 + 3 AS cinq, COUNT(*) AS n FROM {TABLE} WHERE v > 4"
        ))
        .unwrap();
    assert_eq!(
        r.rows,
        [[Value::Int64(1), Value::Int64(5), Value::Int64(0)]]
    );
}

#[test]
fn deux_alias_identiques_ne_perdent_pas_la_premiere_colonne() {
    let db = base();
    let r = db
        .session()
        .execute_sql(
            "SELECT * FROM GRAPH_TABLE (MATCH (p:P)-[:K]->(q:Q) COLUMNS (p.g AS x, q.v AS x))",
        )
        .unwrap();
    assert_eq!(r.rows.len(), 4);
    assert!(r.rows.contains(&vec![Value::from("a"), Value::Int64(1)]));
}

#[test]
fn etoile_entre_guillemets_designe_une_colonne_nullable() {
    let db = base();
    let r = db
        .session()
        .execute_sql(
            r#"SELECT COUNT(t."*") AS valeurs, COUNT("*") AS aussi, COUNT(*) AS lignes
           FROM GRAPH_TABLE (MATCH (p:P)-[:K]->(q:Q) COLUMNS (p.absent AS "*")) t"#,
        )
        .unwrap();
    assert_eq!(
        r.rows,
        [[Value::Int64(0), Value::Int64(0), Value::Int64(4)]]
    );
}
