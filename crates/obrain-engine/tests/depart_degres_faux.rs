//! Une colonne de degrés fausse ne décide pas d'où part un motif (obrain#691).
//!
//! La base de Project Orchestrator porte une colonne d'un seul emplacement. Le planificateur y
//! lisait qu'un projet n'a aucune relation, et croisait ses fichiers avec eux-mêmes.
#![cfg(all(unix, feature = "cypher"))]

use std::os::unix::fs::FileExt;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const CYCLE: &str = "MATCH (p:Project {id: 'P0'})-[:CONTAINS]->(:File)-[:CONTAINS]->(f1:Function)\
    -[:CALLS]->(f2:Function)<-[:CONTAINS]-(:File)<-[:CONTAINS]-(p) \
    RETURN f1.id AS source, f2.id AS cible ORDER BY source, cible";

/// Le plan, une fois l'index de `id` bâti, et les lignes.
fn plan_et_lignes(db: &ObrainDB) -> (String, Vec<Vec<Value>>) {
    let s = db.session();
    let mut lignes = Vec::new();
    for _ in 0..3 {
        lignes = s.execute_cypher(CYCLE).unwrap().rows;
    }
    let plan = s.execute_cypher(&format!("EXPLAIN {CYCLE}")).unwrap();
    (format!("{:?}", plan.rows), lignes)
}

#[test]
fn un_projet_sans_degre_connu_ne_se_croise_pas_avec_lui_meme() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("b");
    let db = ObrainDB::open(&base).unwrap();
    for p in 0..6 {
        let projet =
            db.create_node_with_props(&["Project"], [("id", Value::from(format!("P{p}")))]);
        let mut fonctions = Vec::new();
        for f in 0..100 {
            let fichier = db.create_node(&["File"]);
            db.create_edge(projet, fichier, "CONTAINS");
            for k in 0..14 {
                let id = Value::from(format!("P{p}/{f}/{k}"));
                let fonction = db.create_node_with_props(&["Function"], [("id", id)]);
                db.create_edge(fichier, fonction, "CONTAINS");
                fonctions.push(fonction);
            }
        }
        for (k, de) in fonctions.iter().enumerate() {
            db.create_edge(*de, fonctions[(k * 7 + 13) % fonctions.len()], "CALLS");
        }
    }
    let attendu = plan_et_lignes(&db);
    assert!(attendu.1.len() > 1_300, "{} lignes", attendu.1.len());
    db.close().unwrap();
    drop(db);

    let colonne = base.join("substrate.degrees.node.u32");
    let f = (std::fs::OpenOptions::new().write(true))
        .open(&colonne)
        .unwrap();
    f.write_all_at(&1u32.to_le_bytes(), 8).unwrap();
    f.write_all_at(&crc32fast::hash(&[0; 8]).to_le_bytes(), 16)
        .unwrap();
    drop(f);
    for lecture_seule in [true, false] {
        let db = if lecture_seule {
            ObrainDB::open_read_only(&base).unwrap()
        } else {
            ObrainDB::open(&base).unwrap()
        };
        let lu = plan_et_lignes(&db);
        assert_eq!(lu.0, attendu.0, "lecture seule : {lecture_seule}");
        assert_eq!(lu.1, attendu.1, "lecture seule : {lecture_seule}");
    }
}
