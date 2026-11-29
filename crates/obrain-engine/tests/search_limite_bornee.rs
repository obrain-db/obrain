//! Une limite hors domaine ne doit ni faire paniquer le processus, ni être
//! remplacée en silence. Mesuré AVANT correction, sur un index de TROIS
//! vecteurs (main `d78494ea`) :
//!
//! | porte                              | demande          | comportement               |
//! |------------------------------------|------------------|----------------------------|
//! | `obrain.cognitive.search`          | `limit: i64::MAX`| **panique** capacity overflow |
//! | `obrain.cognitive.search`          | `limit: -1`      | `Ok(3)` — ignoré, retombe sur 10 |
//! | `db.index.vector.queryNodes`       | `k: i64::MAX`    | **panique** capacity overflow |
//!
//! Le point commun est `search::chercher_top_k`, où `Vec::with_capacity(k)`
//! prenait la DEMANDE pour borne alors que `index.len()` était déjà connu.
//! Le backend (`retrieval::chercher`) bornait déjà, lui : `k.min(n)`.
//!
//! Les valeurs choisies rendent le témoin SÛR : `i64::MAX * 16` dépasse la
//! représentation, donc l'ancien code refusait immédiatement sans tenter
//! d'allouer. Aucune valeur intermédiaire (qui, elle, demanderait des Go)
//! n'est essayée ici.
//!
//! Profil : `--features algos,cognitive,vector-index,cypher`.

#![cfg(all(
    feature = "algos",
    feature = "cognitive",
    feature = "vector-index",
    feature = "cypher"
))]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const D: usize = 8;

fn vecteur(i: u32) -> Vec<f32> {
    (0..D)
        .map(|j| ((i as usize * D + j) as f32).sin())
        .collect()
}

fn litteral(v: &[f32]) -> String {
    let corps = v
        .iter()
        .map(|x| format!("{x}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{corps}]")
}

/// Trois nœuds, un index nommé `ix` sur `:Note(embedding)`.
fn base() -> ObrainDB {
    base_de(3)
}

/// `n` nœuds, un index nommé `ix` sur `:Note(embedding)`.
fn base_de(n: u32) -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    for i in 0..n {
        let n = db.create_node(&["Note"]);
        db.set_node_property(n, "embedding", Value::Vector(vecteur(i).into()));
    }
    db.create_named_vector_index(
        "ix",
        "Note",
        "embedding",
        Some(D),
        Some("cosine"),
        None,
        None,
    )
    .expect("index nommé");
    db
}

fn cognitive_search(db: &ObrainDB, limit: &str) -> Result<usize, String> {
    db.execute(&format!(
        "CALL obrain.cognitive.search({{query_embedding: {}, index_name: 'ix', limit: {limit}}}) \
         YIELD node_id RETURN node_id",
        litteral(&vecteur(0))
    ))
    .map(|r| r.rows.len())
    .map_err(|e| e.to_string())
}

/// La même porte, la limite passée en PARAMÈTRE `{limit: $k}` — chemin de
/// `substitute_params`, celui d'un client qui ne colle pas la valeur au texte.
fn cognitive_search_param(db: &ObrainDB, k: Value) -> Result<usize, String> {
    let mut params = std::collections::HashMap::new();
    params.insert("k".to_string(), k);
    db.execute_with_params(
        &format!(
            "CALL obrain.cognitive.search({{query_embedding: {}, index_name: 'ix', limit: $k}}) \
             YIELD node_id RETURN node_id",
            litteral(&vecteur(0))
        ),
        params,
    )
    .map(|r| r.rows.len())
    .map_err(|e| e.to_string())
}

fn query_nodes(db: &ObrainDB, k: &str) -> Result<usize, String> {
    db.execute(&format!(
        "CALL db.index.vector.queryNodes('ix', {k}, {}) YIELD node, score RETURN node, score",
        litteral(&vecteur(0))
    ))
    .map(|r| r.rows.len())
    .map_err(|e| e.to_string())
}

// ── borne supérieure sûre : la demande est bornée par les DONNÉES ─────────

#[test]
fn cognitive_search_une_limite_enorme_est_bornee_par_l_index() {
    let db = base();
    assert_eq!(
        cognitive_search(&db, "9223372036854775807"),
        Ok(3),
        "i64::MAX ne doit ni paniquer ni rendre plus que l'index ne contient"
    );
}

#[test]
fn query_nodes_un_k_enorme_est_borne_par_l_index() {
    let db = base();
    assert_eq!(
        query_nodes(&db, "9223372036854775807"),
        Ok(3),
        "i64::MAX passe la garde `k > 0` : il doit être borné, pas paniquer"
    );
}

#[test]
fn vector_search_rust_un_k_usize_max_est_borne_par_l_index() {
    let db = base();
    let lignes = db
        .vector_search("Note", "embedding", &vecteur(0), usize::MAX, None, None)
        .expect("la porte Rust borne aussi par les données");
    assert_eq!(lignes.len(), 3);
}

// ── refus nommés : la limite négative n'est plus avalée ──────────────────

#[test]
fn cognitive_search_une_limite_negative_est_refusee_en_la_nommant() {
    let db = base();
    let message = cognitive_search(&db, "-1").expect_err("un négatif est un refus, pas 10");
    assert!(
        message.contains("limit") && message.contains("-1"),
        "le refus nomme la clé et la valeur reçue : {message}"
    );
}

#[test]
fn cognitive_search_un_flottant_negatif_est_refuse_en_le_nommant() {
    let db = base();
    // Le refus rend la valeur par `format!("-{f}")` : `2.0_f64` s'affiche « 2 ».
    for (forme, rendu) in [("-2.5", "-2.5"), ("-2.0", "-2")] {
        let message = cognitive_search(&db, forme).expect_err("un flottant négatif est un refus");
        assert!(
            message.contains("limit") && message.contains(rendu),
            "le refus nomme la clé et la valeur reçue ({forme} → {rendu}) : {message}"
        );
    }
}

#[test]
fn cognitive_search_la_negation_d_un_autre_type_est_refusee_en_la_nommant() {
    // Le parseur accepte `-` devant toute expression unaire et le lieur
    // type la négation en `Any` : `-'dix'` atteint bien la procédure.
    let db = base();
    let message =
        cognitive_search(&db, "-'dix'").expect_err("la négation d'une chaîne n'est pas une limite");
    assert!(
        message.contains("limit"),
        "le refus nomme la clé : {message}"
    );
}

#[test]
fn cognitive_search_une_limite_d_un_autre_type_est_refusee_en_la_nommant() {
    let db = base();
    let message = cognitive_search(&db, "'dix'").expect_err("une chaîne n'est pas une limite");
    assert!(
        message.contains("limit"),
        "le refus nomme la clé : {message}"
    );
    let message = cognitive_search(&db, "2.5").expect_err("un flottant fractionnaire non plus");
    assert!(
        message.contains("limit"),
        "le refus nomme la clé : {message}"
    );
}

// ── sémantiques PRÉSERVÉES ───────────────────────────────────────────────

#[test]
fn cognitive_search_limit_zero_rend_zero_ligne_sans_erreur() {
    let db = base();
    assert_eq!(cognitive_search(&db, "0"), Ok(0));
}

#[test]
fn cognitive_search_un_flottant_entier_est_admis_comme_dans_query_nodes() {
    let db = base();
    assert_eq!(cognitive_search(&db, "2.0"), Ok(2));
}

#[test]
fn cognitive_search_sans_limit_garde_sa_valeur_par_defaut() {
    // Douze vecteurs : le défaut 10 est OBSERVÉ, pas masqué par la taille
    // de l'index (sur trois vecteurs, 10 et « tout » se confondent).
    let db = base_de(12);
    let n = db
        .execute(&format!(
            "CALL obrain.cognitive.search({{query_embedding: {}, index_name: 'ix'}}) \
             YIELD node_id RETURN node_id",
            litteral(&vecteur(0))
        ))
        .expect("sans limit : défaut 10")
        .rows
        .len();
    assert_eq!(n, 10);
}

#[test]
fn cognitive_search_moins_zero_vaut_zero() {
    let db = base();
    assert_eq!(
        cognitive_search(&db, "-0"),
        Ok(0),
        "-0 est 0, pas un négatif"
    );
    assert_eq!(cognitive_search(&db, "-0.0"), Ok(0), "-0.0 non plus");
}

// ── porte PARAMÉTRÉE `{limit: $k}` : même règle que le littéral ──────────

#[test]
fn cognitive_search_parametre_entier_suit_la_regle_du_litteral() {
    let db = base();
    assert_eq!(cognitive_search_param(&db, Value::Int64(2)), Ok(2));
    assert_eq!(cognitive_search_param(&db, Value::Int64(0)), Ok(0));
    assert_eq!(cognitive_search_param(&db, Value::Int64(i64::MAX)), Ok(3));
    let message = cognitive_search_param(&db, Value::Int64(-1))
        .expect_err("un $k négatif est un refus nommé");
    assert!(
        message.contains("limit") && message.contains("-1"),
        "{message}"
    );
}

#[test]
fn cognitive_search_parametre_nul_garde_le_defaut() {
    // Un client qui transmet un paramètre optionnel à `null` obtenait 10
    // avant la validation : il l'obtient toujours.
    let db = base_de(12);
    assert_eq!(cognitive_search_param(&db, Value::Null), Ok(10));
}

#[test]
fn cognitive_search_parametre_flottant_seuil_de_2_puissance_63() {
    let db = base();
    assert_eq!(cognitive_search_param(&db, Value::Float64(2.0)), Ok(2));
    assert_eq!(cognitive_search_param(&db, Value::Float64(-0.0)), Ok(0));
    // 2^63 = `i64::MAX as f64` (l'arrondi monte) : premier flottant hors i64.
    let seuil = i64::MAX as f64;
    assert_eq!(seuil.to_bits(), 2.0_f64.powi(63).to_bits());
    // Son prédécesseur immédiat (2^63 − 1024) est un i64 exact : admis, et
    // borné par l'index.
    let sous_le_seuil = f64::from_bits(seuil.to_bits() - 1);
    assert_eq!(
        cognitive_search_param(&db, Value::Float64(sous_le_seuil)),
        Ok(3)
    );
    // 2^63 lui-même est refusé — jamais saturé en i64::MAX.
    let message = cognitive_search_param(&db, Value::Float64(seuil))
        .expect_err("2^63 n'est pas une limite représentable");
    assert!(message.contains("limit"), "{message}");
}

#[test]
fn query_nodes_garde_son_contrat_strictement_positif() {
    let db = base();
    let message = query_nodes(&db, "0").expect_err("queryNodes refuse 0 : inchangé");
    assert!(message.contains("strictement positif"), "{message}");
    let message = query_nodes(&db, "-1").expect_err("queryNodes refuse le négatif : inchangé");
    assert!(message.contains("strictement positif"), "{message}");
    assert_eq!(
        query_nodes(&db, "2"),
        Ok(2),
        "et le chemin nominal est intact"
    );
}
