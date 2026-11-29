//! `obrain.cognitive.search` — les candidats vectoriels viennent d'un INDEX, et
//! les engrammes se lisent dans leur MAGASIN.
//!
//! Deux témoins, deux défauts distincts :
//!
//! 1. **Le stub.** À `48e7e345`, `execute_search` construit
//!    `vector_candidates: Vec<(NodeId, f64)> = Vec::new()` après avoir validé
//!    `query_embedding` — l'embedding était parsé, contrôlé non vide, puis
//!    JETÉ. Or `SearchPipeline::search` ne fabrique ses candidats qu'à partir
//!    de cette liste : énergie, topologie et synapse ne font que RE-PONDÉRER
//!    des nœuds déjà candidats. Conséquence mesurable : la procédure rend
//!    **zéro ligne sur tout graphe**, alors que l'index vectoriel de la même
//!    base trouve le nœud et que `db.index.vector.queryNodes` le rend.
//!    La contre-épreuve est un candidat CONNU : un index réel, une requête
//!    égale au vecteur d'un nœud (distance 0, similarité 1).
//!
//! 2. **La lecture d'engrammes prouve le magasin.** `obrain.engrams.list`
//!    retombe sur un résultat VIDE à colonnes correctes quand la poignée
//!    d'engrammes est absente — indiscernable de « aucun engramme ». Le témoin
//!    forme donc de vrais engrammes par `EngramManager::record_activation`
//!    puis exige de les RELIRE par la procédure : c'est la preuve que le
//!    magasin lu est le vrai.
//!
//! Profil : `--features algos,cognitive,cognitive-engram,vector-index`.
//! `CALL` exige `algos` ; les candidats exigent `vector-index` ; les engrammes
//! exigent `cognitive-engram`.

#![cfg(all(feature = "algos", feature = "cognitive", feature = "vector-index"))]

use std::collections::HashMap;

use obrain_common::types::{NodeId, Value};
use obrain_engine::ObrainDB;

/// Un vecteur unitaire déterministe en `d` dimensions.
fn vecteur_unitaire(d: usize, graine: f32) -> Vec<f32> {
    let mut v: Vec<f32> = (0..d)
        .map(|i| {
            let x = graine + i as f32 * 0.37;
            (x.sin() * 4.0).cos()
        })
        .collect();
    let norme = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    for x in &mut v {
        *x /= norme;
    }
    v
}

fn liste(v: &[f32]) -> Value {
    Value::List(
        v.iter()
            .map(|x| Value::Float64(f64::from(*x)))
            .collect::<Vec<_>>()
            .into(),
    )
}

/// `query_embedding` se passe en LISTE LITTÉRALE, pas en `$param` : mesuré que
/// `execute_with_params` ne substitue pas un paramètre dans la valeur d'une map
/// d'argument de `CALL` (le stub rendait « requires query_embedding »). C'est
/// une limite du contrat GQL à relever séparément, pas une régression.
fn liste_litterale(v: &[f32]) -> String {
    let corps = v
        .iter()
        .map(|x| format!("{x}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{corps}]")
}

/// Base en mémoire avec un index vectoriel nommé sur `:Note(embedding)`.
fn base_avec_index(d: usize, n: usize) -> (ObrainDB, String, Vec<NodeId>) {
    let db = ObrainDB::new_in_memory();
    let ids: Vec<NodeId> = (0..n)
        .map(|i| {
            let id = db.create_node(&["Note"]);
            db.set_node_property(
                id,
                "embedding",
                Value::Vector(vecteur_unitaire(d, i as f32).into()),
            );
            id
        })
        .collect();
    let nom = "note_embeddings".to_string();
    db.create_named_vector_index(
        &nom,
        "Note",
        "embedding",
        Some(d),
        Some("cosine"),
        None,
        None,
    )
    .expect("création de l'index vectoriel nommé");
    (db, nom, ids)
}

/// `(node_id, score)` de `CALL db.index.vector.queryNodes` — l'index sait-il ?
fn query_nodes(db: &ObrainDB, nom: &str, k: i64, q: &[f32]) -> Vec<(u64, f64)> {
    let params = HashMap::from([
        ("k".to_string(), Value::Int64(k)),
        ("q".to_string(), liste(q)),
    ]);
    let r = db
        .execute_with_params(
            &format!(
                "CALL db.index.vector.queryNodes('{nom}', $k, $q) YIELD node, score \
                 RETURN id(node) AS identifiant, score"
            ),
            params,
        )
        .expect("CALL db.index.vector.queryNodes");
    r.rows
        .iter()
        .map(|l| {
            let id = l[0].as_int64().expect("id(node)") as u64;
            let score = l[1].as_float64().expect("score");
            (id, score)
        })
        .collect()
}

/// Les lignes de `CALL obrain.cognitive.search(...)`.
fn cognitive_search(
    db: &ObrainDB,
    q: &[f32],
    index_name: &str,
    limit: i64,
) -> Vec<(u64, f64, f64)> {
    let r = db
        .execute(&format!(
            "CALL obrain.cognitive.search({{query_embedding: {emb}, index_name: '{nom}', \
             limit: {lim}}}) YIELD node_id, score, signal_similarity \
             RETURN node_id, score, signal_similarity",
            emb = liste_litterale(q),
            nom = index_name,
            lim = limit,
        ))
        .expect("CALL obrain.cognitive.search");
    r.rows
        .iter()
        .map(|l| {
            (
                l[0].as_int64().expect("node_id") as u64,
                l[1].as_float64().expect("score"),
                l[2].as_float64().expect("signal_similarity"),
            )
        })
        .collect()
}

// ── T1 — le stub est révélé par un candidat CONNU ────────────────────────

#[test]
fn un_candidat_connu_de_l_index_est_rendu_par_cognitive_search() {
    let d = 16;
    let (db, nom, ids) = base_avec_index(d, 6);
    // La requête EST le vecteur du nœud 2 : distance 0, similarité 1.
    let q = vecteur_unitaire(d, 2.0);

    // (a) L'INDEX trouve le nœud — la contre-épreuve n'est pas facultative :
    //     sans elle, un « 0 ligne » ne prouverait rien.
    let par_index = query_nodes(&db, &nom, 3, &q);
    assert_eq!(
        par_index.first().map(|(n, _)| *n),
        Some(ids[2].0),
        "l'index vectoriel doit rendre le nœud dont le vecteur EST la requête : {par_index:?}"
    );
    assert!(
        par_index[0].1 > 0.99,
        "cosinus ≈ 1 pour un vecteur identique : {}",
        par_index[0].1
    );

    // (b) La procédure cognitive doit rendre CE nœud, avec la similarité de
    //     l'index en signal. À 48e7e345 elle rend 0 ligne (stub mesuré).
    let lignes = cognitive_search(&db, &q, &nom, 3);
    assert!(
        !lignes.is_empty(),
        "cognitive.search doit rendre des candidats issus de l'index ; \
         0 ligne = l'embedding a été jeté (stub de 48e7e345)"
    );
    let (premier, _, similarite) = lignes[0];
    assert_eq!(
        premier, ids[2].0,
        "le meilleur candidat est le nœud dont le vecteur est la requête : {lignes:?}"
    );
    assert!(
        (similarite - par_index[0].1).abs() < 1e-6,
        "signal_similarity doit ÊTRE le score de l'index (1 - distance), \
         mesuré {similarite} vs {}",
        par_index[0].1
    );
}

// ── T2 — le contexte absent est une ERREUR nommée, pas un vide ───────────

#[test]
fn sans_index_nomme_la_procedure_refuse_en_le_nommant() {
    let d = 8;
    let (db, _, _) = base_avec_index(d, 2);
    let q = vecteur_unitaire(d, 0.0);

    let e = db
        .execute(&format!(
            "CALL obrain.cognitive.search({{query_embedding: {}}}) \
             YIELD node_id RETURN node_id",
            liste_litterale(&q),
        ))
        .expect_err("sans index_name, aucun candidat ne peut être produit");
    let message = e.to_string();
    assert!(
        message.contains("index_name"),
        "le refus nomme la clé manquante : {message}"
    );
    assert!(
        message.contains("no neighbour") || message.contains("vide"),
        "le refus dit POURQUOI un vide serait trompeur : {message}"
    );
}

#[test]
fn un_index_inconnu_est_une_erreur_qui_le_nomme() {
    let d = 8;
    let (db, _, _) = base_avec_index(d, 2);
    let q = vecteur_unitaire(d, 0.0);
    let e = db
        .execute(&format!(
            "CALL obrain.cognitive.search({{query_embedding: {}, index_name: 'nexiste_pas'}}) \
             YIELD node_id RETURN node_id",
            liste_litterale(&q),
        ))
        .expect_err("un index inconnu doit échouer");
    let message = e.to_string();
    assert!(
        message.contains("nexiste_pas"),
        "l'erreur nomme l'index demandé : {message}"
    );
}

#[test]
fn un_index_connu_sans_voisin_rend_zero_ligne_sans_erreur() {
    // Distinction explicite : index CONNU sans voisin → 0 ligne n'est pas une
    // erreur ; index INCONNU → erreur. Les deux ne se lisent pas pareil.
    let d = 8;
    let (db, nom, _) = base_avec_index(d, 2);
    // Dimension cohérente mais aucun nœud ne porte ce vecteur : l'index rend
    // ses plus proches voisins quand même, donc on borne le résultat à 0.
    let q = vecteur_unitaire(d, 99.0);
    let lignes = cognitive_search(&db, &q, &nom, 0);
    assert!(
        lignes.is_empty(),
        "limit 0 ne rend aucune ligne, et ce n'est pas une erreur : {lignes:?}"
    );
}

// ── T3 — la lecture d'engrammes prouve le magasin ────────────────────────

#[cfg(feature = "cognitive-engram")]
#[test]
fn les_engrammes_formes_se_relisent_par_la_procedure() {
    // Aucun `use obrain_cognitive::CognitiveEngine` : `db.cognitive_engine()`
    // rend déjà `&Arc<dyn CognitiveEngine>`, et une méthode de trait s'appelle
    // sur un objet-trait SANS importer le trait. L'import était superflu — la
    // CI le refuse (`-D unused-imports`), et c'est elle qui a raison.

    // `new_in_memory()` laisse `cognitive_engine: None` (l'attachement du
    // moteur est fait par la voie substrate, `database/mod.rs`). Le témoin
    // doit donc ouvrir une base substrate réelle pour lire le VRAI magasin.
    let dir = tempfile::tempdir().unwrap();
    let db = ObrainDB::open_substrate(dir.path().join("kb")).unwrap();
    let a = db.create_node(&["Souvenir"]);
    let b = db.create_node(&["Souvenir"]);

    let moteur = db
        .cognitive_engine()
        .expect("base substrate : moteur cognitif attaché")
        .clone();
    let manager = moteur
        .engram_manager()
        .expect("feature cognitive-engram : manager d'engrammes attaché")
        .clone();

    // Formation réelle : co-activation répétée avec erreur de prédiction.
    // Défauts de FormationConfig : min_episodes = 3, min_prediction_error = 0.3.
    let mut formes = Vec::new();
    for _ in 0..8 {
        formes.extend(manager.record_activation(&[a, b], 0.2));
        if !formes.is_empty() {
            break;
        }
    }
    assert!(
        !formes.is_empty(),
        "la formation doit produire au moins un engramme (co-activation répétée)"
    );

    // La procÉDURE doit relire ce que le MAGASIN contient : c'est la preuve que
    // la poignée pointe le vrai store et non le repli « vide à bonnes colonnes ».
    let r = db
        .execute("CALL obrain.engrams.list() YIELD id, strength RETURN id, strength")
        .expect("CALL obrain.engrams.list");
    assert!(
        !r.rows.is_empty(),
        "engrams.list doit voir l'engramme formé — un vide ici est le repli \
         silencieux du magasin absent"
    );
    let ids_relus: Vec<i64> = r
        .rows
        .iter()
        .filter_map(|l| l.first().and_then(Value::as_int64))
        .collect();
    let attendu: Vec<i64> = formes.iter().map(|e| e.0 as i64).collect();
    for f in &attendu {
        assert!(
            ids_relus.contains(f),
            "l'engramme {f} formé dans le magasin doit être relu ; relus {ids_relus:?}"
        );
    }

    // `inspect` lit la MÊME entrée, membres compris.
    let params = HashMap::from([("id".to_string(), Value::Int64(attendu[0]))]);
    let r = db
        .execute_with_params(
            "CALL obrain.engrams.inspect($id) YIELD id, ensemble_size RETURN id, ensemble_size",
            params,
        )
        .expect("CALL obrain.engrams.inspect");
    assert_eq!(r.rows.len(), 1, "une ligne pour l'engramme demandé");
    assert_eq!(
        r.rows[0][0].as_int64(),
        Some(attendu[0]),
        "inspect relit l'identifiant du magasin"
    );
    assert!(
        r.rows[0][1].as_int64().unwrap_or(0) >= 2,
        "l'ensemble formé porte au moins les deux nœuds co-activés"
    );
}
