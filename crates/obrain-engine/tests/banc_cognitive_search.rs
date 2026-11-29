//! Banc séparé de `obrain.cognitive.search` — vérité terrain, parité d'API et
//! ablations, sans chrono par défaut.
//!
//! Base de référence : `6d70cee8` (`main`, #460 `d78494ea` porte les candidats
//! vectoriels réels via un index NOMMÉ). Ce banc vit sur la branche de suivi
//! `suivi/gql-mesures-composition-recherche`, distincte de la PR #451.
//!
//! Ce que ce banc établit, dans l'ordre (parité AVANT chrono) :
//!   1. la fixture est valide : un index nommé réel, un candidat connu rendu ;
//!   2. **vérité terrain par cosinus EXHAUSTIF** : recalculée côté test depuis
//!      les vecteurs de fixture (produit scalaire d'unitaires), SANS réutiliser
//!      l'index — donc indépendante de `chercher_par_nom` ;
//!   3. **parité d'API** : `cognitive.search` et `db.index.vector.queryNodes`
//!      partagent `chercher_par_nom` (`vector_query_nodes.rs:127` vs
//!      `cognitive_procedures.rs:704`) — on vérifie qu'ils rendent les MÊMES
//!      candidats (ce n'est PAS une vérité terrain, c'est la même source) ;
//!   4. **ablation « similarité seule »** : le CLASSEMENT suit la vérité
//!      terrain (score = similarité, les autres signaux à 0) ;
//!   5. **signal brut vs contribution** : un poids nul ne EFFACE pas
//!      `signal_similarity` (la similarité brute reste), il retire sa
//!      CONTRIBUTION au `score` (`search.rs` : `signal_similarity` = brute
//!      clampée, `score` = somme pondérée).
//!
//! Ablations NON permises par le profil `algos,cognitive,vector-index` (nommées,
//! pas silencieusement sautées) : énergie, topologie et synapse exigent un
//! magasin attaché (`EnergyStore`, `FabricStore`, `SynapseStore`) ; sans
//! `cognitive-engram` / `cognitive-fabric` / `synapse`, ces signaux sont 0 et
//! leurs ablations ne sont pas observables. On n'ablate donc que la similarité.
//!
//! Comportement déclaré AVANT clamp :
//!   - **cosinus négatif** : `signal_similarity = (1 - distance).clamp(0,1)` ;
//!     un cosinus négatif est RENDU 0 (l'oracle exhaustif, lui, le garde négatif).
//!   - **ex æquo** : avec des vecteurs pseudo-aléatoires déterministes, deux
//!     cosinus strictement égaux sont improbables ; en cas d'égalité, le tri
//!     stable préserve l'ordre d'insertion (ordre non spécifié).
//!
//! Chronométrage : **aucun** par défaut. `OBRAIN_MESURE_SEARCH=<dir>` l'active
//! (`mesure_search`) et écrit un TSV (série p50/p95/p99 + échantillons).
//!
//! Profil : `--features algos,cognitive,vector-index`.

#![cfg(all(feature = "algos", feature = "cognitive", feature = "vector-index"))]

use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

use obrain_common::types::{NodeId, Value};
use obrain_engine::ObrainDB;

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

/// **Vérité terrain** : cosinus EXHAUSTIF recalculé depuis les vecteurs de
/// fixture (produit scalaire d'unitaires), `(node_id, cosinus)` trié par cosinus
/// DÉCROISSANT. Indépendant de l'index, donc indépendant de `chercher_par_nom`.
fn verite_terrain(q: &[f32], ids: &[NodeId], d: usize) -> Vec<(u64, f64)> {
    // `ids[i]` porte l'embedding `vecteur_unitaire(d, i)` (ordre de la fixture) :
    // le vrai `NodeId` vient de la fixture, PAS d'un `i as u64` qui supposerait
    // le placement/allocation. Indépendant de l'index ET de l'allocation.
    let mut v: Vec<(u64, f64)> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let emb = vecteur_unitaire(d, i as f32);
            let cos = q
                .iter()
                .zip(&emb)
                .map(|(a, b)| f64::from(a * b))
                .sum::<f64>();
            (id.0, cos)
        })
        .collect();
    v.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    v
}

/// Parité d'API : `(node_id, score)` de `db.index.vector.queryNodes`. C'est la
/// MÊME source d'index que `cognitive.search` — à ne pas prendre pour une vérité
/// terrain, mais pour vérifier que les deux procédures s'accordent.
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

/// cosinus → la similarité bornée `[0,1]` que la procédure expose.
fn borner(cos: f64) -> f64 {
    cos.clamp(0.0, 1.0)
}

// ── 1. Fixture + vérité terrain + parité d'API ───────────────────────────

#[test]
fn fixture_et_verite_terrain() {
    let (db, nom, ids) = base_avec_index(DIM, N);
    // La requête est EXACTEMENT le vecteur du nœud 0 : distance 0, similarité 1.
    let q = vecteur_unitaire(DIM, 0.0);

    // Vérité terrain : cosinus exhaustif, indépendant de l'index.
    let gt = verite_terrain(&q, &ids, DIM);
    assert_eq!(gt[0].0, ids[0].0, "le nœud 0 est son plus proche voisin");
    assert!((gt[0].1 - 1.0).abs() < 1e-6, "cosinus 1 pour distance 0");

    let got = cognitive_search(&db, &q, &nom, 10, None);
    assert_eq!(got.len(), 10, "cognitive.search rend k lignes");

    // Parité d'API : mêmes candidats que `queryNodes` (même `chercher_par_nom`).
    let api = oracle_vecteur(&db, &nom, 10, &q);
    let ensemble_api: BTreeSet<u64> = api.iter().map(|(id, _)| *id).collect();
    let ensemble_gql: BTreeSet<u64> = got.iter().map(|(id, _, _)| *id).collect();
    assert_eq!(ensemble_gql, ensemble_api, "parité d'API : mêmes candidats");

    // Vérité terrain : l'index (donc la procédure) rend bien les top-k exacts.
    let ensemble_gt: BTreeSet<u64> = gt.iter().take(10).map(|(id, _)| *id).collect();
    assert_eq!(
        ensemble_gql, ensemble_gt,
        "mêmes top-k candidats que l'exhaustif"
    );

    // Signal brut : `signal_similarity` == cosinus borné (le cosinus négatif est
    // rendu 0, l'exhaustif le garde négatif — on compare au BORNÉ).
    let gt_par_id: HashMap<u64, f64> = gt.iter().cloned().collect();
    for (id, _score, sim) in &got {
        let attendu = borner(gt_par_id[id]);
        assert!(
            (sim - attendu).abs() < 1e-4,
            "signal_similarity == cosinus borné (nœud {id}) : {sim} vs {attendu}"
        );
    }
}

// ── 2. Ablation « similarité seule » : le classement suit la vérité ─────

#[test]
fn ablation_similarite_seule_suit_la_verite() {
    let (db, nom, ids) = base_avec_index(DIM, N);
    let q = vecteur_unitaire(DIM, 3.0); // requête = vecteur du nœud 3

    let gt = verite_terrain(&q, &ids, DIM);
    let got = cognitive_search(
        &db,
        &q,
        &nom,
        10,
        Some("similarity:1.0, energy:0.0, topology:0.0, synapse:0.0"),
    );
    // Le top-10 est à cosinus POSITIF (le nœud 3 à 1,0 et 9 autres positifs sur
    // ~31 positifs) : le clamp est une opération nulle sur ce classement.
    let classement_gql: Vec<u64> = got.iter().map(|(id, _, _)| *id).collect();
    let classement_gt: Vec<u64> = gt.iter().take(10).map(|(id, _)| *id).collect();
    assert_eq!(
        classement_gql, classement_gt,
        "similarité seule : le classement GQL égale la vérité terrain exhaustive"
    );
    assert_eq!(
        classement_gql[0], ids[3].0,
        "le nœud 3 est premier (distance 0)"
    );
}

// ── 3. Signal brut vs contribution : un poids nul ne l'efface pas ────────

#[test]
fn poids_nul_garde_le_signal_brut_et_retire_la_contribution() {
    let (db, nom, ids) = base_avec_index(DIM, N);
    let q = vecteur_unitaire(DIM, 0.0);
    let gt = verite_terrain(&q, &ids, DIM);
    let gt_par_id: HashMap<u64, f64> = gt.iter().cloned().collect();

    // similarité à 0, énergie à 1 : l'énergie n'a PAS de magasin attaché dans ce
    // profil, donc sa contribution est 0 aussi. Le `score` tombe à 0, mais
    // `signal_similarity` garde la similarité BRUTE (bornée).
    let got = cognitive_search(
        &db,
        &q,
        &nom,
        10,
        Some("similarity:0.0, energy:1.0, topology:0.0, synapse:0.0"),
    );
    for (id, score, sim) in &got {
        let attendu = borner(gt_par_id[id]);
        assert!(
            (sim - attendu).abs() < 1e-4,
            "signal_similarity BRUT conservé malgré le poids nul (nœud {id}) : {sim} vs {attendu}"
        );
        assert!(
            score.abs() < 1e-9,
            "score = contribution : similarité (poids 0) et énergie (sans magasin) contribuent 0 (nœud {id}) : {score}"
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
