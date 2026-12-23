//! `ORDER BY` accepte toute expression, sur ce que la clause rend et sur ce qu'elle lit
//! (obrain#540).
//!
//! Une clé calculée échouait selon sa forme, avec une erreur interne ; ou elle se calculait là
//! où ses variables n'existent pas, valait NULL partout, et ne triait rien.
//!
//! Chaque requête est jouée en Cypher et en GQL.
#![cfg(all(feature = "cypher", feature = "gql"))]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn texte(valeur: &Value) -> String {
    match valeur {
        Value::String(s) => s.to_string(),
        autre => autre.to_string(),
    }
}

/// `(1 {n:'b', g:'x'})-[:R {w: 5}]->(2 {n:'a', g:'y'})-[:R {w: 3}]->(3 {n:'c', g:'x'})`.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (:P {id: 1, n: 'b', g: 'x'})-[:R {w: 5}]->(:P {id: 2, n: 'a', g: 'y'})\
             -[:R {w: 3}]->(:P {id: 3, n: 'c', g: 'x'})",
        )
        .unwrap();
    db
}

/// Les colonnes d'un résultat, et ses lignes dans l'ordre : les valeurs séparées d'une virgule.
type Rendu = (Vec<String>, Vec<String>);

/// Joue une requête dans les deux langages, qui doivent s'accorder.
fn jouer(db: &ObrainDB, requete: &str) -> Result<Rendu, String> {
    let [cypher, gql] = ["cypher", "gql"].map(|langage| {
        let rendu = db.session().execute_language(requete, langage, None);
        let rendu = rendu.map_err(|e| e.to_string())?;
        let lignes = (rendu.rows.iter())
            .map(|ligne| ligne.iter().map(texte).collect::<Vec<_>>().join(","))
            .collect();
        Ok((rendu.columns, lignes))
    });
    assert_eq!(cypher, gql, "{requete}");
    cypher
}

/// `lignes` : celles qui sont attendues, dans l'ordre, séparées par une espace.
fn verifier(db: &ObrainDB, cas: &[(&str, &str)]) {
    for (requete, lignes) in cas {
        let (colonnes, rendues) = jouer(db, requete).unwrap_or_else(|e| panic!("{requete} : {e}"));
        let attendues: Vec<&str> = lignes.split_whitespace().collect();
        assert_eq!(rendues, attendues, "{requete}");
        // Ce qui n'a servi qu'à trier ne sort pas.
        assert!(
            colonnes
                .iter()
                .all(|c| !c.starts_with("_tri") && c != "a_n"),
            "{requete} : {colonnes:?}"
        );
    }
}

#[test]
fn une_cle_lit_ce_que_la_clause_rend_et_ce_qu_elle_lit() {
    verifier(
        &base(),
        &[
            // Ce qu'elle rend, sous un alias.
            ("MATCH (a:P) RETURN a.id AS i ORDER BY i * -1", "3 2 1"),
            (
                "MATCH (a:P) RETURN a.id + 1 AS j ORDER BY a.id + 1 DESC",
                "4 3 2",
            ),
            (
                "MATCH (a:P) RETURN a.id + 1 ORDER BY a.id + 1 DESC",
                "4 3 2",
            ),
            ("MATCH (a:P) RETURN a.n AS a ORDER BY a DESC", "c b a"),
            (
                "MATCH (a:P) WITH {x: a.n} AS m RETURN m.x AS x ORDER BY m.x",
                "a b c",
            ),
            ("RETURN 1 AS x ORDER BY -x", "1"),
            // Ce qu'elle ne rend pas.
            ("MATCH (a:P) RETURN a.id ORDER BY a.n", "2 1 3"),
            ("MATCH (a:P) RETURN a.id ORDER BY a DESC", "3 2 1"),
            (
                "MATCH (a:P) WITH a, a.n AS u RETURN a.id ORDER BY u",
                "2 1 3",
            ),
            (
                "MATCH (a:P) WITH a.id AS i, a.n AS u RETURN i + 1 ORDER BY u, i",
                "3 2 4",
            ),
            (
                "UNWIND [3, 1, 2] AS x RETURN x * 2 AS d ORDER BY x",
                "2 4 6",
            ),
            ("MATCH (a:P)-[r:R]->() RETURN a.id ORDER BY r.w * -1", "1 2"),
            (
                "MATCH (a:P) RETURN a.id ORDER BY [x IN [a.id] | x * -1][0]",
                "3 2 1",
            ),
            (
                "MATCH (a:P) RETURN a.id ORDER BY any(x IN [2, 3] WHERE x = a.id) DESC, a.id",
                "2 3 1",
            ),
            (
                "MATCH (a:P) RETURN a.id ORDER BY reduce(s = 0, x IN [1, 2] | s - x * a.id)",
                "3 2 1",
            ),
            // Deux clés qui calculent la même chose, ou qui lisent la même colonne.
            (
                "MATCH (a:P) RETURN a.id ORDER BY toUpper(a.n), toUpper(a.n) DESC",
                "2 1 3",
            ),
            (
                "MATCH (a:P) RETURN a.id % 2 AS r, a.id ORDER BY r * 2, r + 1, a.id DESC",
                "0,2 1,3 1,1",
            ),
            // Les deux à la fois.
            (
                "MATCH (a:P) RETURN 10 - a.id AS i ORDER BY i + 2 * a.id DESC",
                "7 8 9",
            ),
            // Une entité rendue se lit encore comme une entité.
            (
                "MATCH (a:P)-[r:R]->() RETURN a.id, r AS q ORDER BY type(q), q.w LIMIT 0",
                "",
            ),
            (
                "MATCH (a:P) WITH a AS b RETURN b.id ORDER BY labels(b)[0], id(b) DESC",
                "3 2 1",
            ),
        ],
    );
    let (colonnes, lignes) = jouer(&base(), "MATCH (a:P) RETURN * ORDER BY a.n").unwrap();
    assert_eq!((colonnes, lignes.len()), (vec!["a".to_string()], 3));
}

/// Un alias cache la variable de même nom, sauf dans une expression que la clause rend.
#[test]
fn un_alias_cache_la_variable_de_meme_nom() {
    let saut = "MATCH (a:P)-[:R]->(b:P)";
    let db = base();
    verifier(
        &db,
        &[
            ("MATCH (a:P) RETURN a.n AS a ORDER BY a.n DESC", "c b a"),
            (
                "MATCH (a:P) RETURN toUpper(a.n) AS a ORDER BY toUpper(a.n) + 'z' DESC",
                "C B A",
            ),
        ],
    );
    for (suite, lignes) in [
        ("RETURN b.id AS a, 9 - b.id AS b ORDER BY a", "2,7 3,6"),
        ("RETURN b.id AS a, 9 - b.id AS b ORDER BY b", "3,6 2,7"),
        (
            "RETURN DISTINCT b.id AS a, 9 - b.id AS b ORDER BY b",
            "3,6 2,7",
        ),
        (
            "WITH b AS a, a AS b ORDER BY a.n DESC RETURN a.id, b.id",
            "3,2 2,1",
        ),
        (
            "WITH b AS a, a AS b ORDER BY b.n DESC RETURN a.id, b.id",
            "2,1 3,2",
        ),
        (
            "WITH b AS a, a AS b ORDER BY a DESC RETURN a.id, b.id",
            "3,2 2,1",
        ),
        (
            "WITH DISTINCT b AS a, a AS b ORDER BY a DESC RETURN a.id, b.id",
            "3,2 2,1",
        ),
    ] {
        verifier(&db, &[(&format!("{saut} {suite}"), lignes)]);
    }
}

/// Deux `rand()` sont deux tirages : la clé lit celui de sa colonne.
#[test]
fn une_cle_lit_le_tirage_de_sa_colonne() {
    let db = base();
    for langage in ["cypher", "gql"] {
        for (cle, sens) in [("s", 1.0), ("s * -1", -1.0)] {
            let requete =
                format!("UNWIND range(1, 50) AS x RETURN rand() AS r, rand() AS s ORDER BY {cle}");
            let rendu = db
                .session()
                .execute_language(&requete, langage, None)
                .unwrap();
            let lignes: Vec<[f64; 2]> = (rendu.rows.iter())
                .map(|ligne| [0, 1].map(|rang| ligne[rang].as_float64().unwrap() * sens))
                .collect();
            assert!(lignes.iter().any(|[r, s]| r != s), "{langage} : {requete}");
            assert!(
                lignes.is_sorted_by_key(|[_, s]| *s),
                "{langage} : {requete}"
            );
        }
    }
}

#[test]
fn une_cle_lit_la_longueur_d_un_chemin() {
    let chemins = "MATCH p = (a:P {id: 1})-[:R*]->(b)";
    let db = base();
    for (suite, lignes) in [
        ("RETURN b.id ORDER BY length(p) DESC", "3 2"),
        (
            "RETURN b.id, length(p) AS l ORDER BY length(p) DESC",
            "3,2 2,1",
        ),
        ("RETURN length(p) AS l ORDER BY l DESC", "2 1"),
        (
            "RETURN DISTINCT length(p) AS l ORDER BY length(p) DESC",
            "2 1",
        ),
        ("RETURN b.id ORDER BY size(nodes(p)) DESC", "3 2"),
        ("WITH b ORDER BY length(p) DESC RETURN b.id", "3 2"),
        ("WITH p AS q, b RETURN b.id ORDER BY length(q) DESC", "3 2"),
    ] {
        verifier(&db, &[(&format!("{chemins} {suite}"), lignes)]);
    }
    let renomme = format!("{chemins} RETURN p AS q ORDER BY length(q) DESC LIMIT 1");
    assert_eq!(jouer(&db, &renomme).unwrap().1, ["<(1)-[1]-(2)-[2]-(3)>"]);
}

#[test]
fn un_with_se_trie_comme_un_return() {
    verifier(
        &base(),
        &[
            ("MATCH (a:P) WITH a ORDER BY a.n RETURN a.id", "2 1 3"),
            (
                "MATCH (a:P) WITH a ORDER BY toUpper(a.n) DESC RETURN a.id",
                "3 1 2",
            ),
            (
                "MATCH (a:P) WITH a ORDER BY coalesce(a.z, 0), a.n RETURN a.id",
                "2 1 3",
            ),
            (
                "MATCH (a:P) WITH a.id AS i ORDER BY toUpper(a.n) RETURN i",
                "2 1 3",
            ),
            (
                "MATCH (a:P) WITH a.id AS i ORDER BY i * -1 RETURN i",
                "3 2 1",
            ),
            (
                "MATCH (a:P) WITH 10 - a.id AS i ORDER BY i + 2 * a.id DESC RETURN i",
                "7 8 9",
            ),
            ("MATCH (a:P) WITH a ORDER BY a.n LIMIT 2 RETURN a.id", "2 1"),
            // Le nœud reste un nœud : la suite peut en repartir.
            (
                "MATCH (a:P) WITH a ORDER BY toUpper(a.n) LIMIT 1 MATCH (a)-[:R]->(b) RETURN b.id",
                "3",
            ),
            (
                "MATCH (a:P) WITH DISTINCT a.g AS g ORDER BY toUpper(a.g) DESC RETURN g",
                "y x",
            ),
            (
                "MATCH (a:P) WITH * ORDER BY toUpper(a.n) DESC RETURN a.id",
                "3 1 2",
            ),
            (
                "MATCH (a:P) WITH a ORDER BY a.n LIMIT 2 WHERE a.id > 1 RETURN a.id",
                "2",
            ),
        ],
    );
    let (colonnes, _) = jouer(&base(), "MATCH (a:P) WITH a ORDER BY a.n RETURN *").unwrap();
    assert_eq!(colonnes, ["a"]);
}

#[test]
fn apres_un_agregat_une_cle_lit_les_groupes_et_les_agregats() {
    verifier(
        &base(),
        &[
            (
                "MATCH (a:P) RETURN a.g, count(*) ORDER BY count(*) DESC, a.g",
                "x,2 y,1",
            ),
            (
                "MATCH (a:P) RETURN a.g AS g, count(*) AS c ORDER BY count(*), g",
                "y,1 x,2",
            ),
            (
                "MATCH (a:P) RETURN a.g AS g, count(*) AS c ORDER BY c * -1",
                "x,2 y,1",
            ),
            (
                "MATCH (a:P) RETURN a.g AS g, count(*) AS c ORDER BY toUpper(a.g) DESC",
                "y,1 x,2",
            ),
            (
                "MATCH (a:P) RETURN a.g AS g, count(*) AS c ORDER BY toUpper(g) DESC",
                "y,1 x,2",
            ),
            // Un agrégat que la clause ne rend pas.
            (
                "MATCH (a:P) RETURN a.g AS g, count(*) AS c ORDER BY max(a.id)",
                "y,1 x,2",
            ),
            (
                "MATCH (a:P) RETURN a.g, count(*) ORDER BY max(a.id) - min(a.id)",
                "y,1 x,2",
            ),
            (
                "MATCH (a:P) RETURN a.g AS g, max(a.id) AS m ORDER BY m - min(a.id)",
                "y,2 x,3",
            ),
            (
                "MATCH (a:P) WITH a.g AS g, count(*) AS c ORDER BY max(a.id) RETURN g, c",
                "y,1 x,2",
            ),
            (
                "MATCH (a:P) WITH a.g AS g, collect(a.id) AS ids ORDER BY size(ids) RETURN g",
                "y x",
            ),
            (
                "MATCH p = (a:P)-[:R*]->() RETURN a.id AS i, max(length(p)) AS l \
                 ORDER BY max(length(p)), i",
                "2,1 1,2",
            ),
            (
                "MATCH (a:P) WITH a, count(*) ORDER BY max(a.id) DESC RETURN a.id",
                "3 2 1",
            ),
            // Le groupe est un nœud : ses propriétés aussi se lisent.
            (
                "MATCH (a:P)-[:R]-() WITH a, count(*) AS c ORDER BY a.n RETURN a.id, c",
                "2,2 1,1 3,1",
            ),
            (
                "MATCH (a:P) RETURN DISTINCT a.g, count(*) ORDER BY count(*)",
                "y,1 x,2",
            ),
            (
                "MATCH (a:P) WITH DISTINCT a.g AS g, count(*) AS c ORDER BY count(*) DESC RETURN g",
                "x y",
            ),
        ],
    );
}

#[test]
fn apres_un_distinct_une_cle_lit_ce_qu_il_rend() {
    verifier(
        &base(),
        &[
            ("MATCH (a:P) RETURN DISTINCT a.g ORDER BY a.g DESC", "y x"),
            (
                "MATCH (a:P) RETURN DISTINCT a.g AS g ORDER BY toUpper(a.g) DESC",
                "y x",
            ),
            (
                "MATCH (a:P) RETURN DISTINCT a.g AS g ORDER BY toUpper(g) DESC LIMIT 1",
                "y",
            ),
        ],
    );
    // Un nœud rendu garde ses propriétés, son identifiant et ses étiquettes.
    let db = base();
    for (requete, premier) in [
        (
            "MATCH (a:P)-[:R]-() RETURN DISTINCT a ORDER BY id(a) DESC",
            "3",
        ),
        (
            "MATCH (a:P)-[:R]-() RETURN DISTINCT a ORDER BY toUpper(a.n)",
            "2",
        ),
        (
            "MATCH (a:P)-[:R]-() RETURN DISTINCT a AS b ORDER BY a.n",
            "2",
        ),
        (
            "MATCH (a:P)-[:R]-() RETURN DISTINCT * ORDER BY labels(a)[0], a.n DESC",
            "3",
        ),
    ] {
        let (colonnes, lignes) = jouer(&db, requete).unwrap();
        assert_eq!((colonnes.len(), lignes.len()), (1, 3), "{requete}");
        assert!(
            lignes[0].contains(&format!("id: {premier},")),
            "{requete} : {lignes:?}"
        );
    }
}

#[test]
fn une_cle_peut_porter_une_sous_requete() {
    verifier(
        &base(),
        &[
            (
                "MATCH (a:P) RETURN a.id ORDER BY COUNT { (a)-->() }, a.id",
                "3 1 2",
            ),
            (
                "MATCH (a:P) RETURN a.id ORDER BY COUNT { MATCH (a)--(b) WHERE b.id < a.id } DESC, \
                 a.id DESC",
                "3 2 1",
            ),
            (
                "MATCH (a:P) RETURN a.id ORDER BY size([(a)-->(b) | b]), a.id",
                "3 1 2",
            ),
            (
                "MATCH (a:P) WITH a ORDER BY COUNT { (a)-->() }, a.id RETURN a.id",
                "3 1 2",
            ),
        ],
    );
}

/// Ce que l'un des deux langages seul sait écrire.
#[test]
fn les_formes_propres_a_un_langage() {
    let db = base();
    let ids = |langage: &str, requete: &str| -> String {
        let rendu = db.session().execute_language(requete, langage, None);
        let rendu = rendu.unwrap_or_else(|e| panic!("{langage} : {requete} : {e}"));
        let lignes: Vec<String> = rendu.rows.iter().map(|ligne| texte(&ligne[0])).collect();
        lignes.join(" ")
    };
    for (langage, requete, attendu) in [
        // Un filtre garde l'ordre : le tri passe dessous.
        (
            "cypher",
            "MATCH (a:P) WITH a.id AS i WHERE i > 1 ORDER BY i * -1 RETURN i",
            "3 2",
        ),
        (
            "gql",
            "MATCH (a:P) RETURN a.id ORDER BY nullif(a.n, 'b') NULLS FIRST",
            "1 2 3",
        ),
        (
            "gql",
            "MATCH (a:P) RETURN a.id ORDER BY nullif(a.n, 'b') DESC NULLS LAST",
            "3 2 1",
        ),
        (
            "gql",
            "CALL obrain.pagerank() YIELD node_id, score RETURN node_id ORDER BY node_id * -1",
            "3 2 1",
        ),
    ] {
        assert_eq!(ids(langage, requete), attendu, "{langage} : {requete}");
    }
}

/// Une clé hors de portée est une erreur de la requête, qui dit laquelle : pas une erreur
/// interne, ni un tri qui n'ordonne rien.
#[test]
fn une_cle_hors_de_portee_est_refusee() {
    let db = base();
    for (requete, dit) in [
        ("MATCH (a:P) RETURN DISTINCT a.g AS g ORDER BY a.id", "'a'"),
        (
            "MATCH (a:P) WITH DISTINCT a.g AS g ORDER BY a.id RETURN g",
            "'a'",
        ),
        (
            "MATCH (a:P) RETURN a.g AS g, count(*) AS c ORDER BY a.id",
            "'a'",
        ),
        (
            "MATCH (a:P) RETURN a.g AS g, count(*) AS c ORDER BY toUpper(a.n)",
            "'a'",
        ),
        ("MATCH (a:P) RETURN a.id AS i ORDER BY zzz", "'zzz'"),
        // Un agrégat demande une clause qui agrège.
        ("MATCH (a:P) RETURN a.g AS g ORDER BY count(*)", "agrégat"),
        (
            "MATCH (a:P) WITH a.g AS g, count(*) AS c RETURN g ORDER BY max(c)",
            "agrégat",
        ),
        (
            "MATCH (a:P) RETURN DISTINCT a.g, count(*) AS c ORDER BY max(a.id)",
            "DISTINCT",
        ),
        (
            "MATCH (a:P) WITH DISTINCT a.g AS g, count(*) AS c ORDER BY max(a.id) RETURN g",
            "DISTINCT",
        ),
        // Une sous-requête sur un alias, ou après un DISTINCT.
        (
            "MATCH (a:P) RETURN a AS b ORDER BY COUNT { (b)-->() }",
            "sous-requête",
        ),
        (
            "MATCH (a:P) RETURN DISTINCT a ORDER BY COUNT { (a)-->() }",
            "sous-requête",
        ),
    ] {
        let erreur = jouer(&db, requete).expect_err(requete);
        assert!(erreur.contains(dit), "{requete} : {erreur}");
        assert!(!erreur.contains("Internal"), "{requete} : {erreur}");
    }
}

/// Contre un tri fait en Rust, sur des valeurs tirées au hasard, avec des ex æquo : ils gardent
/// leur ordre d'arrivée.
#[test]
fn le_meme_ordre_qu_un_tri_fait_a_part() {
    let db = ObrainDB::new_in_memory();
    let mut graine = 7_u64;
    let lignes: Vec<(i64, i64)> = (0..300)
        .map(|k| {
            graine = graine
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (k, i64::try_from(graine >> 40).unwrap() % 40)
        })
        .collect();
    for (k, v) in &lignes {
        db.session()
            .create_node_with_props(&["T"], [("k", Value::Int64(*k)), ("v", Value::Int64(*v))]);
    }
    type Cle = fn(i64, i64) -> (i64, i64);
    let cas: [(&str, &str, Cle); 7] = [
        ("t.k AS k", "t.v", |_, v| (v, 0)),
        ("t.k AS k", "t.v DESC", |_, v| (-v, 0)),
        ("t.k AS k, t.v AS v", "v * -1", |_, v| (-v, 0)),
        ("t.k AS k, t.v AS v", "v % 7, k DESC", |k, v| (v % 7, -k)),
        ("t.k AS k, t.v AS v", "abs(v - 20), t.k", |k, v| {
            ((v - 20).abs(), k)
        }),
        ("t.k AS k", "k + t.v", |k, v| (k + v, 0)),
        (
            "t.k AS k",
            "CASE WHEN t.v > 20 THEN 0 ELSE 1 END",
            |_, v| (i64::from(v <= 20), 0),
        ),
    ];
    for (colonnes, cle, calcul) in cas {
        let mut attendues = lignes.clone();
        attendues.sort_by_key(|&(k, v)| calcul(k, v));
        let attendues: Vec<String> = attendues.iter().map(|(k, _)| k.to_string()).collect();
        for (fenetre, debut, fin) in [("", 0, 300), ("LIMIT 10", 0, 10), ("SKIP 5 LIMIT 7", 5, 12)]
        {
            for clause in [
                format!("MATCH (t:T) RETURN {colonnes} ORDER BY {cle} {fenetre}"),
                format!("MATCH (t:T) WITH {colonnes} ORDER BY {cle} {fenetre} RETURN k"),
            ] {
                let (_, rendues) = jouer(&db, &clause).unwrap_or_else(|e| panic!("{clause} : {e}"));
                let rendues: Vec<&str> = rendues
                    .iter()
                    .map(|l| l.split(',').next().unwrap())
                    .collect();
                assert_eq!(rendues, attendues[debut..fin], "{clause}");
            }
        }
    }
}
