//! Valeurs de plus de 256 octets et vecteurs entre processus (obrain#665) : ce qu'un
//! écrivain partagé valide se lit chez les autres, et aucun n'écrit sur les octets d'un
//! autre.
#![cfg(all(feature = "cypher", feature = "wal"))]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use obrain_common::types::{NodeId, Value};
use obrain_engine::ObrainDB;

fn base(td: &tempfile::TempDir) -> PathBuf {
    let chemin = td.path().join("b");
    let db = ObrainDB::open_substrate(&chemin).unwrap();
    jouer(
        &db,
        "UNWIND range(1, 40) AS i CREATE (:N {k: i})-[:R {k: i}]->(:M {k: i})",
    );
    db.close().unwrap();
    chemin
}

fn jouer(db: &ObrainDB, q: &str) -> Vec<Vec<Value>> {
    db.session()
        .execute_cypher(q)
        .unwrap_or_else(|e| panic!("{} : {e}", &q[..q.len().min(120)]))
        .rows
}

/// Un texte que rien d'autre ne porte.
fn texte(qui: &str, k: usize, tour: usize) -> String {
    format!("<{qui}:{k}:{tour}>").repeat(40 + (k * 7 + tour) % 90)
}

fn lu(db: &ObrainDB, motif: &str, cle: &str) -> Vec<(i64, Option<String>)> {
    jouer(
        db,
        &format!("MATCH {motif} RETURN x.k, x.{cle} ORDER BY x.k"),
    )
    .into_iter()
    .map(|l| match l.as_slice() {
        [Value::Int64(k), Value::String(s)] => (*k, Some(s.to_string())),
        [Value::Int64(k), Value::Null] => (*k, None),
        autre => panic!("{autre:?}"),
    })
    .collect()
}

const NOEUD: &str = "(x:N)";
const RELATION: &str = "(:N)-[x:R]->(:M)";

/// Chacun écrit à son tour, sous une clé neuve ou connue ; les autres lisent aussitôt.
#[test]
fn ce_qu_un_autre_ecrit_se_lit() {
    for motif in [NOEUD, RELATION] {
        let td = tempfile::tempdir().unwrap();
        let chemin = base(&td);
        let a = ObrainDB::open_shared_write(&chemin).unwrap();
        let b = ObrainDB::open_shared_write(&chemin).unwrap();
        let lecteur = ObrainDB::open_read_only(&chemin).unwrap();
        for cle in ["neuve", "autre"] {
            let mut attendu: Vec<(i64, Option<String>)> = (1..=40).map(|k| (k, None)).collect();
            let verifier = |attendu: &Vec<_>, quand: &str| {
                for (qui, db) in [("a", &a), ("b", &b), ("lecteur", &lecteur)] {
                    assert!(
                        lu(db, motif, cle) == *attendu,
                        "{qui}, {motif}.{cle}, {quand}"
                    );
                }
            };
            for tour in 0..6 {
                let (nom, db) = if tour % 2 == 0 { ("a", &a) } else { ("b", &b) };
                for k in (1..=40).filter(|k| (k + tour) % 3 != 0) {
                    let t = texte(nom, k, tour);
                    jouer(
                        db,
                        &format!("MATCH {motif} WHERE x.k = {k} SET x.{cle} = '{t}'"),
                    );
                    attendu[k - 1].1 = Some(t);
                }
                verifier(&attendu, &format!("tour {tour}"));
                // Une valeur courte, puis plus de valeur du tout.
                jouer(
                    db,
                    &format!(
                        "MATCH {motif} WHERE x.k = {} SET x.{cle} = 'court'",
                        tour + 1
                    ),
                );
                attendu[tour].1 = Some("court".into());
                jouer(
                    db,
                    &format!("MATCH {motif} WHERE x.k = {} REMOVE x.{cle}", tour + 20),
                );
                attendu[tour + 19].1 = None;
                verifier(&attendu, &format!("tour {tour}, raccourcie et retirée"));

                let mut s = db.session();
                s.begin_transaction().unwrap();
                s.execute_cypher(&format!(
                    "MATCH {motif} SET x.{cle} = '{}'",
                    texte("annule", 0, tour)
                ))
                .unwrap();
                for (qui, db) in [("a", &a), ("b", &b), ("lecteur", &lecteur)] {
                    assert!(
                        lu(db, motif, cle) == attendu,
                        "{qui}, {motif}.{cle}, non validé, tour {tour}"
                    );
                }
                s.rollback().unwrap();
                verifier(&attendu, &format!("tour {tour}, annulé"));
                if tour == 3 {
                    db.checkpoint().unwrap();
                    verifier(&attendu, "après un checkpoint");
                }
            }
        }
        let avant = lu(&a, motif, "neuve");
        a.close().unwrap();
        b.close().unwrap();
        drop((a, b, lecteur));
        let db = ObrainDB::open_substrate(&chemin).unwrap();
        assert!(lu(&db, motif, "neuve") == avant, "{motif}, rouverte");
        jouer(&db, &format!("MATCH {motif} SET x.neuve = x.neuve + '!'"));
        db.close().unwrap();
        drop(db);
        let db = ObrainDB::open_shared_write(&chemin).unwrap();
        let apres: Vec<_> = (avant.into_iter())
            .map(|(k, v)| (k, v.map(|v| v + "!")))
            .collect();
        assert!(
            lu(&db, motif, "neuve") == apres,
            "{motif}, après un exclusif"
        );
    }
}

/// En même temps, sans s'attendre : chacun retrouve ses octets.
#[test]
fn deux_ecrivains_ne_s_ecrasent_pas() {
    const PAR_FIL: usize = 1500;
    let td = tempfile::tempdir().unwrap();
    let chemin = base(&td);
    let bases: Vec<_> = (0..3)
        .map(|_| ObrainDB::open_shared_write(&chemin).unwrap())
        .collect();
    let ids: Vec<Vec<NodeId>> = std::thread::scope(|s| {
        let fils: Vec<_> = (bases.iter().enumerate())
            .map(|(qui, db)| {
                s.spawn(move || {
                    (0..PAR_FIL)
                        .map(|k| {
                            let id = db.create_node(&["Doc"]);
                            let t = texte(&qui.to_string(), k, 0);
                            db.set_node_property(id, "corps", Value::from(t.as_str()));
                            if k % 400 == 399 {
                                db.checkpoint().ok();
                            }
                            id
                        })
                        .collect()
                })
            })
            .collect();
        fils.into_iter().map(|f| f.join().unwrap()).collect()
    });
    let verifier = |db: &ObrainDB, lecteur: &str| {
        for (qui, ids) in ids.iter().enumerate() {
            for (k, id) in ids.iter().enumerate() {
                let corps = (db.get_node(*id)).and_then(|n| n.get_property("corps").cloned());
                let attendu = Value::from(texte(&qui.to_string(), k, 0).as_str());
                assert!(
                    corps == Some(attendu),
                    "{lecteur} : valeur {k} de l'écrivain {qui}"
                );
            }
        }
    };
    for (i, db) in bases.iter().enumerate() {
        verifier(db, &format!("écrivain {i}"));
    }
    for db in &bases {
        db.close().unwrap();
    }
    drop(bases);
    verifier(&ObrainDB::open_substrate(&chemin).unwrap(), "rouverte");
}

const BASE: &str = "OBRAIN_665_MORT";

/// Joué par l'enfant de [`un_ecrivain_partage_tue_ne_perd_rien`].
#[test]
fn enfant_qui_se_tue() {
    let Some(chemin) = std::env::var_os(BASE) else {
        return;
    };
    let db = ObrainDB::open_shared_write(chemin).unwrap();
    for k in 1..=40 {
        jouer(
            &db,
            &format!(
                "MATCH (x:N {{k: {k}}}) SET x.neuve = '{}'",
                texte("mort", k, 0)
            ),
        );
    }
    let id = db.create_node(&["V"]);
    db.set_node_property(id, "v", Value::Vector(vec![0.5f32; 32].into()));
    std::process::abort();
}

#[test]
fn un_ecrivain_partage_tue_ne_perd_rien() {
    type Ouvrir = fn(&Path) -> ObrainDB;
    let ouvertures: [(&str, Ouvrir); 3] = [
        ("partagé", |c| ObrainDB::open_shared_write(c).unwrap()),
        ("exclusif", |c| ObrainDB::open_substrate(c).unwrap()),
        ("lecteur", |c| ObrainDB::open_read_only(c).unwrap()),
    ];
    for (quoi, ouvrir) in ouvertures {
        let td = tempfile::tempdir().unwrap();
        let chemin = base(&td);
        // Ouvert avant, il a vu l'autre naître et mourir.
        let temoin = (quoi != "exclusif").then(|| ObrainDB::open_read_only(&chemin).unwrap());
        let etat = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "enfant_qui_se_tue"])
            .env(BASE, &chemin)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(!etat.success(), "l'enfant devait se tuer");
        let attendu: Vec<_> = (1..=40usize)
            .map(|k| (k as i64, Some(texte("mort", k, 0))))
            .collect();
        let db = ouvrir(&chemin);
        for (qui, db) in [("rouverte", Some(&db)), ("témoin", temoin.as_ref())] {
            let Some(db) = db else { continue };
            assert!(lu(db, NOEUD, "neuve") == attendu, "{quoi}, {qui}");
            let v = jouer(db, "MATCH (x:V) RETURN x.v");
            assert_eq!(
                v,
                [[Value::Vector(vec![0.5f32; 32].into())]],
                "{quoi}, {qui}"
            );
        }
    }
}

#[test]
fn un_vecteur_se_lit_chez_les_autres() {
    let td = tempfile::tempdir().unwrap();
    let chemin = base(&td);
    let a = ObrainDB::open_shared_write(&chemin).unwrap();
    let b = ObrainDB::open_shared_write(&chemin).unwrap();
    let lecteur = ObrainDB::open_read_only(&chemin).unwrap();
    for tour in 0..600 {
        let ecrit = if tour % 2 == 0 { &a } else { &b };
        let v = Value::Vector((0..64).map(|i| (tour * 64 + i + 1) as f32).collect());
        let id = ecrit.create_node(&["V"]);
        ecrit.set_node_property(id, "v", v.clone());
        if tour == 300 {
            ecrit.checkpoint().unwrap();
        }
        for (qui, db) in [("a", &a), ("b", &b), ("lecteur", &lecteur)] {
            let lu = (db.get_node(id)).and_then(|n| n.get_property("v").cloned());
            assert_eq!(lu.as_ref(), Some(&v), "{qui}, tour {tour}");
        }
    }
}
