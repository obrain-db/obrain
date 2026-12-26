//! Aucun nom ne se perd à la réouverture : ni une clé longue, ni la 8 192e. Et celui qui n'a
//! plus de place fait refuser la requête, sans rien écrire.
#![cfg(all(feature = "gql", feature = "cypher"))]

use std::path::Path;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn ouvrir(dir: &Path) -> ObrainDB {
    ObrainDB::open(dir).unwrap_or_else(|e| panic!("ouvrir : {e}"))
}

fn lire(db: &ObrainDB, requete: &str) -> Vec<Vec<Value>> {
    let r = db.session().execute_cypher(requete);
    r.unwrap_or_else(|e| panic!("{} : {e}", &requete[..requete.len().min(80)]))
        .rows
}

fn refus(db: &ObrainDB, requete: &str) -> String {
    let r = db.session().execute_cypher(requete);
    r.expect_err("la requête devait être refusée").to_string()
}

/// La clé, l'étiquette et le type de relation, pour chaque taille où un format change de forme.
#[test]
fn les_noms_longs_reviennent() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("b");
    let tailles = [62, 63, 64, 100, 255, 256, 300, 4096];
    let nom = |t: usize| format!("{}{t}", "n".repeat(t - t.to_string().len()));
    let verifier = |db: &ObrainDB, quand: &str| {
        for t in tailles {
            let n = nom(t);
            let r = lire(
                db,
                &format!(
                    "MATCH (a:A)-[r:`{n}`]->(b:`{n}`) WHERE b.t = {t} RETURN b.`{n}`, r.`{n}`"
                ),
            );
            assert_eq!(
                r,
                vec![vec![Value::Int64(t as i64); 2]],
                "{t} octets, {quand}"
            );
            let r = lire(db, &format!("MATCH (b:`{n}`) RETURN keys(b), labels(b)"));
            let Value::List(cles) = &r[0][0] else {
                panic!("{r:?}")
            };
            assert!(
                cles.contains(&Value::from(n.as_str())),
                "{t} octets, {quand}"
            );
            assert_eq!(r[0][1], Value::List(vec![Value::from(n.as_str())].into()));
        }
    };
    {
        let db = ouvrir(&chemin);
        for t in tailles {
            let n = nom(t);
            db.session()
                .execute_cypher(&format!(
                    "CREATE (:A)-[:`{n}` {{`{n}`: {t}}}]->(:`{n}` {{t: {t}, `{n}`: {t}}})"
                ))
                .unwrap();
        }
        verifier(&db, "à l'écriture");
        // Un arrêt brutal : les noms ne sont que dans le WAL.
        let morte = td.path().join("morte");
        std::fs::create_dir(&morte).unwrap();
        for f in std::fs::read_dir(&chemin).unwrap() {
            let f = f.unwrap();
            if f.file_type().unwrap().is_file() {
                std::fs::copy(f.path(), morte.join(f.file_name())).unwrap();
            }
        }
        verifier(&ouvrir(&morte), "après un arrêt brutal");
        db.close().unwrap();
    }
    for quand in ["à la réouverture", "à la suivante"] {
        let db = ouvrir(&chemin);
        verifier(&db, quand);
        db.close().unwrap();
    }

    let db = ouvrir(&chemin);
    let trop = "x".repeat(4097);
    for requete in [
        format!("MATCH (a:A) SET a.vu = 1, a.`{trop}` = 1"),
        format!("CREATE (:Neuf {{`{trop}`: 1}})"),
        format!("CREATE (:Neuf)-[:`{trop}`]->(:Neuf)"),
        format!("CREATE (:Neuf)-[:R {{`{trop}`: 1}}]->(:Neuf)"),
        format!("CREATE (:Neuf:`{trop}`)"),
        format!("MERGE (:Neuf {{`{trop}`: 1}})"),
        format!("MATCH (a:A) MERGE (a)-[:`{trop}`]->(a)"),
        format!("MATCH (a:A) SET a += {{vu: 1, `{trop}`: 1}}"),
    ] {
        let message = refus(&db, &requete);
        assert!(message.contains("4096"), "{message}");
    }
    let reste = lire(&db, "MATCH (n) WHERE n:Neuf OR n.vu = 1 RETURN count(n)");
    assert_eq!(reste, vec![vec![Value::Int64(0)]], "rien n'est écrit");
}

/// Toutes les clés que l'identifiant permet, puis une de trop.
#[test]
fn les_65_534_cles_reviennent_et_la_suivante_est_refusee() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("b");
    let mut total = 0;
    {
        let db = ouvrir(&chemin);
        for noeud in 0..64 {
            let cles: Vec<String> = (0..1000).map(|k| format!("k{noeud}_{k}: {k}")).collect();
            total += cles.len();
            db.session()
                .execute_cypher(&format!("CREATE (:N {{{}}})", cles.join(", ")))
                .unwrap();
        }
        db.close().unwrap();
    }
    let db = ouvrir(&chemin);
    let lues = lire(
        &db,
        "MATCH (n:N) UNWIND keys(n) AS k RETURN count(DISTINCT k)",
    );
    assert_eq!(lues, vec![vec![Value::Int64(total as i64)]]);
    for noeud in [0, 8, 9, 63] {
        let r = lire(
            &db,
            &format!("MATCH (n:N) WHERE n.k{noeud}_999 = 999 RETURN n.k{noeud}_0, n.k{noeud}_500"),
        );
        assert_eq!(
            r,
            vec![vec![Value::Int64(0), Value::Int64(500)]],
            "nœud {noeud}"
        );
    }
    let reste = 65_534 - total;
    let cles = |n: usize| -> String {
        let c: Vec<String> = (0..n).map(|k| format!("fin{k}: {k}")).collect();
        c.join(", ")
    };
    let message = refus(&db, &format!("CREATE (:Trop {{{}}})", cles(reste + 1)));
    assert!(message.contains("65534 clés"), "{message}");
    let trop = lire(&db, "MATCH (n:Trop) RETURN count(n)");
    assert_eq!(trop, vec![vec![Value::Int64(0)]], "rien n'est écrit");
    db.session()
        .execute_cypher(&format!("CREATE (:Fin {{{}}})", cles(reste)))
        .unwrap();
    let message = refus(&db, "MATCH (n:Fin) SET n.encore = 1");
    assert!(message.contains("65534 clés"), "{message}");
    db.session()
        .execute_cypher("MATCH (n:Fin) SET n.fin0 = 'connue'")
        .unwrap();
    db.close().unwrap();
    let db = ouvrir(&chemin);
    let r = lire(
        &db,
        &format!("MATCH (n:Fin) RETURN n.fin0, n.fin{}", reste - 1),
    );
    let dernier = Value::Int64(reste as i64 - 1);
    assert_eq!(r, vec![vec![Value::from("connue"), dernier]]);
}

/// 9 000 types de relation : le 7 996e arrêtait le processus.
#[test]
fn neuf_mille_types_de_relation() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("b");
    {
        let db = ouvrir(&chemin);
        let a = db.create_node(&["N"]);
        let b = db.create_node(&["N"]);
        for k in 0..9_000 {
            db.create_edge(a, b, &format!("T{k}"));
        }
        db.close().unwrap();
    }
    let db = ouvrir(&chemin);
    let types = lire(&db, "MATCH ()-[r]->() RETURN count(DISTINCT type(r))");
    assert_eq!(types, vec![vec![Value::Int64(9_000)]]);
    let un = lire(&db, "MATCH (:N)-[r:T8999]->(:N) RETURN count(r)");
    assert_eq!(un, vec![vec![Value::Int64(1)]]);
}
