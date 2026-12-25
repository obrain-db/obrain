//! Une session ne lit pas ce qu'une autre transaction n'a pas validé, et lit ses propres
//! écritures (obrain#532).
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

mod lectures_532;
use lectures_532::{ECRITURES, VOISINE, egales, lire, remplir};

fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    remplir(&db);
    db
}

/// Chaque écriture, laissée en attente : les autres sessions lisent la base d'avant, celle qui
/// écrit lit la sienne ; puis `ROLLBACK` ou `COMMIT`.
fn matrice(preparer: impl Fn(&ObrainDB)) {
    for ecriture in ECRITURES {
        for (valider, voisine) in [(false, false), (true, false), (false, true), (true, true)] {
            let db = base();
            preparer(&db);
            // Ce que la même écriture, validée d'emblée, donne à lire.
            let temoin = base();
            preparer(&temoin);
            for q in *ecriture {
                temoin.session().execute_cypher(q).unwrap();
            }
            // Lu sur une autre base : ici, la PREMIÈRE lecture — celle qui bâtit les index —
            // se fait pendant que l'écriture est en attente.
            let intacte = base();
            preparer(&intacte);
            let (avant, apres) = (lire(&intacte.session()), lire(&temoin.session()));

            let mut plus_ancienne = db.session();
            plus_ancienne.begin_transaction().unwrap();
            // Une troisième transaction, ouverte de bout en bout, écrit un peu de tout.
            let mut autre = db.session();
            if voisine {
                autre.begin_transaction().unwrap();
                for q in VOISINE {
                    autre.execute_cypher(q).unwrap();
                }
            }
            let mut ecrivain = db.session();
            ecrivain.begin_transaction().unwrap();
            for q in *ecriture {
                ecrivain.execute_cypher(q).unwrap();
            }
            let mut plus_recente = db.session();
            plus_recente.begin_transaction().unwrap();
            let c = |qui: &str| format!("{ecriture:?} en attente (voisine : {voisine}), {qui}");
            egales(&c("celle qui écrit"), &lire(&ecrivain), &apres);
            egales(&c("sans transaction"), &lire(&db.session()), &avant);
            egales(&c("ouverte avant"), &lire(&plus_ancienne), &avant);
            egales(&c("ouverte après"), &lire(&plus_recente), &avant);

            if valider {
                ecrivain.commit().unwrap();
                egales(&c("puis validée"), &lire(&db.session()), &apres);
            } else {
                ecrivain.rollback().unwrap();
                egales(&c("puis annulée"), &lire(&db.session()), &avant);
            }
            if voisine {
                autre.rollback().unwrap();
                let attendu = if valider { &apres } else { &avant };
                egales(&c("la voisine annulée"), &lire(&db.session()), attendu);
            }
        }
    }
}

#[test]
fn matrice_sans_index() {
    matrice(|_| {});
}

#[test]
fn matrice_avec_index() {
    matrice(|db| {
        for cle in ["k", "v", "nom"] {
            db.create_property_index(cle);
        }
    });
}

/// Une écriture HORS transaction est validée à l'instant, même sur une propriété qu'une
/// transaction ouverte a changée.
#[test]
fn une_ecriture_directe_se_lit_par_dessus_une_attente() {
    let db = ObrainDB::new_in_memory();
    let id = db.create_node(&["N"]);
    db.set_node_property(id, "v", Value::Int64(0));
    let mut ecrivain = db.session();
    ecrivain.begin_transaction().unwrap();
    ecrivain.execute_cypher("MATCH (n:N) SET n.v = 5").unwrap();
    db.set_node_property(id, "v", Value::Int64(9));
    let lu = db
        .session()
        .execute_cypher("MATCH (n:N) RETURN n.v")
        .unwrap();
    assert_eq!(lu.rows, [[Value::Int64(9)]]);
}

/// Des transactions s'ouvrent, écrivent et s'annulent pendant que d'autres sessions lisent :
/// rien de ce qui n'est jamais validé ne se lit, même un instant.
#[test]
fn sous_charge_rien_d_annule_ne_se_lit() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let db = ObrainDB::new_in_memory();
    db.create_property_index("v");
    db.session()
        .execute_cypher(
            "UNWIND range(1, 200) AS i CREATE (:N {k: i, v: 1})-[:R {p: 1}]->(:N {k: -i, v: 1})",
        )
        .unwrap();
    let fini = AtomicBool::new(false);
    /// Arrête les écrivains aussi quand une assertion échoue : `scope` les attend.
    struct Fin<'a>(&'a AtomicBool);
    impl Drop for Fin<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    std::thread::scope(|scope| {
        let _fin = Fin(&fini);
        for fil in 0..2 {
            let (db, fini) = (&db, &fini);
            scope.spawn(move || {
                let mut s = db.session();
                let mut i = 0;
                while !fini.load(Ordering::Relaxed) {
                    i += 1;
                    let k = 1 + fil * 100 + i % 100;
                    s.begin_transaction().unwrap();
                    for q in [
                        format!("MATCH (n:N {{k: {k}}}) SET n.v = 666, n:Sale"),
                        format!("CREATE (:Sale:N {{k: {k}, v: 666}})"),
                        format!("MATCH (n:N {{k: {k}}})-[r:R]->() SET r.p = 666 DELETE r"),
                        format!("MATCH (n:N {{k: -{k}}}) DETACH DELETE n"),
                    ] {
                        s.execute_cypher(&q).unwrap();
                    }
                    s.rollback().unwrap();
                }
            });
        }
        let s = db.session();
        let entier = |q: &str| s.execute_cypher(q).unwrap().rows[0][0].as_int64().unwrap();
        for _ in 0..300 {
            for (q, attendu) in [
                ("MATCH (n:N) RETURN count(n)", 400),
                ("MATCH (n) RETURN count(n)", 400),
                ("MATCH (n:Sale) RETURN count(n)", 0),
                ("MATCH (n:N {v: 666}) RETURN count(n)", 0),
                ("MATCH (n:N) RETURN sum(n.v)", 400),
                ("MATCH ()-[r]->() RETURN count(r)", 200),
                ("MATCH (:N)-[r:R]->(:N) RETURN sum(r.p)", 200),
                (
                    "MATCH (n:N) WHERE n.k > 0 RETURN sum(count { (n)-[:R]->() })",
                    200,
                ),
            ] {
                assert_eq!(entier(q), attendu, "{q}");
            }
        }
    });
}
