//! Sondes de croisement de clauses (obrain-db/obrain#522) : une clause LIT ce que les
//! clauses précédentes ont laissé, jamais ce qu'elles allaient écrire ni un état
//! partiel. Tests bornés (3 nœuds, une base neuve par cas).
//!
//! Chaque sonde dit ce qu'elle protège (R2, R4, S1 à S4).
//!
//! Base : trois nœuds `:X {k: 1..3}`, aucun ne porte `t`. Une écriture `SET n.t = 1`
//! suivie de `WITH n MATCH (m:X) WHERE m.t … RETURN count(*)` rend 3 lignes `n` × 3
//! lignes `m` = **9** (et `count(DISTINCT m)` = 3) : le produit est voulu et vérifié.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher,algos --test croisement_clauses_522
//! ```
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const CYPHER: &[&str] = &["cypher"];
const DEUX: &[&str] = &["cypher", "gql"];

/// Trois nœuds `:X {k: 1, 2, 3}` ; aucun ne porte `t`, `u` ni `s`.
fn base_x() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher("CREATE (:X {k: 1}), (:X {k: 2}), (:X {k: 3})")
        .unwrap();
    // Les données de départ, confirmées avant chaque sonde.
    assert_eq!(
        entier(&db, "MATCH (n:X) RETURN count(*)"),
        3,
        "montage : 3 nœuds"
    );
    assert_eq!(
        entier(&db, "MATCH (n:X) WHERE n.t IS NOT NULL RETURN count(*)"),
        0,
        "montage : aucun `t` au départ"
    );
    db
}

fn entier(db: &ObrainDB, q: &str) -> i64 {
    match db.session().execute_cypher(q).unwrap().rows[0][0].clone() {
        Value::Int64(i) => i,
        autre => panic!("{q} : {autre:?}"),
    }
}

fn lignes(db: &ObrainDB, langage: &str, q: &str) -> Vec<Vec<Value>> {
    db.session()
        .execute_language(q, langage, None)
        .unwrap_or_else(|e| panic!("[{langage}] {q}\n{e}"))
        .rows
}

fn un_entier(rows: &[Vec<Value>], q: &str) -> i64 {
    match rows.first().and_then(|l| l.first()) {
        Some(Value::Int64(i)) => *i,
        autre => panic!("{q} : {autre:?}"),
    }
}

/// Joue `q` sur une base neuve, dans chaque langage, et attend `attendu` en première
/// cellule de la première ligne.
#[track_caller]
fn rend(langages: &[&str], q: &str, attendu: i64) {
    for langage in langages {
        let db = base_x();
        let r = lignes(&db, langage, q);
        assert_eq!(un_entier(&r, q), attendu, "[{langage}] {q}");
    }
}

// ── S4 : lectures faites À LA PLANIFICATION, avant toute écriture ──────────

#[test]
fn s4_in_lit_ce_que_la_clause_precedente_a_ecrit() {
    rend(
        DEUX,
        "MATCH (n:X) SET n.t = 1 WITH n MATCH (m:X) WHERE m.t IN [1] RETURN count(*)",
        9,
    );
}

#[test]
fn s4_in_compte_les_trois_noeuds_distincts() {
    rend(
        CYPHER,
        "MATCH (n:X) SET n.t = 1 WITH n MATCH (m:X) WHERE m.t IN [1] RETURN count(DISTINCT m)",
        3,
    );
}

#[test]
fn s4_in_apres_with_count_rend_trois() {
    // Variante sans produit : l'agrégat ferme la clause d'écriture.
    rend(
        CYPHER,
        "MATCH (n:X) SET n.t = 1 WITH count(*) AS c MATCH (m:X) WHERE m.t IN [1] RETURN count(*)",
        3,
    );
}

#[test]
fn s4_existence_lit_ce_que_la_clause_precedente_a_ecrit() {
    rend(
        DEUX,
        "MATCH (n:X) SET n.t = 1 WITH n MATCH (m:X) WHERE m.t IS NOT NULL RETURN count(*)",
        9,
    );
}

#[test]
fn s4_intervalle_lit_ce_que_la_clause_precedente_a_ecrit() {
    rend(
        CYPHER,
        "MATCH (n:X) SET n.t = 1 WITH n MATCH (m:X) WHERE m.t >= 1 AND m.t < 2 RETURN count(*)",
        9,
    );
}

#[test]
fn s4_inegalite_stricte_lit_ce_que_la_clause_precedente_a_ecrit() {
    rend(
        CYPHER,
        "MATCH (n:X) SET n.t = 1 WITH n MATCH (m:X) WHERE m.t > 0 RETURN count(*)",
        9,
    );
}

#[test]
fn s4_contains_lit_ce_que_la_clause_precedente_a_ecrit() {
    rend(
        CYPHER,
        "MATCH (n:X) SET n.s = 'abc' WITH n MATCH (m:X) WHERE m.s CONTAINS 'b' RETURN count(*)",
        9,
    );
}

/// RÉFÉRENCE de #522 : `SET` puis égalité sur la clé écrite. L'égalité peut passer par
/// un chemin d'index interrogé à la planification, avant l'écriture : la lecture ne
/// verrait alors aucune ligne. Elle doit rendre 9, comme les formes `IN`, existence,
/// intervalle et `CONTAINS` ci-dessus. `r4_lecture_apres_foreach` en est le jumeau
/// `FOREACH`, que la barrière ne voit que si `FOREACH` est analysé comme une écriture.
#[test]
fn s4_egalite_simple_reference() {
    rend(
        CYPHER,
        "MATCH (n:X) SET n.t = 1 WITH n MATCH (m:X) WHERE m.t = 1 RETURN count(*)",
        9,
    );
}

// ── R2 : écriture, lecture qui la croise, écriture, sous LIMIT 0 ───────────

/// `t` doit être écrit AVANT que la 2e clause lise `m.t = 1`, et `u` doit l'être sur
/// les trois nœuds, même si la requête ne rend aucune ligne.
#[test]
fn r2_ecriture_lecture_ecriture_sous_limit_0() {
    for langage in DEUX {
        for suite in ["RETURN n LIMIT 0", "RETURN n LIMIT 1", "RETURN count(*)"] {
            let db = base_x();
            let q = format!(
                "MATCH (n:X) SET n.t = 1 WITH n MATCH (m:X) WHERE m.t = 1 SET m.u = 2 {suite}"
            );
            lignes(&db, langage, &q);
            assert_eq!(
                entier(&db, "MATCH (x:X) WHERE x.t = 1 AND x.u = 2 RETURN count(*)"),
                3,
                "[{langage}] {q}\nles trois nœuds portent t = 1 ET u = 2"
            );
        }
    }
}

/// Jumelle de la précédente SANS l'égalité (avec `IN`) : isole l'ordre des écritures
/// et de la fin de flux de tout défaut de lecture par index.
#[test]
fn r2_ecriture_lecture_in_ecriture_sous_limit_0() {
    for langage in DEUX {
        for suite in ["RETURN n LIMIT 0", "RETURN n LIMIT 1", "RETURN count(*)"] {
            let db = base_x();
            let q = format!(
                "MATCH (n:X) SET n.t = 1 WITH n MATCH (m:X) WHERE m.t IN [1] SET m.u = 2 {suite}"
            );
            lignes(&db, langage, &q);
            assert_eq!(
                entier(&db, "MATCH (x:X) WHERE x.t = 1 AND x.u = 2 RETURN count(*)"),
                3,
                "[{langage}] {q}\nles trois nœuds portent t = 1 ET u = 2"
            );
        }
    }
}

// ── R4 : FOREACH est une écriture pour la clause qui lit ensuite ───────────

#[test]
fn r4_lecture_apres_foreach() {
    rend(
        CYPHER,
        "MATCH (n:X) FOREACH (_ IN [1] | SET n.t = 1) WITH n MATCH (m:X) WHERE m.t = 1 \
         RETURN count(*)",
        9,
    );
}

#[test]
fn r4_lecture_in_apres_foreach() {
    rend(
        CYPHER,
        "MATCH (n:X) FOREACH (_ IN [1] | SET n.t = 1) WITH n MATCH (m:X) WHERE m.t IN [1] \
         RETURN count(*)",
        9,
    );
}

#[test]
fn r4_lecture_apres_foreach_sous_limit_0() {
    // Le FOREACH et l'écriture qui suit la lecture vont tous deux jusqu'au bout.
    let db = base_x();
    lignes(
        &db,
        "cypher",
        "MATCH (n:X) FOREACH (_ IN [1] | SET n.t = 1) WITH n MATCH (m:X) WHERE m.t = 1 \
         SET m.u = 2 RETURN n LIMIT 0",
    );
    assert_eq!(
        entier(&db, "MATCH (x:X) WHERE x.t = 1 AND x.u = 2 RETURN count(*)"),
        3
    );
}

/// Jumelle en `IN` de `r4_lecture_apres_foreach_sous_limit_0`.
#[test]
fn r4_lecture_in_apres_foreach_sous_limit_0() {
    let db = base_x();
    lignes(
        &db,
        "cypher",
        "MATCH (n:X) FOREACH (_ IN [1] | SET n.t = 1) WITH n MATCH (m:X) WHERE m.t IN [1] \
         SET m.u = 2 RETURN n LIMIT 0",
    );
    assert_eq!(
        entier(&db, "MATCH (x:X) WHERE x.t = 1 AND x.u = 2 RETURN count(*)"),
        3
    );
}

// ── S1 : lecture après écriture DANS un sous-plan, deux lignes externes ────

/// Deux lignes externes `a`. Le sous-plan écrit `a.t`, puis relit SON propre nœud (pas
/// de produit ambigu : `m` est apparié par `k`). Attendu : 1 pour chaque ligne externe.
/// Lu avant l'écriture, il rendrait 0 ; si la 2e ligne externe n'était pas ordonnée
/// (reset du sous-plan), elle rendrait 0 et pas la 1re.
#[test]
fn s1_sous_plan_lit_sa_propre_ecriture_a_chaque_ligne_externe() {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher("CREATE (:A {k: 1}), (:A {k: 2})")
        .unwrap();
    assert_eq!(
        entier(&db, "MATCH (a:A) RETURN count(*)"),
        2,
        "montage : 2 lignes externes"
    );
    let r = lignes(
        &db,
        "cypher",
        "MATCH (a:A) CALL { WITH a SET a.t = 1 WITH a MATCH (m:A {k: a.k}) WHERE m.t = 1 \
         RETURN count(*) AS c } RETURN a.k, c ORDER BY a.k",
    );
    assert_eq!(
        r,
        vec![
            vec![Value::Int64(1), Value::Int64(1)],
            vec![Value::Int64(2), Value::Int64(1)]
        ],
        "chaque ligne externe relit SON écriture"
    );
}

#[test]
fn s1_corps_de_foreach_lit_sa_propre_ecriture() {
    // Le corps écrit `t` puis la clause suivante du MÊME corps lit `t` : seul un
    // sous-plan à deux clauses peut le dire. `SET` puis `SET` en dépendance de lecture.
    let db = base_x();
    lignes(
        &db,
        "cypher",
        "MATCH (n:X) FOREACH (_ IN [1] | SET n.t = 1 SET n.u = n.t + 1)",
    );
    assert_eq!(
        entier(&db, "MATCH (x:X) WHERE x.t = 1 AND x.u = 2 RETURN count(*)"),
        3
    );
}

// ── S2 (optionnel) : OPTIONAL MATCH après écriture ─────────────────────────

#[test]
fn s2_optional_match_lit_ce_que_la_clause_precedente_a_ecrit() {
    rend(
        CYPHER,
        "MATCH (n:X) SET n.t = 1 WITH n OPTIONAL MATCH (m:X) WHERE m.t = 1 RETURN count(m)",
        9,
    );
}

/// Jumelle en `IN` : sépare l'ordre de `LeftJoin` du défaut de lecture par égalité.
#[test]
fn s2_optional_match_in_lit_ce_que_la_clause_precedente_a_ecrit() {
    rend(
        CYPHER,
        "MATCH (n:X) SET n.t = 1 WITH n OPTIONAL MATCH (m:X) WHERE m.t IN [1] RETURN count(m)",
        9,
    );
}

#[test]
fn s2_not_exists_lit_ce_que_la_clause_precedente_a_ecrit() {
    // Après `SET`, aucun nœud n'est sans `t` : le filtre n'en laisse passer aucun.
    rend(
        CYPHER,
        "MATCH (n:X) SET n.t = 1 WITH n MATCH (m:X) WHERE NOT m.t IS NULL RETURN count(*)",
        9,
    );
}

// ── S3 : Apply en lecture après une écriture, au-delà d'un lot (2 100 lignes) ──

/// Borné : 2 100 nœuds, pas un de plus. L'externe est tiré par lots de 2 048 : sans
/// barrière, les lignes du 1er lot lisent un graphe où seuls 2 048 nœuds sont écrits.
#[test]
fn s3_apply_non_correle_voit_toute_l_ecriture_au_dela_d_un_lot() {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher("UNWIND range(1, 2100) AS i CREATE (:X {k: i})")
        .unwrap();
    assert_eq!(entier(&db, "MATCH (n:X) RETURN count(*)"), 2100, "montage");
    let r = lignes(
        &db,
        "cypher",
        "MATCH (n:X) SET n.t = 1 WITH n CALL { MATCH (m:X) WHERE m.t = 1 RETURN count(*) AS c } \
         RETURN min(c), max(c)",
    );
    assert_eq!(
        r,
        vec![vec![Value::Int64(2100), Value::Int64(2100)]],
        "toutes les lignes voient les 2 100 écritures"
    );
}
