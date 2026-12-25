//! Une recherche par clé bâtit un index. Les écritures suivantes remplissaient alors le
//! fichier de propriétés hérité, et la base ne s'ouvrait plus en écriture partagée.
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;
use std::path::Path;

fn jouer(db: &ObrainDB, q: &str) -> Vec<Vec<Value>> {
    db.session()
        .execute_cypher(q)
        .unwrap_or_else(|e| panic!("{q} : {e}"))
        .rows
}

fn sidecar(chemin: &Path) -> u64 {
    std::fs::metadata(chemin.join("substrate.props")).map_or(0, |m| m.len())
}

#[test]
fn la_base_reste_ouvrable_et_l_index_suit() {
    for partage in [false, true] {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("b");
        {
            let db = ObrainDB::open_substrate(&chemin).unwrap();
            jouer(&db, "UNWIND range(1, 50) AS i CREATE (:N {k: i, v: i})");
            db.close().unwrap();
        }
        let vide = sidecar(&chemin);
        let db = if partage {
            ObrainDB::open_shared_write(&chemin).unwrap()
        } else {
            ObrainDB::open_substrate(&chemin).unwrap()
        };
        let combien = |k: i64| jouer(&db, &format!("MATCH (n:N) WHERE n.k = {k} RETURN count(n)"));
        assert_eq!(combien(3), [[Value::Int64(1)]]);
        // L'ancienne valeur sort de l'index, la nouvelle y entre.
        jouer(&db, "MATCH (n:N {k: 3}) SET n.k = 300, n.v = 7");
        assert_eq!(combien(3), [[Value::Int64(0)]]);
        assert_eq!(combien(300), [[Value::Int64(1)]]);
        let mut s = db.session();
        s.begin_transaction().unwrap();
        s.execute_cypher("MATCH (n:N {k: 4}) SET n.k = 400")
            .unwrap();
        s.execute_cypher("MATCH (n:N {k: 5}) DELETE n").unwrap();
        s.rollback().unwrap();
        drop(s);
        assert_eq!(combien(4), [[Value::Int64(1)]]);
        assert_eq!(combien(400), [[Value::Int64(0)]]);
        assert_eq!(combien(5), [[Value::Int64(1)]]);
        jouer(&db, "MATCH (n:N {k: 6}) DELETE n");
        jouer(&db, "MERGE (n:N {k: 6}) SET n.v = 66");
        assert_eq!(combien(6), [[Value::Int64(1)]]);
        db.checkpoint().unwrap();
        assert_eq!(sidecar(&chemin), vide, "partagé {partage}");
        db.close().unwrap();
        drop(db);
        let db = ObrainDB::open_shared_write(&chemin).unwrap();
        assert_eq!(
            jouer(
                &db,
                "MATCH (n:N) WHERE n.k IN [6, 300] RETURN n.v ORDER BY n.v"
            ),
            [[Value::Int64(7)], [Value::Int64(66)]]
        );
    }
}

/// Une base que le défaut a déjà touchée : le fichier hérité, périmé, ne la ferme pas.
#[test]
fn un_fichier_herite_perime_ne_ferme_pas_la_base() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("b");
    {
        let db = ObrainDB::open_substrate(&chemin).unwrap();
        jouer(&db, "CREATE (:N {k: 1})");
        db.close().unwrap();
    }
    std::fs::write(chemin.join("substrate.props"), b"valeurs d'avant").unwrap();
    let db = ObrainDB::open_shared_write(&chemin).unwrap();
    assert_eq!(jouer(&db, "MATCH (n:N) RETURN n.k"), [[Value::Int64(1)]]);
}
