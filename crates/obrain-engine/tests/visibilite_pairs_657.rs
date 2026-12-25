//! Un écrivain partagé ouvert voit ce qu'un autre a validé depuis (obrain#657) : nœuds,
//! relations, noms neufs, par balayage, par index et dans les comptes.
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;
use std::path::PathBuf;

fn base(td: &tempfile::TempDir) -> PathBuf {
    let chemin = td.path().join("b");
    let db = ObrainDB::open_substrate(&chemin).unwrap();
    jouer(
        &db,
        "UNWIND range(1, 9) AS i CREATE (:N {k: i, nom: 'n' + toString(i)})",
    );
    db.close().unwrap();
    chemin
}

fn jouer(db: &ObrainDB, q: &str) -> Vec<Vec<Value>> {
    db.session()
        .execute_cypher(q)
        .unwrap_or_else(|e| panic!("{q} : {e}"))
        .rows
}

fn un(db: &ObrainDB, q: &str) -> i64 {
    match jouer(db, q).as_slice() {
        [ligne] => match ligne.as_slice() {
            [Value::Int64(n)] => *n,
            autre => panic!("{q} : {autre:?}"),
        },
        autre => panic!("{q} : {autre:?}"),
    }
}

/// Des noms que l'autre n'a jamais vus, et plus d'un bloc d'identifiants.
#[test]
fn ce_qui_est_valide_se_voit() {
    let td = tempfile::tempdir().unwrap();
    let chemin = base(&td);
    let a = ObrainDB::open_shared_write(&chemin).unwrap();
    let b = ObrainDB::open_shared_write(&chemin).unwrap();
    // Bâtit les index et les têtes de chaînes de `b` avant les écritures de `a`.
    for q in [
        "MATCH (n:N) WHERE n.nom CONTAINS 'n1' RETURN count(n)",
        "MATCH (n:N {k: 3})<--(m) RETURN count(m)",
        "MATCH (n:N) WHERE n.k = 3 RETURN count(n)",
    ] {
        jouer(&b, q);
    }
    let mut total = 9;
    for tour in 1..=4i64 {
        let (ecrit, lit) = if tour % 2 == 1 { (&a, &b) } else { (&b, &a) };
        jouer(
            ecrit,
            &format!(
                "MATCH (c:N {{k: 3}}) UNWIND range(1, 700) AS i \
                 CREATE (:N:Neuf{tour} {{k: {tour} * 10000 + i, cle{tour}: i, nom: 'x' + toString(i)}})\
                 -[:LIEN{tour} {{p: i}}]->(c)"
            ),
        );
        total += 700;
        for (q, attendu) in [
            ("MATCH (n:N) RETURN count(n)".to_string(), total),
            ("MATCH (n) RETURN count(n)".to_string(), total),
            (format!("MATCH (n:Neuf{tour}) RETURN count(n)"), 700),
            (
                format!("MATCH (n:Neuf{tour}) RETURN sum(n.cle{tour})"),
                245_350,
            ),
            (
                format!("MATCH (n:N {{k: {tour}0500}}) RETURN n.cle{tour}"),
                500,
            ),
            (
                "MATCH (n:N) WHERE n.nom = 'x7' RETURN count(n)".to_string(),
                tour,
            ),
            (
                "MATCH (n:N) WHERE n.nom CONTAINS 'x69' RETURN count(n)".to_string(),
                11 * tour,
            ),
            (
                format!("MATCH ()-[r:LIEN{tour}]->() RETURN sum(r.p)"),
                245_350,
            ),
            (
                "MATCH (c:N {k: 3})<-[r]-(n) RETURN count(n)".to_string(),
                700 * tour,
            ),
            ("MATCH ()-[r]->() RETURN count(r)".to_string(), 700 * tour),
        ] {
            assert_eq!(un(lit, &q), attendu, "tour {tour}, l'autre : {q}");
            assert_eq!(un(ecrit, &q), attendu, "tour {tour}, lui-même : {q}");
        }
    }
    a.close().unwrap();
    b.close().unwrap();
    drop((a, b));
    let db = ObrainDB::open_substrate(&chemin).unwrap();
    assert_eq!(un(&db, "MATCH (n:N) RETURN count(n)"), total);
    assert_eq!(un(&db, "MATCH (:N {k: 3})<-[r]-() RETURN count(r)"), 2800);
}

#[test]
fn merge_ne_double_pas_ce_qu_un_autre_a_cree() {
    let td = tempfile::tempdir().unwrap();
    let chemin = base(&td);
    let a = ObrainDB::open_shared_write(&chemin).unwrap();
    let b = ObrainDB::open_shared_write(&chemin).unwrap();
    for k in 50..80 {
        let (x, y) = if k % 2 == 0 { (&a, &b) } else { (&b, &a) };
        let q = format!("MERGE (n:N {{k: {k}}}) RETURN id(n)");
        assert_eq!(un(x, &q), un(y, &q), "k = {k}");
        let lien =
            format!("MATCH (a:N {{k: 1}}), (b:N {{k: {k}}}) MERGE (a)-[r:L]->(b) RETURN id(r)");
        assert_eq!(un(y, &lien), un(x, &lien), "relation vers {k}");
    }
    for db in [&a, &b] {
        assert_eq!(un(db, "MATCH (n:N) RETURN count(n)"), 39);
        assert_eq!(un(db, "MATCH (:N {k: 1})-[r:L]->() RETURN count(r)"), 30);
        // Ce qu'un autre a créé se modifie et se supprime.
        jouer(
            db,
            "MATCH (n:N) WHERE n.k >= 50 SET n.vu = coalesce(n.vu, 0) + 1",
        );
    }
    assert_eq!(un(&a, "MATCH (n:N) RETURN sum(n.vu)"), 60);
    jouer(&a, "MATCH (n:N) WHERE n.k >= 50 DETACH DELETE n");
    assert_eq!(un(&b, "MATCH (n:N) RETURN count(n)"), 9);
    assert_eq!(un(&b, "MATCH ()-[r]->() RETURN count(r)"), 0);
}

/// Un point de sauvegarde se défait sans toucher à ce que l'autre a créé entre-temps.
#[test]
fn un_point_de_sauvegarde_n_efface_rien_chez_l_autre() {
    let td = tempfile::tempdir().unwrap();
    let chemin = base(&td);
    let a = ObrainDB::open_shared_write(&chemin).unwrap();
    let b = ObrainDB::open_shared_write(&chemin).unwrap();
    let mut s = a.session();
    s.begin_transaction().unwrap();
    s.execute_cypher("CREATE (:N {k: 100})").unwrap();
    s.savepoint("p").unwrap();
    jouer(&b, "UNWIND range(201, 700) AS i CREATE (:N {k: i})");
    s.execute_cypher("UNWIND range(1001, 1400) AS i CREATE (:N {k: i})")
        .unwrap();
    s.rollback_to_savepoint("p").unwrap();
    s.commit().unwrap();
    drop(s);
    for db in [&a, &b] {
        assert_eq!(un(db, "MATCH (n:N) RETURN count(n)"), 510);
    }
}
