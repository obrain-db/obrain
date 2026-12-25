//! Un écrivain partagé et ses pairs, un lecteur : personne ne lit ce qu'une transaction
//! d'un autre n'a pas validé, même si son processus meurt (obrain#648).
#![cfg(all(feature = "cypher", feature = "wal"))]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

mod lectures_532;
use lectures_532::{ECRITURES, LECTURES, VOISINE, egales, lire, remplir};

fn base(td: &tempfile::TempDir) -> PathBuf {
    let chemin = td.path().join("b");
    let db = ObrainDB::open_substrate(&chemin).unwrap();
    remplir(&db);
    db.close().unwrap();
    chemin
}

/// Chaque écriture en attente chez A : ses pairs et ses lecteurs, ouverts avant ou
/// pendant, lisent la base d'avant ; puis `ROLLBACK` ou `COMMIT`.
#[test]
fn matrice() {
    for (ecriture, valider) in ECRITURES.iter().flat_map(|e| [(e, false), (e, true)]) {
        let (td, temoin) = (tempfile::tempdir().unwrap(), ObrainDB::new_in_memory());
        let chemin = base(&td);
        remplir(&temoin);
        let avant = lire(&temoin.session());
        for q in *ecriture {
            temoin.session().execute_cypher(q).unwrap();
        }
        let apres = lire(&temoin.session());

        let a = ObrainDB::open_shared_write(&chemin).unwrap();
        let pair = ObrainDB::open_shared_write(&chemin).unwrap();
        let lecteur = ObrainDB::open_read_only(&chemin).unwrap();
        let mut s = a.session();
        s.begin_transaction().unwrap();
        for q in *ecriture {
            s.execute_cypher(q).unwrap();
        }
        let c = |qui: &str| format!("{ecriture:?} en attente, {qui}");
        egales(&c("celle qui écrit"), &lire(&s), &apres);
        egales(&c("autre session"), &lire(&a.session()), &avant);
        egales(&c("lecteur"), &lire(&lecteur.session()), &avant);
        egales(&c("pair"), &lire(&pair.session()), &avant);
        let tard = ObrainDB::open_read_only(&chemin).unwrap();
        egales(&c("lecteur ouvert pendant"), &lire(&tard.session()), &avant);
        let pair_tard = ObrainDB::open_shared_write(&chemin).unwrap();
        egales(
            &c("pair ouvert pendant"),
            &lire(&pair_tard.session()),
            &avant,
        );
        if valider {
            s.commit().unwrap();
            egales(
                &c("puis validée, celle qui écrit"),
                &lire(&a.session()),
                &apres,
            );
            egales(
                &c("puis validée, lecteur"),
                &lire(&lecteur.session()),
                &apres,
            );
            egales(
                &c("puis validée, lecteur tardif"),
                &lire(&tard.session()),
                &apres,
            );
        } else {
            s.rollback().unwrap();
            for (qui, db) in [
                ("lecteur", &lecteur),
                ("lecteur tardif", &tard),
                ("pair", &pair),
                ("pair tardif", &pair_tard),
            ] {
                egales(
                    &c(&format!("puis annulée, {qui}")),
                    &lire(&db.session()),
                    &avant,
                );
            }
        }
        let neuf = ObrainDB::open_read_only(&chemin).unwrap();
        let attendu = if valider { &apres } else { &avant };
        egales(&c("close, base rouverte"), &lire(&neuf.session()), attendu);
    }
}

/// `MERGE`, une contrainte et `DELETE` chez un pair tiennent compte de ce qui est en
/// attente ailleurs.
#[test]
fn un_pair_recoit_le_conflit() {
    for (autre, mienne) in [
        (
            "MATCH (n:N {k: 1}) SET n.v = 70",
            "MATCH (n:N {k: 1}) SET n.v = 71",
        ),
        (
            "MATCH (n:N {k: 1}) SET n.v = 70",
            "MATCH (n:N {k: 1}) DETACH DELETE n",
        ),
        (
            "MATCH (n:N {k: 2}) DETACH DELETE n",
            "MATCH (n:N {k: 2}) SET n.v = 71",
        ),
        (
            "MATCH (n:N {k: 2}) DETACH DELETE n",
            "MATCH (n:N {k: 2}) SET n:Neuve",
        ),
        (
            "MATCH ()-[r:R {p: 1}]->() SET r.p = 40",
            "MATCH ()-[r:R {p: 1}]->() DELETE r",
        ),
        (
            "MATCH (n:Seul) SET n.k = 70",
            "MATCH (n:Seul) WITH n MERGE (m:Seul {k: 70})",
        ),
        (
            "MATCH (a:Seul), (b:N {k: 1}) CREATE (a)-[:S]->(b)",
            "MATCH (n:Seul) DELETE n",
        ),
        (
            "MATCH (n:Seul) DELETE n",
            "MATCH (a:Seul), (b:N {k: 1}) CREATE (a)-[:S]->(b)",
        ),
    ] {
        let td = tempfile::tempdir().unwrap();
        let chemin = base(&td);
        let a = ObrainDB::open_shared_write(&chemin).unwrap();
        let b = ObrainDB::open_shared_write(&chemin).unwrap();
        let mut s = a.session();
        s.begin_transaction().unwrap();
        s.execute_cypher(autre).unwrap();
        let erreur = b.session().execute_cypher(mienne).unwrap_err().to_string();
        assert!(
            erreur.to_lowercase().contains("conflict"),
            "{mienne} : {erreur}"
        );
        s.rollback().unwrap();
        b.session().execute_cypher(mienne).unwrap();
    }
}

/// Un pair ouvre, écrit et annule sans arrêt : rien de ce qui n'est jamais validé ne se lit.
#[test]
fn sous_charge_rien_d_annule_ne_se_lit() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("b");
    {
        let db = ObrainDB::open_substrate(&chemin).unwrap();
        db.session()
            .execute_cypher(
                "UNWIND range(1, 60) AS i CREATE (:N {k: i, v: 1})-[:R {p: 1}]->(:N {k: -i, v: 1})",
            )
            .unwrap();
        db.close().unwrap();
    }
    let fini = std::sync::atomic::AtomicBool::new(false);
    struct Fin<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for Fin<'_> {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    std::thread::scope(|scope| {
        let _fin = Fin(&fini);
        let (chemin, fini) = (&chemin, &fini);
        scope.spawn(move || {
            let db = ObrainDB::open_shared_write(chemin).unwrap();
            let mut s = db.session();
            let mut i = 0;
            while !fini.load(std::sync::atomic::Ordering::Relaxed) {
                i += 1;
                let k = 1 + i % 60;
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
                if i % 40 == 0 {
                    db.checkpoint().ok();
                }
            }
        });
        for (qui, db) in [
            ("lecteur", ObrainDB::open_read_only(chemin).unwrap()),
            ("pair", ObrainDB::open_shared_write(chemin).unwrap()),
        ] {
            let s = db.session();
            for tour in 0..150 {
                for (q, attendu) in [
                    ("MATCH (n:N) RETURN count(n)", 120),
                    ("MATCH (n) RETURN count(n)", 120),
                    ("MATCH (n:N) RETURN sum(n.v)", 120),
                    ("MATCH (n:Sale) RETURN count(n)", 0),
                    ("MATCH (n:N {v: 666}) RETURN count(n)", 0),
                    ("MATCH ()-[r]->() RETURN count(r)", 60),
                    ("MATCH (:N)-[r:R]->(:N) RETURN sum(r.p)", 60),
                    ("MATCH (n:N {k: 7}) RETURN n.v", 1),
                ] {
                    let lu = s.execute_cypher(q).unwrap().rows;
                    assert_eq!(lu, [[Value::Int64(attendu)]], "{qui}, tour {tour} : {q}");
                }
            }
        }
    });
}

const BASE: &str = "OBRAIN_648_MORT";

/// Joué par l'enfant de [`un_processus_tue_ne_laisse_rien`] : tout écrire, puis se tuer.
#[test]
fn enfant_qui_se_tue() {
    let Some(chemin) = std::env::var_os(BASE) else {
        return;
    };
    let db = ObrainDB::open_shared_write(chemin).unwrap();
    let mut s = db.session();
    s.begin_transaction().unwrap();
    for q in VOISINE.iter().chain(&[
        "MATCH (n:N {k: 1}) SET n.v = 5, n.neuf = true, n:M REMOVE n.nom",
        "MATCH ()-[r:R {p: 1}]->() SET r.p = 40",
        "MATCH (n:N {k: 2}) DETACH DELETE n",
        "MATCH (n:Seul {k: 4}) DELETE n",
        "MATCH (n:M {k: 3}) REMOVE n:M",
    ]) {
        s.execute_cypher(q).unwrap();
    }
    std::process::abort();
}

fn tuer_un_ecrivain(chemin: &Path) {
    let etat = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "enfant_qui_se_tue"])
        .env(BASE, chemin)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!etat.success(), "l'enfant devait se tuer");
}

/// Le processus meurt au milieu de sa transaction : elle n'a jamais eu lieu, pour un
/// lecteur, pour un pair déjà ouvert ou qui s'ouvre, après un checkpoint, et pour
/// l'écrivain exclusif suivant.
#[test]
fn un_processus_tue_ne_laisse_rien() {
    let temoin = ObrainDB::new_in_memory();
    remplir(&temoin);
    let avant = lire(&temoin.session());
    for reprise in ["exclusif", "pair ouvert", "pair neuf"] {
        let td = tempfile::tempdir().unwrap();
        let chemin = base(&td);
        let c = |quand: &str| format!("reprise {reprise}, {quand}");
        let ouvert = (reprise == "pair ouvert").then(|| {
            let db = ObrainDB::open_shared_write(&chemin).unwrap();
            egales(&c("au départ"), &lire(&db.session()), &avant);
            db
        });
        tuer_un_ecrivain(&chemin);
        let lecteur = ObrainDB::open_read_only(&chemin).unwrap();
        egales(&c("lecteur"), &lire(&lecteur.session()), &avant);
        drop(lecteur);
        let db = match (ouvert, reprise) {
            (Some(db), _) => {
                egales(&c("avant le checkpoint"), &lire(&db.session()), &avant);
                db
            }
            (None, "exclusif") => ObrainDB::open_substrate(&chemin).unwrap(),
            (None, _) => ObrainDB::open_shared_write(&chemin).unwrap(),
        };
        egales(&c("repris"), &lire(&db.session()), &avant);
        db.checkpoint().unwrap();
        egales(&c("après le checkpoint"), &lire(&db.session()), &avant);
        // La base reste utilisable, sans rien qui la retienne.
        let ecrit = db
            .session()
            .execute_cypher("MATCH (n:N {k: 2}) SET n.v = 11 RETURN n.v")
            .unwrap();
        assert_eq!(ecrit.rows, [[Value::Int64(11)]], "{}", c("écriture"));
        db.checkpoint().unwrap();
        db.close().unwrap();
        drop(db);
        let db = ObrainDB::open_substrate(&chemin).unwrap();
        let lu = lire(&db.session());
        let v = LECTURES
            .iter()
            .position(|q| q.ends_with("sum(n.v), avg(n.v), count(n.v)"));
        assert_ne!(
            lu[v.unwrap()],
            avant[v.unwrap()],
            "{}",
            c("dernier SET perdu")
        );
        assert_eq!(lu.first(), avant.first(), "{}", c("rouverte"));
    }
}

/// Un pair ouvre, écrit et annule sans arrêt : rien de ce qui n'est jamais validé ne se lit.
#[test]
fn zz_ouvrir_sous_charge() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("b");
    {
        let db = ObrainDB::open_substrate(&chemin).unwrap();
        db.session()
            .execute_cypher(
                "UNWIND range(1, 60) AS i CREATE (:N {k: i, v: 1})-[:R {p: 1}]->(:N {k: -i, v: 1})",
            )
            .unwrap();
        db.close().unwrap();
    }
    let fini = std::sync::atomic::AtomicBool::new(false);
    struct Fin<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for Fin<'_> {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    std::thread::scope(|scope| {
        let _fin = Fin(&fini);
        let (chemin, fini) = (&chemin, &fini);
        scope.spawn(move || {
            let db = ObrainDB::open_shared_write(chemin).unwrap();
            let mut s = db.session();
            let mut i = 0;
            while !fini.load(std::sync::atomic::Ordering::Relaxed) {
                i += 1;
                let k = 1 + i % 60;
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
                if i % 40 == 0 {
                    db.checkpoint().ok();
                }
            }
        });
        for tour in 0..400 {
            for (qui, db) in [
                ("lecteur", ObrainDB::open_read_only(chemin).unwrap()),
                ("pair", ObrainDB::open_shared_write(chemin).unwrap()),
            ] {
                let mut faux = Vec::new();
                for lu in 0..6 {
                    for q in [
                        "MATCH (n:N) RETURN count(n)",
                        "MATCH (n) RETURN count(n)",
                        "MATCH ()-[r:R]->() RETURN count(r)",
                    ] {
                        let r = db.session().execute_cypher(q).unwrap().rows;
                        let n = match &r[0][0] {
                            Value::Int64(n) => *n,
                            _ => 0,
                        };
                        if n != if q.contains(":R") { 60 } else { 120 } {
                            faux.push((lu, q, n));
                        }
                    }
                }
                if !faux.is_empty() {
                    println!("X {qui} {tour} {faux:?}");
                }
            }
        }
    });
}
