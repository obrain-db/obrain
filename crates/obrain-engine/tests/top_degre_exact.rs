//! Le raccourci « les K nœuds les plus reliés » rend ce que rend la même requête sans lui.
//!
//! Il lisait des degrés (un compte de RELATIONS) là où la requête compte des voisins DISTINCTS,
//! et croyait un histogramme en mémoire sur l'étiquette des voisins. La référence est la même
//! requête sans `LIMIT`, que le planificateur ne raccourcit pas.
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_core::execution::operators::typed_degree_rewrite_counter;
use obrain_engine::ObrainDB;

/// Un voisin, compté de toutes les façons d'écrire le motif. Raccourcies, puis non.
const MOTIFS: &[&str] = &[
    "(f)-[:IMPORTS]->(x)",
    "(f)-[:IMPORTS]->(x:File)",
    "(x)-[:IMPORTS]->(f)",
    "(x:File)-[:IMPORTS]->(f)",
    "(f)<-[:IMPORTS]-(x:File)",
    "(f)-[:IMPORTS*1..1]->(x)",
    "(f)-[:imports]->(x)",
    "(f)-[:IMPORTS|CALLS]->(x)",
    "(f)-[:ABSENT]->(x)",
    "(f)-[r:IMPORTS]->(x:File)",
];
const MOTIFS_ORDINAIRES: &[&str] = &[
    // Le degré dit trop peu de ces voisins, rares : presque tous les nœuds seraient à compter.
    "(f)<-[:IMPORTS]-(x:Module)",
    "(f)-[r:IMPORTS]->(x:Test)",
    "(f)-[:IMPORTS*1..2]->(x)",
    "(f)-[:IMPORTS*0..1]->(x)",
    "(f)-[:IMPORTS]-(x)",
    "(f)-[]->(x)",
    "(f:Test)-[:IMPORTS]->(x)",
    "p = (f)-[:IMPORTS]->(x)",
    "(f)-[:IMPORTS]->(x {i: 3})",
    "(f)-[:IMPORTS]->(x) WHERE x.i > 2",
    "(f)-[:IMPORTS]->(:File)-[:IMPORTS]->(x)",
];

/// Le reste de la requête, de `MATCH` à `RETURN`, et ce qu'elle rend.
const FORMES: &[(&str, &str)] = &[
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) WITH f, count(DISTINCT f) AS n",
        "f.i, n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[r:IMPORTS]->(x) WITH f, count(DISTINCT r) AS n",
        "f.i, n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) WITH f, count(x) AS n",
        "f.i, n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) WITH f, count(*) AS n",
        "f.i, n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) WITH f, sum(x.i) AS n",
        "f.i, n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) WITH f.i AS i, count(DISTINCT x) AS n",
        "i, n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) WITH f, count(DISTINCT x) AS n WHERE n < 3",
        "f.i, n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) WITH f, count(DISTINCT x) AS m",
        "m, f.i AS n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) WITH f, count(DISTINCT x) AS m, sum(x.i) AS n",
        "f.i, m, n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) WITH f, count(DISTINCT x) AS n, collect(DISTINCT x.i) AS t",
        "f.i, n, size(t) AS s",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) WITH f, count(DISTINCT x) AS n",
        "DISTINCT n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) WITH f, count(DISTINCT x) AS n",
        "f, n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) WITH f, count(DISTINCT x) AS n",
        "f.i, n, COUNT { (f)-[:CALLS]->() } AS c",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) WHERE f.i > 2 WITH f, count(DISTINCT x) AS n",
        "f.i, n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(f) WITH f, count(DISTINCT f) AS n",
        "f.i, n",
    ),
    (
        "MATCH (g:Absent) MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) WITH f, count(DISTINCT x) AS n",
        "f.i, n",
    ),
    (
        "MATCH (f:File:Test) OPTIONAL MATCH (f)-[:IMPORTS]->(x) WITH f, count(DISTINCT x) AS n",
        "f.i, n",
    ),
    (
        "MATCH (f:File) WHERE f.i > 2 OPTIONAL MATCH (f)-[:IMPORTS]->(x) WITH f, count(DISTINCT x) AS n",
        "f.i, n",
    ),
    (
        "MATCH (f:File)-[:IMPORTS]->(x) WITH f, count(DISTINCT x) AS n",
        "f.i, n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) OPTIONAL MATCH (y)-[:IMPORTS]->(f) WITH f, count(DISTINCT x) AS a, count(DISTINCT y) AS b",
        "f.i, a, b, a + b AS n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) OPTIONAL MATCH (y)-[:IMPORTS]->(f) WITH f, count(DISTINCT y) AS a, count(DISTINCT x) AS b",
        "b, f.i, a + b AS n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) OPTIONAL MATCH (y)-[:IMPORTS]->(f) WITH f, count(DISTINCT x) AS a, count(DISTINCT x) AS b",
        "f.i, a + b AS n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) OPTIONAL MATCH (y)-[:IMPORTS]->(f) WITH f, count(DISTINCT x) AS n, count(DISTINCT y) AS b",
        "b, f.i, n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) OPTIONAL MATCH (y)-[:IMPORTS]->(f) WITH f, count(DISTINCT x) AS a, count(DISTINCT y) AS b",
        "f.i, a * b AS n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) OPTIONAL MATCH (x)-[:IMPORTS]->(f) WITH f, count(DISTINCT x) AS n",
        "f.i, n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) OPTIONAL MATCH (x)-[:IMPORTS]->(y) WITH f, count(DISTINCT x) AS n",
        "f.i, n",
    ),
    (
        "MATCH (f:File) OPTIONAL MATCH (f)-[:IMPORTS]->(x) OPTIONAL MATCH (y)-[:IMPORTS]->(f) OPTIONAL MATCH (f)-[:CALLS]->(z:Module) WITH f, count(DISTINCT z) AS n, count(DISTINCT y) AS b",
        "f.i, n, b",
    ),
];

/// Ce qu'un compte simple rend.
const RENDUS: &[&str] = &[
    "f.i, n",
    "n, f.i",
    "f.i AS i, n",
    "f.i, n AS n",
    "f.i, n, n + 1 AS m",
    "f.i, n, 7 AS sept",
    "f.i, f.nom, n",
    "f.i, n, labels(f) AS e",
];

fn peupler(db: &ObrainDB) {
    let s = db.session();
    for i in 0..60 {
        let etiquettes = match i % 4 {
            0 | 1 => "File",
            2 => "File:Test",
            _ => "Module",
        };
        s.execute_cypher(&format!("CREATE (:{etiquettes} {{i: {i}, nom: 'n{i}'}})"))
            .unwrap();
    }
    // Des relations parallèles, des boucles, des voisins de toute étiquette.
    let mut x: usize = 7;
    for k in 0..300 {
        x = (x * 75 + 74) % 65537;
        let (a, b) = (x % 41 + x % 5, x / 16 % 13 * (1 + x % 4));
        let relation = if k % 7 == 0 { "CALLS" } else { "IMPORTS" };
        s.execute_cypher(&format!(
            "MATCH (a {{i: {a}}}), (b {{i: {b}}}) CREATE (a)-[:{relation}]->(b)"
        ))
        .unwrap();
    }
}

fn requetes() -> Vec<String> {
    let mut requetes = Vec::new();
    for motif in MOTIFS.iter().chain(MOTIFS_ORDINAIRES) {
        for rendu in RENDUS {
            requetes.push(format!(
                "MATCH (f:File) OPTIONAL MATCH {motif} WITH f, count(DISTINCT x) AS n RETURN {rendu}"
            ));
        }
    }
    requetes.extend(
        FORMES
            .iter()
            .map(|(debut, rendu)| format!("{debut} RETURN {rendu}")),
    );
    requetes
}

fn comparer(db: &ObrainDB, quand: &str) -> Vec<String> {
    let s = db.session();
    let mut fautes = Vec::new();
    for requete in requetes() {
        for sens in ["DESC", "ASC"] {
            let entiere = format!("{requete} ORDER BY n {sens}");
            let Ok(toutes) = s.execute_cypher(&entiere) else {
                panic!("{entiere} : {:?}", s.execute_cypher(&entiere).err());
            };
            for k in [1, 3, 5, 50] {
                let requete = format!("{entiere} LIMIT {k}");
                let bornee = s.execute_cypher(&requete).unwrap();
                let place = toutes.columns.iter().position(|c| c == "n").unwrap();
                let cles = |l: &[Vec<Value>]| -> Vec<String> {
                    l.iter()
                        .take(k)
                        .map(|l| format!("{:?}", l[place]))
                        .collect()
                };
                let juste = bornee.columns == toutes.columns
                    && cles(&bornee.rows) == cles(&toutes.rows)
                    && bornee.rows.iter().all(|l| toutes.rows.contains(l));
                if !juste {
                    fautes.push(format!(
                        "{quand} : {requete}\n  rendu    {:?} {:?}\n  attendu  {:?} {:?}",
                        bornee.columns,
                        bornee.rows,
                        toutes.columns,
                        &toutes.rows[..k.min(toutes.rows.len())]
                    ));
                    break;
                }
            }
        }
    }
    fautes
}

#[test]
fn le_raccourci_rend_ce_que_rend_la_requete_entiere() {
    let td = tempfile::tempdir().unwrap();
    let vivante = td.path().join("vivante");
    let db = ObrainDB::open_substrate(&vivante).unwrap();
    peupler(&db);
    let mut fautes = comparer(&db, "vivante");
    db.checkpoint().unwrap();
    let s = db.session();
    for q in [
        "MATCH (a:File {i: 0}) CREATE (a)-[:IMPORTS]->(:Module {i: 90})",
        "MATCH (a {i: 5}) SET a:Module REMOVE a:File",
        "MATCH (a {i: 3}) SET a:File",
        "MATCH (a {i: 2}) DETACH DELETE a",
    ] {
        s.execute_cypher(q).unwrap();
    }
    fautes.extend(comparer(&db, "modifiée"));
    let tuee = td.path().join("tuee");
    std::fs::create_dir(&tuee).unwrap();
    for f in std::fs::read_dir(&vivante).unwrap() {
        let f = f.unwrap();
        if f.file_type().unwrap().is_file() {
            std::fs::copy(f.path(), tuee.join(f.file_name())).unwrap();
        }
    }
    let lecteur = ObrainDB::open_read_only(&tuee).unwrap();
    fautes.extend(comparer(&lecteur, "lue après un arrêt"));
    drop(lecteur);
    let reprise = ObrainDB::open_substrate(&tuee).unwrap();
    fautes.extend(comparer(&reprise, "reprise après un arrêt"));
    let pris = typed_degree_rewrite_counter();
    assert!(pris > 500, "le raccourci n'a rien raccourci : {pris}");
    assert!(
        fautes.is_empty(),
        "{} fautes\n{}",
        fautes.len(),
        fautes.join("\n")
    );
}

/// Le raccourci sert encore : il se prend sur les formes qu'il vise, et sur elles seules.
#[test]
fn le_raccourci_se_prend() {
    let db = ObrainDB::new_in_memory();
    peupler(&db);
    let s = db.session();
    let pris = |motif: &str| {
        let avant = typed_degree_rewrite_counter();
        s.execute_cypher(&format!(
            "MATCH (f:File) OPTIONAL MATCH {motif} WITH f, count(DISTINCT x) AS n \
             RETURN f.i, n ORDER BY n DESC LIMIT 2"
        ))
        .unwrap();
        typed_degree_rewrite_counter() > avant
    };
    let ratees: Vec<&&str> = (MOTIFS.iter().filter(|m| !pris(m)))
        .chain(MOTIFS_ORDINAIRES.iter().filter(|m| pris(m)))
        .collect();
    assert!(ratees.is_empty(), "{ratees:?}");
}
