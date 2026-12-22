//! Mesure un filtre `=~` sur N nœuds (obrain#189, reste relevé sur `topo_03`).
//!
//! `topo_03` filtre 34 516 fichiers par une regex ; l'opérateur de filtre la
//! compilait à chaque ligne. Cette sonde reproduit la forme sans la copie PO :
//! N nœuds `:File`, un `=~` sur leur chemin, motif littéral puis paramètre.
//!
//! ```bash
//! cargo run -p obrain-engine --features cypher --example mesure_regex -- 34516 10
//! ```
//!
//! Elle n'affirme rien : elle imprime. Le fichier se compile tel quel sur un
//! commit antérieur au correctif, ce qui donne la colonne « avant ».

use std::collections::HashMap;
use std::time::Instant;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn main() {
    let mut args = std::env::args().skip(1);
    let n: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(34_516);
    let tours: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(10);

    let db = ObrainDB::new_in_memory();
    let s = db.session();
    s.execute_cypher(&format!(
        "UNWIND range(1, {n}) AS i \
         CREATE (:File {{path: 'src/module' + toString(i % 97) + '/fichier' + toString(i) + '.rs'}})"
    ))
    .expect("création");

    // Motif de la forme de ceux de PO : un préfixe, un segment libre, une extension.
    let motif = "src/module1[0-9]/.*\\.rs";
    let mesurer = |nom: &str, jouer: &dyn Fn() -> Value| {
        let mut durees = Vec::with_capacity(tours);
        let mut rendu = Value::Null;
        for _ in 0..tours {
            let t = Instant::now();
            rendu = jouer();
            durees.push(t.elapsed().as_secs_f64() * 1e3);
        }
        durees.sort_by(|a, b| a.total_cmp(b));
        println!(
            "{nom:<16} : {n} lignes, {rendu:?} retenues — min {:>8.2} ms, médiane {:>8.2} ms, {:>7.0} ns par ligne (min)",
            durees[0],
            durees[durees.len() / 2],
            durees[0] * 1e6 / n as f64
        );
    };

    mesurer("=~ littéral", &|| {
        s.execute_cypher(&format!(
            "MATCH (f:File) WHERE f.path =~ '{}' RETURN count(f)",
            motif.replace('\\', "\\\\")
        ))
        .expect("requête")
        .rows[0][0]
            .clone()
    });
    mesurer("=~ paramètre", &|| {
        let params = HashMap::from([("rs".to_string(), Value::from(motif))]);
        db.execute_cypher_with_params("MATCH (f:File) WHERE f.path =~ $rs RETURN count(f)", params)
            .expect("requête")
            .rows[0][0]
            .clone()
    });
    // Témoin sans regex : le coût du balayage et de la lecture de la propriété.
    mesurer("STARTS WITH", &|| {
        s.execute_cypher("MATCH (f:File) WHERE f.path STARTS WITH 'src/module1' RETURN count(f)")
            .expect("requête")
            .rows[0][0]
            .clone()
    });
}
