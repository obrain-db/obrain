//! obrain#737 : ce qui entoure un agrégat, ou s'y trouve, en Cypher et en GQL.
//!
//! `RETURN n.a, n.a + count(*)` rendait NULL. Une clé du groupe s'y lit dans la colonne que
//! l'agrégat en sort ; ce qui n'en est pas une est refusé.
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// Quatre `:B`, `i` de 1 à 4 et `g` sa parité, chacun relié à un `:C`.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.execute_cypher(
        "UNWIND range(1, 4) AS i CREATE (:B {i: i, g: i % 2})-[:T {w: i}]->(:C {i: i})",
    )
    .unwrap();
    db
}

fn dite(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Int64(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::String(s) => s.to_string(),
        Value::List(l) => format!("[{}]", l.iter().map(dite).collect::<Vec<_>>().join(" ")),
        Value::Map(m) => {
            let champ = |(k, v): (&_, &Value)| format!("{k}:{}", dite(v));
            format!("{{{}}}", m.iter().map(champ).collect::<Vec<_>>().join(" "))
        }
        autre => format!("{autre:?}"),
    }
}

/// Les lignes rendues, triées ; ou l'erreur, après un `!`.
fn lignes(r: obrain_common::utils::error::Result<obrain_engine::database::QueryResult>) -> String {
    match r {
        Ok(r) => {
            let mut lignes: Vec<String> = (r.rows.iter())
                .map(|l| l.iter().map(dite).collect::<Vec<_>>().join(","))
                .collect();
            lignes.sort();
            lignes.join(" | ")
        }
        Err(e) => format!("!{e}"),
    }
}

fn verifier(cas: &[(&str, &str)]) {
    let db = base();
    for (requete, attendu) in cas {
        for (langue, rendu) in [
            ("cypher", lignes(db.execute_cypher(requete))),
            ("gql", lignes(db.execute(requete))),
        ] {
            assert_eq!(rendu, *attendu, "{langue} : {requete}");
        }
    }
}

#[test]
fn une_cle_du_groupe_se_lit_a_cote_d_un_agregat() {
    verifier(&[
        ("MATCH (b:B) RETURN b.g, b.g + count(b)", "0,2 | 1,3"),
        (
            "MATCH (b:B) RETURN b.g AS g, b.g + count(b) AS s",
            "0,2 | 1,3",
        ),
        (
            "MATCH (b:B) WITH b.g AS g, b.g + count(b) AS s RETURN g, s",
            "0,2 | 1,3",
        ),
        (
            "MATCH (b:B) RETURN b.g * 2 AS d, b.g * 2 + count(*) AS s",
            "0,2 | 2,4",
        ),
        (
            "MATCH (b:B) RETURN id(b) - id(b) AS z, count(*) AS n",
            "0,4",
        ),
        (
            "MATCH (b:B) RETURN size(labels(b)) AS l, size(labels(b)) + count(*) AS s",
            "1,5",
        ),
        (
            "MATCH (b:B) WITH b, b.i + count(*) AS s RETURN s",
            "2 | 3 | 4 | 5",
        ),
        (
            "MATCH (b:B) RETURN b.g AS g, CASE WHEN count(b) > 2 THEN 'n' ELSE b.g END AS c",
            "0,0 | 1,1",
        ),
        (
            "MATCH (b:B) RETURN b.g AS g, {n: count(b), g: b.g} AS m",
            "0,{g:0 n:2} | 1,{g:1 n:2}",
        ),
        // La variable d'une compréhension n'est pas une clé ; une clé s'y lit.
        (
            "MATCH (b:B) RETURN b.g AS g, [x IN collect(b.i) WHERE x > b.g] AS l",
            "0,[2 4] | 1,[3]",
        ),
        (
            "MATCH (b:B) RETURN b.g AS g, reduce(t = count(*), x IN collect(b.i) | t + x) AS r",
            "0,8 | 1,6",
        ),
        (
            "MATCH (b:B) RETURN b.g AS g, count(*) + b.g AS s ORDER BY b.g",
            "0,2 | 1,3",
        ),
        // Rien à grouper.
        ("MATCH (b:B) RETURN 10 - count(b)", "6"),
        ("MATCH (b:B) RETURN sum(b.i) / count(b)", "2"),
    ]);
}

#[test]
fn ce_qui_n_est_pas_une_cle_est_refuse() {
    let db = base();
    for (requete, nomme) in [
        ("MATCH (b:B) RETURN b.g + count(b)", "'b.g'"),
        ("MATCH (b:B) WITH b.g + count(b) AS s RETURN s", "'b.g'"),
        (
            "MATCH (b:B) WITH b.g AS g, b.i AS i RETURN g + sum(i)",
            "'g'",
        ),
        (
            "MATCH (a:C) WITH count(a) AS n MATCH (b:B) RETURN n - count(b)",
            "'n'",
        ),
        (
            "MATCH (b:B)-[t:T]->(c) RETURN b, t.w + count(c) AS s",
            "'t.w'",
        ),
        ("MATCH p = (b:B)-->(c) RETURN length(p) + count(*)", "'p'"),
        (
            "MATCH (b:B) RETURN [x IN collect(b.i) WHERE x > b.g]",
            "'b.g'",
        ),
    ] {
        for rendu in [
            lignes(db.execute_cypher(requete)),
            lignes(db.execute(requete)),
        ] {
            assert!(
                rendu.starts_with('!') && rendu.contains(nomme) && rendu.contains("grouping key"),
                "{requete} : {rendu}"
            );
        }
    }
}

#[test]
fn la_longueur_d_un_chemin_suit_sa_cle() {
    verifier(&[
        (
            "MATCH p = (b:B)-->(c) WITH p, count(*) AS n RETURN length(p) + n",
            "2 | 2 | 2 | 2",
        ),
        (
            "MATCH p = (b:B)-->(c) WITH p AS q, count(*) AS n RETURN length(q) + n",
            "2 | 2 | 2 | 2",
        ),
        (
            "MATCH p = (b:B)-->(c) WITH p, length(p) + count(*) AS s RETURN s",
            "2 | 2 | 2 | 2",
        ),
        (
            "MATCH p = (b:B)-->(c) WITH p, count(*) AS n WHERE length(p) = 1 RETURN count(n)",
            "4",
        ),
    ]);
}

#[test]
fn une_sous_requete_autour_ou_dans_un_agregat() {
    verifier(&[
        // Dans un argument.
        (
            "MATCH (b:B) RETURN b.g AS g, collect([(b)-->(c) | c.i]) AS l",
            "0,[[2] [4]] | 1,[[1] [3]]",
        ),
        (
            "MATCH (b:B) RETURN b.g AS g, sum(COUNT { (b)-->(c:C) WHERE c.i > 2 }) AS n",
            "0,1 | 1,1",
        ),
        (
            "MATCH (b:B) RETURN count(CASE WHEN EXISTS { (b)-->(c:C) WHERE c.i > 1 } THEN 1 END)",
            "3",
        ),
        // Dans une clé.
        (
            "MATCH (b:B) RETURN size([(b)-->(c) | c]) AS d, count(*) AS n",
            "1,4",
        ),
        (
            "MATCH (b:B) WITH size([(b)-->(c) | c]) AS d, count(*) AS n RETURN d, n",
            "1,4",
        ),
        (
            "MATCH (b:B) RETURN COUNT { (b)-->(c:C) WHERE c.i > 2 } AS d, count(*) AS n",
            "0,2 | 1,2",
        ),
        // Autour, sur le nœud du groupe.
        (
            "MATCH (b:B) WITH b, COUNT { (b)-->(c:C) WHERE c.i > 2 } + count(*) AS s \
             RETURN b.i, s",
            "1,1 | 2,1 | 3,2 | 4,2",
        ),
    ]);
}
