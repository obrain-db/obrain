//! Bancs des formes GQL cognitives (voir `docs/GQL_FORMES_REFERENCE.md`).
//!
//! Chaque banc fait d'abord **trois choses sans chronomètre** :
//!   1. valider sa fixture — une fixture invalide **échoue** (`assert!`), elle
//!      ne saute jamais ;
//!   2. comparer la voie GQL à la voie Rust équivalente (mêmes colonnes, mêmes
//!      lignes, mêmes limites) ou à un oracle indépendant ;
//!   3. vérifier les bornes documentées.
//!
//! Le **chronométrage** n'a lieu que si `scripts/gql-formes-bench.sh` l'autorise
//! (`OBRAIN_GQL_BENCH_CHRONO=1`) ; l'accès au calcul relève du seul gouverneur et la
//! charge 1 min relevée classe la mesure (exploratoire / comparable). Sans autorisation, aucune durée n'est calculée
//! ni inscrite : le test affiche `CHRONO NON AUTORISE`.
//!
//! Variables lues quand le chrono est autorisé (toutes obligatoires, sinon
//! panique : un temps sans contexte n'est pas un chiffre) :
//! `OBRAIN_GQL_BENCH_SHA`, `_HOTE`, `_FEATURES`, `_CHARGE_AVANT`, `_OUT`.
//!
//! « À froid » = **premier appel après construction** de la base dans le
//! processus (le cache de pages de l'OS n'est pas vidé). « Chaud » = appels
//! répétés après échauffement. Les ouvertures de base sont mesurées à part
//! (`ouverture_froide_chaude`).
//!
//! Features : `cdc,algos` (base) ; `hybrid-search` pour les bancs hybrides.
//!
//! ```bash
//! cargo test -p obrain-engine --features cdc,algos,hybrid-search \
//!   --test gql_formes_bench -- --nocapture --test-threads=1
//! ```
#![cfg(all(feature = "cdc", feature = "algos"))]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::Instant;

use obrain_common::types::{NodeId, Value};
use obrain_engine::ObrainDB;
use obrain_engine::cdc::{ChangeKind, EntityId};
use obrain_engine::cdc_persist::CDC_RELOAD_CAP;
use obrain_engine::database::QueryResult;

// ============================================================================
// Utilitaires : graine, accès aux valeurs, GQL
// ============================================================================

const GRAINE: u64 = 20_261_129;
/// Tailles de fixture (nombre de nœuds `P`).
const TAILLES: [usize; 2] = [200, 2000];

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    /// Flottant dans [0, 1).
    fn unit(&mut self) -> f64 {
        self.next() as f64 / (1u64 << 31) as f64
    }
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Int64(n) => *n,
        autre => panic!("entier attendu, reçu {autre:?}"),
    }
}

fn flt(v: &Value) -> f64 {
    match v {
        Value::Float64(f) => *f,
        autre => panic!("flottant attendu, reçu {autre:?}"),
    }
}

fn chaine(v: &Value) -> String {
    match v {
        Value::String(s) => s.to_string(),
        autre => panic!("chaîne attendue, reçu {autre:?}"),
    }
}

/// `RETURN node` après `YIELD node` rend le nœud **matérialisé** en map
/// (`_id`, `_labels`, propriétés) — mesuré sur ce SHA — et non un entier.
fn id_noeud(v: &Value) -> i64 {
    match v {
        Value::Map(m) => m
            .iter()
            .find(|(k, _)| k.as_str() == "_id")
            .map_or_else(|| panic!("nœud sans _id : {m:?}"), |(_, v)| int(v)),
        autre => int(autre),
    }
}

fn gql(db: &ObrainDB, q: &str) -> QueryResult {
    db.session()
        .execute(q)
        .unwrap_or_else(|e| panic!("GQL refusé : {q}\n  → {e}"))
}

fn colonnes(r: &QueryResult) -> Vec<&str> {
    r.columns.iter().map(String::as_str).collect()
}

// ============================================================================
// Chrono : désactivé sauf autorisation explicite du script de recette
// ============================================================================

fn chrono_autorise() -> bool {
    std::env::var("OBRAIN_GQL_BENCH_CHRONO").as_deref() == Ok("1")
}

fn env_requis(nom: &str) -> String {
    std::env::var(nom).unwrap_or_else(|_| {
        panic!("chrono autorisé mais {nom} absente : un temps sans contexte n'est pas un chiffre")
    })
}

fn echapper(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn ecrire_ligne(ligne: &str) {
    match std::env::var("OBRAIN_GQL_BENCH_OUT") {
        Ok(chemin) => {
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&chemin)
                .unwrap_or_else(|e| panic!("sortie brute {chemin} : {e}"));
            writeln!(f, "{ligne}").expect("écriture de la sortie brute");
        }
        Err(_) => eprintln!("BRUT {ligne}"),
    }
}

/// Une ligne JSON d'échantillons (en ns) avec tout le contexte.
fn emettre(forme: &str, mode: &str, taille: usize, ech: &mut [u128]) {
    ech.sort_unstable();
    let n = ech.len();
    let med = ech[n / 2];
    let p95_idx = ((n as f64 * 0.95).ceil() as usize).max(1) - 1;
    let p95 = ech[p95_idx.min(n - 1)];
    let liste = ech
        .iter()
        .map(u128::to_string)
        .collect::<Vec<_>>()
        .join(",");
    ecrire_ligne(&format!(
        "{{\"type\":\"chrono\",\"forme\":\"{}\",\"mode\":\"{}\",\"taille\":{},\"graine\":{},\
         \"n\":{},\"min_ns\":{},\"mediane_ns\":{},\"p95_ns\":{},\"p95_fiable\":{},\"max_ns\":{},\
         \"sha\":\"{}\",\"hote\":\"{}\",\"features\":\"{}\",\"charge_avant\":\"{}\",\
         \"memoire\":\"non mesuree\",\"echantillons_ns\":[{}]}}",
        echapper(forme),
        mode,
        taille,
        GRAINE,
        n,
        ech[0],
        med,
        p95,
        // Sous 20 échantillons, le rang 95 % est le maximum : p95 non fiable.
        n >= 20,
        ech[n - 1],
        echapper(&env_requis("OBRAIN_GQL_BENCH_SHA")),
        echapper(&env_requis("OBRAIN_GQL_BENCH_HOTE")),
        echapper(&env_requis("OBRAIN_GQL_BENCH_FEATURES")),
        echapper(&env_requis("OBRAIN_GQL_BENCH_CHARGE_AVANT")),
        liste
    ));
}

/// Nombre de constructions neuves du mode « premier appel » : 20 pour que le
/// p95 ne soit plus le maximum (n = 5 donnait p95 = max).
const N_FROID: usize = 20;

/// Mesure froid (`N_FROID` constructions NEUVES de la base via `build`, un appel
/// chacune) puis chaud (10 appels d'échauffement écartés, 200 mesurés sur une
/// base construite une fois). Ne fait **rien** si le chrono n'est pas autorisé.
fn froid_chaud<T>(forme: &str, taille: usize, build: impl Fn() -> T, appel: impl Fn(&T)) {
    if !chrono_autorise() {
        eprintln!("  CHRONO NON AUTORISE : {forme} (taille {taille}) — parité seule");
        return;
    }
    let mut froid = Vec::new();
    for _ in 0..N_FROID {
        let monde = build();
        let t = Instant::now();
        appel(&monde);
        froid.push(t.elapsed().as_nanos());
    }
    emettre(forme, "premier_appel", taille, &mut froid);

    let monde = build();
    for _ in 0..10 {
        appel(&monde);
    }
    let mut chaud = Vec::with_capacity(200);
    for _ in 0..200 {
        let t = Instant::now();
        appel(&monde);
        chaud.push(t.elapsed().as_nanos());
    }
    emettre(forme, "repete", taille, &mut chaud);
}

// ============================================================================
// Fixture « monde » : base substrat avec CDC, graphe T, chaîne CAUSES, claims
// ============================================================================

struct Monde {
    _td: tempfile::TempDir,
    chemin: PathBuf,
    db: ObrainDB,
    taille: usize,
    p: Vec<NodeId>,
    ev: Vec<NodeId>,
    /// (nœud, séquence de valeurs posées sur `x`).
    claims: Vec<(NodeId, Vec<i64>)>,
}

/// Construit le monde et **valide la fixture** : toute incohérence panique.
fn monde(taille: usize) -> Monde {
    let td = tempfile::tempdir().expect("tempdir");
    let chemin = td.path().join("monde");
    let db = ObrainDB::open_substrate(&chemin).expect("open_substrate");
    let mut rng = Lcg(GRAINE ^ taille as u64);

    let p: Vec<NodeId> = (0..taille)
        .map(|i| {
            let n = db.create_node(&["P"]);
            db.set_node_property(n, "i", Value::Int64(i as i64));
            n
        })
        .collect();
    for i in 0..taille {
        for _ in 0..4 {
            let j = rng.below(taille as u64) as usize;
            if j != i {
                db.create_edge(p[i], p[j], "T");
            }
        }
    }
    // Étoile vers p[0] : un nœud de degré élevé et connu.
    for j in 1..20.min(taille) {
        db.create_edge(p[j], p[0], "T");
    }
    // Chaîne causale e0 → e1 → … → e11.
    let ev: Vec<NodeId> = (0..12)
        .map(|i| {
            let n = db.create_node(&["Event"]);
            db.set_node_property(n, "seq", Value::Int64(i));
            n
        })
        .collect();
    for w in ev.windows(2) {
        db.create_edge(w[0], w[1], "CAUSES");
    }
    // Claims : séquences sans deux valeurs consécutives égales.
    let mut claims = Vec::new();
    for _ in 0..20 {
        let n = db.create_node(&["Claim"]);
        // État initial DISTINCT (99 ∉ {0,1,2}), même contrat que le test du
        // dépôt `search_conflicts_concorde_avec_l_oracle_naif` : le moteur ne
        // suit que les événements `Update` (before ET after présents) ; la
        // première écriture d'une clé n'entre pas dans la chaîne. L'oracle sur
        // la séquence seule vaut l'oracle sur [99] ++ séquence, 99 n'y
        // revenant jamais.
        db.set_node_property(n, "x", Value::Int64(99));
        let len = 3 + rng.below(6) as usize;
        let mut v: Vec<i64> = Vec::with_capacity(len);
        for _ in 0..len {
            let mut x = rng.below(3) as i64;
            while v.last() == Some(&x) {
                x = rng.below(3) as i64;
            }
            v.push(x);
        }
        for &x in &v {
            db.set_node_property(n, "x", Value::Int64(x));
        }
        claims.push((n, v));
    }

    // ── Validation explicite de la fixture ──
    assert_eq!(p.len(), taille, "fixture : nombre de nœuds P");
    assert_eq!(ev.len(), 12, "fixture : longueur de la chaîne causale");
    assert!(
        claims.iter().any(|(_, v)| reversals(v) > 0),
        "fixture : au moins un claim doit osciller, sinon l'oracle est vide"
    );
    let n_p = int(&gql(&db, "MATCH (n:P) RETURN count(n) AS c").rows[0][0]);
    assert_eq!(n_p as usize, taille, "fixture : MATCH (n:P) ≠ taille");

    Monde {
        _td: td,
        chemin,
        db,
        taille,
        p,
        ev,
        claims,
    }
}

/// Oracle indépendant : nombre de retours A→B→A (`v[i] == v[i-2]`, `v[i] ≠ v[i-1]`).
fn reversals(v: &[i64]) -> usize {
    (2..v.len())
        .filter(|&i| v[i] == v[i - 2] && v[i] != v[i - 1])
        .count()
}

// ============================================================================
// 1. Catalogue : export brut de obrain.procedures()
// ============================================================================

#[test]
fn procedures_export() {
    let db = ObrainDB::new_in_memory();
    let r = gql(
        &db,
        "CALL obrain.procedures() YIELD name, description, parameters, output_columns \
         RETURN name, description, parameters, output_columns",
    );
    assert_eq!(
        colonnes(&r),
        ["name", "description", "parameters", "output_columns"],
        "colonnes de obrain.procedures()"
    );
    assert!(!r.rows.is_empty(), "le catalogue ne peut pas être vide");
    let noms: BTreeSet<String> = r.rows.iter().map(|l| chaine(&l[0])).collect();
    for attendu in ["obrain.pagerank", "obrain.louvain"] {
        assert!(noms.contains(attendu), "{attendu} absent de {noms:?}");
    }
    // Noms du document hors registre : leur présence ou absence est ENREGISTRÉE,
    // jamais supposée (voir § 1 de la référence).
    for nom in [
        "obrain.hybrid_search",
        "db.index.vector.queryNodes",
        "obrain.spatial.nearest",
        "obrain.spatial.within",
        "obrain.search_delta",
        "obrain.relief",
        "obrain.window_2d",
        "obrain.reachable_count",
        "obrain.decide",
    ] {
        ecrire_ligne(&format!(
            "{{\"type\":\"catalogue\",\"nom\":\"{nom}\",\"liste_par_obrain_procedures\":{}}}",
            noms.contains(nom)
        ));
    }
    for l in &r.rows {
        ecrire_ligne(&format!(
            "{{\"type\":\"procedure\",\"name\":\"{}\",\"parameters\":\"{}\",\"output_columns\":\"{}\"}}",
            echapper(&chaine(&l[0])),
            echapper(&chaine(&l[2])),
            echapper(&chaine(&l[3]))
        ));
    }
}

// ============================================================================
// 2. search_conflicts : oracle indépendant + parité Rust/GQL
// ============================================================================

#[test]
fn conflicts_oracle() {
    for taille in TAILLES {
        let m = monde(taille);
        let attendu: BTreeSet<(u64, String, i64)> = m
            .claims
            .iter()
            .filter(|(_, v)| reversals(v) > 0)
            .map(|(n, v)| (n.0, "x".to_string(), reversals(v) as i64))
            .collect();

        let rust: BTreeSet<(u64, String, i64)> =
            m.db.search_conflicts(0, 1000)
                .expect("search_conflicts")
                .into_iter()
                .map(|r| (r.node_id, r.property, r.reversals as i64))
                .collect();

        let r = gql(
            &m.db,
            "CALL obrain.search_conflicts(0, 1000) YIELD node_id, property, reversals \
             RETURN node_id, property, reversals",
        );
        assert_eq!(colonnes(&r), ["node_id", "property", "reversals"]);
        let g: BTreeSet<(u64, String, i64)> = r
            .rows
            .iter()
            .map(|l| (int(&l[0]) as u64, chaine(&l[1]), int(&l[2])))
            .collect();
        // 1. PARITÉ GQL = Rust : ce que ce banc établit.
        assert_eq!(g, rust, "voie GQL ≠ voie Rust (taille {taille})");

        // 2. ORACLE (assertion STRICTE conservée, évaluée en dernier). Mesuré
        //    ROUGE sur b4f086d7 : le moteur sous-compte (30/39 à 200 nœuds,
        //    18/28 à 2 000), de façon stable entre lectures (`sonde_coherence_cdc`).
        //    Les observations sont émises AVANT l'assertion pour que les
        //    données brutes existent même quand le verdict est rouge.
        let oracle: BTreeMap<u64, i64> = attendu.iter().map(|(n, _, r)| (*n, *r)).collect();
        let total_oracle: i64 = oracle.values().sum();
        let total_vu: i64 = rust.iter().map(|x| x.2).sum();
        ecrire_ligne(&format!(
            "{{\"type\":\"observation\",\"sonde\":\"conflits_vs_oracle\",\"taille\":{taille},\
             \"reversals_oracle\":{total_oracle},\"reversals_vus\":{total_vu},\
             \"manquants\":{},\"noeuds_oracle\":{},\"noeuds_vus\":{}}}",
            total_oracle - total_vu,
            oracle.len(),
            rust.len()
        ));
        eprintln!(
            "  ORACLE conflits t={taille} : {total_vu}/{total_oracle} reversals vus \
             ({} nœuds vus / {} attendus)",
            rust.len(),
            oracle.len()
        );

        // Borne : limit respectée et tri par reversals décroissant.
        let top = gql(
            &m.db,
            "CALL obrain.search_conflicts(0, 2) YIELD node_id, reversals RETURN node_id, reversals",
        );
        assert!(top.rows.len() <= 2, "limit 2 non respectée");
        let rev: Vec<i64> = top.rows.iter().map(|l| int(&l[1])).collect();
        assert!(
            rev.windows(2).all(|w| w[0] >= w[1]),
            "tri décroissant : {rev:?}"
        );

        // Verdict strict (rouge sur ce SHA — propriétaire : lot moteur CDC).
        assert_eq!(rust, attendu, "voie Rust ≠ oracle (taille {taille})");
        assert_eq!(g, attendu, "voie GQL ≠ oracle (taille {taille})");

        froid_chaud(
            "gql:search_conflicts",
            taille,
            || monde(taille),
            |m| {
                gql(
                    &m.db,
                    "CALL obrain.search_conflicts(0, 1000) YIELD node_id RETURN node_id",
                );
            },
        );
        froid_chaud(
            "rust:search_conflicts",
            taille,
            || monde(taille),
            |m| {
                m.db.search_conflicts(0, 1000).expect("rust");
            },
        );
    }
}

// ============================================================================
// 3. search_delta : parité à limit égal, partition nœuds/arêtes, borne CDC
// ============================================================================

fn evt_rust(db: &ObrainDB, nodes: bool, edges: bool, limit: usize) -> Vec<(i64, String, i64)> {
    db.search_delta(0, nodes, edges)
        .expect("search_delta")
        .into_iter()
        .take(limit)
        .map(|e| {
            let id = match e.entity_id {
                EntityId::Node(n) => n.0 as i64,
                EntityId::Edge(x) => x.0 as i64,
            };
            let kind = match e.kind {
                ChangeKind::Create => "create",
                ChangeKind::Update => "update",
                ChangeKind::Delete => "delete",
            };
            (id, kind.to_string(), e.timestamp as i64)
        })
        .collect()
}

fn evt_gql(db: &ObrainDB, nodes: bool, edges: bool, limit: usize) -> Vec<(i64, String, i64)> {
    let r = gql(
        db,
        &format!(
            "CALL obrain.search_delta(0, {nodes}, {edges}, {limit}) YIELD entity_id, kind, timestamp \
             RETURN entity_id, kind, timestamp"
        ),
    );
    assert_eq!(colonnes(&r), ["entity_id", "kind", "timestamp"]);
    r.rows
        .iter()
        .map(|l| (int(&l[0]), chaine(&l[1]), int(&l[2])))
        .collect()
}

#[test]
fn delta_parite() {
    for taille in TAILLES {
        let m = monde(taille);
        let limite = CDC_RELOAD_CAP;
        let tout_rust = evt_rust(&m.db, false, false, limite);
        assert!(
            !tout_rust.is_empty() && tout_rust.len() < limite,
            "fixture : la fenêtre CDC ({}) doit être non vide et sous le plafond {limite}",
            tout_rust.len()
        );
        // Multiensemble : l'ordre n'est pas ce qui est comparé ici.
        let tri = |mut v: Vec<(i64, String, i64)>| {
            v.sort();
            v
        };
        for (nodes, edges) in [(false, false), (true, false), (false, true)] {
            assert_eq!(
                tri(evt_gql(&m.db, nodes, edges, limite)),
                tri(evt_rust(&m.db, nodes, edges, limite)),
                "GQL ≠ Rust pour only_nodes={nodes} only_edges={edges} (taille {taille})"
            );
        }
        let n_nodes = evt_rust(&m.db, true, false, limite).len();
        let n_edges = evt_rust(&m.db, false, true, limite).len();
        assert_eq!(n_nodes + n_edges, tout_rust.len(), "nœuds ⊎ arêtes ≠ tout");
        assert!(
            n_nodes > 0 && n_edges > 0,
            "fixture : il faut des deux sortes"
        );
        // Borne : limit.
        assert_eq!(evt_gql(&m.db, false, false, 5).len(), 5, "limit 5");

        froid_chaud(
            "gql:search_delta(limit=100000)",
            taille,
            || monde(taille),
            |m| {
                gql(
                    &m.db,
                    "CALL obrain.search_delta(0, false, false, 100000) YIELD entity_id RETURN entity_id",
                );
            },
        );
        froid_chaud(
            "rust:search_delta",
            taille,
            || monde(taille),
            |m| {
                m.db.search_delta(0, false, false).expect("rust");
            },
        );
    }
}

// ============================================================================
// 4. search_surprise et relief : parité exacte + bornes
// ============================================================================

#[test]
fn surprise_relief_parite() {
    for taille in TAILLES {
        let m = monde(taille);

        // Surprise. L'ORDRE DES ÉGALITÉS n'est pas déterministe (agrégation
        // `HashMap` puis tri sur |surprise| sans départage — mesuré 29/11 :
        // deux appels permutent des node_id, ex. 209/210) : la parité se
        // compare en ENSEMBLE à limite couvrante ; l'ordre n'est vérifié que
        // par la monotonie de |surprise|. `relief`, lui, départage par node_id.
        let rust = m.db.search_surprise(0, 1_000_000, false).expect("surprise");
        assert!(
            !rust.is_empty(),
            "fixture : aucune surprise sur une fenêtre active"
        );
        let r = gql(
            &m.db,
            "CALL obrain.search_surprise(0, 1000000, false) YIELD node_id, activity, degree, expected, surprise \
             RETURN node_id, activity, degree, expected, surprise",
        );
        assert_eq!(
            colonnes(&r),
            ["node_id", "activity", "degree", "expected", "surprise"]
        );
        let cle = |n: u64, a: u64, d: usize, e: f64, s: f64| (n, a, d, e.to_bits(), s.to_bits());
        let g: BTreeSet<_> = r
            .rows
            .iter()
            .map(|l| {
                cle(
                    int(&l[0]) as u64,
                    int(&l[1]) as u64,
                    int(&l[2]) as usize,
                    flt(&l[3]),
                    flt(&l[4]),
                )
            })
            .collect();
        let ru: BTreeSet<_> = rust
            .iter()
            .map(|s| cle(s.node_id, s.activity, s.degree, s.expected, s.surprise))
            .collect();
        assert_eq!(g, ru, "surprise : GQL ≠ Rust en ensemble (taille {taille})");
        let abs: Vec<f64> = r.rows.iter().map(|l| flt(&l[4]).abs()).collect();
        assert!(
            abs.windows(2).all(|w| w[0] >= w[1]),
            "surprise : |z| doit décroître"
        );
        let top = gql(
            &m.db,
            "CALL obrain.search_surprise(0, 50, false) YIELD node_id RETURN node_id",
        );
        assert!(top.rows.len() <= 50, "surprise : limit 50");
        let egalites = r
            .rows
            .windows(2)
            .filter(|w| flt(&w[0][4]).to_bits() == flt(&w[1][4]).to_bits())
            .count();
        ecrire_ligne(&format!(
            "{{\"type\":\"observation\",\"sonde\":\"surprise_egalites\",\"taille\":{taille},\
             \"lignes\":{},\"egalites_consecutives\":{egalites}}}",
            r.rows.len()
        ));
        // Parité ORDONNÉE ligne à ligne à limit 50 — l'assertion d'origine,
        // conservée. Rouge mesuré sur b4f086d7 : à valeurs |z| égales l'ordre
        // varie d'un appel à l'autre (209/210 permutés ; 202 vs 204, 210 vs
        // 209 lignes aux passages 1 et 2). Verdict évalué après les familles
        // indépendantes de ce test (relief).
        let rust50 = m.db.search_surprise(0, 50, false).expect("surprise 50");
        let g50 = gql(
            &m.db,
            "CALL obrain.search_surprise(0, 50, false) YIELD node_id, activity, degree, expected, surprise \
             RETURN node_id, activity, degree, expected, surprise",
        );
        let ecart_ordre: Option<String> = if g50.rows.len() != rust50.len() {
            Some(format!(
                "{} lignes GQL contre {} Rust",
                g50.rows.len(),
                rust50.len()
            ))
        } else {
            g50.rows
                .iter()
                .zip(&rust50)
                .enumerate()
                .find_map(|(i, (l, s))| {
                    let ok = int(&l[0]) as u64 == s.node_id
                        && int(&l[1]) as u64 == s.activity
                        && int(&l[2]) as usize == s.degree
                        && flt(&l[3]).to_bits() == s.expected.to_bits()
                        && flt(&l[4]).to_bits() == s.surprise.to_bits();
                    (!ok).then(|| {
                        format!(
                            "rang {i} : GQL node {} contre Rust node {}",
                            int(&l[0]),
                            s.node_id
                        )
                    })
                })
        };
        ecrire_ligne(&format!(
            "{{\"type\":\"observation\",\"sonde\":\"surprise_ordre\",\"taille\":{taille},\
             \"ecart\":\"{}\"}}",
            echapper(ecart_ordre.as_deref().unwrap_or("aucun"))
        ));

        // Relief.
        let rust = m.db.search_relief(0, 50).expect("relief");
        assert!(
            !rust.is_empty(),
            "fixture : aucun relief sur une fenêtre active"
        );
        let r = gql(
            &m.db,
            "CALL obrain.relief(0, 50) YIELD node_id, relief, novelty, recency, centrality, conflict \
             RETURN node_id, relief, novelty, recency, centrality, conflict",
        );
        assert_eq!(
            colonnes(&r),
            [
                "node_id",
                "relief",
                "novelty",
                "recency",
                "centrality",
                "conflict"
            ]
        );
        assert_eq!(r.rows.len(), rust.len(), "relief : nombre de lignes");
        for (l, x) in r.rows.iter().zip(&rust) {
            assert_eq!(int(&l[0]) as u64, x.node_id);
            assert_eq!(flt(&l[1]).to_bits(), x.relief.to_bits(), "relief");
            for (i, v) in [x.novelty, x.recency, x.centrality, x.conflict]
                .iter()
                .enumerate()
            {
                assert_eq!(flt(&l[2 + i]).to_bits(), v.to_bits(), "composante {i}");
                assert!((0.0..=1.0).contains(v), "composante {i} hors [0,1] : {v}");
            }
            // θ = (0,35 ; 0,15 ; 0,25 ; 0,25), pénalité sur X : relief ∈ [−0,25 ; 0,75].
            assert!(
                (-0.25 - 1e-12..=0.75 + 1e-12).contains(&x.relief),
                "relief hors [−0,25 ; 0,75] : {}",
                x.relief
            );
            let recompose =
                0.35 * x.novelty + 0.15 * x.recency + 0.25 * x.centrality - 0.25 * x.conflict;
            assert!(
                (recompose - x.relief).abs() < 1e-9,
                "relief ≠ θ·dimensions : {} vs {}",
                x.relief,
                recompose
            );
        }

        // Verdict strict de l'ordre de surprise (rouge sur ce SHA — propriétaire :
        // lot moteur, ex æquo de `search_surprise`).
        assert!(
            ecart_ordre.is_none(),
            "surprise : parité ordonnée GQL/Rust rompue (taille {taille}) : {ecart_ordre:?}"
        );

        froid_chaud(
            "gql:relief(0,50)",
            taille,
            || monde(taille),
            |m| {
                gql(
                    &m.db,
                    "CALL obrain.relief(0, 50) YIELD node_id, relief RETURN node_id, relief",
                );
            },
        );
        froid_chaud(
            "rust:search_relief",
            taille,
            || monde(taille),
            |m| {
                m.db.search_relief(0, 50).expect("rust");
            },
        );
        froid_chaud(
            "gql:search_surprise(0,50)",
            taille,
            || monde(taille),
            |m| {
                gql(
                    &m.db,
                    "CALL obrain.search_surprise(0, 50, false) YIELD node_id RETURN node_id",
                );
            },
        );
    }
}

// ============================================================================
// 5. search_by_role : parité
// ============================================================================

#[test]
fn role_parite() {
    for taille in TAILLES {
        let m = monde(taille);
        let id = m.p[0].0;
        let rust = m.db.search_by_role(id, 10, None).expect("search_by_role");
        assert!(
            !rust.is_empty(),
            "fixture : le nœud d'étoile (degré élevé) doit avoir des jumeaux de rôle"
        );
        let r = gql(
            &m.db,
            &format!(
                "CALL obrain.search_by_role({id}, 10) YIELD node_id, distance RETURN node_id, distance"
            ),
        );
        assert_eq!(colonnes(&r), ["node_id", "distance"]);
        assert_eq!(r.rows.len(), rust.len());
        assert!(r.rows.len() <= 10, "limit 10");
        for (l, x) in r.rows.iter().zip(&rust) {
            assert_eq!(int(&l[0]) as u64, x.node_id);
            assert_eq!(flt(&l[1]).to_bits(), f64::from(x.distance).to_bits());
        }
        froid_chaud(
            "gql:search_by_role",
            taille,
            || monde(taille),
            |m| {
                let id = m.p[0].0;
                gql(
                    &m.db,
                    &format!("CALL obrain.search_by_role({id}, 10) YIELD node_id RETURN node_id"),
                );
            },
        );
    }
}

// ============================================================================
// 6. Causalité : chaîne connue, ordre exact, parité
// ============================================================================

#[test]
fn causalite_chaine() {
    let m = monde(200);
    let e = &m.ev;
    // Effets de e0 : l'ordre de la chaîne e1, e2, e3, … (jamais e0 lui-même).
    let fx = m.db.search_effects(e[0].0, 10, 3).expect("effects");
    let ids: Vec<u64> = fx.iter().map(|r| r.node_id).collect();
    assert!(
        !ids.contains(&e[0].0),
        "la source ne figure pas dans ses effets"
    );
    assert_eq!(
        ids,
        e[1..=ids.len()].iter().map(|n| n.0).collect::<Vec<_>>(),
        "effets(e0) doivent suivre la chaîne dans l'ordre : {ids:?}"
    );
    assert!(ids.len() >= 2, "au moins deux effets pour une chaîne de 12");
    // Causes de e5 : e4, e3, … dans l'ordre inverse.
    let cs = m.db.search_causes(e[5].0, 10, 3).expect("causes");
    let ids: Vec<u64> = cs.iter().map(|r| r.node_id).collect();
    let attendu: Vec<u64> = (0..ids.len()).map(|i| e[4 - i].0).collect();
    assert_eq!(ids, attendu, "causes(e5) : {ids:?}");
    assert!(ids.len() >= 2);

    // Parité GQL (tous les champs, ordre compris).
    for (nom, src, rust) in [
        (
            "search_effects",
            e[0].0,
            m.db.search_effects(e[0].0, 10, 3).unwrap(),
        ),
        (
            "search_causes",
            e[5].0,
            m.db.search_causes(e[5].0, 10, 3).unwrap(),
        ),
    ] {
        let r = gql(
            &m.db,
            &format!(
                "CALL obrain.{nom}({src}, 10, 3) YIELD node_id, level, score RETURN node_id, level, score"
            ),
        );
        assert_eq!(colonnes(&r), ["node_id", "level", "score"]);
        assert_eq!(r.rows.len(), rust.len(), "{nom} : nombre de lignes");
        for (l, x) in r.rows.iter().zip(&rust) {
            assert_eq!(int(&l[0]) as u64, x.node_id);
            assert_eq!(int(&l[1]) as usize, x.level);
            assert_eq!(flt(&l[2]).to_bits(), x.score.to_bits());
        }
    }
    // Borne : limit.
    let r = gql(
        &m.db,
        &format!(
            "CALL obrain.search_effects({}, 1, 3) YIELD node_id RETURN node_id",
            e[0].0
        ),
    );
    assert_eq!(r.rows.len(), 1, "limit 1");

    froid_chaud(
        "gql:search_effects(depth=3)",
        200,
        || monde(200),
        |m| {
            let src = m.ev[0].0;
            gql(
                &m.db,
                &format!("CALL obrain.search_effects({src}, 10, 3) YIELD node_id RETURN node_id"),
            );
        },
    );
}

// ============================================================================
// 7. reachable_count : GQL = Rust = MATCH count(DISTINCT)
// ============================================================================

fn match_distinct(db: &ObrainDB, label: &str, edge: &str, hops: usize) -> i64 {
    let mut motif = String::new();
    for i in 0..=hops {
        if i > 0 {
            write!(motif, "-[:{edge}]->").expect("écriture dans un String");
        }
        let v = if i == hops {
            "d".to_string()
        } else {
            format!("x{i}")
        };
        write!(motif, "({v}:{label})").expect("écriture dans un String");
    }
    int(&gql(db, &format!("MATCH {motif} RETURN count(DISTINCT d) AS n")).rows[0][0])
}

#[test]
fn reachable_oracle_match() {
    for taille in TAILLES {
        let m = monde(taille);
        let oracle: BTreeMap<i64, i64> = (1..=3)
            .map(|h| (h as i64, match_distinct(&m.db, "P", "T", h)))
            .collect();
        assert!(
            oracle.values().all(|&c| c > 0),
            "fixture : portée vide {oracle:?}"
        );

        let r = gql(
            &m.db,
            "CALL obrain.reachable_count('P', 'T', 1, 3) YIELD hop_count, distinct_count \
             RETURN hop_count, distinct_count",
        );
        assert_eq!(colonnes(&r), ["hop_count", "distinct_count"]);
        let g: BTreeMap<i64, i64> = r.rows.iter().map(|l| (int(&l[0]), int(&l[1]))).collect();
        assert_eq!(g, oracle, "positionnelle ≠ MATCH (taille {taille})");

        let r = gql(
            &m.db,
            "CALL obrain.reachable_count({from_label: 'P', edge_type: 'T', min_hops: 1, max_hops: 3}) \
             YIELD hop_count, distinct_count RETURN hop_count, distinct_count",
        );
        let gm: BTreeMap<i64, i64> = r.rows.iter().map(|l| (int(&l[0]), int(&l[1]))).collect();
        assert_eq!(gm, oracle, "forme map ≠ MATCH");

        let rust: BTreeMap<i64, i64> =
            m.db.reachable_count("P", "T", 1, 3)
                .expect("reachable_count")
                .into_iter()
                .map(|x| (x.hop_count as i64, x.distinct_count as i64))
                .collect();
        assert_eq!(rust, oracle, "voie Rust ≠ MATCH");

        // Erreur nommée : min_hops > max_hops.
        let e = m.db.session().execute(
            "CALL obrain.reachable_count('P', 'T', 5, 3) YIELD hop_count RETURN hop_count",
        );
        assert!(e.is_err(), "min_hops > max_hops doit être refusé");

        froid_chaud(
            "gql:reachable_count(1..3)",
            taille,
            || monde(taille),
            |m| {
                gql(
                    &m.db,
                    "CALL obrain.reachable_count('P', 'T', 1, 3) YIELD hop_count, distinct_count RETURN hop_count",
                );
            },
        );
        froid_chaud(
            "match:count_distinct(3 sauts)",
            taille,
            || monde(taille),
            |m| {
                match_distinct(&m.db, "P", "T", 3);
            },
        );
    }
}

// ============================================================================
// 8. Fenêtre 2D : parité avec window_query_2d + oracle d'énergie
// ============================================================================

/// Base fraîche : 3 communautés × 300 nœuds, centralités tirées de la graine.
/// Reconstruite à chaque appel — `froid_chaud` y mesure un VRAI premier appel.
fn base_fenetre() -> (tempfile::TempDir, ObrainDB, BTreeMap<u32, Vec<(u64, u16)>>) {
    let td = tempfile::tempdir().expect("tempdir");
    let db = ObrainDB::open_substrate(td.path().join("kb")).expect("open_substrate");
    let store = db.substrate_handle().expect("base substrat");
    let mut rng = Lcg(GRAINE);
    let mut par_cid: BTreeMap<u32, Vec<(u64, u16)>> = BTreeMap::new();
    for cid in [7u32, 8, 9] {
        for _ in 0..300 {
            let q16 = rng.below(65_536) as u16;
            let node = store.create_node_in_community(&["L"], cid);
            store
                .update_centrality_batch_f32(vec![(node, f32::from(q16) / f32::from(u16::MAX))])
                .expect("centralité");
            par_cid.entry(cid).or_default().push((node.0, q16));
        }
    }
    drop(store);
    (td, db, par_cid)
}

#[test]
fn window_parite() {
    let (_td, db, par_cid) = base_fenetre();
    let store = db.substrate_handle().expect("base substrat");
    assert_eq!(
        par_cid.values().map(Vec::len).sum::<usize>(),
        900,
        "fixture"
    );

    for (cid, c_lo, c_hi) in [(7u32, 0u16, 65535u16), (8, 20000, 40000), (9, 50000, 65535)] {
        let mut rust = db
            .window_query_2d(cid, c_lo, c_hi, 0, u32::MAX)
            .expect("rust");
        rust.sort_unstable();
        let r = gql(
            &db,
            &format!(
                "CALL obrain.window_2d({cid}, {c_lo}, {c_hi}, 0, 4294967295) YIELD node_id RETURN node_id"
            ),
        );
        assert_eq!(colonnes(&r), ["node_id"]);
        let mut g: Vec<u64> = r.rows.iter().map(|l| int(&l[0]) as u64).collect();
        g.sort_unstable();
        assert_eq!(g, rust, "GQL ≠ window_query_2d (cid {cid})");
        // Les bornes de centralité sont des tolérances de quantification Q0.16 :
        // on exige l'inclusion large (aucun faux négatif à une marge d'un pas).
        let attendu_large: BTreeSet<u64> = par_cid[&cid]
            .iter()
            .filter(|(_, q)| *q >= c_lo.saturating_add(1) && *q <= c_hi.saturating_sub(1))
            .map(|(n, _)| *n)
            .collect();
        assert!(
            attendu_large.is_subset(&g.iter().copied().collect()),
            "fenêtre cid {cid} : faux négatifs"
        );
        assert!(!g.is_empty(), "fixture : fenêtre vide pour cid {cid}");
    }

    // Communauté inconnue : vide, sans erreur.
    let r = gql(
        &db,
        "CALL obrain.window_2d(42, 0, 65535, 0, 4294967295) YIELD node_id RETURN node_id",
    );
    assert_eq!(
        r.rows.len(),
        0,
        "communauté inconnue : aucune ligne, sans erreur"
    );
    // Bornes : centralité hors u16 → erreur nommée.
    assert!(
        db.session()
            .execute("CALL obrain.window_2d(7, 0, 70000, 0, 10) YIELD node_id RETURN node_id")
            .is_err()
    );

    // Énergie : trois niveaux, seuil entre les deux derniers.
    let ids: Vec<u64> = par_cid[&7].iter().take(9).map(|(n, _)| *n).collect();
    for (i, n) in ids.iter().enumerate() {
        let e = [0.1f32, 0.5, 0.9][i % 3];
        store.set_node_energy_f32(NodeId(*n), e).expect("énergie");
    }
    let r = gql(
        &db,
        "CALL obrain.window_2d_energy(7, 0, 65535, 0, 4294967295, 20000) YIELD node_id, energy \
         RETURN node_id, energy",
    );
    assert_eq!(colonnes(&r), ["node_id", "energy"]);
    let attendu: BTreeSet<u64> = ids
        .iter()
        .enumerate()
        .filter(|(i, _)| i % 3 == 2)
        .map(|(_, n)| *n)
        .collect();
    let g: BTreeSet<u64> = r.rows.iter().map(|l| int(&l[0]) as u64).collect();
    assert_eq!(
        g, attendu,
        "seuil Q15 20000 : seuls les nœuds à énergie 0,9"
    );
    assert!(
        r.rows
            .iter()
            .all(|l| flt(&l[1]) >= 20000.0 / 32767.0 - 1e-3)
    );

    froid_chaud(
        "gql:window_2d(300/communauté)",
        900,
        base_fenetre,
        |(_, base, _)| {
            gql(
                base,
                "CALL obrain.window_2d(7, 0, 65535, 0, 4294967295) YIELD node_id RETURN node_id",
            );
        },
    );
}

// ============================================================================
// 9. Ouvertures froide / chaude d'une base substrat (CDC rechargé)
// ============================================================================

/// Témoin STRICT, non chronométré : après `close()` puis réouverture, la
/// fenêtre CDC relue doit égaler la fenêtre en mémoire. **Rouge mesuré** sur
/// b4f086d7 : 12 188 en mémoire → 12 176/12 181 relus (2 000 nœuds) ; 1 406 →
/// 1 390 (200 nœuds) ; `drop` seul ou `close()` : même perte. Cause lue :
/// `CdcLog::persist_event` avale l'erreur d'append (`let _ = p.append(event)`,
/// cdc.rs) — hypothèse de lecture, non démontrée. Propriétaire : lot moteur CDC.
#[test]
fn cdc_reouverture_parite() {
    let m = monde(2000);
    let chemin = m.chemin.clone();
    let taille = m.taille;
    let attendu = evt_rust(&m.db, false, false, usize::MAX).len();
    let _td = m._td;
    m.db.close().expect("close");
    drop(m.db);

    let db = ObrainDB::open_substrate(&chemin).expect("réouverture");
    let apres = evt_rust(&db, false, false, usize::MAX).len();
    ecrire_ligne(&format!(
        "{{\"type\":\"observation\",\"sonde\":\"cdc_reouverture\",\"taille\":{taille},\
         \"evenements_avant_close\":{attendu},\"evenements_relus\":{apres},\"perdus\":{}}}",
        attendu as i64 - apres as i64
    ));
    eprintln!("  CDC réouverture t={taille} : {apres}/{attendu} événements relus");
    assert_eq!(apres, attendu, "fenêtre CDC relue ≠ fenêtre en mémoire");
}

/// Ouverture d'une base substrat existante : `open_substrate` puis premier
/// `search_delta` (le CDC est rechargé à la première lecture). Indépendant de
/// l'écart CDC ci-dessus : seule la durée est mesurée. Cache de pages OS non
/// vidé : ce n'est pas un froid disque.
#[test]
fn ouverture_froide_chaude() {
    let m = monde(2000);
    let chemin = m.chemin.clone();
    let taille = m.taille;
    let _td = m._td;
    m.db.close().expect("close");
    drop(m.db);

    // La base se rouvre et répond : fixture valide (pas de parité CDC ici).
    {
        let db = ObrainDB::open_substrate(&chemin).expect("réouverture");
        assert!(
            !evt_gql(&db, false, false, CDC_RELOAD_CAP).is_empty(),
            "fixture : fenêtre CDC vide après réouverture"
        );
    }
    if !chrono_autorise() {
        eprintln!("  CHRONO NON AUTORISE : ouverture_froide_chaude");
        return;
    }
    let mut ouv = Vec::new();
    let mut premier = Vec::new();
    for _ in 0..N_FROID {
        let t = Instant::now();
        let db = ObrainDB::open_substrate(&chemin).expect("open");
        ouv.push(t.elapsed().as_nanos());
        let t = Instant::now();
        gql(
            &db,
            "CALL obrain.search_delta(0, false, false, 100000) YIELD entity_id RETURN entity_id",
        );
        premier.push(t.elapsed().as_nanos());
    }
    emettre(
        "open_substrate(réouverture, cache OS non vidé)",
        "ouverture_repetee",
        taille,
        &mut ouv,
    );
    emettre(
        "gql:search_delta après réouverture",
        "ouverture_repetee",
        taille,
        &mut premier,
    );
}

// ============================================================================
// 10. Spatial : bornes (pas d'oracle exact ; voir la référence § 8)
// ============================================================================

/// SONDE (observation, pas de verdict) : la fenêtre CDC lue juste après une
/// rafale d'écritures est-elle stable ? Écart constaté au premier passage de
/// parité : sous-comptage des reversals, 202 vs 204 lignes de surprise entre
/// deux lectures, 12 événements absents après réouverture. La sonde relit la
/// même grandeur à quatre instants et consigne chaque valeur brute.
#[test]
fn sonde_coherence_cdc() {
    for taille in TAILLES {
        let m = monde(taille);
        let attendu: usize = m.claims.iter().map(|(_, v)| reversals(v)).sum();
        let releve = |db: &ObrainDB| -> [usize; 4] {
            [
                db.search_conflicts(0, 1_000_000)
                    .expect("conflits")
                    .iter()
                    .map(|x| x.reversals)
                    .sum(),
                evt_rust(db, false, false, usize::MAX).len(),
                db.search_surprise(0, 1_000_000, false)
                    .expect("surprise")
                    .len(),
                db.search_relief(0, 1_000_000).expect("relief").len(),
            ]
        };
        let mut obs: Vec<(&str, [usize; 4])> = Vec::new();
        obs.push(("lecture_1", releve(&m.db)));
        obs.push(("lecture_2", releve(&m.db)));
        obs.push(("lecture_3_via_gql_delta", {
            // Une lecture GQL intercalée : change-t-elle les lectures suivantes ?
            let _ = evt_gql(&m.db, false, false, CDC_RELOAD_CAP);
            releve(&m.db)
        }));
        m.db.flush_wal().expect("flush_wal");
        obs.push(("apres_flush_wal", releve(&m.db)));
        std::thread::sleep(std::time::Duration::from_millis(500));
        obs.push(("apres_500ms", releve(&m.db)));
        let chemin = m.chemin.clone();
        let _td = m._td;
        drop(m.db);
        {
            let db = ObrainDB::open_substrate(&chemin).expect("réouverture sans close");
            obs.push(("reouverture_apres_drop", releve(&db)));
            db.close().expect("close");
        }
        {
            let db = ObrainDB::open_substrate(&chemin).expect("réouverture après close");
            obs.push(("reouverture_apres_close", releve(&db)));
            db.close().expect("close");
        }
        for (instant, [rev, evts, surp, rel]) in &obs {
            ecrire_ligne(&format!(
                "{{\"type\":\"observation\",\"sonde\":\"coherence_cdc\",\"taille\":{taille},\
                 \"instant\":\"{instant}\",\"reversals_attendus\":{attendu},\"reversals_vus\":{rev},\
                 \"evenements_vus\":{evts},\"lignes_surprise\":{surp},\"lignes_relief\":{rel}}}"
            ));
            eprintln!(
                "  SONDE t={taille} {instant} : reversals {rev}/{attendu}, événements {evts}, \
                 surprise {surp}, relief {rel}"
            );
        }
    }
}

#[test]
fn spatial_bornes() {
    let build = || {
        let db = ObrainDB::new_in_memory();
        for i in 0..40u32 {
            for j in 0..25u32 {
                let lon = (2_000.0 + f64::from(i)) / 1_000.0;
                let lat = (48_000.0 + f64::from(j)) / 1_000.0;
                db.create_node_with_props(
                    &["Lieu"],
                    [(
                        "pos",
                        Value::List(vec![Value::Float64(lon), Value::Float64(lat)].into()),
                    )],
                );
            }
        }
        db.execute("CREATE INDEX lieux_pos FOR (n:Lieu) ON (n.pos) USING SPATIAL")
            .expect("DDL SPATIAL");
        db
    };
    let db = build();
    let n = int(&gql(&db, "MATCH (n:Lieu) RETURN count(n) AS c").rows[0][0]);
    assert_eq!(n, 1000, "fixture : 40 × 25 points");

    let r = gql(
        &db,
        "CALL obrain.spatial.nearest('lieux_pos', 2.020, 48.012, 5) YIELD node, distance RETURN distance",
    );
    assert_eq!(r.rows.len(), 5, "k = 5");
    let d: Vec<f64> = r.rows.iter().map(|l| flt(&l[0])).collect();
    assert!(
        d.windows(2).all(|w| w[0] <= w[1]),
        "distances croissantes : {d:?}"
    );
    assert!(
        d[0] < 1.0,
        "le point de grille le plus proche est à moins d'un mètre : {d:?}"
    );

    let r = gql(
        &db,
        "CALL obrain.spatial.within('lieux_pos', 2.020, 48.012, 300) YIELD node, distance RETURN distance",
    );
    assert!(!r.rows.is_empty(), "fixture : fenêtre de 300 m vide");
    assert!(
        r.rows.iter().all(|l| flt(&l[0]) <= 300.0),
        "distance > rayon"
    );
    // Erreurs nommées.
    let e = db
        .session()
        .execute("CALL obrain.spatial.nearest('inexistant', 2.0, 48.0, 3) YIELD node RETURN node");
    assert!(e.is_err() && e.err().unwrap().to_string().contains("inexistant"));
    assert!(
        db.session()
            .execute(
                "CALL obrain.spatial.nearest('lieux_pos', 2.0, 95.0, 3) YIELD node RETURN node"
            )
            .is_err()
    );

    froid_chaud("gql:spatial.nearest(k=5)", 1000, build, |db| {
        gql(
            db,
            "CALL obrain.spatial.nearest('lieux_pos', 2.020, 48.012, 5) YIELD node, distance RETURN distance",
        );
    });
}

// ============================================================================
// 11. Hybride : ablations lexical / vectoriel / hybride + recomposition RRF
// ============================================================================

#[cfg(feature = "hybrid-search")]
mod hybride {
    use super::*;

    /// Six documents. Le classement texte et le classement vecteur DIFFÈRENT :
    /// - texte (BM25 « rust graph ») : d0 > d1 (d2…d5 ne contiennent aucun des deux mots) ;
    /// - vecteur (cosinus à [1,0,0]) : d1 (1,0) > d2 (0,994) > d3 (0,707) >
    ///   d4 (0,243) > {d0, d5} (0, ex æquo : leur ordre n'est pas affirmé).
    fn docs() -> (ObrainDB, Vec<NodeId>) {
        let db = ObrainDB::new_in_memory();
        let corpus: [(&str, [f32; 3]); 6] = [
            ("rust graph rust graph rust graph", [0.0, 1.0, 0.0]),
            ("rust", [1.0, 0.0, 0.0]),
            ("python machine learning", [0.9, 0.1, 0.0]),
            ("cuisine italienne", [0.5, 0.5, 0.0]),
            ("jardinage potager", [0.2, 0.8, 0.0]),
            ("astronomie", [0.0, 0.0, 1.0]),
        ];
        let mut ids = Vec::new();
        for (titre, emb) in corpus {
            let n = db.create_node(&["Doc"]);
            db.set_node_property(n, "title", Value::String(titre.into()));
            db.set_node_property(n, "emb", Value::Vector(emb.to_vec().into()));
            ids.push(n);
        }
        db.create_text_index("Doc", "title").expect("index texte");
        db.create_vector_index("Doc", "emb", Some(3), Some("cosine"), None, None)
            .expect("index vectoriel");
        (db, ids)
    }

    fn appel(db: &ObrainDB, texte: &str, vecteur: bool, k: usize) -> Vec<(i64, f64)> {
        let v = if vecteur { ", [1.0, 0.0, 0.0]" } else { "" };
        let r = gql(
            db,
            &format!(
                "CALL obrain.hybrid_search('Doc', 'title', 'emb', '{texte}'{v}, {{k: {k}}}) \
                 YIELD node_id, score RETURN node_id, score"
            ),
        );
        assert_eq!(colonnes(&r), ["node_id", "score"]);
        r.rows.iter().map(|l| (int(&l[0]), flt(&l[1]))).collect()
    }

    fn rust(db: &ObrainDB, texte: &str, vecteur: bool, k: usize) -> Vec<(i64, f64)> {
        let q = [1.0f32, 0.0, 0.0];
        db.hybrid_search(
            "Doc",
            "title",
            "emb",
            texte,
            vecteur.then_some(&q[..]),
            k,
            None,
        )
        .expect("hybrid_search rust")
        .into_iter()
        .map(|(n, s)| (n.0 as i64, s))
        .collect()
    }

    #[test]
    fn hybrid_ablations() {
        let (db, d) = docs();
        let id = |i: usize| d[i].0 as i64;
        let k = 6;

        // Ablation lexicale : seul BM25 contribue (pas de vecteur).
        let texte = appel(&db, "rust graph", false, k);
        assert_eq!(
            texte.first().map(|x| x.0),
            Some(id(0)),
            "texte seul : d0 d'abord {texte:?}"
        );
        assert_eq!(
            texte.get(1).map(|x| x.0),
            Some(id(1)),
            "texte seul : d1 ensuite {texte:?}"
        );

        // Ablation vectorielle : un texte qui ne correspond à rien.
        let vecteur = appel(&db, "zzzqqq", true, k);
        let ordre_v: Vec<i64> = vecteur.iter().map(|x| x.0).collect();
        assert_eq!(
            ordre_v[..4],
            [id(1), id(2), id(3), id(4)],
            "vecteur seul : classement cosinus {ordre_v:?}"
        );

        // Hybride.
        let hybride = appel(&db, "rust graph", true, k);
        let top2: BTreeSet<i64> = hybride.iter().take(2).map(|x| x.0).collect();
        assert_eq!(
            top2,
            BTreeSet::from([id(0), id(1)]),
            "hybride : d0 et d1 en tête {hybride:?}"
        );

        // Recomposition indépendante du RRF (rang 1-based, k = 60) à partir des
        // deux classements d'ablation.
        let mut attendu: BTreeMap<i64, f64> = BTreeMap::new();
        for liste in [&texte, &vecteur] {
            for (rang, (n, _)) in liste.iter().enumerate() {
                *attendu.entry(*n).or_default() += 1.0 / (60.0 + (rang as f64 + 1.0));
            }
        }
        for (n, s) in &hybride {
            let a = attendu[n];
            assert!(
                (a - s).abs() < 1e-9,
                "RRF du nœud {n} : moteur {s} vs recomposition {a}"
            );
        }

        // Parité GQL = Rust, texte, vecteur, hybride (mêmes limites).
        for (t, v) in [
            ("rust graph", false),
            ("zzzqqq", true),
            ("rust graph", true),
        ] {
            let g = appel(&db, t, v, k);
            let r = rust(&db, t, v, k);
            assert_eq!(g.len(), r.len(), "{t}/{v} : nombre de lignes");
            for (a, b) in g.iter().zip(&r) {
                assert_eq!(a.0, b.0, "{t}/{v} : ordre");
                assert_eq!(a.1.to_bits(), b.1.to_bits(), "{t}/{v} : score");
            }
        }

        // Borne : k.
        assert_eq!(appel(&db, "rust graph", true, 2).len(), 2, "k = 2");
        // Erreur nommée : sans index texte.
        let (db2, _) = {
            let db = ObrainDB::new_in_memory();
            let n = db.create_node(&["Doc"]);
            db.set_node_property(n, "title", Value::String("x".into()));
            (db, n)
        };
        let e = db2
            .session()
            .execute("CALL obrain.hybrid_search('Doc', 'title', 'emb', 'x') YIELD node_id RETURN node_id")
            .expect_err("sans index, la procédure doit refuser")
            .to_string();
        assert!(
            e.contains("title"),
            "l'erreur doit nommer l'index attendu : {e}"
        );

        froid_chaud(
            "gql:hybrid_search(texte+vecteur,k=6)",
            6,
            docs,
            |(db, _)| {
                appel(db, "rust graph", true, 6);
            },
        );
        froid_chaud(
            "rust:hybrid_search(texte+vecteur,k=6)",
            6,
            docs,
            |(db, _)| {
                rust(db, "rust graph", true, 6);
            },
        );
    }

    // ─── Rappel vectoriel contre l'oracle exact (cosinus en force brute) ───

    fn cosinus(a: &[f32], b: &[f32]) -> f64 {
        let (mut p, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
        for (x, y) in a.iter().zip(b) {
            p += f64::from(*x) * f64::from(*y);
            na += f64::from(*x).powi(2);
            nb += f64::from(*y).powi(2);
        }
        p / (na.sqrt() * nb.sqrt())
    }

    #[test]
    fn vecteur_recall_oracle() {
        let n: usize = std::env::var("OBRAIN_GQL_BENCH_N")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1000);
        let dim = 16usize;
        let mut rng = Lcg(GRAINE);
        let vecs: Vec<Vec<f32>> = (0..n)
            .map(|_| (0..dim).map(|_| (rng.unit() * 2.0 - 1.0) as f32).collect())
            .collect();
        let build = || {
            let db = ObrainDB::new_in_memory();
            let ids: Vec<NodeId> = vecs
                .iter()
                .map(|v| {
                    let nd = db.create_node(&["V"]);
                    db.set_node_property(nd, "emb", Value::Vector(v.clone().into()));
                    nd
                })
                .collect();
            db.create_named_vector_index(
                "bench_emb",
                "V",
                "emb",
                Some(dim),
                Some("cosine"),
                None,
                None,
            )
            .expect("index nommé");
            (db, ids)
        };
        let (db, ids) = build();
        assert_eq!(ids.len(), n, "fixture");

        let requetes: Vec<Vec<f32>> = (0..20)
            .map(|_| (0..dim).map(|_| (rng.unit() * 2.0 - 1.0) as f32).collect())
            .collect();
        let k = 10usize;
        let mut rappel_total = 0.0;
        for q in &requetes {
            // Oracle : top-k exact par cosinus.
            let mut tous: Vec<(usize, f64)> = vecs
                .iter()
                .enumerate()
                .map(|(i, v)| (i, cosinus(q, v)))
                .collect();
            tous.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            let vrais: BTreeSet<i64> = tous[..k].iter().map(|(i, _)| ids[*i].0 as i64).collect();

            let liste = q
                .iter()
                .map(|x| format!("{x}"))
                .collect::<Vec<_>>()
                .join(", ");
            let r = gql(
                &db,
                &format!(
                    "CALL db.index.vector.queryNodes('bench_emb', {k}, [{liste}]) YIELD node, score \
                     RETURN node, score"
                ),
            );
            assert_eq!(colonnes(&r), ["node", "score"]);
            assert_eq!(r.rows.len(), k, "k lignes attendues");
            let scores: Vec<f64> = r.rows.iter().map(|l| flt(&l[1])).collect();
            assert!(scores.windows(2).all(|w| w[0] >= w[1]), "score décroissant");
            let trouves: BTreeSet<i64> = r.rows.iter().map(|l| id_noeud(&l[0])).collect();
            // Cohérence du score : c'est le cosinus lui-même (pas (1+cos)/2).
            for l in &r.rows {
                let i = ids
                    .iter()
                    .position(|x| x.0 as i64 == id_noeud(&l[0]))
                    .expect("id inconnu");
                assert!(
                    (flt(&l[1]) - cosinus(q, &vecs[i])).abs() < 1e-4,
                    "score ≠ cosinus exact"
                );
            }
            rappel_total += trouves.intersection(&vrais).count() as f64 / k as f64;
        }
        let rappel = rappel_total / requetes.len() as f64;
        // Pas de seuil : le rappel est ENREGISTRÉ, il n'est pas jugé ici.
        eprintln!("  recall@{k} (n={n}, dim={dim}, 20 requêtes) = {rappel:.4}");
        ecrire_ligne(&format!(
            "{{\"type\":\"fidelite\",\"forme\":\"db.index.vector.queryNodes\",\"n\":{n},\"dim\":{dim},\
             \"k\":{k},\"requetes\":20,\"graine\":{GRAINE},\"recall_moyen\":{rappel:.6}}}"
        ));

        // Erreur nommée : index inconnu.
        let e = db
            .session()
            .execute(
                "CALL db.index.vector.queryNodes('inconnu', 3, [1.0, 0.0]) YIELD node RETURN node",
            )
            .expect_err("index inconnu")
            .to_string();
        assert!(e.contains("inconnu"), "l'erreur doit nommer l'index : {e}");

        let q0 = requetes[0].clone();
        froid_chaud("gql:queryNodes(k=10)", n, build, move |(db, _)| {
            let liste = q0
                .iter()
                .map(|x| format!("{x}"))
                .collect::<Vec<_>>()
                .join(", ");
            gql(
                db,
                &format!(
                    "CALL db.index.vector.queryNodes('bench_emb', 10, [{liste}]) YIELD node, score RETURN score"
                ),
            );
        });
    }
}
