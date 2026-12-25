//! « Vérifier puis écrire » pendant qu'une autre transaction est ouverte (obrain#532).
//!
//! Une session ne lit pas ce qu'une autre n'a pas validé. `MERGE`, une contrainte
//! d'unicité ou `DELETE` ne peuvent donc pas conclure de leur seule lecture : ils
//! attendent (validation automatique) ou refusent (transaction explicite).
#![cfg(feature = "cypher")]

use std::time::Duration;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

struct Cas {
    /// Préparation, validée.
    base: &'static [&'static str],
    /// Laissée en attente par l'autre transaction.
    autre: &'static str,
    /// Lancée pendant ce temps.
    mienne: &'static str,
    /// Un compte, et ce qu'il vaut si l'autre valide, puis si elle annule.
    compte: &'static str,
    validee: i64,
    annulee: i64,
    /// La mienne réussit-elle, si l'autre valide, puis si elle annule ?
    reussit: (bool, bool),
}

const CAS: &[Cas] = &[
    Cas {
        base: &[],
        autre: "CREATE (:T {a: 1})",
        mienne: "MERGE (n:T {a: 1}) SET n.vu = true",
        compte: "MATCH (n:T {a: 1}) RETURN count(n)",
        validee: 1,
        annulee: 1,
        reussit: (true, true),
    },
    Cas {
        base: &["CREATE (:T {a: 0})"],
        autre: "MATCH (n:T) SET n.a = 1",
        mienne: "MERGE (n:T {a: 1})",
        compte: "MATCH (n:T {a: 1}) RETURN count(n)",
        validee: 1,
        annulee: 1,
        reussit: (true, true),
    },
    Cas {
        base: &["CREATE (:T {a: 1}), (:T {a: 2})"],
        autre: "MATCH (x:T {a: 1}), (y:T {a: 2}) CREATE (x)-[:R]->(y)",
        mienne: "MATCH (x:T {a: 1}), (y:T {a: 2}) MERGE (x)-[:R]->(y)",
        compte: "MATCH ()-[r:R]->() RETURN count(r)",
        validee: 1,
        annulee: 1,
        reussit: (true, true),
    },
    Cas {
        base: &["CREATE CONSTRAINT u FOR (n:T) REQUIRE n.a IS UNIQUE"],
        autre: "CREATE (:T {a: 1})",
        mienne: "CREATE (:T {a: 1})",
        compte: "MATCH (n:T {a: 1}) RETURN count(n)",
        validee: 1,
        annulee: 1,
        reussit: (false, true),
    },
    Cas {
        base: &[
            "CREATE CONSTRAINT u FOR (n:T) REQUIRE n.a IS UNIQUE",
            "CREATE (:T {a: 2})",
        ],
        autre: "CREATE (:T {a: 1})",
        mienne: "MATCH (n:T {a: 2}) SET n.a = 1",
        compte: "MATCH (n:T {a: 1}) RETURN count(n)",
        validee: 1,
        annulee: 1,
        reussit: (false, true),
    },
    Cas {
        base: &["CREATE (:T {a: 1}), (:T {a: 2})"],
        autre: "MATCH (x:T {a: 1}), (y:T {a: 2}) CREATE (x)-[:R]->(y)",
        mienne: "MATCH (n:T {a: 2}) DELETE n",
        compte: "MATCH (n:T) RETURN count(n)",
        validee: 2,
        annulee: 1,
        reussit: (false, true),
    },
    Cas {
        base: &["CREATE (:T {a: 1}), (:T {a: 2})"],
        autre: "MATCH (x:T {a: 1}), (y:T {a: 2}) CREATE (x)-[:R]->(y)",
        mienne: "MATCH (n:T {a: 2}) DETACH DELETE n",
        compte: "MATCH (n:T) OPTIONAL MATCH (n)-[r]-() RETURN count(n) + 10 * count(r)",
        validee: 1,
        annulee: 1,
        reussit: (true, true),
    },
    Cas {
        base: &["CREATE (:T {a: 1}), (:T {a: 2})"],
        autre: "MATCH (n:T {a: 2}) DELETE n",
        mienne: "MATCH (x:T {a: 1}), (y:T {a: 2}) CREATE (x)-[:R]->(y)",
        compte: "MATCH ()-[r:R]->() RETURN count(r)",
        validee: 0,
        annulee: 1,
        reussit: (true, true),
    },
    Cas {
        base: &["CREATE (:T {a: 1}), (:T {a: 2})"],
        autre: "MATCH (n:T {a: 2}) DELETE n",
        mienne: "MATCH (x:T {a: 1}), (y:T {a: 2}) MERGE (x)-[:R]->(y)",
        compte: "MATCH ()-[r:R]->() RETURN count(r)",
        validee: 0,
        annulee: 1,
        reussit: (true, true),
    },
    // Deux suppressions du même nœud : la seconde ne défait rien de la première.
    Cas {
        base: &["CREATE (:T {a: 1, b: 7})-[:R {p: 1}]->(:T {a: 2})"],
        autre: "MATCH (n:T {a: 1}) DETACH DELETE n",
        mienne: "MATCH (n:T {a: 1})-[r]->() DELETE r SET n.c = 3",
        compte: "MATCH (n:T) RETURN sum(n.a) + 10 * sum(coalesce(n.b, 0)) + 100 * sum(coalesce(n.c, 0))",
        validee: 2,
        annulee: 373,
        reussit: (true, true),
    },
];

fn entier(db: &ObrainDB, q: &str) -> i64 {
    match db.session().execute_cypher(q).unwrap().rows[0][0] {
        Value::Int64(n) => n,
        ref v => panic!("{q} : {v:?}"),
    }
}

/// En validation automatique, l'instruction attend que l'autre conclue, puis conclut juste.
#[test]
fn la_validation_automatique_attend_l_autre() {
    for cas in CAS {
        for valider in [true, false] {
            let db = ObrainDB::new_in_memory();
            for q in cas.base {
                db.session().execute_cypher(q).unwrap();
            }
            let mut autre = db.session();
            autre.begin_transaction().unwrap();
            autre.execute_cypher(cas.autre).unwrap();
            let mienne = std::thread::scope(|scope| {
                let fil = scope.spawn(|| db.session().execute_cypher(cas.mienne));
                std::thread::sleep(Duration::from_millis(60));
                if valider {
                    autre.commit().unwrap();
                } else {
                    autre.rollback().unwrap();
                }
                fil.join().unwrap()
            });
            let contexte = format!("{} | {} | validée : {valider}", cas.autre, cas.mienne);
            let (attendu, reussit) = if valider {
                (cas.validee, cas.reussit.0)
            } else {
                (cas.annulee, cas.reussit.1)
            };
            assert_eq!(mienne.is_ok(), reussit, "{contexte} : {mienne:?}");
            assert_eq!(entier(&db, cas.compte), attendu, "{contexte}");
        }
    }
}

/// Dans une transaction explicite, le conflit remonte aussitôt, et ne laisse rien.
#[test]
fn une_transaction_explicite_recoit_le_conflit() {
    for cas in CAS {
        let db = ObrainDB::new_in_memory();
        for q in cas.base {
            db.session().execute_cypher(q).unwrap();
        }
        let avant = entier(&db, cas.compte);
        let mut autre = db.session();
        autre.begin_transaction().unwrap();
        autre.execute_cypher(cas.autre).unwrap();
        let mut mienne = db.session();
        mienne.begin_transaction().unwrap();
        let erreur = mienne.execute_cypher(cas.mienne).unwrap_err().to_string();
        assert!(
            erreur.to_lowercase().contains("conflict"),
            "{} | {} : {erreur}",
            cas.autre,
            cas.mienne
        );
        mienne.rollback().unwrap();
        autre.rollback().unwrap();
        assert_eq!(entier(&db, cas.compte), avant, "{}", cas.mienne);
    }
}

/// Le tuple que l'autre transaction LIBÈRE n'est pas libre tant qu'elle n'a pas validé.
#[test]
fn un_tuple_libere_mais_pas_valide_reste_pris() {
    for liberer in ["MATCH (n:T) DELETE n", "MATCH (n:T) SET n.a = 2"] {
        let db = ObrainDB::new_in_memory();
        let s = db.session();
        s.execute_cypher("CREATE CONSTRAINT u FOR (n:T) REQUIRE n.a IS UNIQUE")
            .unwrap();
        s.execute_cypher("CREATE (:T {a: 1})").unwrap();
        let mut autre = db.session();
        autre.begin_transaction().unwrap();
        autre.execute_cypher(liberer).unwrap();
        assert!(s.execute_cypher("CREATE (:T {a: 1})").is_err(), "{liberer}");
        autre.rollback().unwrap();
        for q in [
            "MATCH (n:T) RETURN count(n)",
            "MATCH (n:T) RETURN sum(n.a)",
            "MATCH (n:T {a: 1}) RETURN count(n)",
        ] {
            assert_eq!(entier(&db, q), 1, "{liberer} | {q}");
        }
    }
}

/// Plusieurs sessions `MERGE` les mêmes nœuds et les mêmes arêtes : un seul de chaque, sur le
/// graphe par défaut comme sur un graphe nommé.
#[test]
fn merge_simultanes_un_seul_porteur() {
    const FILS: usize = 4;
    const CLES: i64 = 60;
    for (graphe, sur_disque) in [
        (None, false),
        (Some("g"), false),
        (None, true),
        (Some("g"), true),
    ] {
        let td = tempfile::tempdir().unwrap();
        let db = if sur_disque {
            ObrainDB::open_substrate(td.path().join("b")).unwrap()
        } else {
            ObrainDB::new_in_memory()
        };
        if let Some(g) = graphe {
            db.session().execute(&format!("CREATE GRAPH {g}")).unwrap();
        }
        let session = || {
            let s = db.session();
            if let Some(g) = graphe {
                s.execute(&format!("USE GRAPH {g}")).unwrap();
            }
            s
        };
        session().execute_cypher("CREATE (:Hub {h: 1})").unwrap();
        let depart = std::sync::Barrier::new(FILS);
        std::thread::scope(|scope| {
            for _ in 0..FILS {
                scope.spawn(|| {
                    let s = session();
                    for k in 0..CLES {
                        depart.wait();
                        s.execute_cypher(&format!("MERGE (n:K {{k: {k}}})"))
                            .unwrap();
                        s.execute_cypher(&format!(
                            "MATCH (h:Hub), (n:K {{k: {k}}}) MERGE (h)-[:A]->(n)"
                        ))
                        .unwrap();
                    }
                });
            }
        });
        let s = session();
        for q in [
            "MATCH (n:K) RETURN count(n)",
            "MATCH (:Hub)-[r:A]->(:K) RETURN count(r)",
        ] {
            let n = s.execute_cypher(q).unwrap().rows[0][0].clone();
            assert_eq!(n, Value::Int64(CLES), "{graphe:?} {sur_disque} {q}");
        }
    }
}

/// Une transaction supprime le nœud auquel une autre se relie, au même instant : quel que soit
/// l'ordre, aucune relation ne reste accrochée à un mort.
#[test]
fn aucune_relation_vers_un_noeud_supprime_au_meme_instant() {
    let db = ObrainDB::new_in_memory();
    db.create_property_index("a");
    db.session().execute_cypher("CREATE (:H {a: 0})").unwrap();
    for (tour, supprimer) in (1..=400).zip(["DELETE", "DETACH DELETE"].into_iter().cycle()) {
        db.session()
            .execute_cypher(&format!("CREATE (:T {{a: {tour}}})"))
            .unwrap();
        let depart = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let s = db.session();
                depart.wait();
                s.execute_cypher(&format!("MATCH (n:T {{a: {tour}}}) {supprimer} n"))
                    .ok();
            });
            scope.spawn(|| {
                let s = db.session();
                depart.wait();
                s.execute_cypher(&format!(
                    "MATCH (h:H {{a: 0}}), (n:T {{a: {tour}}}) CREATE (h)-[:R]->(n)"
                ))
                .unwrap();
            });
        });
        let relies = entier(
            &db,
            "MATCH (n:T) WHERE count { (n)<-[:R]-() } > 0 RETURN count(n)",
        );
        let relations = entier(&db, "MATCH ()-[r:R]->() RETURN count(r)");
        assert_eq!(relations, relies, "tour {tour}, {supprimer}");
    }
}
