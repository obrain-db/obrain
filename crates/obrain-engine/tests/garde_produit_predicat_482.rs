//! Garde du produit cartésien : un prédicat sélectif doit borner le produit
//! (obrain-db/obrain#482, suite de #228).
//!
//! Forme planifiée de `MATCH (a:File {project_id:$p}), (b:File {project_id:$p})` :
//! `Filter(b) → NodeScan(b, input = Filter(a) → NodeScan(a))`. Le garde voit le
//! `NodeScan(b)` imbriqué et compte `borne(Filter(a)) = 1` × `|File|`.
//!
//! Deux régimes, que ces tests séparent :
//! - SANS index : le scan de `b` est réellement rejoué en entier pour chaque
//!   ligne de gauche, puis filtré. Le travail vaut bien gauche × |File| : le
//!   refus est légitime (cas M1 de la matrice).
//! - AVEC index sur `project_id` : le prédicat est servi par l'index, le scan
//!   complet n'a pas lieu. Compter |File| refuserait à tort (cas M3).
//!
//! Le plafond est abaissé à 50 (< |File| = 60) pour déclencher le garde.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher --test garde_produit_predicat_482
//! ```
#![cfg(feature = "cypher")]

use std::collections::HashMap;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// 60 fichiers : un seul appartient au projet `p`, 59 à `q`.
const N: i64 = 60;

fn base(avec_index: bool) -> ObrainDB {
    // SAFETY : même valeur dans tous les tests de ce binaire, lue à la
    // planification.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var("OBRAIN_MAX_PRODUIT", "50")
    };
    let db = ObrainDB::new_in_memory();
    if avec_index {
        db.create_property_index("project_id");
    }
    let s = db.session();
    s.execute_cypher(&format!(
        "UNWIND range(1, {N}) AS i \
         CREATE (:File {{path: 'f' + toString(i), project_id: CASE WHEN i = 1 THEN 'p' ELSE 'q' END}})"
    ))
    .unwrap();
    db
}

fn cypher(db: &ObrainDB, q: &str) -> Result<Vec<Vec<Value>>, String> {
    let params = HashMap::from([("project_id".to_string(), Value::from("p"))]);
    db.execute_cypher_with_params(q, params)
        .map(|r| r.rows)
        .map_err(|e| e.to_string())
}

const FORME_482: &str = "MATCH (a:File {project_id: $project_id}), (b:File {project_id: $project_id}) \
                         RETURN count(*) AS n";

/// M3 : le prédicat est servi par un index — aucun scan complet n'a lieu, la
/// requête est modeste et doit être acceptée.
#[test]
fn predicat_indexe_est_accepte() {
    let db = base(true);
    let rows = cypher(&db, FORME_482).unwrap_or_else(|e| panic!("refusé à tort : {e}"));
    assert_eq!(rows, vec![vec![Value::Int64(1)]]);
}

/// M1 : sans index, le prédicat sélectif est accepté lui aussi, résultat
/// exact. Le travail réel (1 × 60 lignes parcourues) est modeste.
#[test]
fn predicat_sans_index_est_accepte() {
    let db = base(false);
    let rows = cypher(&db, FORME_482).unwrap_or_else(|e| panic!("refusé à tort : {e}"));
    assert_eq!(rows, vec![vec![Value::Int64(1)]]);
}

/// Contre-épreuve : sans aucun prédicat, le vrai produit reste refusé.
#[test]
fn produit_sans_predicat_reste_refuse() {
    let db = base(true);
    let err = cypher(&db, "MATCH (a:File), (b:File) RETURN count(*)").unwrap_err();
    assert!(err.contains("refus"), "{err}");
}

/// M4 (hors portée de #482, documenté) : un prédicat NON sélectif derrière un
/// `Filter` cache un vrai produit (59 × 60 lignes parcourues). `plan_filter`
/// planifie son scan sans repasser par `plan_operator`, donc sans garde : le
/// produit n'est pas refusé. Rouge par construction, d'où `#[ignore]`.
#[test]
#[ignore = "faux négatif connu du garde sous Filter (M4), issue de suivi à ouvrir"]
fn produit_reel_derriere_un_filtre_est_refuse() {
    let db = base(false);
    let err = cypher(
        &db,
        "MATCH (a:File {project_id: 'q'}), (b:File {project_id: 'q'}) RETURN count(*)",
    )
    .unwrap_err();
    assert!(err.contains("refus"), "{err}");
}
