//! Une propriété se lit sur SON entité, quel que soit l'opérateur traversé
//! (obrain-db/obrain#507).
//!
//! Nœuds et arêtes numérotent chacun depuis le même départ : l'entier 5 désigne le
//! plus souvent un nœud ET une arête. Une colonne recopiée comme des entiers par un
//! tri, un `DISTINCT`, un `UNWIND`, un `CALL`, une jointure ou un agrégat perdait la
//! nature de ses identifiants, et la lecture suivante se trompait d'entité, sans
//! erreur :
//!
//! - `r.c` rendait la propriété `c` du NŒUD de même numéro ;
//! - `x.seul`, absente du nœud `x`, rendait celle de l'ARÊTE de même numéro — après un
//!   simple `OPTIONAL MATCH` ou `EXISTS`.
//!
//! Le graphe est fait pour que chaque confusion se voie : les deux séries se
//! recouvrent, `c` existe des deux côtés avec des valeurs différentes, et `seul` n'existe
//! que sur les arêtes. L'attendu est calculé ici, sans le moteur.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher --test nature_des_identifiants_507
//! ```
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// Un centre `a`, et `n` relations `(a)-[:R {c: rang, seul: 'e'}]->(x:X {k: rang, c: 100000 + rang})`.
/// Un nœud `:Z` isolé sert aux produits et aux jointures.
fn base(n: i64) -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let s = db.session();
    s.execute_cypher("CREATE (:Centre {k: 'a'}), (:Z {k: 'z', c: -1})")
        .unwrap();
    s.execute_cypher(&format!(
        "MATCH (a:Centre) UNWIND range(1, {n}) AS i \
         CREATE (a)-[:R {{c: i, seul: 'e'}}]->(:X {{k: i, c: 100000 + i}})"
    ))
    .unwrap();
    // Les deux séries se recouvrent bien : sans cela le test ne prouverait rien.
    let communs = s
        .execute_cypher("MATCH ()-[r:R]->() MATCH (x) WHERE id(x) = id(r) RETURN count(*)")
        .unwrap()
        .rows[0][0]
        .clone();
    assert!(
        matches!(communs, Value::Int64(v) if v >= n / 2),
        "montage : identifiants de nœuds et d'arêtes disjoints ({communs:?})"
    );
    db
}

const DEBUT: &str = "MATCH (a:Centre)-[r:R]->(x:X)";
/// Propriété brute, expression, propriété homonyme du nœud, propriété absente du nœud
/// (brute, puis dans une expression).
const LECTURES: &str = "x.k, r.c, r.c * 2, x.c, x.seul, coalesce(x.seul, 'absente')";

fn attendu(n: i64) -> Vec<Vec<Value>> {
    (1..=n)
        .map(|i| {
            vec![
                Value::Int64(i),
                Value::Int64(i),
                Value::Int64(2 * i),
                Value::Int64(100_000 + i),
                Value::Null,
                Value::String("absente".into()),
            ]
        })
        .collect()
}

fn lignes(db: &ObrainDB, langage: &str, requete: &str) -> Vec<Vec<Value>> {
    let mut r = db
        .session()
        .execute_language(requete, langage, None)
        .unwrap_or_else(|e| panic!("[{langage}] {requete}\n{e}"))
        .rows;
    r.sort_by_key(|l| match l.first() {
        Some(Value::Int64(k)) => *k,
        _ => i64::MIN,
    });
    r
}

/// `(ce qui sépare la liaison de sa lecture, la requête)`.
fn formes() -> Vec<(&'static str, String)> {
    let suite = |milieu: &str| format!("{DEBUT} {milieu} RETURN {LECTURES}");
    vec![
        ("rien (témoin)", suite("")),
        ("tri", suite("WITH r, x ORDER BY x.k")),
        ("tri borné", suite("WITH r, x ORDER BY x.k LIMIT 1000000")),
        ("DISTINCT", suite("WITH DISTINCT r, x")),
        ("SKIP et LIMIT", suite("WITH r, x SKIP 0 LIMIT 1000000")),
        ("alias", suite("WITH r AS q, x AS y WITH q AS r, y AS x")),
        ("UNWIND", suite("UNWIND [1] AS i")),
        ("CALL", suite("CALL { WITH x MATCH (x) RETURN x.k AS kk }")),
        (
            "CALL, lecture à l'intérieur",
            format!(
                "{DEBUT} CALL {{ WITH r, x RETURN r.c AS c, r.c * 2 AS d, x.c AS e, x.seul AS f, \
                 coalesce(x.seul, 'absente') AS g }} RETURN x.k, c, d, e, f, g"
            ),
        ),
        ("produit, à gauche", suite(", (z:Z)")),
        (
            "produit, à droite",
            format!("MATCH (z:Z) {DEBUT} RETURN {LECTURES}"),
        ),
        ("second MATCH indépendant", suite("MATCH (z:Z)")),
        (
            "OPTIONAL MATCH sans correspondance",
            suite("OPTIONAL MATCH (x)-[:NON]->(y)"),
        ),
        (
            "OPTIONAL MATCH avec correspondance",
            suite("OPTIONAL MATCH (x)<-[:R]-(y:Centre)"),
        ),
        ("OPTIONAL MATCH non corrélé", suite("OPTIONAL MATCH (y:Z)")),
        (
            "EXISTS",
            suite("WHERE EXISTS { MATCH (x)<-[:R]-(:Centre) }"),
        ),
        (
            "EXISTS à extrémité liée",
            suite("WHERE EXISTS { MATCH (x)<-[:R]-(a) }"),
        ),
        (
            "NOT EXISTS",
            suite("WHERE NOT EXISTS { MATCH (x)-[:NON]->() }"),
        ),
        ("groupe", suite("WITH r, x, count(*) AS n")),
        (
            "tri puis groupe puis DISTINCT",
            suite("WITH r, x ORDER BY x.k WITH r, x, count(*) AS n WITH DISTINCT r, x"),
        ),
        (
            "tri puis saut",
            suite("WITH a, r, x ORDER BY x.k MATCH (x)<-[:R]-(a)"),
        ),
        (
            "tri puis longueur variable",
            suite("WITH a, r, x ORDER BY x.k MATCH (x)<-[:R*1..1]-(a)"),
        ),
        (
            "tri puis OPTIONAL MATCH",
            suite("WITH r, x ORDER BY x.k OPTIONAL MATCH (x)-[:NON]->(y)"),
        ),
        (
            "compréhension de motif",
            suite("WITH r, x, [(x)<-[:R]-(y) | y.k] AS ks"),
        ),
        (
            "filtre après tri",
            suite("WITH r, x ORDER BY x.k WHERE r.c > 0 AND x.seul IS NULL"),
        ),
        (
            "nom réutilisé",
            format!(
                "MATCH ()-[x:R]->() WITH count(x) AS n MATCH (r:Z) WITH count(r) AS m {DEBUT} WITH r, x ORDER BY x.k RETURN {LECTURES}"
            ),
        ),
    ]
}

fn verifier(n: i64) {
    let db = base(n);
    let attendu = attendu(n);
    for (nom, requete) in formes() {
        for langage in ["cypher", "gql"] {
            let obtenu = lignes(&db, langage, &requete);
            assert_eq!(obtenu.len(), attendu.len(), "[{langage}] {nom}\n{requete}");
            for (o, a) in obtenu.iter().zip(&attendu) {
                assert_eq!(o, a, "[{langage}] {nom}, {n} relations\n{requete}");
            }
        }
    }
}

#[test]
fn chaque_forme_lit_la_bonne_entite() {
    verifier(3);
}

/// Au-delà d'un lot de 2 048 lignes : la nature tient d'un lot à l'autre.
#[test]
fn chaque_forme_lit_la_bonne_entite_au_dela_d_un_lot() {
    verifier(2_500);
}

/// Les écritures qui laissent passer leurs lignes : la relation et le nœud lus après
/// elles sont les mêmes qu'avant. Une base neuve par forme.
#[test]
fn les_ecritures_laissent_passer_la_bonne_entite() {
    for ecriture in [
        "SET x.t = 1",
        "SET r.t = 1",
        "SET x:Marque",
        "MERGE (m:M {k: 1})",
        "MERGE (a)-[q:T]->(x)",
        "CREATE (m:M {k: 1})",
        "CREATE (a)-[q:T {c: -9, seul: 'q'}]->(x)",
    ] {
        for langage in ["cypher", "gql"] {
            let db = base(5);
            assert_eq!(
                lignes(
                    &db,
                    langage,
                    &format!("{DEBUT} {ecriture} RETURN {LECTURES}")
                ),
                attendu(5),
                "[{langage}] {ecriture}"
            );
        }
    }
}

/// L'entité que la requête vient de créer : son identifiant sort typé de l'opérateur.
#[test]
fn une_relation_creee_se_lit_dans_la_meme_requete() {
    for langage in ["cypher", "gql"] {
        let db = ObrainDB::new_in_memory();
        assert_eq!(
            lignes(
                &db,
                langage,
                "CREATE (a:N {c: 1000})-[r:R {c: 5, seul: 'e'}]->(b:N {c: 2000}) \
                 RETURN r.c, r.c * 2, a.c, b.c, a.seul, b.seul"
            ),
            vec![vec![
                Value::Int64(5),
                Value::Int64(10),
                Value::Int64(1000),
                Value::Int64(2000),
                Value::Null,
                Value::Null,
            ]],
            "[{langage}]"
        );
    }
}

/// Les premières lignes d'un `OPTIONAL MATCH` sont sans correspondance, sur plus d'un
/// lot : la colonne commence par des NULL et doit quand même prendre sa nature.
#[test]
fn des_premieres_lignes_sans_correspondance_ne_font_pas_perdre_la_nature() {
    let db = ObrainDB::new_in_memory();
    let s = db.session();
    s.execute_cypher("UNWIND range(1, 2600) AS i CREATE (:X {k: i, w: -i})")
        .unwrap();
    s.execute_cypher(
        "MATCH (x:X) WHERE x.k > 2590 CREATE (x)-[:S {w: x.k * 10, seul: 'e'}]->(:Y {n: x.k})",
    )
    .unwrap();
    for langage in ["cypher", "gql"] {
        for milieu in ["", "WITH x, s, y ORDER BY x.k", "WITH DISTINCT x, s, y"] {
            let obtenu = lignes(
                &db,
                langage,
                &format!(
                    "MATCH (x:X) OPTIONAL MATCH (x)-[s:S]->(y:Y) {milieu} \
                     RETURN x.k, s.w, s.w + 1, y.n, x.seul, y.seul"
                ),
            );
            assert_eq!(obtenu.len(), 2_600, "[{langage}] {milieu}");
            for ligne in &obtenu {
                let Value::Int64(k) = ligne[0] else {
                    panic!("{ligne:?}")
                };
                let attendu = if k > 2_590 {
                    [
                        Value::Int64(k * 10),
                        Value::Int64(k * 10 + 1),
                        Value::Int64(k),
                    ]
                } else {
                    [Value::Null, Value::Null, Value::Null]
                };
                assert_eq!(&ligne[1..4], &attendu, "[{langage}] {milieu}, k = {k}");
                assert_eq!(&ligne[4..], &[Value::Null, Value::Null], "k = {k}");
            }
        }
    }
}
