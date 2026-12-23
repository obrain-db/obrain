//! Une valeur n'est pas une entité (obrain#568) : l'entier 1 passait pour le nœud n° 1, et
//! `UNWIND [1, 2] AS x RETURN x.n` rendait les données de deux nœuds que la requête ne désigne
//! pas.
#![cfg(all(feature = "cypher", feature = "gql"))]

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use obrain_common::types::{PropertyKey, Value};
use obrain_engine::ObrainDB;

const LES_DEUX: &[&str] = &["cypher", "gql"];
const CYPHER: &[&str] = &["cypher"];
const GQL: &[&str] = &["gql"];

fn texte(valeur: &Value) -> String {
    match valeur {
        Value::String(s) => s.to_string(),
        autre => autre.to_string(),
    }
}

/// Ce que reçoivent les requêtes : des entiers, et des lignes à écrire.
fn parametres() -> HashMap<String, Value> {
    let ligne = |n: &str| {
        let carte = BTreeMap::from([(PropertyKey::new("n"), Value::from(n))]);
        Value::Map(Arc::new(carte))
    };
    HashMap::from([
        (
            "cles".to_string(),
            Value::List(vec![Value::Int64(1), Value::Int64(2)].into()),
        ),
        (
            "lignes".to_string(),
            Value::List(vec![ligne("a"), ligne("b")].into()),
        ),
    ])
}

/// Les lignes d'une requête, dans l'ordre où elles sortent, ou le message de son erreur.
fn essayer(db: &ObrainDB, langage: &str, requete: &str) -> Result<Vec<String>, String> {
    let resultat = (db.session()).execute_language(requete, langage, Some(parametres()));
    Ok((resultat.map_err(|e| e.to_string())?.rows.iter())
        .map(|ligne| ligne.iter().map(texte).collect::<Vec<_>>().join(" "))
        .collect())
}

fn lignes(db: &ObrainDB, langage: &str, requete: &str) -> Vec<String> {
    essayer(db, langage, requete).unwrap_or_else(|e| panic!("{langage} : {requete} : {e}"))
}

/// Deux nœuds et une relation, dont les identifiants sont de petits entiers.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let motif = "CREATE (:P {n: 'un', a: 7})-[:R {w: 1}]->(:P {n: 'deux', a: 8})";
    lignes(&db, "cypher", motif);
    // Sans quoi ces tests ne diraient rien.
    assert_eq!(
        lignes(&db, "cypher", "MATCH (p:P) RETURN id(p)"),
        ["1", "2"]
    );
    db
}

/// Joue chaque requête dans ses langages, et compare toutes ses lignes.
fn verifier(cas: &[(&[&str], &str, &[&str])]) {
    let db = base();
    for (langages, requete, attendues) in cas {
        for langage in *langages {
            assert_eq!(
                lignes(&db, langage, requete),
                *attendues,
                "{langage} : {requete}"
            );
        }
    }
}

#[test]
fn un_nombre_n_a_ni_propriete_ni_etiquette() {
    verifier(&[
        (LES_DEUX, "UNWIND [1, 2] AS x RETURN x.n", &["NULL", "NULL"]),
        (GQL, "FOR x IN [1, 2] RETURN x.n", &["NULL", "NULL"]),
        (LES_DEUX, "UNWIND $cles AS x RETURN x.n", &["NULL", "NULL"]),
        (
            LES_DEUX,
            "UNWIND range(1, 2) AS x RETURN x.n",
            &["NULL", "NULL"],
        ),
        (
            LES_DEUX,
            "UNWIND [1, 2, 9] AS x WITH x WHERE x.n = 'un' RETURN x",
            &[],
        ),
        (
            LES_DEUX,
            "UNWIND [1] AS x RETURN labels(x), type(x), id(x)",
            &["NULL NULL NULL"],
        ),
        (
            LES_DEUX,
            "UNWIND [1] AS x RETURN properties(x), keys(x), x['n']",
            &["NULL NULL NULL"],
        ),
        (CYPHER, "UNWIND [1] AS x RETURN x:P", &["NULL"]),
        (CYPHER, "UNWIND [1] AS x WITH x WHERE x:P RETURN x", &[]),
        (
            CYPHER,
            "UNWIND [1] AS x RETURN x {.n, y: x}, x {.*}",
            &["{n: NULL, y: 1} {}"],
        ),
        (
            LES_DEUX,
            "UNWIND [1, 2] AS x RETURN coalesce(x.n, '-'), CASE WHEN x.n = 'un' THEN 1 ELSE 0 END",
            &["- 0", "- 0"],
        ),
        (
            LES_DEUX,
            "UNWIND [1, 2] AS x RETURN x.n AS k, count(*) AS n",
            &["NULL 2"],
        ),
        (
            LES_DEUX,
            "UNWIND [1, 2] AS x RETURN count(x.n), max(x.n)",
            &["0 NULL"],
        ),
        (
            CYPHER,
            "RETURN [x IN [1, 2] | x.n], any(x IN [1, 2] WHERE x.n = 'un')",
            &["[NULL, NULL] false"],
        ),
        (
            CYPHER,
            "RETURN reduce(s = '', x IN [1, 2] | s + coalesce(x.n, '-'))",
            &["--"],
        ),
    ]);
}

/// Le nom qu'une clause donne à une valeur, et les noms que d'autres clauses lui donnent.
#[test]
fn un_nom_calcule_reste_une_valeur() {
    verifier(&[
        (
            LES_DEUX,
            "MATCH (p:P) WITH id(p) AS p RETURN p.n",
            &["NULL", "NULL"],
        ),
        (
            LES_DEUX,
            "UNWIND [1, 2] AS x WITH x AS y WITH y AS z RETURN z.n",
            &["NULL", "NULL"],
        ),
        (GQL, "FOR x IN [1, 2] LET y = x RETURN y.n", &["NULL"; 2]),
        (
            LES_DEUX,
            "MATCH (p:P) WITH id(p) AS k, count(*) AS c RETURN k.n, c.n",
            &["NULL NULL", "NULL NULL"],
        ),
        (
            LES_DEUX,
            "MATCH (p:P) WITH count(p) AS c RETURN c.n",
            &["NULL"],
        ),
        (
            LES_DEUX,
            "UNWIND [1, 2] AS x CALL { WITH x RETURN x.n AS k } RETURN x, k",
            &["1 NULL", "2 NULL"],
        ),
        (
            CYPHER,
            "UNWIND [1, 2] AS x RETURN [(a:P)-->(b:P) | coalesce(x.n, '-')] AS l",
            &["[-]", "[-]"],
        ),
        (
            LES_DEUX,
            "UNWIND [1, 2] AS x RETURN x, COUNT { MATCH (p:P) WHERE p.n = x.n } AS c",
            &["1 0", "2 0"],
        ),
        // Une liste où se mêlent un nombre et une carte.
        (
            CYPHER,
            "UNWIND [1, {n: 'm'}] AS x RETURN x.n, x {.*}",
            &["NULL {}", "m {n: m}"],
        ),
    ]);
}

/// Un tri par une propriété que la valeur n'a pas laisse les lignes comme elles sont.
#[test]
fn un_tri_ne_lit_pas_le_noeud_de_meme_numero() {
    // Trié par le nom des nœuds, 2 (« deux ») passerait devant 1 (« un »).
    verifier(&[
        (
            LES_DEUX,
            "UNWIND [1, 2] AS x RETURN x ORDER BY x.n, x",
            &["1", "2"],
        ),
        (
            LES_DEUX,
            "UNWIND [1, 2] AS x RETURN x.n AS n, x ORDER BY x.n, x LIMIT 1",
            &["NULL 1"],
        ),
        (
            LES_DEUX,
            "UNWIND [1, 2] AS x WITH x ORDER BY x.n, x RETURN collect(x)",
            &["[1, 2]"],
        ),
    ]);
}

/// Ce qu'une clause rend se trie dans sa colonne, même si l'alias a pris le nom de la variable
/// que l'expression lit.
#[test]
fn une_cle_ecrite_comme_une_colonne_est_cette_colonne() {
    verifier(&[
        (
            LES_DEUX,
            "MATCH (p:P) RETURN p.n AS p ORDER BY p.n",
            &["deux", "un"],
        ),
        (
            LES_DEUX,
            "MATCH (p:P) RETURN DISTINCT p.a AS p ORDER BY p.a DESC",
            &["8", "7"],
        ),
        (
            LES_DEUX,
            "MATCH (p:P) WITH p.a AS p ORDER BY -p.a RETURN p",
            &["8", "7"],
        ),
        (
            LES_DEUX,
            "MATCH (p:P) WITH DISTINCT p.a AS p ORDER BY -p.a RETURN p",
            &["8", "7"],
        ),
        (
            LES_DEUX,
            "MATCH (p:P) RETURN p.a AS p, count(*) AS c ORDER BY p.a DESC",
            &["8 1", "7 1"],
        ),
        (
            LES_DEUX,
            "UNWIND [{n: 2}, {n: 1}] AS x RETURN x.n AS x ORDER BY x.n",
            &["1", "2"],
        ),
    ]);
}

/// Une carte et une date sont des valeurs qui ont des champs.
#[test]
fn une_carte_et_une_date_se_lisent() {
    verifier(&[
        (
            LES_DEUX,
            "UNWIND [{n: 'a'}, {n: 'b'}] AS x RETURN x.n",
            &["a", "b"],
        ),
        (LES_DEUX, "UNWIND $lignes AS x RETURN x.n", &["a", "b"]),
        (
            LES_DEUX,
            "UNWIND $lignes AS x WITH x WHERE x.n = 'b' RETURN x.n",
            &["b"],
        ),
        (
            LES_DEUX,
            "UNWIND [{n: 'a', z: 3}] AS m RETURN m.n, m['z'], keys(m)",
            &["a 3 [n, z]"],
        ),
        // `properties(carte)` valait NULL, et `carte {.*}` une carte vide.
        (
            LES_DEUX,
            "UNWIND [{n: 'a', z: 3}] AS m RETURN properties(m)",
            &["{n: a, z: 3}"],
        ),
        (
            CYPHER,
            "WITH {n: 'a', z: 3} AS m RETURN m {.*}, m {.*, k: 1}, m {.z}",
            &["{n: a, z: 3} {k: 1, n: a, z: 3} {z: 3}"],
        ),
        (
            LES_DEUX,
            "UNWIND [date('2026-12-23')] AS d RETURN d.year, d.month",
            &["2026 12"],
        ),
    ]);
}

/// Un nœud qui passe par une liste y voyage comme son identifiant : il se lit encore.
#[test]
fn une_entite_sortie_d_une_liste_se_lit_encore() {
    verifier(&[
        (
            LES_DEUX,
            "MATCH (p:P) WITH collect(p) AS l UNWIND l AS q RETURN q.n, labels(q)",
            &["un [P]", "deux [P]"],
        ),
        (
            LES_DEUX,
            "MATCH ()-[r:R]->() WITH collect(r) AS l UNWIND l AS q RETURN q.w, type(q)",
            &["1 R"],
        ),
        (
            LES_DEUX,
            "MATCH (p:P) WITH p AS q, p.a AS a RETURN q.n, a",
            &["un 7", "deux 8"],
        ),
        (
            LES_DEUX,
            "MATCH (p:P) WITH max(p.a) AS m MATCH (q:P) WHERE q.a = m RETURN q.n",
            &["deux"],
        ),
        (
            CYPHER,
            "MATCH (p:P) WITH {e: p} AS m WITH m.e AS q RETURN q.n",
            &["un", "deux"],
        ),
        (
            LES_DEUX,
            "UNWIND [1, 2] AS x MATCH (p:P) WHERE id(p) = x RETURN p.n, x.n",
            &["un NULL", "deux NULL"],
        ),
    ]);
}

/// Ce qu'un motif reprend est une entité de la sorte qu'il attend, dans toutes les clauses.
#[test]
fn un_motif_ne_part_pas_d_une_valeur() {
    let db = base();
    for (langages, debut, motif) in [
        (LES_DEUX, "UNWIND [1, 2] AS x", "MATCH (x)-->(y) RETURN y.n"),
        (LES_DEUX, "UNWIND $cles AS x", "MATCH (x)-->(y) RETURN y.n"),
        (LES_DEUX, "UNWIND $cles AS x", "MATCH (y)-->(x) RETURN y.n"),
        (LES_DEUX, "UNWIND range(1, 2) AS x", "MATCH (x:P) RETURN x"),
        (
            LES_DEUX,
            "MATCH (p:P) WITH collect(id(p)) AS l UNWIND l AS x",
            "MATCH (x)-->(y) RETURN y.n",
        ),
        (
            LES_DEUX,
            "UNWIND [1, 2] AS x",
            "OPTIONAL MATCH (x)-->(y) RETURN y.n",
        ),
        (
            LES_DEUX,
            "UNWIND [1, 2] AS x",
            "OPTIONAL MATCH (y)-->(x) RETURN y.n",
        ),
        (
            LES_DEUX,
            "UNWIND [1, 2] AS x",
            "MATCH (p:P) WHERE EXISTS { MATCH (x)-->(p) } RETURN p.n",
        ),
        (
            LES_DEUX,
            "UNWIND [1, 2] AS x",
            "RETURN COUNT { MATCH (x)-->() } AS n",
        ),
        (
            LES_DEUX,
            "UNWIND [1, 2] AS x",
            "CALL { WITH x MATCH (x)-->(y) RETURN y.n AS n } RETURN n",
        ),
        (
            LES_DEUX,
            "UNWIND [1, 2] AS x",
            "CALL { WITH x MATCH (y)-->(x) RETURN y.n AS n } RETURN n",
        ),
        (
            LES_DEUX,
            "UNWIND [1] AS x",
            "MATCH (a:P)-[x]->(b:P) RETURN a.n",
        ),
        // Une relation, un chemin et une liste ne sont pas des nœuds non plus.
        (
            LES_DEUX,
            "MATCH (:P)-[x:R]->(:P)",
            "OPTIONAL MATCH (x)-->(y) RETURN y.n",
        ),
        (
            CYPHER,
            "MATCH x = (:P)-[:R]->(:P)",
            "MATCH (x)-->(y) RETURN y.n",
        ),
        (
            CYPHER,
            "MATCH (:P)-[x:R*1..2]->(:P)",
            "MATCH (x)-->(y) RETURN y.n",
        ),
        (
            CYPHER,
            "MATCH (x:P)",
            "OPTIONAL MATCH (:P)-[x]->(:P) RETURN x",
        ),
    ] {
        for langage in langages {
            let requete = format!("{debut} {motif}");
            match essayer(&db, langage, &requete) {
                Ok(lignes) => panic!("{langage} : {requete} : {lignes:?}"),
                Err(e) => assert!(
                    e.contains("la variable 'x' est déjà liée à"),
                    "{langage} : {requete} : {e}"
                ),
            }
        }
    }
}

/// Un nom qui n'est plus visible, ou que le corps d'un `CALL` n'importe pas, est libre.
#[test]
fn un_motif_reprend_un_nom_libre_ou_une_entite() {
    verifier(&[
        (
            LES_DEUX,
            "MATCH (a:P {n: 'un'}) WITH a.a AS x WITH 1 AS z MATCH (x:P) RETURN x.n",
            &["un", "deux"],
        ),
        (
            LES_DEUX,
            "UNWIND [5] AS x CALL { MATCH (x:P) RETURN x.n AS n } RETURN n, x",
            &["un 5", "deux 5"],
        ),
        (
            CYPHER,
            "UNWIND [5] AS x CALL { WITH x WITH x AS z MATCH (x:P) RETURN x.n AS n } RETURN n, x",
            &["un 5", "deux 5"],
        ),
        (
            LES_DEUX,
            "MATCH (p:P) WITH collect(p) AS l UNWIND l AS x MATCH (x)-->(y) RETURN y.n",
            &["deux"],
        ),
        (
            LES_DEUX,
            "MATCH (p:P) WITH max(p) AS x MATCH (y)-->(x) RETURN y.n",
            &["un"],
        ),
        (
            LES_DEUX,
            "MATCH (a:P)-[x:R]->(b:P) MATCH (a)-[x]->(b) RETURN a.n",
            &["un"],
        ),
        (
            CYPHER,
            "WITH NULL AS x OPTIONAL MATCH (x)-->(y) RETURN y.n",
            &["NULL"],
        ),
    ]);
}
