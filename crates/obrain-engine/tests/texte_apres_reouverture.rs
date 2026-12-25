//! L'index de sous-chaînes persisté sert encore juste après des écritures (obrain#662).
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn compter(db: &ObrainDB, filtre: &str) -> Value {
    db.session()
        .execute_cypher(&format!("MATCH (n:N) WHERE {filtre} RETURN count(n)"))
        .unwrap()
        .rows[0][0]
        .clone()
}

/// Chaque prédicat, par l'index puis sans lui.
fn verifier(db: &ObrainDB, quand: &str) {
    for predicat in ["CONTAINS 'xyz'", "STARTS WITH 'xyz'", "ENDS WITH 'xyz'"] {
        assert_eq!(
            compter(db, &format!("n.nom {predicat}")),
            compter(db, &format!("n.nom + '' {predicat}")),
            "{quand} : {predicat}"
        );
    }
}

fn creer(db: &ObrainDB, de: i64, combien: i64) {
    db.session()
        .execute_cypher(&format!(
            "UNWIND range({de}, {de} + {combien} - 1) AS i \
             CREATE (:N {{k: i, nom: 'a xyz ' + toString(i)}}), (:N {{k: i, nom: 'xyz' + toString(i)}}), \
             (:N {{k: i, nom: toString(i) + 'xyz'}})"
        ))
        .unwrap();
}

#[test]
fn ce_qui_est_ecrit_ensuite_se_trouve() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("b");
    {
        let db = ObrainDB::open_substrate(&chemin).unwrap();
        db.session()
            .execute_cypher(
                "UNWIND range(1, 3000) AS i CREATE (:N {k: -i, nom: 'banal ' + toString(i)})",
            )
            .unwrap();
        creer(&db, 1, 5);
        // Assez de demandes pour bâtir l'index, et le persister.
        for _ in 0..8 {
            verifier(&db, "à la construction");
        }
        creer(&db, 100, 3);
        verifier(&db, "après la construction");
        db.close().unwrap();
    }
    assert!(
        chemin.join("substrate.trigrammes.nom.v1").exists(),
        "sans index persisté, ce test ne prouve rien"
    );
    for reouverture in 1..=2i64 {
        let db = ObrainDB::open_substrate(&chemin).unwrap();
        verifier(&db, "rouverte");
        for tour in 0..4 {
            creer(&db, 1000 * reouverture + 10 * tour, 3);
            verifier(&db, &format!("réouverture {reouverture}, tour {tour}"));
            db.session()
                .execute_cypher(&format!(
                    "MATCH (n:N {{k: -{}}}) SET n.nom = 'xyz' + toString({tour})",
                    100 * reouverture + tour
                ))
                .unwrap();
            verifier(&db, &format!("réouverture {reouverture}, SET {tour}"));
            // Hors transaction, sans déplacer la tête de page du nœud.
            db.set_node_property(
                obrain_common::types::NodeId((500 * reouverture + tour) as u64),
                "nom",
                Value::String(format!("{tour} direct xyz").into()),
            );
            verifier(
                &db,
                &format!("réouverture {reouverture}, hors transaction {tour}"),
            );
            db.checkpoint().unwrap();
            verifier(
                &db,
                &format!("réouverture {reouverture}, checkpoint {tour}"),
            );
        }
        db.close().unwrap();
    }
}
