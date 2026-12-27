//! (obrain#720) Chaque incrément validé compte. Une transaction qui commençait entre la validation
//! d'une autre et le moment où ses écritures se voient lisait l'ancienne valeur, sans que leur
//! conflit soit vu : elle réécrivait par-dessus.
#![cfg(feature = "cypher")]

use std::sync::atomic::{AtomicU64, Ordering};

use obrain_common::types::Value;
use obrain_common::utils::error::{Error, Result, TransactionError};
use obrain_engine::ObrainDB;

const FILS: i64 = 4;
const PAR_FIL: i64 = 250;

/// Chaque fil incrémente jusqu'à `PAR_FIL` réussites ; un conflit se rejoue.
fn incrementer(un_de_plus: impl Fn(&ObrainDB) -> Result<()> + Sync, lire: &str) {
    let dossier = tempfile::tempdir().unwrap();
    let db = ObrainDB::open(dossier.path().join("base")).unwrap();
    (db.session().execute_cypher("CREATE (:C {c: 0, l: []})")).unwrap();
    let conflits = AtomicU64::new(0);
    std::thread::scope(|fils| {
        for _ in 0..FILS {
            fils.spawn(|| {
                let mut faits = 0;
                while faits < PAR_FIL {
                    match un_de_plus(&db) {
                        Ok(()) => faits += 1,
                        Err(Error::Transaction(TransactionError::WriteConflict(_))) => {
                            conflits.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => panic!("{e}"),
                    }
                }
            });
        }
    });
    let lu = db.session().execute_cypher(lire).unwrap().rows[0][0].clone();
    assert_eq!(lu, Value::Int64(FILS * PAR_FIL), "{conflits:?} conflits");
}

#[test]
fn par_une_requete_seule() {
    incrementer(
        |db| {
            let r = (db.session()).execute_cypher("MATCH (n:C) SET n.c = n.c + 1");
            r.map(|_| ())
        },
        "MATCH (n:C) RETURN n.c",
    );
}

#[test]
fn par_une_liste_qui_grandit() {
    incrementer(
        |db| {
            let r = (db.session()).execute_cypher("MATCH (n:C) SET n.l = n.l + [1]");
            r.map(|_| ())
        },
        "MATCH (n:C) RETURN size(n.l)",
    );
}

/// Lue par une requête, écrite par la suivante.
#[test]
fn par_une_transaction_qui_lit_puis_ecrit() {
    incrementer(
        |db| {
            let mut session = db.session();
            session.begin_transaction()?;
            let ecrit = (session.execute_cypher("MATCH (n:C) RETURN n.c")).and_then(|r| {
                let Value::Int64(c) = r.rows[0][0] else {
                    panic!("{:?}", r.rows)
                };
                session.execute_cypher(&format!("MATCH (n:C) SET n.c = {}", c + 1))
            });
            match ecrit {
                Ok(_) => session.commit(),
                Err(e) => {
                    session.rollback()?;
                    Err(e)
                }
            }
        },
        "MATCH (n:C) RETURN n.c",
    );
}
