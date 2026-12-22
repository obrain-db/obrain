//! Une clause d'écriture s'applique à TOUTES ses lignes, même si la suite
//! n'en garde qu'une partie (obrain-db/obrain#516).
//!
//! L'exécution est tirée par le haut : un `LIMIT`, un `FINISH` (traduit en
//! `LIMIT 0`) ou une jointure dont un côté est vide cessent de tirer, et
//! l'écriture située plus bas ne recevait jamais le reste de ses lignes — sans
//! erreur. `MATCH (n:X) SET n.t = 1 RETURN n LIMIT 1` n'écrivait que 2 048
//! nœuds sur 5 000.
//!
//! Chaque requête part d'une base neuve de 5 000 nœuds `:X {k: 0..4999}`. On
//! relit ensuite le CONTENU FINAL du graphe, par des requêtes de lecture
//! simples, et non la seule réponse de la requête d'écriture.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher --test ecritures_exhaustives_516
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
    assert_eq!(compter(&db, "MATCH (n:X) RETURN count(*)"), N, "montage");
    db
}

fn compter(db: &ObrainDB, q: &str) -> i64 {
    match db.session().execute_cypher(q).unwrap().rows[0][0].clone() {
        Value::Int64(i) => i,
        autre => panic!("{q} : {autre:?}"),
    }
}

/// Ce que porte le graphe : (nœuds X, X marqués t=1, X marqués avec la valeur
/// attendue, nœuds Y, somme des Y.i).
#[derive(Debug, PartialEq, Eq)]
struct Etat {
    x: i64,
    x_marques: i64,
    y: i64,
    somme_y: i64,
}

fn relire(db: &ObrainDB) -> Etat {
    Etat {
        x: compter(db, "MATCH (n:X) RETURN count(*)"),
        x_marques: compter(db, "MATCH (n:X) WHERE n.t = 1 RETURN count(*)"),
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

fn marques() -> Etat {
    Etat {
        x: N,
        x_marques: N,
        y: 0,
        somme_y: 0,
    }
}

fn somme_0_a(n: i64) -> i64 {
    n * (n - 1) / 2
}

// ── SET ─────────────────────────────────────────────────────────────────

#[test]
fn set_puis_limit_1_ecrit_toutes_les_lignes() {
    verifier(DEUX, "MATCH (n:X) SET n.t = 1 RETURN n LIMIT 1", marques());
}

#[test]
fn set_puis_limit_0_ecrit_toutes_les_lignes() {
    verifier(DEUX, "MATCH (n:X) SET n.t = 1 RETURN n LIMIT 0", marques());
}

#[test]
fn set_puis_with_limit_ecrit_toutes_les_lignes() {
    verifier(
        DEUX,
        "MATCH (n:X) SET n.t = 1 WITH n LIMIT 1 RETURN n.k",
        marques(),
    );
}

#[test]
fn set_puis_match_sans_resultat_ecrit_toutes_les_lignes() {
    verifier(
        DEUX,
        "MATCH (n:X) SET n.t = 1 WITH n MATCH (m:Inexistant) RETURN count(*)",
        marques(),
    );
}

#[test]
fn set_puis_finish_ecrit_toutes_les_lignes() {
    verifier(GQL, "MATCH (n:X) SET n.t = 1 FINISH", marques());
}

#[test]
fn set_puis_limit_ne_s_execute_pas_deux_fois() {
    // Une écriture non idempotente : un doublon d'exécution se verrait.
    for langage in DEUX {
        let db = base();
        db.session()
            .execute_language(
                "MATCH (n:X) SET n.t = coalesce(n.t, 0) + 1 RETURN n LIMIT 1",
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

#[test]
fn limit_en_amont_de_l_ecriture_est_preserve() {
    // Ici la limite est AVANT l'écriture : un seul nœud doit être écrit.
    verifier(
        DEUX,
        "MATCH (n:X) WITH n LIMIT 1 SET n.t = 1 RETURN n.k",
        Etat {
            x: N,
            x_marques: 1,
            y: 0,
            somme_y: 0,
        },
    );
}

#[test]
fn limit_en_amont_puis_limit_en_aval() {
    verifier(
        DEUX,
        "MATCH (n:X) WITH n LIMIT 3000 SET n.t = 1 RETURN n LIMIT 1",
        Etat {
            x: N,
            x_marques: 3000,
            y: 0,
            somme_y: 0,
        },
    );
}

#[test]
fn set_puis_agregat_limit_0_ecrit_toutes_les_lignes() {
    // `LIMIT 0` ne tire pas l'agrégat, qui ne tire donc pas l'écriture.
    verifier(
        DEUX,
        "MATCH (n:X) SET n.t = 1 RETURN count(*) LIMIT 0",
        marques(),
    );
}

#[test]
fn set_puis_tri_limit_0_ecrit_toutes_les_lignes() {
    verifier(
        DEUX,
        "MATCH (n:X) SET n.t = 1 RETURN n.k ORDER BY n.k LIMIT 0",
        marques(),
    );
}

#[test]
fn une_branche_otherwise_non_retenue_n_ecrit_rien() {
    // La gauche rend des lignes : la droite n'est pas retenue, son écriture
    // ne doit pas avoir lieu — ni pendant le flux, ni à sa fin.
    let intact = || Etat {
        x: N,
        x_marques: 0,
        y: 0,
        somme_y: 0,
    };
    verifier(
        GQL,
        "MATCH (n:X) RETURN n.k AS k OTHERWISE MATCH (n:X) SET n.t = 1 RETURN n.k AS k",
        intact(),
    );
    verifier(
        GQL,
        "MATCH (n:X) RETURN n.k AS k OTHERWISE MATCH (n:X) SET n.t = 1 RETURN n.k AS k LIMIT 1",
        intact(),
    );
}

#[test]
fn une_branche_otherwise_retenue_ecrit_toutes_ses_lignes() {
    verifier(
        GQL,
        "MATCH (n:Inexistant) RETURN n.k AS k OTHERWISE MATCH (n:X) SET n.t = 1 RETURN n.k AS k LIMIT 1",
        marques(),
    );
}

/// Deux écritures à la suite : chaque nœud doit porter `t = 1` ET `u = 2`.
fn verifier_deux_ecritures(langages: &[&str], requete: &str) {
    for langage in langages {
        let db = base();
        db.session()
            .execute_language(requete, langage, None)
            .unwrap_or_else(|e| panic!("[{langage}] {requete}\n{e}"));
        let c = |q: &str| compter(&db, q);
        assert_eq!(c("MATCH (n:X) RETURN count(*)"), N, "[{langage}] {requete}");
        assert_eq!(
            c("MATCH (n:X) WHERE n.t = 1 RETURN count(*)"),
            N,
            "[{langage}] t : {requete}"
        );
        assert_eq!(
            c("MATCH (n:X) WHERE n.u = 2 RETURN count(*)"),
            N,
            "[{langage}] u : {requete}"
        );
        assert_eq!(
            c("MATCH (n:X) WHERE n.t = 1 AND n.u = 2 RETURN count(*)"),
            N,
            "[{langage}] t et u : {requete}"
        );
    }
}

#[test]
fn deux_set_puis_limit_0_ecrivent_les_deux_sur_tous_les_noeuds() {
    verifier_deux_ecritures(
        DEUX,
        "MATCH (n:X) SET n.t = 1 WITH n SET n.u = 2 RETURN n LIMIT 0",
    );
}

#[test]
fn deux_set_puis_limit_1_ecrivent_les_deux_sur_tous_les_noeuds() {
    verifier_deux_ecritures(
        DEUX,
        "MATCH (n:X) SET n.t = 1 WITH n SET n.u = 2 RETURN n LIMIT 1",
    );
}

#[test]
fn deux_set_puis_finish_ecrivent_les_deux_sur_tous_les_noeuds() {
    verifier_deux_ecritures(GQL, "MATCH (n:X) SET n.t = 1 WITH n SET n.u = 2 FINISH");
}

#[test]
fn deux_set_puis_jointure_a_droite_vide_ecrivent_les_deux() {
    verifier_deux_ecritures(
        CYPHER,
        "MATCH (n:X) SET n.t = 1 WITH n SET n.u = 2 WITH n MATCH (m:Inexistant) RETURN count(*)",
    );
}

#[test]
fn branche_otherwise_retenue_avec_limit_0_ecrit_toutes_ses_lignes() {
    // Retenue, la branche de droite porte un `LIMIT 0` qui ne tire jamais son
    // écriture : elle doit pourtant aller au bout, une fois la branche choisie.
    verifier(
        GQL,
        "MATCH (n:Inexistant) RETURN n.k AS k OTHERWISE MATCH (n:X) SET n.t = 1 RETURN n.k AS k LIMIT 0",
        marques(),
    );
}

#[test]
fn branche_otherwise_non_retenue_avec_limit_0_n_ecrit_rien() {
    verifier(
        GQL,
        "MATCH (n:X) RETURN n.k AS k OTHERWISE MATCH (n:X) SET n.t = 1 RETURN n.k AS k LIMIT 0",
        Etat {
            x: N,
            x_marques: 0,
            y: 0,
            somme_y: 0,
        },
    );
}

// ── DELETE ──────────────────────────────────────────────────────────────

#[test]
fn delete_puis_limit_1_supprime_toutes_les_lignes() {
    verifier(
        DEUX,
        "MATCH (n:X) DETACH DELETE n RETURN 1 LIMIT 1",
        Etat {
            x: 0,
            x_marques: 0,
            y: 0,
            somme_y: 0,
        },
    );
}

#[test]
fn delete_puis_finish_supprime_toutes_les_lignes() {
    verifier(
        GQL,
        "MATCH (n:X) DETACH DELETE n FINISH",
        Etat {
            x: 0,
            x_marques: 0,
            y: 0,
            somme_y: 0,
        },
    );
}

// ── CREATE / MERGE ──────────────────────────────────────────────────────

#[test]
fn create_puis_limit_1_cree_toutes_les_lignes() {
    verifier(
        DEUX,
        "MATCH (n:X) CREATE (:Y {i: n.k}) RETURN n.k LIMIT 1",
        Etat {
            x: N,
            x_marques: 0,
            y: N,
            somme_y: somme_0_a(N),
        },
    );
}

#[test]
fn unwind_create_puis_limit_1_cree_toutes_les_lignes() {
    verifier(
        CYPHER,
        &format!("UNWIND range(1, {N}) AS i CREATE (y:Y {{i: i}}) RETURN y.i LIMIT 1"),
        Etat {
            x: N,
            x_marques: 0,
            y: N,
            somme_y: N * (N + 1) / 2,
        },
    );
}

#[test]
fn unwind_merge_puis_limit_1_fusionne_toutes_les_lignes() {
    verifier(
        CYPHER,
        &format!("UNWIND range(1, {N}) AS i MERGE (y:Y {{i: i}}) RETURN y.i LIMIT 1"),
        Etat {
            x: N,
            x_marques: 0,
            y: N,
            somme_y: N * (N + 1) / 2,
        },
    );
}

#[test]
fn create_puis_limit_0_ne_cree_pas_de_doublon() {
    verifier(
        DEUX,
        "MATCH (n:X) CREATE (:Y {i: n.k}) RETURN n.k LIMIT 0",
        Etat {
            x: N,
            x_marques: 0,
            y: N,
            somme_y: somme_0_a(N),
        },
    );
}

// ── Jointure à droite vide ──────────────────────────────────────────────

#[test]
fn ecriture_a_gauche_d_une_jointure_a_droite_vide() {
    verifier(
        DEUX,
        "MATCH (n:X) SET n.t = 1 WITH n MATCH (m:Inexistant) RETURN n.k, m.k",
        marques(),
    );
}

#[test]
fn ecriture_a_gauche_d_un_produit_cartesien_a_droite_vide() {
    verifier(
        CYPHER,
        "MATCH (n:X) SET n.t = 1 WITH n MATCH (m:Inexistant), (p:X) RETURN count(*)",
        marques(),
    );
}

// ── Régressions proches ─────────────────────────────────────────────────

#[test]
fn les_formes_deja_justes_le_restent() {
    for langage in DEUX {
        let db = base();
        let r = db
            .session()
            .execute_language(
                "MATCH (n:X) SET n.t = 1 RETURN n.k ORDER BY n.k LIMIT 1",
                langage,
                None,
            )
            .unwrap();
        assert_eq!(r.rows.len(), 1, "[{langage}]");
        assert_eq!(r.rows[0][0], Value::Int64(0), "[{langage}] ordre conservé");
        assert_eq!(relire(&db), marques(), "[{langage}]");

        let db = base();
        db.session()
            .execute_language(
                "MATCH (n:X) SET n.t = 1 RETURN count(*) LIMIT 1",
                langage,
                None,
            )
            .unwrap();
        assert_eq!(relire(&db), marques(), "[{langage}]");
    }
}

#[test]
fn une_lecture_pure_avec_limit_ne_change_rien() {
    for langage in DEUX {
        let db = base();
        let r = db
            .session()
            .execute_language("MATCH (n:X) RETURN n.k LIMIT 3", langage, None)
            .unwrap();
        assert_eq!(r.rows.len(), 3, "[{langage}]");
        assert_eq!(
            relire(&db),
            Etat {
                x: N,
                x_marques: 0,
                y: 0,
                somme_y: 0
            },
            "[{langage}]"
        );
    }
}

#[test]
fn une_erreur_d_ecriture_reste_une_erreur() {
    // `DELETE` sans `DETACH` d'un nœud qui porte des relations : erreur, que
    // la suite limite ou non. L'écriture ne doit pas masquer l'erreur.
    for langage in DEUX {
        let db = base();
        db.session()
            .execute_cypher("MATCH (a:X {k: 0}), (b:X {k: 1}) CREATE (a)-[:R]->(b)")
            .unwrap();
        let r =
            db.session()
                .execute_language("MATCH (n:X) DELETE n RETURN 1 LIMIT 1", langage, None);
        assert!(r.is_err(), "[{langage}] l'erreur doit remonter");
    }
}
