//! Banc séparé de `obrain.cognitive.search` — vérité terrain, parité et
//! ablations, sans chrono par défaut.
//!
//! Base de référence : `6d70cee8` (`main`, #460 `d78494ea` porte les candidats
//! vectoriels réels via un index NOMMÉ). Ce banc vit sur la branche de suivi
//! `suivi/gql-mesures-composition-recherche`, distincte de la PR #451.
//!
//! Ce que ce banc établit, dans l'ordre (parité AVANT chrono) :
//!   1. la fixture est valide : un index nommé réel, un candidat connu rendu ;
//!   2. vérité terrain : les candidats de `cognitive.search` sont les MÊMES que
//!      l'oracle `db.index.vector.queryNodes` (cosinus exact, force brute), et le
//!      premier est le nœud dont l'embedding EST la requête (distance 0) ;
//!   3. ablation « similarité seule » (weights similarity=1, les autres 0) : le
//!      CLASSEMENT GQL égale le classement de l'oracle vectoriel ;
//!   4. ablation « similarité nulle » (similarity=0, énergie/synapse/topologie
//!      absents) : `signal_similarity` tombe à 0 — le signal isolé est bien celui
//!      qu'on croit isoler.
//!
//! Nuance de signal, NON escamotée : `signal_similarity` est `(1 - distance)`
//! BORNÉ à `[0,1]` (`clamp`), alors que le `score` de l'oracle
//! `db.index.vector.queryNodes` est le cosinus NON borné (`1 - distance` en f32).
//! La parité porte donc sur les CANDIDATS et le CLASSEMENT, pas sur l'égalité
//! ligne à ligne des scores dans le régime des corrélations négatives.
//!
//! Chronométrage : **aucun** par défaut. `OBRAIN_MESURE_SEARCH=<dir>` l'active
//! (`mesure_search`) et écrit un TSV (séries p50/p95/p99 + échantillons).
//!
//! Profil : `--features algos,cognitive,vector-index`.
//! `CALL` exige `algos` ; les candidats exigent `vector-index` ; le pipeline
//! cognitif exige `cognitive`.

#![cfg(all(feature = "algos", feature = "cognitive", feature = "vector-index"))]

use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

use obrain_common::types::{NodeId, Value};
use obrain_engine::ObrainDB;

/// Graine consignée (aucun tirage aléatoire : déterminisme).
const DIM: usize = 16;
const N: usize = 64;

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

/// `query_embedding` se passe en LISTE LITTÉRALE (limite du contrat relevée par
/// `cognitive_search_candidats.rs` : `$param` n'est pas substitué dans une map).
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

/// Oracle vectoriel : `(node_id, score_cosinus)` trié par score DÉCROISSANT.
/// `score` est le cosinus NON borné (`1 - distance`, en f32).
fn oracle_vecteur(db: &ObrainDB, nom: &str, k: i64, q: &[f32]) -> Vec<(u64, f64)> {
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

/// `(node_id, score, signal_similarity)` de `CALL obrain.cognitive.search`.
fn cognitive_search(
    db: &ObrainDB,
    q: &[f32],
    index_name: &str,
    limit: i64,
    poids: Option<&str>,
) -> Vec<(u64, f64, f64)> {
    let poids = match poids {
        Some(p) => format!("weights: {{{p}}}, "),
        None => String::new(),
    };
    let r = db
        .execute(&format!(
            "CALL obrain.cognitive.search({{query_embedding: {emb}, index_name: '{nom}', \
             {poids}limit: {lim}}}) YIELD node_id, score, signal_similarity \
             RETURN node_id, score, signal_similarity",
            emb = liste_litterale(q),
            nom = index_name,
            poids = poids,
            lim = limit,
        ))
        .expect("CALL obrain.cognitive.search");
    r.rows
        .iter()
        .map(|l| {
            let id = l[0].as_int64().expect("node_id") as u64;
            let score = l[1].as_float64().expect("score");
            let sim = l[2].as_float64().expect("signal_similarity");
            (id, score, sim)
        })
        .collect()
}

// ── 1. Fixture + vérité terrain ──────────────────────────────────────────

#[test]
fn fixture_et_verite_terrain() {
    let (db, nom, ids) = base_avec_index(DIM, N);
    // La requête est EXACTEMENT le vecteur du nœud 0 : distance 0, similarité 1.
    let q = vecteur_unitaire(DIM, 0.0);

    let oracle = oracle_vecteur(&db, &nom, 10, &q);
    assert_eq!(oracle.len(), 10, "l'oracle rend k lignes");
    assert_eq!(
        oracle[0].0, ids[0].0,
        "le nœud 0 est son plus proche voisin"
    );
    assert!(
        (oracle[0].1 - 1.0).abs() < 1e-6,
        "cosinus 1 pour distance 0"
    );

    let got = cognitive_search(&db, &q, &nom, 10, None);
    assert_eq!(got.len(), 10, "cognitive.search rend k lignes");
    assert_eq!(got[0].0, ids[0].0, "le premier rendu est le nœud 0");
    assert!(
        (got[0].2 - 1.0).abs() < 1e-4,
        "signal_similarity 1 pour distance 0 : {}",
        got[0].2
    );
    // Vérité terrain : MÊMES candidats que l'oracle (la parité porte sur
    // l'ensemble et le classement, pas sur l'égalité des scores bornés).
    let ensemble_gql: BTreeSet<u64> = got.iter().map(|(id, _, _)| *id).collect();
    let ensemble_oracle: BTreeSet<u64> = oracle.iter().map(|(id, _)| *id).collect();
    assert_eq!(ensemble_gql, ensemble_oracle, "mêmes top-k candidats");
    // signal_similarity est borné à [0,1] par construction.
    for (_id, _score, sim) in &got {
        assert!((0.0..=1.0).contains(sim), "signal_similarity borné : {sim}");
    }
}

// ── 2. Ablation « similarité seule » : le classement suit l'oracle ───────

#[test]
fn ablation_similarite_seule_suit_l_oracle() {
    let (db, nom, ids) = base_avec_index(DIM, N);
    let q = vecteur_unitaire(DIM, 3.0); // requête = vecteur du nœud 3

    let oracle = oracle_vecteur(&db, &nom, 10, &q);
    let got = cognitive_search(
        &db,
        &q,
        &nom,
        10,
        Some("similarity:1.0, energy:0.0, topology:0.0, synapse:0.0"),
    );
    let classement_gql: Vec<u64> = got.iter().map(|(id, _, _)| *id).collect();
    let classement_oracle: Vec<u64> = oracle.iter().map(|(id, _)| *id).collect();
    assert_eq!(
        classement_gql, classement_oracle,
        "similarité seule : le classement GQL égale l'oracle vectoriel"
    );
    assert_eq!(
        classement_gql[0], ids[3].0,
        "le nœud 3 est premier (distance 0)"
    );
}

// ── 3. Ablation « similarité nulle » : le signal isolé tombe à 0 ─────────

#[test]
fn ablation_similarite_nulle_rend_un_signal_nul() {
    let (db, nom, _ids) = base_avec_index(DIM, N);
    let q = vecteur_unitaire(DIM, 0.0);

    let got = cognitive_search(
        &db,
        &q,
        &nom,
        10,
        Some("similarity:0.0, energy:1.0, topology:0.0, synapse:0.0"),
    );
    for (id, _score, sim) in &got {
        assert!(
            sim.abs() < 1e-6,
            "similarité nulle : signal_similarity nul (nœud {id}), pas un résidu : {sim}"
        );
    }
}

// ── 4. Chronométrage (hors CI, activé par variable d'environnement) ──────

#[test]
fn mesure_search() {
    let Ok(dir) = std::env::var("OBRAIN_MESURE_SEARCH") else {
        eprintln!("CHRONO NON AUTORISE : mesure_search (OBRAIN_MESURE_SEARCH absent)");
        return;
    };
    let sha = std::env::var("OBRAIN_MESURE_SHA").unwrap_or_else(|_| "inconnu".to_string());
    let hote = std::env::var("OBRAIN_MESURE_HOTE").unwrap_or_else(|_| "non declare".to_string());
    let (db, nom, _ids) = base_avec_index(DIM, N);
    let q = vecteur_unitaire(DIM, 0.0);

    // Série « répété » : une base déjà chaude, 200 échantillons.
    let n_rep = 200usize;
    let mut ech: Vec<u128> = Vec::with_capacity(n_rep);
    for _ in 0..n_rep {
        let t = Instant::now();
        let _ = cognitive_search(&db, &q, &nom, 10, None);
        ech.push(t.elapsed().as_nanos());
    }
    let mut trie = ech.clone();
    trie.sort_unstable();
    let p = |frac: f64| trie[((trie.len() as f64) * frac).ceil() as usize - 1];
    let mut lignes = vec![
        "forme\tmode\tn\tmin_ns\tmediane_ns\tp95_ns\tp99_ns\tsha\thote".to_string(),
        format!(
            "gql:cognitive.search(k=10)\trepete\t{n_rep}\t{}\t{}\t{}\t{}\t{sha}\t{hote}",
            trie[0],
            trie[n_rep / 2],
            p(0.95),
            p(0.99),
        ),
        String::new(),
        "forme\tmode\techantillon_ns".to_string(),
    ];
    for x in &ech {
        lignes.push(format!("gql:cognitive.search(k=10)\trepete\t{x}"));
    }
    let chemin = std::path::Path::new(&dir).join("search.tsv");
    std::fs::write(&chemin, lignes.join("\n") + "\n").expect("écriture du TSV");
    eprintln!("MESURE ECRITE : {}", chemin.display());
}
