//! Après un `WHERE`, une clause lit les lignes retenues — pas les premières du lot
//! (obrain-db/obrain#515) — et `UNWIND` ne perd pas la liste qu'il déroule.
//!
//! Un filtre ne recopie pas son lot, il y attache une sélection. `UNWIND l AS i` et
//! les mises à jour SPARQL (`DELETE { … } WHERE { … FILTER … }`) lisaient les
//! premières lignes du lot, retenues ou non. Le NOMBRE de lignes était juste, ce qui
//! cachait le défaut : les tests comparent donc les valeurs.
//!
//! Le contrat, opérateur par opérateur, est dans
//! `crates/obrain-substrate/tests/operators_lignes_retenues.rs`.
//!
//! ```bash
//! cargo test -p obrain-engine --features "languages rdf" --test lignes_retenues_515
//! ```
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// `a b c d`, `x` valant 2, 3, 9 et absent ; `l` est une propriété liste.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (:X {k: 'a', x: 2, l: [1, 2]}), (:X {k: 'b', x: 3, l: [3]}), \
                    (:X {k: 'c', x: 9, l: [4, 5]}), (:X {k: 'd', l: []})",
        )
        .unwrap();
    db
}

/// Les lignes, chacune en texte, triées.
fn lignes(db: &ObrainDB, langage: &str, requete: &str) -> Vec<String> {
    let s = db.session();
    let r = match langage {
        "gql" => s.execute(requete),
        _ => s.execute_cypher(requete),
    }
    .unwrap_or_else(|e| panic!("{langage} : {requete}\n{e}"));
    let texte = |v: &Value| match v {
        Value::String(s) => s.to_string(),
        autre => format!("{autre}"),
    };
    let mut sortie: Vec<String> = r
        .rows
        .iter()
        .map(|l| l.iter().map(texte).collect::<Vec<_>>().join(" "))
        .collect();
    sortie.sort();
    sortie
}

/// La requête rend ces lignes, en Cypher et en GQL.
#[track_caller]
fn rend(requete: &str, attendu: &[&str]) {
    let db = base();
    for langage in ["cypher", "gql"] {
        assert_eq!(
            lignes(&db, langage, requete),
            attendu,
            "{langage} : {requete}"
        );
    }
}

/// La requête écrit, et seuls ces nœuds portent ensuite `t`.
#[track_caller]
fn marque(requete: &str, attendu: &[&str]) {
    for langage in ["cypher", "gql"] {
        let db = base();
        lignes(&db, langage, requete);
        assert_eq!(
            lignes(
                &db,
                "cypher",
                "MATCH (n:X) WHERE n.t IS NOT NULL RETURN n.k, n.t"
            ),
            attendu,
            "{langage} : {requete}"
        );
    }
}

#[test]
fn unwind_deroule_les_lignes_que_le_filtre_retient() {
    // `a`, écarté, ressortait ; `c`, retenu, disparaissait.
    rend(
        "MATCH (n:X) WITH n, [1, 2] AS l WHERE n.x > 2 UNWIND l AS i RETURN n.k, i",
        &["b 1", "b 2", "c 1", "c 2"],
    );
    rend(
        "MATCH (n:X) WITH n.k AS k, n.l AS l WHERE size(l) = 2 UNWIND l AS i RETURN k, i",
        &["a 1", "a 2", "c 4", "c 5"],
    );
    // La liste reste entière sur chaque ligne retenue.
    rend(
        "MATCH (n:X) WITH n, [1, 2] AS l WHERE n.x > 2 UNWIND l AS i RETURN n.k, i, size(l)",
        &["b 1 2", "b 2 2", "c 1 2", "c 2 2"],
    );
    // Le filtre écarte tout.
    rend(
        "MATCH (n:X) WITH n, [1, 2] AS l WHERE n.x > 100 UNWIND l AS i RETURN n.k, i",
        &[],
    );
    // Témoins : une expression passe par une projection, qui compacte le lot.
    rend(
        "MATCH (n:X) WITH n WHERE n.x > 2 UNWIND [1, 2] AS i RETURN n.k, i",
        &["b 1", "b 2", "c 1", "c 2"],
    );
    rend(
        "MATCH (n:X) WITH n WHERE n.x > 2 UNWIND n.l AS i RETURN n.k, i",
        &["b 3", "c 4", "c 5"],
    );
}

#[test]
fn une_ecriture_derriere_unwind_ne_touche_pas_un_noeud_ecarte() {
    marque(
        "MATCH (n:X) WITH n, [7] AS l WHERE n.x > 2 UNWIND l AS i SET n.t = i",
        &["b 7", "c 7"],
    );
    marque(
        "MATCH (n:X) WITH n, [7] AS l WHERE n.x > 2 FOREACH (i IN l | SET n.t = i)",
        &["b 7", "c 7"],
    );
}

#[test]
fn la_liste_deroulee_reste_lisible() {
    rend(
        "MATCH (n:X) WHERE n.x < 9 WITH collect(n.k) AS ks UNWIND ks AS k RETURN k, size(ks)",
        &["a 2", "b 2"],
    );
    // La façon usuelle d'énumérer des paires, ici de nœuds que le filtre retient.
    rend(
        "MATCH (n:X) WHERE n.x > 2 WITH collect(n) AS ns UNWIND ns AS a UNWIND ns AS b \
         RETURN a.k, b.k",
        &["b b", "b c", "c b", "c c"],
    );
    rend(
        "MATCH (n:X) WHERE n.x < 9 WITH collect(n) AS ns UNWIND ns AS a UNWIND ns AS b \
         RETURN a.k, b.k",
        &["a a", "a b", "b a", "b b"],
    );
    rend(
        "MATCH (n:X) WITH n.k AS k, n.l AS l UNWIND l AS i WITH k, l, i WHERE i = l[0] \
         RETURN k, i",
        &["a 1", "b 3", "c 4"],
    );
    rend(
        "MATCH (n:X) WITH n.l AS l UNWIND l AS i WITH l, count(*) AS c RETURN size(l), c",
        &["1 1", "2 2", "2 2"],
    );
}

/// Plus d'éléments qu'un lot n'en contient, répartis sur plusieurs lignes.
#[test]
fn une_longue_liste_sort_en_entier() {
    let db = ObrainDB::new_in_memory();
    for (requete, attendu) in [
        (
            "UNWIND range(1, 5000) AS i RETURN count(i), sum(i), min(i), max(i)",
            "5000 12502500 1 5000",
        ),
        (
            "UNWIND range(1, 3) AS a UNWIND range(1, 3000) AS i \
             RETURN count(*), sum(a), sum(i), max(i)",
            "9000 18000 13504500 3000",
        ),
        (
            "UNWIND range(1, 3000) AS i WITH i WHERE i % 2 = 0 WITH i, [i, -i] AS l UNWIND l AS x \
             RETURN count(*), sum(x), max(x)",
            "3000 0 3000",
        ),
    ] {
        for langage in ["cypher", "gql"] {
            assert_eq!(
                lignes(&db, langage, requete),
                [attendu],
                "{langage} : {requete}"
            );
        }
    }
}

/// SPARQL : les triplets visés sont ceux que le `FILTER` garde.
#[cfg(all(feature = "sparql", feature = "rdf"))]
mod sparql {
    use obrain_common::types::Value;
    use obrain_engine::{Config, GraphModel, ObrainDB};

    /// `n1 … n5`, d'âges 1 à 5.
    fn base() -> ObrainDB {
        let db = ObrainDB::with_config(Config::in_memory().with_graph_model(GraphModel::Rdf))
            .expect("base RDF");
        for i in 1..=5 {
            db.session()
                .execute_sparql(&format!(
                    "INSERT DATA {{ <http://ex.org/n{i}> <http://ex.org/age> {i} . }}"
                ))
                .unwrap();
        }
        db
    }

    /// Les sujets de `predicat`, triés.
    fn sujets(db: &ObrainDB, predicat: &str) -> Vec<String> {
        let r = db
            .session()
            .execute_sparql(&format!(
                "SELECT ?s WHERE {{ ?s <http://ex.org/{predicat}> ?o }}"
            ))
            .unwrap();
        let mut v: Vec<String> = r
            .rows
            .iter()
            .map(|l| match &l[0] {
                Value::String(s) => s.trim_start_matches("http://ex.org/").to_string(),
                autre => format!("{autre:?}"),
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn une_mise_a_jour_filtree_vise_les_bons_triplets() {
        const OU: &str = "WHERE { ?s <http://ex.org/age> ?o . FILTER(?o > 3) }";
        const AGE: &str = "?s <http://ex.org/age> ?o";
        const VIEUX: &str = "?s <http://ex.org/vieux> ?o";

        for (requete, age, vieux) in [
            (
                format!("DELETE {{ {AGE} }} {OU}"),
                vec!["n1", "n2", "n3"],
                vec![],
            ),
            (
                format!("INSERT {{ {VIEUX} }} {OU}"),
                vec!["n1", "n2", "n3", "n4", "n5"],
                vec!["n4", "n5"],
            ),
            (
                format!("DELETE {{ {AGE} }} INSERT {{ {VIEUX} }} {OU}"),
                vec!["n1", "n2", "n3"],
                vec!["n4", "n5"],
            ),
            // La forme courte, dont le motif est aussi ce qui est supprimé.
            (format!("DELETE WHERE {{ {AGE} }}"), vec![], vec![]),
        ] {
            let db = base();
            db.session().execute_sparql(&requete).unwrap();
            assert_eq!(sujets(&db, "age"), age, "{requete}");
            assert_eq!(sujets(&db, "vieux"), vieux, "{requete}");
        }
    }
}
