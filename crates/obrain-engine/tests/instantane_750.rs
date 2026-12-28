//! Une requête qui ne fait que lire voit un seul instant de la base (obrain#750).
//!
//! Deux écrivains virent de l'argent entre vingt-quatre comptes, créent et suppriment des billets
//! avec leur relation, sans relâche. Un lecteur vérifie à chaque requête ce qui est vrai entre
//! deux validations : le total, et qu'aucun billet n'est sans son compte.
#![cfg(all(feature = "cypher", unix))]

use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const BASE: &str = "OBRAIN_TEST_750_BASE";
const GRAINE: &str = "OBRAIN_TEST_750_GRAINE";
const COMPTES: i64 = 24;
const CHACUN: i64 = 1_000;

fn preparer(db: &ObrainDB) {
    let q = format!("UNWIND range(1, {COMPTES}) AS i CREATE (:Compte {{n: i, solde: {CHACUN}}})");
    db.session().execute_cypher(&q).unwrap();
}

/// Des virements et des billets, jusqu'à ce que `fini`. Rend combien de transactions ont tenu.
fn ecrire(db: &ObrainDB, graine: u64, fini: impl Fn() -> bool) -> usize {
    let mut etat = graine.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut hasard = |n: u64| {
        etat ^= etat << 13;
        etat ^= etat >> 7;
        etat ^= etat << 17;
        etat % n
    };
    let mut validees = 0;
    while !fini() {
        let (de, vers) = (hasard(24) + 1, hasard(24) + 1);
        let (combien, cle) = (hasard(50), hasard(1 << 40));
        let requetes = match hasard(4) {
            0 | 1 if de != vers => vec![
                format!("MATCH (c:Compte {{n: {de}}}) SET c.solde = c.solde - {combien}"),
                format!("MATCH (c:Compte {{n: {vers}}}) SET c.solde = c.solde + {combien}"),
            ],
            2 => vec![
                format!("CREATE (:Billet {{cle: {cle}, de: {de}}})"),
                format!(
                    "MATCH (b:Billet {{cle: {cle}}}), (c:Compte {{n: {de}}}) CREATE (c)-[:TIENT]->(b)"
                ),
            ],
            _ => vec![format!(
                "MATCH (b:Billet {{de: {de}}}) WITH b LIMIT 1 DETACH DELETE b"
            )],
        };
        let mut session = db.session();
        session.begin_transaction().unwrap();
        let jouees = (requetes.iter()).try_for_each(|q| session.execute_cypher(q).map(drop));
        match jouees {
            Ok(()) => validees += usize::from(session.commit().is_ok()),
            Err(_) => session.rollback().unwrap(),
        }
    }
    validees
}

fn entiers(db: &ObrainDB, requete: &str) -> Vec<i64> {
    let lu = db.session().execute_cypher(requete).unwrap();
    let ligne = (lu.rows.first()).unwrap_or_else(|| panic!("{requete} : aucune ligne"));
    let entier = |v: &Value| v.as_int64().unwrap_or_else(|| panic!("{requete} : {v:?}"));
    ligne.iter().map(entier).collect()
}

/// Rend combien de lectures ont été faites, et celles qui étaient fausses.
fn lire(db: &ObrainDB, duree: Duration) -> (usize, Vec<String>) {
    const TOTAL: i64 = COMPTES * CHACUN;
    let attendus = [
        (
            "MATCH (c:Compte) RETURN count(c), sum(c.solde)",
            vec![COMPTES, TOTAL],
        ),
        (
            "MATCH (b:Billet) WHERE NOT (:Compte)-[:TIENT]->(b) RETURN count(b)",
            vec![0],
        ),
        (
            "MATCH (c:Compte) WITH sum(c.solde) AS s MATCH (d:Compte) RETURN s, sum(d.solde)",
            vec![TOTAL, TOTAL],
        ),
        (
            "MATCH (b:Billet) WITH count(b) AS a OPTIONAL MATCH (:Compte)-[r:TIENT]->(:Billet) \
             WITH a, count(r) AS c RETURN a - c",
            vec![0],
        ),
    ];
    let debut = Instant::now();
    let (mut lectures, mut fausses) = (0, Vec::new());
    while debut.elapsed() < duree {
        for (requete, attendu) in &attendus {
            let lu = entiers(db, requete);
            lectures += 1;
            if lu != *attendu {
                fausses.push(format!("{requete} : {lu:?}"));
            }
        }
    }
    (lectures, fausses)
}

fn verifier(quoi: &str, (lectures, fausses): (usize, Vec<String>)) {
    println!("{quoi} : {} fausses sur {lectures}", fausses.len());
    assert!(lectures > 20, "{quoi} : {lectures} lectures seulement");
    assert_eq!(fausses, Vec::<String>::new(), "{quoi}, sur {lectures}");
}

struct Arreter<'a>(&'a AtomicBool);

impl Drop for Arreter<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[test]
fn entre_les_fils_d_un_processus() {
    let dossier = tempfile::tempdir().unwrap();
    for (quoi, db) in [
        (
            "fichier",
            ObrainDB::open(dossier.path().join("base")).unwrap(),
        ),
        ("mémoire", ObrainDB::new_in_memory()),
    ] {
        preparer(&db);
        let fini = AtomicBool::new(false);
        let lu = std::thread::scope(|s| {
            let ecrivains: Vec<_> = (1..=2)
                .map(|g| {
                    s.spawn({
                        let (db, fini) = (&db, &fini);
                        move || ecrire(db, g, || fini.load(Ordering::Relaxed))
                    })
                })
                .collect();
            // Une lecture qui panique les arrête aussi.
            let arreter = Arreter(&fini);
            let lu = lire(&db, Duration::from_secs(3));
            drop(arreter);
            let validees: usize = ecrivains.into_iter().map(|e| e.join().unwrap()).sum();
            assert!(validees > 50, "{quoi} : {validees} validées seulement");
            lu
        });
        verifier(quoi, lu);
        // Les écrivains se taisent : tout est là.
        verifier(quoi, lire(&db, Duration::from_millis(300)));
    }
}

/// Ce qu'une transaction a lu à un instant, un autre l'a changé depuis : elle ne peut plus
/// l'écrire. Entre processus : `ecrivains_concurrents_721`.
#[test]
fn ce_qui_a_ete_lu_puis_change_ne_s_ecrit_pas() {
    const FILS: i64 = 4;
    const CHACUN: i64 = 100;
    let db = ObrainDB::new_in_memory();
    db.session().execute_cypher("CREATE (:C {c: 0})").unwrap();
    let ajouter = || {
        let mut session = db.session();
        session.begin_transaction().unwrap();
        let lu = session.execute_cypher("MATCH (n:C) RETURN n.c").unwrap();
        let c = lu.rows[0][0].as_int64().unwrap();
        let ecrit = session.execute_cypher(&format!("MATCH (n:C) SET n.c = {}", c + 1));
        match ecrit {
            Ok(_) => session.commit().is_ok(),
            Err(_) => session.rollback().is_err(),
        }
    };
    std::thread::scope(|s| {
        for _ in 0..FILS {
            s.spawn(|| (0..CHACUN).for_each(|_| while !ajouter() {}));
        }
    });
    assert_eq!(entiers(&db, "MATCH (n:C) RETURN n.c"), [FILS * CHACUN]);
}

/// Dans une transaction, un compte dit autant de nœuds et de relations que la même requête en rend.
#[test]
fn un_compte_et_un_balayage_disent_la_meme_chose() {
    let db = ObrainDB::new_in_memory();
    let creer = |n: i64| {
        let q = format!("CREATE (:B {{n: {n}}})-[:R]->(:C {{n: {n}}})");
        db.session().execute_cypher(&q).unwrap();
    };
    creer(1);
    let mut session = db.session();
    session.begin_transaction().unwrap();
    for tour in 1..3 {
        for (compte, lus) in [
            ("MATCH (b:B) RETURN count(b)", "MATCH (b:B) RETURN b.n"),
            ("MATCH (b) RETURN count(b)", "MATCH (b) RETURN b.n"),
            ("MATCH (b:B) RETURN count(*)", "MATCH (b:B) RETURN b.n"),
            (
                "MATCH ()-[r:R]->() RETURN count(r)",
                "MATCH (b)-[r:R]->() RETURN b.n",
            ),
        ] {
            let compte = session.execute_cypher(compte).unwrap().rows[0][0].as_int64();
            let lus = session.execute_cypher(lus).unwrap().rows.len();
            assert_eq!(compte, Some(lus as i64), "tour {tour}");
        }
        creer(tour + 1);
    }
}

/// Pas un test : un écrivain partagé, dans son processus.
#[test]
fn un_ecrivain() {
    let Some(base) = std::env::var_os(BASE) else {
        return;
    };
    let graine = std::env::var(GRAINE).unwrap().parse().unwrap();
    let db = ObrainDB::open_shared_write(base).unwrap();
    let debut = Instant::now();
    ecrire(&db, graine, || debut.elapsed() > Duration::from_secs(8));
    db.close().unwrap();
}

fn lancer(base: &Path, graine: u64) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "un_ecrivain"])
        .env(BASE, base)
        .env(GRAINE, graine.to_string())
        .spawn()
        .unwrap()
}

#[test]
fn entre_processus() {
    let dossier = tempfile::tempdir().unwrap();
    for lecture_seule in [false, true] {
        let base = dossier.path().join(format!("base{lecture_seule}"));
        let db = ObrainDB::open(&base).unwrap();
        preparer(&db);
        db.close().unwrap();
        drop(db);
        let mut ecrivains = [lancer(&base, 3), lancer(&base, 4)];
        std::thread::sleep(Duration::from_secs(1));
        let db = if lecture_seule {
            ObrainDB::open_read_only(&base).unwrap()
        } else {
            ObrainDB::open_shared_write(&base).unwrap()
        };
        let lu = lire(&db, Duration::from_secs(5));
        db.close().unwrap();
        drop(db);
        for e in &mut ecrivains {
            assert!(e.wait().unwrap().success());
        }
        verifier(
            if lecture_seule {
                "lecture seule"
            } else {
                "autre écrivain"
            },
            lu,
        );
    }
}
