//! Que coûte un `OPTIONAL MATCH` dont une variable est déjà liée (obrain#189) ?
//!
//! Graphe synthétique de `mesure_exists_formes` (projet ⊃ fichiers ⊃ fonctions,
//! `CALLS` entre fonctions), aux tailles passées en argument. Chaque forme est
//! mesurée trois fois dans le même processus, `OBRAIN_OPTIONAL_CORRELE` étant lu
//! à chaque planification : plan corrélé forcé (`1`), jointure externe par
//! hachage (`0`), choix du planificateur (variable absente). Le résultat doit
//! être le même partout ; la sonde l'imprime, avec le travail du côté optionnel
//! sous le choix du planificateur (lignes de gauche rejouées, lignes internes
//! rendues : `0 0` veut dire qu'il a gardé la jointure).
//!
//! Le critère n'est pas la valeur d'une durée, c'est sa **croissance** : un
//! motif ancré sur une variable liée ne doit pas suivre la taille du graphe.
//! Les deux dernières formes sont les contre-cas, où partir de la variable liée
//! n'est pas le petit côté : un départ de motif fixé par une égalité, et une
//! gauche qui couvre tout le label.
//!
//! ```bash
//! cargo run -p obrain-engine --release --features cypher --example mesure_optional_lie -- 2000 8000 32000
//! ```
//!
//! Elle n'affirme rien : elle imprime.

#[cfg(feature = "cypher")]
use obrain_common::types::Value;
#[cfg(feature = "cypher")]
use obrain_core::execution::operators::travail_des_apply_optionnels;
#[cfg(feature = "cypher")]
use obrain_engine::ObrainDB;
#[cfg(feature = "cypher")]
use std::time::Instant;

#[cfg(feature = "cypher")]
const DEPART: &str =
    "MATCH (f:Function {name: 'fn0_0'})<-[:CONTAINS]-(:File)<-[:CONTAINS]-(p:Project {id: 'p1'})";

#[cfg(feature = "cypher")]
fn formes() -> Vec<(&'static str, String)> {
    vec![
        (
            "témoin : MATCH (caller)-[:CALLS]->(f), sans OPTIONAL",
            format!("{DEPART} MATCH (caller:Function)-[:CALLS]->(f) RETURN count(caller)"),
        ),
        (
            "arrivée liée : OPTIONAL MATCH (caller:Function)-[:CALLS]->(f)",
            format!("{DEPART} OPTIONAL MATCH (caller:Function)-[:CALLS]->(f) RETURN count(caller)"),
        ),
        (
            "départ lié : OPTIONAL MATCH (f)<-[:CALLS]-(caller:Function)",
            format!("{DEPART} OPTIONAL MATCH (f)<-[:CALLS]-(caller:Function) RETURN count(caller)"),
        ),
        (
            "forme de code_33 : OPTIONAL MATCH … WHERE caller IS NOT NULL AND EXISTS { chaîne étiquetée }",
            format!(
                "{DEPART} OPTIONAL MATCH (caller:Function)-[:CALLS]->(f) \
                 WHERE caller IS NOT NULL AND EXISTS {{ MATCH (caller)<-[:CONTAINS]-(:File)<-[:CONTAINS]-(p) }} \
                 RETURN count(caller)"
            ),
        ),
        (
            "contre-cas, départ fixé par une égalité : OPTIONAL MATCH (g:Function {name: 'fn1_1'})<-[:CONTAINS]-(:File)<-[:CONTAINS]-(p)",
            "MATCH (p:Project {id: 'p1'}) \
             OPTIONAL MATCH (g:Function {name: 'fn1_1'})<-[:CONTAINS]-(h:File)<-[:CONTAINS]-(p) \
             RETURN count(g)"
                .to_string(),
        ),
        (
            "contre-cas, gauche = tout le label : MATCH (n:Function) OPTIONAL MATCH (n)-[:CALLS]->(m:Function)",
            "MATCH (n:Function) OPTIONAL MATCH (n)-[:CALLS]->(m:Function) RETURN count(m)"
                .to_string(),
        ),
    ]
}

#[cfg(feature = "cypher")]
fn construire(fichiers: u64) -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let s = db.session();
    let projet = s.create_node_with_props(&["Project"], [("id", Value::String("p1".into()))]);
    let mut fonctions = Vec::new();
    for i in 0..fichiers {
        let f =
            s.create_node_with_props(&["File"], [("path", Value::String(format!("f{i}").into()))]);
        s.create_edge(projet, f, "CONTAINS");
        for j in 0..3 {
            let g = s.create_node_with_props(
                &["Function"],
                [("name", Value::String(format!("fn{i}_{j}").into()))],
            );
            s.create_edge(f, g, "CONTAINS");
            fonctions.push(g);
        }
    }
    let n = fonctions.len();
    // `fn0_0` reçoit 5 appelants fixes (voisinage constant) ; le reste est un bruit de fond.
    for k in 1..=5 {
        s.create_edge(fonctions[(k * 7) % n], fonctions[0], "CALLS");
    }
    for i in 1..n {
        for cible in [(i * 5 + 1) % n, (i * 11 + 3) % n] {
            if cible != i && cible != 0 {
                s.create_edge(fonctions[i], fonctions[cible], "CALLS");
            }
        }
    }
    db
}

/// Médiane de cinq exécutions (ms), valeur rendue, travail d'une exécution.
#[cfg(feature = "cypher")]
fn mesurer(db: &ObrainDB, requete: &str) -> (f64, String, (u64, u64)) {
    let s = db.session();
    let avant = travail_des_apply_optionnels();
    let valeur = match s.execute_cypher(requete) {
        Ok(r) => r
            .rows
            .first()
            .and_then(|l| l.first())
            .map_or("?".into(), |v| format!("{v:?}")),
        Err(e) => format!("ERR {}", e.to_string().chars().take(40).collect::<String>()),
    };
    let apres = travail_des_apply_optionnels();
    let mut ms: Vec<f64> = (0..5)
        .map(|_| {
            let t = Instant::now();
            let _ = s.execute_cypher(requete);
            t.elapsed().as_secs_f64() * 1000.0
        })
        .collect();
    ms.sort_by(f64::total_cmp);
    (ms[2], valeur, (apres.0 - avant.0, apres.1 - avant.1))
}

/// `Some("1")` : corrélé forcé ; `Some("0")` : jointure par hachage ; `None` :
/// choix du planificateur.
#[cfg(feature = "cypher")]
#[allow(unsafe_code)]
fn regler(reglage: Option<&str>) {
    // SAFETY : la sonde est mono-fil ; rien d'autre ne lit ni n'écrit
    // l'environnement pendant qu'elle le modifie.
    unsafe {
        match reglage {
            Some(valeur) => std::env::set_var("OBRAIN_OPTIONAL_CORRELE", valeur),
            None => std::env::remove_var("OBRAIN_OPTIONAL_CORRELE"),
        }
    }
}

#[cfg(feature = "cypher")]
fn main() {
    let tailles: Vec<u64> = std::env::args()
        .skip(1)
        .filter_map(|a| a.parse().ok())
        .collect();
    let tailles = if tailles.is_empty() {
        vec![2_000, 8_000, 32_000]
    } else {
        tailles
    };
    let bases: Vec<ObrainDB> = tailles.iter().map(|&t| construire(t)).collect();
    for (nom, requete) in formes() {
        println!("\n{nom}");
        println!(
            "{:>10}  {:>12} {:>12} {:>12}  {:>8} {:>8}  résultat (corrélé / hachage / choix)",
            "fichiers", "corrélé ms", "hachage ms", "choix ms", "rejeux", "lignes"
        );
        for (taille, db) in tailles.iter().zip(&bases) {
            regler(Some("1"));
            let (ms_c, valeur_c, _) = mesurer(db, &requete);
            regler(Some("0"));
            let (ms_h, valeur_h, _) = mesurer(db, &requete);
            regler(None);
            let (ms_a, valeur_a, travail) = mesurer(db, &requete);
            println!(
                "{taille:>10}  {ms_c:>12.3} {ms_h:>12.3} {ms_a:>12.3}  {:>8} {:>8}  {valeur_c} / {valeur_h} / {valeur_a}",
                travail.0, travail.1
            );
        }
    }
}

#[cfg(not(feature = "cypher"))]
fn main() {
    eprintln!("mesure_optional_lie : requiert --features cypher");
}
