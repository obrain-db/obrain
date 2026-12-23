//! `FOREACH` sous un `LIMIT`, un `FINISH` ou une jointure à droite vide : ses
//! écritures ont lieu pour TOUTES les lignes, ou la requête est refusée avant
//! effet — jamais sautées en silence (obrain-db/obrain#516, #517).
//!
//! `FOREACH` est un sous-plan corrélé joué ligne par ligne (`Apply`). Un
//! `LIMIT 0`, un `FINISH` ou une jointure à droite vide ne tirent pas leur enfant :
//! le `FOREACH` n'était alors joué pour aucune ligne, sans erreur ; sous un
//! `LIMIT 1`, il ne l'était que pour le premier lot.
//!
//! Chaque requête part d'une base neuve de 5 000 nœuds `:X {k: 0..4999}` et on
//! relit le CONTENU FINAL du graphe.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher,algos --test foreach_ecritures_exhaustives_517
//! ```
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const N: i64 = 5000;
const DEUX: &[&str] = &["cypher", "gql"];
const CYPHER: &[&str] = &["cypher"];
const GQL: &[&str] = &["gql"];

fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(&format!(
            "UNWIND range(0, {}) AS i CREATE (:X {{k: i}})",
            N - 1
        ))
        .unwrap();
    db
}

fn compter(db: &ObrainDB, q: &str) -> i64 {
    match db.session().execute_cypher(q).unwrap().rows[0][0].clone() {
        Value::Int64(i) => i,
        autre => panic!("{q} : {autre:?}"),
    }
}

/// (nœuds X, X marqués t = 1, X marqués u = 2, nœuds Y, somme des Y.i).
#[derive(Debug, PartialEq, Eq)]
struct Etat {
    x: i64,
    t: i64,
    u: i64,
    y: i64,
    somme_y: i64,
}

fn relire(db: &ObrainDB) -> Etat {
    Etat {
        x: compter(db, "MATCH (n:X) RETURN count(*)"),
        t: compter(db, "MATCH (n:X) WHERE n.t = 1 RETURN count(*)"),
        u: compter(db, "MATCH (n:X) WHERE n.u = 2 RETURN count(*)"),
        y: compter(db, "MATCH (n:Y) RETURN count(*)"),
        somme_y: compter(db, "MATCH (n:Y) RETURN coalesce(sum(n.i), 0)"),
    }
}

fn verifier(langages: &[&str], requete: &str, attendu: Etat) {
    for langage in langages {
        let db = base();
        db.session()
            .execute_language(requete, langage, None)
            .unwrap_or_else(|e| panic!("[{langage}] {requete}\n{e}"));
        assert_eq!(relire(&db), attendu, "[{langage}] {requete}");
    }
}

fn marques_t() -> Etat {
    Etat {
        x: N,
        t: N,
        u: 0,
        y: 0,
        somme_y: 0,
    }
}

// ── LIMIT 0, LIMIT 1, FINISH, droite vide ────────────────────────────────

#[test]
fn foreach_puis_limit_0_s_applique_a_toutes_les_lignes() {
    verifier(
        DEUX,
        "MATCH (n:X) FOREACH (_ IN [1] | SET n.t = 1) RETURN n LIMIT 0",
        marques_t(),
    );
}

#[test]
fn foreach_puis_limit_1_s_applique_a_toutes_les_lignes() {
    verifier(
        DEUX,
        "MATCH (n:X) FOREACH (_ IN [1] | SET n.t = 1) RETURN n LIMIT 1",
        marques_t(),
    );
}

#[test]
fn foreach_puis_finish_s_applique_a_toutes_les_lignes() {
    verifier(
        GQL,
        "MATCH (n:X) FOREACH (_ IN [1] | SET n.t = 1) FINISH",
        marques_t(),
    );
}

#[test]
fn foreach_puis_jointure_a_droite_vide_s_applique_a_toutes_les_lignes() {
    verifier(
        DEUX,
        "MATCH (n:X) FOREACH (_ IN [1] | SET n.t = 1) WITH n MATCH (m:Inexistant) RETURN count(*)",
        marques_t(),
    );
}

#[test]
fn foreach_a_plusieurs_elements_puis_limit_1_ecrit_chaque_element_pour_chaque_ligne() {
    // 5 000 lignes × 2 éléments = 10 000 nœuds, ni 2 048 ni 5 000.
    let attendu = Etat {
        x: N,
        t: 0,
        u: 0,
        y: 2 * N,
        somme_y: 3 * N,
    };
    verifier(
        DEUX,
        "MATCH (n:X) FOREACH (i IN [1, 2] | CREATE (:Y {i: i})) RETURN n.k LIMIT 1",
        attendu,
    );
}

#[test]
fn foreach_ne_s_execute_pas_deux_fois() {
    for langage in DEUX {
        let db = base();
        db.session()
            .execute_language(
                "MATCH (n:X) FOREACH (_ IN [1] | SET n.t = coalesce(n.t, 0) + 1) RETURN n LIMIT 1",
                langage,
                None,
            )
            .unwrap();
        assert_eq!(
            compter(&db, "MATCH (n:X) WHERE n.t = 1 RETURN count(*)"),
            N,
            "[{langage}] chaque nœud est écrit exactement une fois"
        );
    }
}

// ── Interactions avec les autres écritures ──────────────────────────────

#[test]
fn set_puis_foreach_puis_limit_0_ecrivent_les_deux() {
    // Cypher seul : la grammaire GQL du moteur ne lit pas `SET … FOREACH`.
    let attendu = Etat {
        x: N,
        t: N,
        u: N,
        y: 0,
        somme_y: 0,
    };
    verifier(
        CYPHER,
        "MATCH (n:X) SET n.t = 1 FOREACH (_ IN [1] | SET n.u = 2) RETURN n LIMIT 0",
        attendu,
    );
}

#[test]
fn foreach_puis_set_puis_limit_1_ecrivent_les_deux() {
    let attendu = Etat {
        x: N,
        t: N,
        u: N,
        y: 0,
        somme_y: 0,
    };
    verifier(
        DEUX,
        "MATCH (n:X) FOREACH (_ IN [1] | SET n.t = 1) SET n.u = 2 RETURN n LIMIT 1",
        attendu,
    );
}

#[test]
fn deux_foreach_a_la_suite_sous_limit_0() {
    let attendu = Etat {
        x: N,
        t: N,
        u: N,
        y: 0,
        somme_y: 0,
    };
    verifier(
        DEUX,
        "MATCH (n:X) FOREACH (_ IN [1] | SET n.t = 1) FOREACH (_ IN [1] | SET n.u = 2) \
         RETURN n LIMIT 0",
        attendu,
    );
}

#[test]
fn limit_en_amont_du_foreach_est_preserve() {
    // La limite est AVANT le FOREACH : un seul nœud est écrit.
    verifier(
        DEUX,
        "MATCH (n:X) WITH n LIMIT 1 FOREACH (_ IN [1] | SET n.t = 1) RETURN n.k",
        Etat {
            x: N,
            t: 1,
            u: 0,
            y: 0,
            somme_y: 0,
        },
    );
}

#[test]
fn corps_correle_sous_limit_1() {
    // Le corps lit la ligne en cours : un nœud Y par X, valeur k.
    let attendu = Etat {
        x: N,
        t: 0,
        u: 0,
        y: N,
        somme_y: N * (N - 1) / 2,
    };
    verifier(
        DEUX,
        "MATCH (n:X) FOREACH (i IN [n.k] | CREATE (:Y {i: i})) RETURN n.k LIMIT 1",
        attendu,
    );
}

#[test]
fn foreach_imbrique_sous_limit_0() {
    // 5 000 lignes × 2 × 2 écritures sur n.
    verifier(
        DEUX,
        "MATCH (n:X) FOREACH (a IN [1, 2] | FOREACH (b IN [1, 2] | SET n.t = 1)) RETURN n LIMIT 0",
        marques_t(),
    );
}

// ── Branches conditionnelles ────────────────────────────────────────────

#[test]
fn foreach_dans_une_branche_otherwise_retenue_sous_limit_0() {
    verifier(
        GQL,
        "MATCH (n:Inexistant) RETURN n.k AS k OTHERWISE \
         MATCH (n:X) FOREACH (_ IN [1] | SET n.t = 1) RETURN n.k AS k LIMIT 0",
        marques_t(),
    );
}

#[test]
fn foreach_dans_une_branche_otherwise_non_retenue_n_ecrit_rien() {
    let intact = || Etat {
        x: N,
        t: 0,
        u: 0,
        y: 0,
        somme_y: 0,
    };
    for limite in ["", " LIMIT 0", " LIMIT 1"] {
        verifier(
            GQL,
            &format!(
                "MATCH (n:X) RETURN n.k AS k OTHERWISE \
                 MATCH (n:X) FOREACH (_ IN [1] | SET n.t = 1) RETURN n.k AS k{limite}"
            ),
            intact(),
        );
    }
}

// ── Carte de relations (#511) : écrire sur la relation, jamais sur le nœud ──

/// Quatre nœuds `a b c d`, trois relations `(a)-[:R {c: 1|2|3}]->(b|c|d)` : des
/// nœuds et des relations de mêmes numéros.
fn base_relations() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (a:X {k: 'a'})-[:R {c: 1}]->(:X {k: 'b'}), \
                    (a)-[:R {c: 2}]->(:X {k: 'c'}), \
                    (a)-[:R {c: 3}]->(:X {k: 'd'})",
        )
        .unwrap();
    db
}

fn relire_relations(db: &ObrainDB) -> (i64, i64) {
    (
        compter(db, "MATCH (n:X) WHERE n.t = 1 RETURN count(*)"),
        compter(db, "MATCH ()-[r:R]->() WHERE r.t = 1 RETURN count(*)"),
    )
}

#[test]
fn foreach_sur_une_carte_de_relations_marque_les_relations_et_aucun_noeud() {
    // `m[cle]` désigne une relation : FOREACH écrit dessus, sous tout `LIMIT`,
    // ou la requête est refusée AVANT toute écriture. Marquer un nœud, ou ne
    // rien marquer sans erreur, est une perte.
    for langage in DEUX {
        for suite in ["RETURN 1", "RETURN 1 LIMIT 0", "RETURN 1 LIMIT 1"] {
            let db = base_relations();
            let requete = format!(
                "MATCH (a:X)-[r:R]->(:X) WITH {{a: r}} AS m, a.k AS cle \
                 FOREACH (q IN [m[cle]] | SET q.t = 1) {suite}"
            );
            let issue = db.session().execute_language(&requete, langage, None);
            eprintln!(
                "[{langage}] {suite} -> {}",
                if issue.is_ok() {
                    "exécutée"
                } else {
                    "refusée"
                }
            );
            match issue {
                Ok(_) => assert_eq!(
                    relire_relations(&db),
                    (0, 3),
                    "[{langage}] {requete}\nles 3 relations, aucun nœud"
                ),
                Err(_) => assert_eq!(
                    relire_relations(&db),
                    (0, 0),
                    "[{langage}] {requete}\nrefusée : rien n'est écrit"
                ),
            }
        }
    }
}

#[test]
fn foreach_delete_d_une_carte_de_relations_ne_supprime_aucun_noeud() {
    for langage in DEUX {
        for suite in ["RETURN 1", "RETURN 1 LIMIT 0"] {
            let db = base_relations();
            let requete = format!(
                "MATCH (a:X)-[r:R]->(:X) WITH {{a: r}} AS m, a.k AS cle \
                 FOREACH (q IN [m[cle]] | DELETE q) {suite}"
            );
            let _ = db.session().execute_language(&requete, langage, None);
            assert_eq!(
                compter(&db, "MATCH (n:X) RETURN count(*)"),
                4,
                "[{langage}] {requete}\naucun nœud ne doit disparaître"
            );
        }
    }
}
