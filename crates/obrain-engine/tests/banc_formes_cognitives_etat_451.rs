//! Banc #451 — FORMES COGNITIVES **AVEC ÉTAT**, sur base réelle observée.
//!
//! Ce fichier est un BANC, pas un test de conformité du moteur. Il n'ajoute
//! aucune dépendance cachée (tous les oracles sont pris dans le même processus,
//! sur le même store, par l'API publique) et ne modifie ni le moteur, ni la
//! documentation, ni les scripts de #451.
//!
//! Baseline : `origin/main` = 48e7e345f8a44a4c63faef803463c491d731d74b.
//! Variante : tête #452 = 0fbc41953803c3195efb1cde30684e8aff971786 — un seul
//! test marqué `#[ignore]` (contrat de LECTURE SEULE des trois introspections),
//! activable sur cette tête sans changer une ligne du reste.
//!
//! ## Les quatre formes et leur oracle
//!
//! | forme GQL                                | oracle Rust (même store)                                    |
//! |------------------------------------------|-------------------------------------------------------------|
//! | `CALL obrain.cognitive.spread(...)`      | `activation::spread` + `SynapseActivationSource`            |
//! | `CALL obrain.cognitive.metrics()`        | `EngramMetricsCollector::snapshot()`                        |
//! | `CALL obrain.engrams.list()/inspect(id)` | `EngramStore::list()` / `get(id)`                           |
//! | `CALL obrain.decide({...})`              | `DecisionStore::distribution` = `posterior_beta(k, n)`       |
//!
//! ## Ce que le banc a appris en s'exécutant (CI du 29/11, run 46207637488)
//!
//! `spread` n'est pas bit à bit reproductible : le poids d'une synapse décroît
//! dans le temps (`W(t) = W0 · 2^(-Δt / H)`) et la décroissance est appliquée À
//! LA LECTURE. Relevé au profil debug de la CI : 1,19e-10 relatif entre GQL et
//! l'oracle Rust (cas « lien organique »), ~1,0e-10 après réouverture, 6,8e-12
//! entre deux `spread` consécutifs — soit un Δt de l'ordre de 100 µs pour la
//! demi-vie de 7 jours de la fixture.
//!
//! La borne n'est donc PAS une constante : elle est recalculée à chaque
//! comparaison depuis l'intervalle réellement mesuré et la demi-vie lue dans
//! `SynapseStore::config()`, et refusée si elle dépasse le seuil de
//! discrimination (`ECART_DISCRIMINANT`). Un témoin dédié vérifie que cette borne
//! refuse un poids faux de 1 %, un nœud manquant et un nœud en trop.
//!
//! ## Exécution
//!
//! ```text
//! cargo test -p obrain-engine --features cognitive-full,cognitive-engram \
//!     --test banc_formes_cognitives_etat_451
//! ```
//!
//! Variante #452 (attendue VERTE sur 0fbc4195, ROUGE sur main) :
//!
//! ```text
//! cargo test -p obrain-engine --features cognitive-full,cognitive-engram \
//!     --test banc_formes_cognitives_etat_451 -- --ignored --nocapture
//! ```
//!
//! ## Mesure (ne mesure RIEN sans la variable)
//!
//! ```text
//! OBRAIN_MESURE_FORMES_COGNITIVES=/tmp/banc451 \
//! cargo test --release -p obrain-engine --features cognitive-full,cognitive-engram \
//!     --test banc_formes_cognitives_etat_451 mesure_formes -- --nocapture
//! ```
//!
//! Écrit `formes_cognitives_etat_451.tsv` (forme, n, p50_us, p95_us, p99_us) et
//! `formes_cognitives_etat_451_bruts.tsv` (forme, échantillon, us). Les temps ne
//! se lisent que sur une machine calme (charge < 2) : sous charge, seuls les
//! COMPTES restent valides, pas les durées.

#![cfg(all(
    feature = "cognitive",
    feature = "cognitive-engram",
    feature = "decision",
    feature = "algos"
))]

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use obrain_cognitive::activation::{SpreadConfig, SynapseActivationSource, spread};
use obrain_cognitive::posterior_beta;
use obrain_common::types::{NodeId, Value};
use obrain_engine::ObrainDB;

const ATTENTE: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------
// Outils communs
// ---------------------------------------------------------------------------

/// Attend que la cognition observée ait traité tout ce qui a été publié.
///
/// Chaque forme mesurée plus bas lit l'état APRÈS ce point : sans lui, on
/// mesurerait un store en cours de drainage et les oracles divergeraient au
/// hasard.
fn quiesce(db: &ObrainDB) {
    assert!(
        db.cognitive_quiesce(ATTENTE),
        "quiesce incomplet : publiés={}, dispatchés={}, perdus={}",
        db.cognitive_events_published(),
        db.cognitive_events_dispatched(),
        db.cognitive_events_lost()
    );
    assert_eq!(
        db.cognitive_events_lost(),
        0,
        "aucun événement cognitif perdu"
    );
}

fn ids_etiquetes(session: &obrain_engine::Session, label: &str) -> Vec<NodeId> {
    session
        .execute(&format!("MATCH (n:{label}) RETURN id(n) ORDER BY id(n)"))
        .expect("lecture des identifiants")
        .rows
        .iter()
        .filter_map(|ligne| match ligne.first() {
            Some(Value::Int64(i)) => Some(NodeId(*i as u64)),
            _ => None,
        })
        .collect()
}

fn texte(valeur: &Value) -> String {
    match valeur {
        Value::String(s) => s.to_string(),
        autre => autre.to_string(),
    }
}

fn nombre_synapses(db: &ObrainDB) -> usize {
    db.cognitive_engine()
        .and_then(|e| e.synapse_store())
        .map_or(0, |store| store.len())
}

/// Poids de la synapse apprise entre `a` et `b`, dans un sens ou dans l'autre.
fn poids_synapse(db: &ObrainDB, a: NodeId, b: NodeId) -> Option<f64> {
    let store = db.cognitive_engine()?.synapse_store()?;
    store
        .get_synapse(a, b)
        .or_else(|| store.get_synapse(b, a))
        .map(|s| s.raw_weight())
}

// ---------------------------------------------------------------------------
// Forme 1 — spread, oracle Rust
// ---------------------------------------------------------------------------

fn spread_gql(db: &ObrainDB, graines: &[NodeId], sauts: u32) -> BTreeMap<i64, f64> {
    let liste = graines
        .iter()
        .map(|n| n.0.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let requete = format!(
        "CALL obrain.cognitive.spread([{liste}], {{hops: {sauts}}}) \
         YIELD activated, energy RETURN activated, energy"
    );
    db.session()
        .execute(&requete)
        .unwrap_or_else(|e| panic!("spread GQL `{requete}` : {e}"))
        .rows
        .into_iter()
        .map(|ligne| match ligne.as_slice() {
            [Value::Int64(id), Value::Float64(energie)] => (*id, *energie),
            autre => panic!("ligne de spread inattendue : {autre:?}"),
        })
        .collect()
}

/// Le MÊME calcul, sans passer par GQL : c'est exactement ce qu'exécute
/// `execute_spread` (`cognitive_procedures.rs`), avec la même configuration.
fn spread_oracle(db: &ObrainDB, graines: &[NodeId], sauts: u32) -> BTreeMap<i64, f64> {
    let engine = db.cognitive_engine().expect("moteur cognitif construit");
    let store = engine.synapse_store().expect("store de synapses actif");
    let source = SynapseActivationSource::new(std::sync::Arc::clone(store));
    let config = SpreadConfig::default()
        .with_max_hops(sauts)
        .with_causal_boost(1.0);
    let seeds: Vec<(NodeId, f64)> = graines.iter().map(|&id| (id, 1.0)).collect();
    spread(&seeds, &source, &config)
        .into_iter()
        .map(|(id, energie)| (id.0 as i64, energie))
        .collect()
}

/// Comparaison de cartes d'activation : borne DÉRIVÉE de la fixture, pas une
/// constante choisie à la main.
///
/// Le poids d'une synapse décroît dans le temps — `W(t) = W0 · 2^(-Δt / H)`
/// (`Synapse::weight_at`) — et la décroissance est appliquée À LA LECTURE. Deux
/// lectures séparées de Δt diffèrent donc d'au plus `ln2 · Δt / H` en relatif :
/// c'est une conséquence du modèle, pas du bruit de mesure.
///
/// Relevé sur la CI du 29/11 (run 46207637488, profil debug) : entre GQL et
/// l'oracle Rust, 1,19e-10 relatif sur le cas « lien organique » et ~1,0e-10
/// après réouverture — soit Δt ≈ 100 µs pour une demi-vie de 7 jours. Une borne
/// FIXE serait un pari sur l'ordonnancement : sur un runner préempté, Δt peut
/// atteindre des dizaines de millisecondes et dépasser n'importe quelle constante
/// raisonnable. On MESURE donc Δt autour des deux appels et on borne l'écart par
/// `ln2 · Δt / H`, multiplié par un facteur de sécurité, avec un plancher pour
/// l'arrondi flottant.
///
/// Le seuil de DISCRIMINATION est l'autre moitié du contrat : au-delà de
/// [`ECART_DISCRIMINANT`], la borne n'interdirait plus rien d'utile — le pas de la
/// colonne Q0.16 qui porte le poids vaut `1/65536 ≈ 1,5e-5`, et un poids faux de
/// 1 % est 650 fois plus gros. Si la borne dépasse ce seuil, la comparaison est
/// REFUSÉE : la machine a été trop lente entre les deux lectures pour que le
/// verdict veuille dire quelque chose.
const FACTEUR_SECURITE: f64 = 4.0;
const PLANCHER_RELATIF: f64 = 1e-12;
const ECART_DISCRIMINANT: f64 = 1e-5;

fn ecart_relatif(a: f64, b: f64) -> f64 {
    (a - b).abs() / (1.0 + a.abs().max(b.abs()))
}

/// Borne d'écart admissible pour un intervalle mesuré entre les deux lectures.
///
/// La demi-vie est lue dans la configuration VIVANTE du store
/// (`SynapseStore::config`), pas supposée : changer la fixture change la borne.
fn borne_de_derive(db: &ObrainDB, intervalle: Duration) -> f64 {
    let demi_vie = db
        .cognitive_engine()
        .and_then(|e| e.synapse_store())
        .expect("store de synapses actif")
        .config()
        .default_half_life;
    let derive = std::f64::consts::LN_2 * intervalle.as_secs_f64() / demi_vie.as_secs_f64();
    let borne = (derive * FACTEUR_SECURITE).max(PLANCHER_RELATIF);
    // Profil exact : ce que la machine a réellement laissé s'écouler entre les
    // deux lectures, et la borne qui en découle. Visible avec `--nocapture`.
    println!("borne d'écart : Δt = {intervalle:?}, demi-vie = {demi_vie:?}, borne = {borne:.3e}");
    assert!(
        borne <= ECART_DISCRIMINANT,
        "borne {borne:.3e} > seuil de discrimination {ECART_DISCRIMINANT:.0e} : Δt = {intervalle:?} \
         pour une demi-vie de {demi_vie:?} — la machine a été trop lente entre les deux lectures, \
         la comparaison ne distinguerait plus un poids faux. Relancer."
    );
    borne
}

/// Compare deux cartes : mêmes nœuds ACTIVÉS (égalité stricte des ensembles),
/// puis énergies à la borne près. Rend le premier écart rencontré, sans paniquer,
/// pour que le témoin de discrimination puisse l'interroger directement.
fn ecart_de_carte(
    gauche: &BTreeMap<i64, f64>,
    droite: &BTreeMap<i64, f64>,
    borne: f64,
) -> Result<(), String> {
    if gauche.len() != droite.len() {
        return Err(format!(
            "ensembles de nœuds différents : {gauche:?} contre {droite:?}"
        ));
    }
    for (id, energie) in gauche {
        let Some(reference) = droite.get(id) else {
            return Err(format!(
                "nœud {id} activé à gauche, absent à droite ({droite:?})"
            ));
        };
        let ecart = ecart_relatif(*energie, *reference);
        if ecart > borne {
            return Err(format!(
                "nœud {id} — {energie} contre {reference} : écart relatif {ecart:.3e} > borne {borne:.3e}"
            ));
        }
    }
    Ok(())
}

fn carte_proche(
    gauche: &BTreeMap<i64, f64>,
    droite: &BTreeMap<i64, f64>,
    borne: f64,
    contexte: &str,
) {
    if let Err(ecart) = ecart_de_carte(gauche, droite, borne) {
        panic!("{contexte} : {ecart}");
    }
}

/// Sans aucun lien appris, la propagation ne doit pas sortir des graines.
///
/// Deux nœuds isolés, une instruction `CREATE` chacun : aucune arête, donc
/// aucun couple à co-activer. Si une synapse apparaît malgré tout, c'est un
/// FAIT à reporter (l'observation apprend sans arête) — le message le dit.
#[test]
fn spread_sans_lien_appris_ne_sort_pas_des_graines() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ObrainDB::open_substrate_observed(dir.path().join("base")).expect("ouverture");
    let session = db.session();

    // En mode OBSERVÉ, la co-activation suit les ARÊTES, pas les lots :
    // `config_cognitive_pour` (`database/mod.rs`) force `batch` → `edges`, donc
    // seule une arête co-active ses deux extrémités et un nœud créé seul
    // n'apprend rien. Le quiesce entre les deux CREATE garde le cas vrai même si
    // la configuration revenait à `batch`, où tous les nœuds d'un lot (50 ms)
    // sont appariés deux à deux.
    session.execute("CREATE (:Iso {nom:'a'})").expect("nœud a");
    quiesce(&db);
    session.execute("CREATE (:Iso {nom:'b'})").expect("nœud b");
    quiesce(&db);

    assert_eq!(
        nombre_synapses(&db),
        0,
        "deux nœuds isolés ne doivent produire aucune synapse ; un compte non nul est un FAIT à reporter"
    );

    let ids = ids_etiquetes(&session, "Iso");
    assert_eq!(ids.len(), 2, "deux nœuds Iso");
    let source = ids[0];

    let gql = spread_gql(&db, &[source], 1);
    let oracle = spread_oracle(&db, &[source], 1);

    assert_eq!(
        gql,
        BTreeMap::from([(source.0 as i64, 1.0)]),
        "sans synapse, seul le nœud de départ doit être activé"
    );
    assert_eq!(gql, oracle, "GQL et oracle Rust doivent coïncider");
}

/// Avec un lien appris ORGANIQUEMENT (une arête créée par GQL, apprise par
/// l'observateur), la cible est atteinte et l'énergie suit le poids réellement
/// stocké — pas une constante du banc.
#[test]
fn spread_avec_lien_appris_organique_suit_le_poids_du_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ObrainDB::open_substrate_observed(dir.path().join("base")).expect("ouverture");
    let session = db.session();

    session
        .execute("CREATE (:Lie {nom:'a'})-[:COACT]->(:Lie {nom:'b'})")
        .expect("arête a -> b");
    quiesce(&db);

    let ids = ids_etiquetes(&session, "Lie");
    assert_eq!(ids.len(), 2, "deux nœuds Lie");
    let (a, b) = (ids[0], ids[1]);

    let poids = poids_synapse(&db, a, b).unwrap_or_else(|| {
        panic!(
            "aucune synapse apprise après une arête CREATE : c'est le câblage observé \
             qui est en cause (synapses={}), pas ce banc",
            nombre_synapses(&db)
        )
    });
    assert!(
        poids > 0.0,
        "poids de la synapse apprise = {poids} (attendu > 0)"
    );

    let debut = Instant::now();
    let gql = spread_gql(&db, &[a], 1);
    let oracle = spread_oracle(&db, &[a], 1);
    let borne = borne_de_derive(&db, debut.elapsed());
    carte_proche(&gql, &oracle, borne, "spread avec lien appris organique");

    let energie_b = *gql
        .get(&(b.0 as i64))
        .expect("la cible du lien appris doit être activée");
    assert!(
        (0.0..1.0).contains(&energie_b),
        "énergie propagée sur b = {energie_b} (attendu dans ]0, 1[)"
    );
}

/// `reinforce` est le côté ÉCRITURE de `spread` : il matérialise une synapse
/// que `spread` ne pourrait jamais découvrir depuis une arête nue. Après lui,
/// GQL et oracle Rust rendent la même carte d'activation à la tolérance près.
#[test]
fn spread_apres_reinforce_rejoint_loracle_rust() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ObrainDB::open_substrate_observed(dir.path().join("base")).expect("ouverture");
    let session = db.session();

    // Un nœud par lot (voir le test « sans lien appris ») : la synapse ne doit
    // pas exister avant `reinforce`, sinon le test ne prouverait rien.
    session.execute("CREATE (:Ren {nom:'a'})").expect("nœud a");
    quiesce(&db);
    session.execute("CREATE (:Ren {nom:'b'})").expect("nœud b");
    quiesce(&db);

    let ids = ids_etiquetes(&session, "Ren");
    let (a, b) = (ids[0], ids[1]);

    let avant = nombre_synapses(&db);
    assert_eq!(
        avant, 0,
        "aucune synapse avant reinforce (deux lots séparés)"
    );
    session
        .execute(&format!(
            "CALL obrain.cognitive.reinforce({}, {}, {{amount: 0.7}}) \
             YIELD source, target, amount RETURN source, target, amount",
            a.0, b.0
        ))
        .expect("reinforce GQL");
    quiesce(&db);

    assert!(
        poids_synapse(&db, a, b).is_some(),
        "reinforce doit matérialiser la synapse (avant={avant}, après={})",
        nombre_synapses(&db)
    );

    let debut = Instant::now();
    let gql = spread_gql(&db, &[a], 2);
    let oracle = spread_oracle(&db, &[a], 2);
    let borne = borne_de_derive(&db, debut.elapsed());
    carte_proche(&gql, &oracle, borne, "spread après reinforce");
    assert!(
        gql.contains_key(&(b.0 as i64)),
        "b doit être atteint après renforcement"
    );
}

/// La propagation est une LECTURE : deux appels consécutifs rendent la même
/// carte (à la décroissance temporelle du poids près, voir [`TOLERANCE_RELATIVE`])
/// et ne changent pas le nombre de synapses.
#[test]
fn spread_redonne_la_meme_carte_et_ne_mute_pas_le_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ObrainDB::open_substrate_observed(dir.path().join("base")).expect("ouverture");
    let session = db.session();

    session
        .execute("CREATE (:Det {nom:'a'})-[:COACT]->(:Det {nom:'b'})")
        .expect("arête");
    quiesce(&db);

    let ids = ids_etiquetes(&session, "Det");
    let avant = nombre_synapses(&db);

    let debut = Instant::now();
    let premier = spread_gql(&db, &[ids[0]], 3);
    let second = spread_gql(&db, &[ids[0]], 3);
    let borne = borne_de_derive(&db, debut.elapsed());

    carte_proche(
        &premier,
        &second,
        borne,
        "deux spread consécutifs, même graine",
    );
    assert_eq!(
        nombre_synapses(&db),
        avant,
        "spread ne doit pas créer de synapse"
    );
}

/// Le comparateur n'est pas complaisant — sans ce témoin, une borne généreuse
/// passerait pour une preuve.
///
/// Trois écarts RÉELS doivent être refusés : un poids faux de 1 % (650 fois le pas
/// de la colonne Q0.16), un nœud activé manquant, un nœud activé en trop. Et les
/// cartes réellement produites doivent passer la MÊME borne, dans le même appel.
#[test]
fn le_comparateur_refuse_un_ecart_reel_de_poids_ou_d_ensemble() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ObrainDB::open_substrate_observed(dir.path().join("base")).expect("ouverture");
    let session = db.session();

    session
        .execute("CREATE (:Tem {nom:'a'})-[:COACT]->(:Tem {nom:'b'})")
        .expect("arête a -> b");
    quiesce(&db);

    let ids = ids_etiquetes(&session, "Tem");
    let (a, b) = (ids[0], ids[1]);

    let debut = Instant::now();
    let gql = spread_gql(&db, &[a], 1);
    let oracle = spread_oracle(&db, &[a], 1);
    let borne = borne_de_derive(&db, debut.elapsed());

    assert!(
        ecart_de_carte(&gql, &oracle, borne).is_ok(),
        "les cartes réellement produites passent la borne : {:?}",
        ecart_de_carte(&gql, &oracle, borne)
    );

    // 1 % sur le poids appris : c'est un poids FAUX, pas une dérive d'horloge.
    let mut poids_faux = oracle.clone();
    if let Some(energie) = poids_faux.get_mut(&(b.0 as i64)) {
        *energie *= 1.01;
    }
    assert!(
        ecart_de_carte(&gql, &poids_faux, borne).is_err(),
        "un poids faux de 1 % doit être refusé (borne {borne:.3e})"
    );

    // Un nœud activé manquant : ce n'est plus la même propagation.
    let mut noeud_manquant = oracle.clone();
    noeud_manquant.remove(&(b.0 as i64));
    assert!(
        ecart_de_carte(&gql, &noeud_manquant, borne).is_err(),
        "un nœud activé manquant doit être refusé"
    );

    // Un nœud activé en trop, à énergie faible : le piège du « presque pareil ».
    let mut noeud_en_trop = oracle.clone();
    noeud_en_trop.insert(b.0 as i64 + 1000, 1e-6);
    assert!(
        ecart_de_carte(&gql, &noeud_en_trop, borne).is_err(),
        "un nœud activé en trop doit être refusé"
    );
}

// ---------------------------------------------------------------------------
// Forme 2 — metrics, oracle = snapshot natif
// ---------------------------------------------------------------------------

fn metrics_gql(db: &ObrainDB) -> Vec<(String, Value)> {
    const COLONNES: &str = "engrams_active, engrams_formed, engrams_decayed, \
         engrams_recalled, engrams_crystallized, formations_attempted, \
         recalls_attempted, recalls_successful, recalls_rejected, homeostasis_sweeps, \
         prediction_errors_total, mean_strength, pheromone_entropy, \
         max_pheromone_ratio, immune_fp_rate, immune_detector_count, \
         avg_precision_beta, marks_evaluated, marks_applied, marks_suppressed";
    let requete = format!("CALL obrain.cognitive.metrics() YIELD {COLONNES} RETURN {COLONNES}");
    let resultat = db
        .session()
        .execute(&requete)
        .unwrap_or_else(|e| panic!("metrics GQL : {e}"));
    assert_eq!(resultat.rows.len(), 1, "metrics rend exactement une ligne");
    resultat
        .columns
        .iter()
        .cloned()
        .zip(resultat.rows[0].iter().cloned())
        .collect()
}

fn metrics_oracle(db: &ObrainDB) -> Vec<(String, Value)> {
    let engine = db.cognitive_engine().expect("moteur cognitif");
    let collecteur = engine.engram_metrics().expect("collecteur de métriques");
    let s = collecteur.snapshot();
    vec![
        (
            "engrams_active".to_string(),
            Value::Int64(s.engrams_active as i64),
        ),
        (
            "engrams_formed".to_string(),
            Value::Int64(s.engrams_formed as i64),
        ),
        (
            "engrams_decayed".to_string(),
            Value::Int64(s.engrams_decayed as i64),
        ),
        (
            "engrams_recalled".to_string(),
            Value::Int64(s.engrams_recalled as i64),
        ),
        (
            "engrams_crystallized".to_string(),
            Value::Int64(s.engrams_crystallized as i64),
        ),
        (
            "formations_attempted".to_string(),
            Value::Int64(s.formations_attempted as i64),
        ),
        (
            "recalls_attempted".to_string(),
            Value::Int64(s.recalls_attempted as i64),
        ),
        (
            "recalls_successful".to_string(),
            Value::Int64(s.recalls_successful as i64),
        ),
        (
            "recalls_rejected".to_string(),
            Value::Int64(s.recalls_rejected as i64),
        ),
        (
            "homeostasis_sweeps".to_string(),
            Value::Int64(s.homeostasis_sweeps as i64),
        ),
        (
            "prediction_errors_total".to_string(),
            Value::Int64(s.prediction_errors_total as i64),
        ),
        ("mean_strength".to_string(), Value::Float64(s.mean_strength)),
        (
            "pheromone_entropy".to_string(),
            Value::Float64(s.pheromone_entropy),
        ),
        (
            "max_pheromone_ratio".to_string(),
            Value::Float64(s.max_pheromone_ratio),
        ),
        (
            "immune_fp_rate".to_string(),
            Value::Float64(s.immune_fp_rate),
        ),
        (
            "immune_detector_count".to_string(),
            Value::Int64(s.immune_detector_count as i64),
        ),
        (
            "avg_precision_beta".to_string(),
            Value::Float64(s.avg_precision_beta),
        ),
        (
            "marks_evaluated".to_string(),
            Value::Int64(s.marks_evaluated as i64),
        ),
        (
            "marks_applied".to_string(),
            Value::Int64(s.marks_applied as i64),
        ),
        (
            "marks_suppressed".to_string(),
            Value::Int64(s.marks_suppressed as i64),
        ),
    ]
}

/// `metrics` n'est pas une jauge décorative : c'est EXACTEMENT le snapshot du
/// collecteur natif, champ par champ (les flottants sortent des mêmes bits).
#[test]
fn metrics_est_le_snapshot_natif_exact() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = forme_des_engrammes(dir.path());

    let gql = metrics_gql(&db);
    let oracle = metrics_oracle(&db);
    assert_eq!(
        gql, oracle,
        "metrics GQL doit être le snapshot du collecteur, sans écart"
    );
    let formes = oracle
        .iter()
        .find(|(nom, _)| nom == "engrams_formed")
        .map(|(_, v)| v.clone())
        .expect("colonne engrams_formed");
    assert!(
        matches!(&formes, Value::Int64(n) if *n >= 1),
        "au moins un engramme formé par co-activation, obtenu {formes:?}"
    );
}

/// Sur une base neuve, tous les compteurs sont nuls — et le restent après
/// quiesce. Un compteur non nul sur une base vide signalerait une écriture
/// fantôme du moteur cognitif.
#[test]
fn metrics_sur_base_neuve_est_nul() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ObrainDB::open_substrate_observed(dir.path().join("base")).expect("ouverture");
    quiesce(&db);

    let gql = metrics_gql(&db);
    assert_eq!(gql, metrics_oracle(&db), "métriques nues = snapshot nu");
    for (nom, valeur) in &gql {
        match valeur {
            Value::Int64(n) => assert_eq!(*n, 0, "compteur {nom} non nul sur base neuve"),
            Value::Float64(f) => assert!(
                f.abs() < f64::EPSILON,
                "flottant {nom} non nul sur base neuve : {f}"
            ),
            autre => panic!("type inattendu pour {nom} : {autre:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Forme 3 — engrams.list / engrams.inspect, oracle = store natif
// ---------------------------------------------------------------------------

/// Forme un engramme par co-activation RÉELLE : trois arêtes `COACT` sur trois
/// nœuds, trois passages. C'est le chemin qu'un client emprunte (observateur →
/// bus → pont engram), pas un store fabriqué à la main.
fn forme_des_engrammes(dir: &Path) -> ObrainDB {
    let db = ObrainDB::open_substrate_observed(dir.join("base")).expect("ouverture");
    let session = db.session();

    session
        .execute("CREATE (:Item {nom:'a'}), (:Item {nom:'b'}), (:Item {nom:'c'})")
        .expect("trois nœuds");
    quiesce(&db);

    for passage in 1..=3 {
        for (x, y) in [("a", "b"), ("b", "c"), ("c", "a")] {
            session
                .execute(&format!(
                    "MATCH (n:Item {{nom:'{x}'}}), (m:Item {{nom:'{y}'}}) \
                     CREATE (n)-[:COACT {{r:{passage}}}]->(m)"
                ))
                .expect("arête de co-activation");
        }
        quiesce(&db);
    }
    db
}

#[test]
fn engrams_list_est_le_store_natif_exact() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = forme_des_engrammes(dir.path());

    let natifs = db
        .cognitive_engine()
        .and_then(|e| e.engram_store())
        .expect("store d'engrammes câblé")
        .list();
    let mut attendu = natifs.clone();
    attendu.sort_by_key(|e| e.id.0);
    assert!(
        !attendu.is_empty(),
        "la co-activation doit former au moins un engramme"
    );

    let resultat = db
        .session()
        .execute(
            "CALL obrain.engrams.list() \
             YIELD id, strength, valence, precision, recall_count, horizon, ensemble_size \
             RETURN id, strength, valence, precision, recall_count, horizon, ensemble_size",
        )
        .expect("CALL obrain.engrams.list");

    assert_eq!(
        resultat.columns,
        vec![
            "id",
            "strength",
            "valence",
            "precision",
            "recall_count",
            "horizon",
            "ensemble_size"
        ],
        "colonnes de list"
    );
    assert_eq!(
        resultat.rows.len(),
        attendu.len(),
        "list rend exactement le nombre d'engrammes du store natif"
    );

    for (ligne, engram) in resultat.rows.iter().zip(attendu.iter()) {
        assert_eq!(ligne[0], Value::Int64(engram.id.0 as i64), "id");
        assert_eq!(ligne[1], Value::Float64(engram.strength), "strength");
        assert_eq!(ligne[2], Value::Float64(engram.valence), "valence");
        assert_eq!(ligne[3], Value::Float64(engram.precision), "precision");
        assert_eq!(
            ligne[4],
            Value::Int64(engram.recall_count as i64),
            "recall_count"
        );
        assert_eq!(
            texte(&ligne[5]),
            engram.horizon.to_string(),
            "horizon de l'engramme {}",
            engram.id.0
        );
        assert_eq!(
            ligne[6],
            Value::Int64(engram.ensemble.len() as i64),
            "ensemble_size"
        );
    }
}

#[test]
fn engrams_inspect_est_le_detail_natif_exact() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = forme_des_engrammes(dir.path());

    // L'identifiant vient de la requête elle-même : pas d'id codé en dur.
    let liste = db
        .session()
        .execute("CALL obrain.engrams.list() YIELD id RETURN id")
        .expect("CALL obrain.engrams.list");
    let Some(Value::Int64(id)) = liste.rows.first().and_then(|l| l.first()) else {
        panic!("id Int64 attendu de list, obtenu {:?}", liste.rows.first());
    };
    let id = *id;

    let natif = db
        .cognitive_engine()
        .and_then(|e| e.engram_store())
        .expect("store d'engrammes câblé")
        .get(obrain_cognitive::EngramId(id as u64))
        .unwrap_or_else(|| {
            panic!("l'engramme {id} listé par GQL doit exister dans le store natif")
        });

    let insp = db
        .session()
        .execute(&format!(
            "CALL obrain.engrams.inspect({id}) \
             YIELD id, strength, valence, precision, recall_count, horizon, ensemble_size, \
                   ensemble, recall_history_count, source_episodes, spectral_dim, \
                   fsrs_stability, fsrs_difficulty \
             RETURN id, strength, valence, precision, recall_count, horizon, ensemble_size, \
                   ensemble, recall_history_count, source_episodes, spectral_dim, \
                   fsrs_stability, fsrs_difficulty"
        ))
        .expect("CALL obrain.engrams.inspect");

    assert_eq!(
        insp.row_count(),
        1,
        "inspect rend une ligne pour un id connu"
    );
    let ligne = &insp.rows[0];

    assert_eq!(ligne[0], Value::Int64(natif.id.0 as i64), "id");
    assert_eq!(ligne[1], Value::Float64(natif.strength), "strength");
    assert_eq!(ligne[2], Value::Float64(natif.valence), "valence");
    assert_eq!(ligne[3], Value::Float64(natif.precision), "precision");
    assert_eq!(
        ligne[4],
        Value::Int64(natif.recall_count as i64),
        "recall_count"
    );
    assert_eq!(texte(&ligne[5]), natif.horizon.to_string(), "horizon");
    assert_eq!(
        ligne[6],
        Value::Int64(natif.ensemble.len() as i64),
        "ensemble_size"
    );

    // `ensemble` est un TEXTE au formatage stable (`id:poids` à 3 décimales) :
    // on le reconstruit depuis le store natif au lieu de le comparer à la main.
    let ensemble_attendu = natif
        .ensemble
        .iter()
        .map(|(nid, poids)| format!("{}:{:.3}", nid.0, poids))
        .collect::<Vec<_>>()
        .join(", ");
    assert_eq!(texte(&ligne[7]), ensemble_attendu, "ensemble");
    assert_eq!(
        ligne[8],
        Value::Int64(natif.recall_history.len() as i64),
        "recall_history_count"
    );
    let episodes_attendus = natif
        .source_episodes
        .iter()
        .map(|ep| ep.0.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    assert_eq!(texte(&ligne[9]), episodes_attendus, "source_episodes");
    assert_eq!(
        ligne[10],
        Value::Int64(natif.spectral_signature.len() as i64),
        "spectral_dim"
    );
    assert_eq!(
        ligne[11],
        Value::Float64(natif.fsrs_state.stability),
        "fsrs_stability"
    );
    assert_eq!(
        ligne[12],
        Value::Float64(natif.fsrs_state.difficulty),
        "fsrs_difficulty"
    );
}

/// Un identifiant inconnu rend ZÉRO ligne (contrat documenté), pas une erreur et
/// pas une ligne vide : la distinction compte pour un client qui chaîne.
#[test]
fn engrams_inspect_id_inconnu_rend_zero_ligne() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = forme_des_engrammes(dir.path());

    let inconnu = db
        .cognitive_engine()
        .and_then(|e| e.engram_store())
        .expect("store d'engrammes câblé")
        .list()
        .iter()
        .map(|e| e.id.0 as i64)
        .max()
        .unwrap_or(0)
        + 1000;

    let resultat = db
        .session()
        .execute(&format!(
            "CALL obrain.engrams.inspect({inconnu}) YIELD id RETURN id"
        ))
        .expect("inspect doit RÉPONDRE pour un id inconnu, pas échouer");
    assert_eq!(
        resultat.rows.len(),
        0,
        "un id inconnu rend zéro ligne (obtenu {:?})",
        resultat.rows
    );
    assert_eq!(
        resultat.columns,
        vec!["id".to_string()],
        "colonnes conservées"
    );
}

// ---------------------------------------------------------------------------
// Forme 4 — decide, oracle = posterior_beta / distribution
// ---------------------------------------------------------------------------

fn decide_gql(db: &ObrainDB, question: &str, options: &[&str]) -> Vec<(i64, String, f64)> {
    let liste = options
        .iter()
        .map(|o| format!("'{o}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let requete = format!(
        "CALL obrain.decide({{question: '{question}', options: [{liste}]}}) \
         YIELD node_id, decision, confidence RETURN node_id, decision, confidence"
    );
    db.session()
        .execute(&requete)
        .unwrap_or_else(|e| panic!("decide GQL `{requete}` : {e}"))
        .rows
        .into_iter()
        .map(|ligne| match ligne.as_slice() {
            [Value::Int64(id), option, Value::Float64(confiance)] => {
                (*id, texte(option), *confiance)
            }
            autre => panic!("ligne de decide inattendue : {autre:?}"),
        })
        .collect()
}

/// Le MÊME calcul, sans GQL : `distribution` du registre natif, option par
/// option, plus le `node_id` que la procédure doit rendre.
fn decide_oracle(db: &ObrainDB, question: &str, options: &[&str]) -> Vec<(i64, String, f64)> {
    let registre = db
        .cognitive_engine()
        .expect("moteur cognitif")
        .decision_store()
        .expect("registre de décision câblé (feature `decision`)");
    let opts: Vec<String> = options.iter().map(|o| (*o).to_string()).collect();
    let distribution = registre.distribution(question, &opts);
    opts.iter()
        .enumerate()
        .map(|(i, option)| {
            let node_id = registre
                .option_node_id(question, option)
                .or_else(|| registre.decision_node_id(question))
                .unwrap_or(NodeId(0));
            (node_id.0 as i64, option.clone(), distribution[i])
        })
        .collect()
}

/// Sans aucune preuve : prior uniforme Beta(1,1) = 0.5 par option, et aucun
/// nœud — c'est `posterior_beta(0, 0)`, pas une valeur « par défaut » du banc.
#[test]
fn decide_sans_preuve_est_le_prior_uniforme() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ObrainDB::open_substrate_observed(dir.path().join("base")).expect("ouverture");
    quiesce(&db);

    let options = ["billing", "technique"];
    let gql = decide_gql(&db, "triage.departement", &options);

    assert_eq!(gql.len(), options.len(), "une ligne par option");
    for (id, option, confiance) in &gql {
        assert_eq!(*id, 0, "aucun nœud de décision avant enregistrement");
        assert!(
            options.contains(&option.as_str()),
            "option inattendue {option}"
        );
        // Égalité EXACTE attendue (même expression, mêmes bits) : on compare
        // par différence nulle plutôt que par `==`, que clippy interdit sur
        // les flottants (pedantic, `-D warnings`).
        assert!(
            (*confiance - posterior_beta(0, 0)).abs() < f64::EPSILON,
            "confiance de {option} sans preuve : {confiance} (attendu Beta(1,1) = 0.5)"
        );
    }
    assert_eq!(gql, decide_oracle(&db, "triage.departement", &options));
}

/// Après des issues réelles, `decide` suit le postérieur Beta des comptes
/// persistés : 2 succès sur 3 essais → 3/5. L'oracle est double — la
/// distribution du registre ET `posterior_beta(k, n)` relu des comptes.
#[test]
fn decide_apres_settle_suit_le_posterieur_beta() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ObrainDB::open_substrate_observed(dir.path().join("base")).expect("ouverture");
    let session = db.session();
    let question = "triage.departement";
    let options = ["billing", "technique"];

    for (option, succes) in [("billing", true), ("billing", true), ("billing", false)] {
        session
            .execute(&format!(
                "CALL obrain.settle({{question: '{question}', option: '{option}', \
                  success: {succes}, options: ['billing', 'technique']}}) \
                 YIELD question, option, success RETURN question, option, success"
            ))
            .unwrap_or_else(|e| panic!("settle GQL ({option}, {succes}) : {e}"));
    }
    quiesce(&db);

    let registre = db
        .cognitive_engine()
        .expect("moteur cognitif")
        .decision_store()
        .expect("registre de décision câblé");

    let comptes = registre
        .option_counts(question, "billing")
        .expect("billing enregistré par settle");
    assert_eq!((comptes.k, comptes.n), (2, 3), "2 succès sur 3 essais");

    let gql = decide_gql(&db, question, &options);
    assert_eq!(
        gql,
        decide_oracle(&db, question, &options),
        "GQL == registre"
    );

    let confiance_billing = gql
        .iter()
        .find(|(_, option, _)| option == "billing")
        .map(|(_, _, c)| *c)
        .expect("ligne billing");
    assert!(
        (confiance_billing - posterior_beta(comptes.k, comptes.n)).abs() < f64::EPSILON,
        "postérieur attendu (k={}, n={}) : {confiance_billing}",
        comptes.k,
        comptes.n
    );
    assert!(
        (confiance_billing - 0.6).abs() < 1e-12,
        "3/5 = 0.6, obtenu {confiance_billing}"
    );

    let confiance_technique = gql
        .iter()
        .find(|(_, option, _)| option == "technique")
        .map(|(_, _, c)| *c)
        .expect("ligne technique");
    assert!(
        (confiance_technique - posterior_beta(0, 0)).abs() < f64::EPSILON,
        "une option sans essai garde le prior : {confiance_technique}"
    );

    for (id, option, _) in &gql {
        let attendu = registre
            .option_node_id(question, option)
            .map_or(0, |n| n.0 as i64);
        assert_eq!(*id, attendu, "node_id de l'option {option}");
    }
}

// ---------------------------------------------------------------------------
// Négatifs — refus francs, jamais un silence
// ---------------------------------------------------------------------------

fn doit_echouer(db: &ObrainDB, requete: &str) {
    match db.session().execute(requete) {
        Ok(resultat) => panic!(
            "`{requete}` devait échouer, il a réussi ({} ligne(s))",
            resultat.rows.len()
        ),
        Err(erreur) => {
            let message = erreur.to_string();
            assert!(
                !message.is_empty(),
                "`{requete}` échoue sans message : un refus muet n'est pas un refus"
            );
            println!("négatif : {requete}\n           → {message}");
        }
    }
}

#[test]
fn negatifs_des_formes_cognitives() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = forme_des_engrammes(dir.path());

    // spread : liste vide, type non entier, arité.
    doit_echouer(
        &db,
        "CALL obrain.cognitive.spread([], {hops: 1}) YIELD activated RETURN activated",
    );
    doit_echouer(
        &db,
        "CALL obrain.cognitive.spread([1, 'texte'], {hops: 1}) YIELD activated RETURN activated",
    );
    doit_echouer(
        &db,
        "CALL obrain.cognitive.spread() YIELD activated RETURN activated",
    );

    // engrams.inspect : arité et type.
    doit_echouer(&db, "CALL obrain.engrams.inspect() YIELD id RETURN id");
    doit_echouer(
        &db,
        "CALL obrain.engrams.inspect('texte') YIELD id RETURN id",
    );

    // decide : options absentes, options vides.
    doit_echouer(
        &db,
        "CALL obrain.decide({question: 'sans.options'}) YIELD decision RETURN decision",
    );
    doit_echouer(
        &db,
        "CALL obrain.decide({question: 'options.vides', options: []}) \
         YIELD decision RETURN decision",
    );
}

/// Une procédure qui n'existe pas doit ÉCHOUER, jamais rendre une colonne NULL
/// (même règle que « fonction inconnue = erreur », appliquée aux `CALL`).
#[test]
fn procedure_inconnue_echoue_au_lieu_de_rendre_null() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ObrainDB::open_substrate_observed(dir.path().join("base")).expect("ouverture");
    doit_echouer(
        &db,
        "CALL obrain.cognitive.procedure_inconnue(1) YIELD x RETURN x",
    );
}

/// En session `open_read_only`, les procédures qui ÉCRIVENT sont refusées —
/// `reinforce` (synapse) et `engrams.forget` (effacement RGPD) restent hors de
/// `PROCEDURES_DE_LECTURE`, et c'est ce qui les protège.
#[test]
fn lecture_seule_refuse_les_formes_qui_ecrivent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let chemin = dir.path().join("base");
    {
        let db = forme_des_engrammes(dir.path());
        db.close().expect("fermeture du producteur");
    }

    let lecture = ObrainDB::open_read_only(&chemin).expect("ouverture en lecture seule");
    doit_echouer(
        &lecture,
        "CALL obrain.cognitive.reinforce(1, 2, {amount: 0.3}) \
         YIELD source, target, amount RETURN source, target, amount",
    );
    doit_echouer(
        &lecture,
        "CALL obrain.engrams.forget(1) YIELD id, status RETURN id, status",
    );
    lecture.close().expect("fermeture du lecteur");
}

// ---------------------------------------------------------------------------
// Réouverture — ce que la fermeture scelle, ce qu'elle perd
// ---------------------------------------------------------------------------

fn etat_natif(db: &ObrainDB) -> (usize, usize, usize) {
    let engine = db.cognitive_engine().expect("moteur cognitif");
    let synapses = engine.synapse_store().map_or(0, |s| s.len());
    let engrammes = engine.engram_store().map_or(0, |s| s.list().len());
    let decisions = engine.decision_store().map_or(0, |registre| {
        usize::from(registre.decision_node_id("triage.departement").is_some())
    });
    (synapses, engrammes, decisions)
}

/// Fermer puis rouvrir : chaque forme doit rester ÉGALE à son oracle sur le
/// store rouvert. Le banc mesure aussi, et affiche, ce que la fermeture a
/// réellement conservé (synapses, engrammes, décisions) : c'est un fait
/// observé, pas une promesse du banc.
#[test]
fn reouverture_garde_la_parite_avec_le_store_natif() {
    let dir = tempfile::tempdir().expect("tempdir");
    let chemin = dir.path().join("base");
    let fait = {
        let db = forme_des_engrammes(dir.path());
        let session = db.session();

        // Une synapse explicitement renforcée et une décision tranchée, en plus
        // des engrammes déjà formés par co-activation.
        let ids = ids_etiquetes(&session, "Item");
        session
            .execute(&format!(
                "CALL obrain.cognitive.reinforce({}, {}, {{amount: 0.5}}) \
                 YIELD source RETURN source",
                ids[0].0, ids[1].0
            ))
            .expect("reinforce avant fermeture");
        session
            .execute(
                "CALL obrain.settle({question: 'triage.departement', option: 'billing', \
                  success: true, options: ['billing', 'technique']}) \
                 YIELD question RETURN question",
            )
            .expect("settle avant fermeture");
        quiesce(&db);

        let fait = etat_natif(&db);
        println!(
            "avant fermeture : synapses={}, engrammes={}, décisions={}",
            fait.0, fait.1, fait.2
        );

        db.close().expect("fermeture");
        fait
    };

    let db = ObrainDB::open_substrate_observed(&chemin).expect("réouverture observée");
    quiesce(&db);

    let apres = etat_natif(&db);
    println!(
        "après réouverture : synapses={}, engrammes={}, décisions={} \
         (avant : {}/{}/{})",
        apres.0, apres.1, apres.2, fait.0, fait.1, fait.2
    );

    // 1. metrics : toujours le snapshot natif, quel qu'il soit.
    assert_eq!(
        metrics_gql(&db),
        metrics_oracle(&db),
        "metrics après réouverture"
    );

    // 2. engrams.list : toujours exactement le store natif.
    let session = db.session();
    let liste = session
        .execute("CALL obrain.engrams.list() YIELD id RETURN id")
        .expect("CALL list après réouverture");
    let natifs = db
        .cognitive_engine()
        .and_then(|e| e.engram_store())
        .map_or(0, |s| s.list().len());
    assert_eq!(
        liste.rows.len(),
        natifs,
        "list après réouverture = store natif ({natifs})"
    );

    // 3. decide : toujours le registre natif (comptes relus ou prior).
    let options = ["billing", "technique"];
    assert_eq!(
        decide_gql(&db, "triage.departement", &options),
        decide_oracle(&db, "triage.departement", &options),
        "decide après réouverture"
    );

    // 4. spread : égalité GQL/oracle sur le store rouvert. Et SI la synapse a
    //    survécu, la cible doit être atteinte — implication vérifiée, pas
    //    supposée.
    let ids = ids_etiquetes(&session, "Item");
    if ids.len() >= 2 {
        let debut = Instant::now();
        let gql = spread_gql(&db, &[ids[0]], 1);
        let oracle = spread_oracle(&db, &[ids[0]], 1);
        let borne = borne_de_derive(&db, debut.elapsed());
        carte_proche(&gql, &oracle, borne, "spread après réouverture");
        if poids_synapse(&db, ids[0], ids[1]).is_some() {
            assert!(
                gql.contains_key(&(ids[1].0 as i64)),
                "la synapse a survécu : la cible doit être activée (carte={gql:?})"
            );
        }
    }

    db.close().expect("fermeture finale");
}

// ---------------------------------------------------------------------------
// Variante #452 — contrat de LECTURE SEULE des trois introspections
// ---------------------------------------------------------------------------

fn empreinte(base: &Path) -> BTreeMap<std::ffi::OsString, Vec<u8>> {
    std::fs::read_dir(base)
        .expect("lister la base")
        .map(|entree| {
            let entree = entree.expect("entrée du répertoire");
            (
                entree.file_name(),
                std::fs::read(entree.path()).expect("lire un fichier de la base"),
            )
        })
        .collect()
}

/// Sur la tête #452 (0fbc4195), `engrams.list`, `engrams.inspect` et
/// `cognitive.metrics` sont déclarées comme LECTURES : elles doivent réussir en
/// session `open_read_only` ET ne changer aucun octet de la base.
///
/// Sur `origin/main` (48e7e345) ces trois noms ne sont pas dans
/// `PROCEDURES_DE_LECTURE` : la session les refuse avec `Transaction(ReadOnly)`.
/// Le test est donc `#[ignore]` — il s'active sur la tête #452, pas sur la
/// baseline. Aucune autre ligne du fichier n'en dépend.
#[test]
#[ignore = "variante #452 : contrat de lecture seule, à activer sur 0fbc4195"]
fn variante_452_lecture_seule_des_trois_introspections() {
    let dir = tempfile::tempdir().expect("tempdir");
    let chemin = dir.path().join("base");
    {
        let db = forme_des_engrammes(dir.path());
        db.close().expect("fermeture du producteur");
    }

    let avant = empreinte(&chemin);
    let lecture = ObrainDB::open_read_only(&chemin).expect("ouverture en lecture seule");
    let session = lecture.session();

    let liste = session
        .execute("CALL obrain.engrams.list() YIELD id RETURN id")
        .expect("list en lecture seule");
    // La persistance des engrammes n'est PAS le sujet de ce test : on inspecte
    // l'id listé s'il existe, sinon un id délibérément inconnu (qui doit
    // répondre zéro ligne, jamais échouer).
    let id = match liste.rows.first().and_then(|l| l.first()) {
        Some(Value::Int64(i)) => *i,
        _ => 1,
    };
    session
        .execute(&format!(
            "CALL obrain.engrams.inspect({id}) YIELD id RETURN id"
        ))
        .expect("inspect en lecture seule");
    let metrics = session
        .execute("CALL obrain.cognitive.metrics() YIELD engrams_active RETURN engrams_active")
        .expect("metrics en lecture seule");
    assert_eq!(metrics.rows.len(), 1, "metrics rend une ligne");
    assert_eq!(
        metrics_gql(&lecture),
        metrics_oracle(&lecture),
        "metrics en lecture seule = snapshot natif"
    );

    lecture.close().expect("fermeture du lecteur");
    drop(lecture);

    assert_eq!(
        avant,
        empreinte(&chemin),
        "la lecture seule ne doit modifier ni créer aucun fichier de la base"
    );
}

// ---------------------------------------------------------------------------
// Mesure — p50/p95/p99 + bruts par forme, JAMAIS sans la variable
// ---------------------------------------------------------------------------

const ECHAUFFEMENT: usize = 20;
const MESURES: usize = 100;

fn quantile(trie: &[u128], q: f64) -> u128 {
    if trie.is_empty() {
        return 0;
    }
    let index = (((trie.len() as f64) - 1.0) * q).round() as usize;
    trie[index]
}

fn mesurer(
    nom: &str,
    mut forme: impl FnMut(),
    synthese: &mut std::fs::File,
    bruts: &mut std::fs::File,
) {
    for _ in 0..ECHAUFFEMENT {
        forme();
    }
    let mut durees = Vec::with_capacity(MESURES);
    for echantillon in 0..MESURES {
        let debut = Instant::now();
        forme();
        let us = debut.elapsed().as_micros();
        writeln!(bruts, "{nom}\t{echantillon}\t{us}").expect("écriture des bruts");
        durees.push(us);
    }
    durees.sort_unstable();
    writeln!(
        synthese,
        "{nom}\t{}\t{}\t{}\t{}",
        durees.len(),
        quantile(&durees, 0.50),
        quantile(&durees, 0.95),
        quantile(&durees, 0.99)
    )
    .expect("écriture de la synthèse");
    synthese.flush().expect("flush synthèse");
    bruts.flush().expect("flush bruts");
}

/// Base de mesure : une chaîne de nœuds réellement écrite par GQL (donc des
/// synapses apprises), un engramme formé par co-activation, une décision
/// tranchée. C'est la « vraie base observée » sur laquelle les formes sont
/// chronométrées — pas une base vide où tout est trivial.
fn base_de_mesure(chemin: &Path) -> (ObrainDB, NodeId, NodeId) {
    let db = ObrainDB::open_substrate_observed(chemin).expect("ouverture");
    let session = db.session();

    const NOEUDS: u64 = 40;
    for i in 0..NOEUDS {
        session
            .execute(&format!("CREATE (:Mesure {{i: {i}}})"))
            .expect("nœud de mesure");
        if i > 0 {
            session
                .execute(&format!(
                    "MATCH (a:Mesure {{i: {}}}), (b:Mesure {{i: {i}}}) CREATE (a)-[:LIEN]->(b)",
                    i - 1
                ))
                .expect("arête de mesure");
        }
    }
    session
        .execute("CREATE (:Item {nom:'a'}), (:Item {nom:'b'}), (:Item {nom:'c'})")
        .expect("nœuds d'engramme");
    quiesce(&db);
    for passage in 1..=3 {
        for (x, y) in [("a", "b"), ("b", "c"), ("c", "a")] {
            session
                .execute(&format!(
                    "MATCH (n:Item {{nom:'{x}'}}), (m:Item {{nom:'{y}'}}) \
                     CREATE (n)-[:COACT {{r:{passage}}}]->(m)"
                ))
                .expect("co-activation");
        }
        quiesce(&db);
    }
    session
        .execute(
            "CALL obrain.settle({question: 'banc.forme', option: 'a', success: true, \
              options: ['a', 'b']}) YIELD question RETURN question",
        )
        .expect("settle de préparation");
    quiesce(&db);

    let ids = ids_etiquetes(&session, "Mesure");
    (db, ids[0], ids[1])
}

#[test]
fn mesure_formes_cognitives_avec_etat() {
    let Ok(repertoire) = std::env::var("OBRAIN_MESURE_FORMES_COGNITIVES") else {
        return;
    };
    let repertoire = Path::new(&repertoire);
    std::fs::create_dir_all(repertoire).expect("répertoire de sortie");

    let mut synthese = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(repertoire.join("formes_cognitives_etat_451.tsv"))
        .expect("synthèse");
    let mut bruts = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(repertoire.join("formes_cognitives_etat_451_bruts.tsv"))
        .expect("bruts");
    writeln!(synthese, "forme\tn\tp50_us\tp95_us\tp99_us").expect("en-tête synthèse");
    writeln!(bruts, "forme\technatillon\tus").expect("en-tête bruts");

    let espace = tempfile::tempdir().expect("tempdir");
    let (db, a, b) = base_de_mesure(&espace.path().join("base"));
    let session = db.session();

    // -- spread, sans lien appris (base séparée, un seul nœud) ---------------
    let espace_vide = tempfile::tempdir().expect("tempdir");
    let vide = ObrainDB::open_substrate_observed(espace_vide.path().join("base")).expect("open");
    let isole = vide.create_node(&["Isole"]);
    quiesce(&vide);
    let session_vide = vide.session();
    let requete_isole = format!(
        "CALL obrain.cognitive.spread([{}], {{hops: 1}}) YIELD activated, energy RETURN activated, energy",
        isole.0
    );
    mesurer(
        "spread_1_saut_sans_lien",
        || {
            session_vide
                .execute(&requete_isole)
                .expect("spread sans lien");
        },
        &mut synthese,
        &mut bruts,
    );

    // -- spread, avec lien appris -------------------------------------------
    let requete_1 = format!(
        "CALL obrain.cognitive.spread([{}], {{hops: 1}}) YIELD activated, energy RETURN activated, energy",
        a.0
    );
    mesurer(
        "spread_1_saut_avec_lien",
        || {
            session.execute(&requete_1).expect("spread 1 saut");
        },
        &mut synthese,
        &mut bruts,
    );

    let requete_3 = format!(
        "CALL obrain.cognitive.spread([{}], {{hops: 3}}) YIELD activated, energy RETURN activated, energy",
        a.0
    );
    mesurer(
        "spread_3_sauts_avec_lien",
        || {
            session.execute(&requete_3).expect("spread 3 sauts");
        },
        &mut synthese,
        &mut bruts,
    );

    // -- metrics (même session que les autres formes : pas de Session créée
    //    à chaque échantillon, sinon la comparaison entre formes est biaisée)
    mesurer(
        "metrics",
        || {
            session
                .execute(
                    "CALL obrain.cognitive.metrics() YIELD engrams_active RETURN engrams_active",
                )
                .expect("metrics");
        },
        &mut synthese,
        &mut bruts,
    );

    // -- engrams.list / inspect ---------------------------------------------
    mesurer(
        "engrams_list",
        || {
            session
                .execute("CALL obrain.engrams.list() YIELD id RETURN id")
                .expect("list");
        },
        &mut synthese,
        &mut bruts,
    );

    let engramme = session
        .execute("CALL obrain.engrams.list() YIELD id RETURN id")
        .expect("list")
        .rows
        .first()
        .and_then(|l| l.first())
        .map(texte)
        .expect("au moins un engramme dans la base de mesure");
    let requete_inspect = format!(
        "CALL obrain.engrams.inspect({engramme}) YIELD id, ensemble_size RETURN id, ensemble_size"
    );
    mesurer(
        "engrams_inspect",
        || {
            session.execute(&requete_inspect).expect("inspect");
        },
        &mut synthese,
        &mut bruts,
    );

    // -- decide (lecture) ----------------------------------------------------
    mesurer(
        "decide_sans_preuve",
        || {
            decide_gql(&db, "banc.inconnue", &["a", "b"]);
        },
        &mut synthese,
        &mut bruts,
    );
    mesurer(
        "decide_avec_preuve",
        || {
            decide_gql(&db, "banc.forme", &["a", "b"]);
        },
        &mut synthese,
        &mut bruts,
    );

    // -- écritures, pour situer les lectures ---------------------------------
    let requete_reinforce = format!(
        "CALL obrain.cognitive.reinforce({}, {}, {{amount: 0.01}}) YIELD source RETURN source",
        a.0, b.0
    );
    mesurer(
        "reinforce_ecriture",
        || {
            session
                .execute(&requete_reinforce)
                .expect("reinforce de mesure");
        },
        &mut synthese,
        &mut bruts,
    );

    mesurer(
        "settle_ecriture",
        || {
            session
                .execute(
                    "CALL obrain.settle({question: 'banc.mesure', option: 'a', success: true, \
                      options: ['a', 'b']}) YIELD question RETURN question",
                )
                .expect("settle de mesure");
        },
        &mut synthese,
        &mut bruts,
    );

    println!(
        "mesure terminée : {MESURES} échantillons par forme (échauffement {ECHAUFFEMENT}), \
         sorties dans {}",
        repertoire.display()
    );
}
