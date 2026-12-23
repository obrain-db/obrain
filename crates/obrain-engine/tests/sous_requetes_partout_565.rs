//! Une sous-requête répond la même chose partout où on l'écrit (obrain#565).
//!
//! `WHERE a.v = 3 OR EXISTS { … }` devenait une union de deux filtres, dédoublonnée : elle
//! perdait les lignes en double, et chaque branche rejouait l'entrée, écritures comprises.
//! Ailleurs, un raccourci ne retenait du motif que son départ, son sens et ses types : une
//! étiquette, un nombre de sauts, un bout déjà lié s'y perdaient, sans erreur.
#![cfg(all(feature = "cypher", feature = "gql"))]

use std::collections::BTreeSet;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const DEUX: [&str; 2] = ["cypher", "gql"];

fn base(ecriture: &str) -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session().execute_cypher(ecriture).unwrap();
    db
}

/// `a1` et `a2` ont une relation, `a2` en a une deuxième derrière la première, `a3` aucune.
const TROIS: &str = "CREATE (:A {v: 1})-[:R]->(:B {w: 1}), \
                            (:A {v: 2})-[:R]->(:B {w: 2})-[:R]->(:C {w: 3}), \
                            (:A {v: 3})";

fn texte(valeur: &Value) -> String {
    match valeur {
        Value::String(s) => s.to_string(),
        Value::Null => "NULL".to_string(),
        autre => autre.to_string(),
    }
}

/// Les lignes d'une requête, triées.
fn jouer(db: &ObrainDB, langage: &str, requete: &str) -> Result<Vec<String>, String> {
    let resultat = db.session().execute_language(requete, langage, None);
    let mut lignes: Vec<String> = (resultat.map_err(|e| e.to_string())?.rows.iter())
        .map(|ligne| ligne.iter().map(texte).collect::<Vec<_>>().join(" "))
        .collect();
    lignes.sort();
    Ok(lignes)
}

fn lignes(db: &ObrainDB, langage: &str, requete: &str) -> Vec<String> {
    jouer(db, langage, requete).unwrap_or_else(|e| panic!("{langage} : {requete} : {e}"))
}

// ---------------------------------------------------------------------------
// Le même motif, à chaque place
// ---------------------------------------------------------------------------

/// Un motif, et les `v` des `a` pour lesquels il trouve quelque chose.
const MOTIFS: &[(&str, &[i64])] = &[
    ("(a)-[:R]->()", &[1, 2]),
    ("(a)-[]-()", &[1, 2]),
    ("(a)<-[:R]-()", &[]),
    ("(a)-[:S]->()", &[]),
    // Le départ redit son étiquette, ou en demande une autre.
    ("(a:A)-[:R]->()", &[1, 2]),
    ("(a:Z)-[:R]->()", &[]),
    // Plus d'un saut.
    ("(a)-[:R*2]->()", &[2]),
    ("(a)-[:R*1..2]->(:C)", &[2]),
    ("(a)-[:R]->()-[:R]->()", &[2]),
    ("(a)-[:R]->()-[:S]->()", &[]),
    // L'arrivée est décrite.
    ("(a)-[:R]->(:B {w: 2})", &[2]),
    ("(a)-[:R]->(b) WHERE b.w = a.v - 1", &[]),
    ("(b)<-[:R]-(a) WHERE b.w = a.v", &[1, 2]),
    // Rien n'y vient de la ligne.
    ("(:B)-[:R]->()", &[1, 2, 3]),
    ("(:Z)-[:R]->()", &[]),
];

type Suite = fn(&BTreeSet<i64>) -> Vec<i64>;

/// Une requête où `{}` est la sous-requête, et ce qu'elle rend quand celle-ci est vraie pour
/// les `v` donnés.
const PLACES: &[(&str, Suite)] = &[
    ("MATCH (a:A) WHERE {} RETURN a.v", |vrais| {
        vrais.iter().copied().collect()
    }),
    ("MATCH (a:A) WHERE NOT ({}) RETURN a.v", |vrais| {
        (1..=3).filter(|v| !vrais.contains(v)).collect()
    }),
    ("MATCH (a:A) WHERE a.v < 2 AND {} RETURN a.v", |vrais| {
        vrais.iter().copied().filter(|v| *v < 2).collect()
    }),
    ("MATCH (a:A) WHERE a.v = 3 OR {} RETURN a.v", |vrais| {
        (1..=3).filter(|v| *v == 3 || vrais.contains(v)).collect()
    }),
    ("MATCH (a:A) WHERE a.v = 3 XOR {} RETURN a.v", |vrais| {
        (1..=3).filter(|v| (*v == 3) != vrais.contains(v)).collect()
    }),
    (
        "MATCH (a:A) WHERE a.v = 3 OR (a.v > 1 AND NOT ({})) RETURN a.v",
        |vrais| {
            (1..=3)
                .filter(|v| *v == 3 || (*v > 1 && !vrais.contains(v)))
                .collect()
        },
    ),
    // Une valeur inconnue ne rend pas la ligne ; la sous-requête, si.
    ("MATCH (a:A) WHERE a.absent = 3 OR {} RETURN a.v", |vrais| {
        vrais.iter().copied().collect()
    }),
    (
        "MATCH (a:A) WHERE CASE WHEN a.v = 1 THEN true ELSE {} END RETURN a.v",
        |vrais| (1..=3).filter(|v| *v == 1 || vrais.contains(v)).collect(),
    ),
    ("MATCH (a:A) WHERE ({}) OR ({}) RETURN a.v", |vrais| {
        vrais.iter().copied().collect()
    }),
    // Une ligne en double le reste.
    (
        "UNWIND [1, 1] AS x MATCH (a:A) WHERE a.v = 3 OR {} RETURN a.v",
        |vrais| {
            (1..=3)
                .filter(|v| *v == 3 || vrais.contains(v))
                .flat_map(|v| [v, v])
                .collect()
        },
    ),
    ("MATCH (a:A) WITH a, {} AS e WHERE e RETURN a.v", |vrais| {
        vrais.iter().copied().collect()
    }),
];

#[test]
fn une_sous_requete_repond_pareil_a_chaque_place() {
    let db = base(TROIS);
    for (motif, vrais) in MOTIFS {
        let vrais: BTreeSet<i64> = vrais.iter().copied().collect();
        for sous_requete in [
            format!("EXISTS {{ MATCH {motif} }}"),
            format!("COUNT {{ MATCH {motif} }} > 0"),
        ] {
            for (place, suite) in PLACES {
                let requete = place.replace("{}", &sous_requete);
                let attendu: Vec<String> = suite(&vrais).iter().map(i64::to_string).collect();
                for langage in DEUX {
                    let rendu = lignes(&db, langage, &requete);
                    assert_eq!(rendu, attendu, "{langage} : {requete}");
                }
            }
        }
    }
}

/// Chaque branche d'un `OR` rejouait l'entrée : six nœuds pour trois `CREATE`.
#[test]
fn une_disjonction_ne_rejoue_pas_les_ecritures() {
    for langage in DEUX {
        let db = base(TROIS);
        let requete = "MATCH (a:A) CREATE (:X {v: a.v}) WITH a \
                       WHERE a.v = 3 OR EXISTS { MATCH (a)-[:R]->(b) } RETURN a.v";
        assert_eq!(lignes(&db, langage, requete), ["1", "2", "3"], "{langage}");
        assert_eq!(
            lignes(&db, langage, "MATCH (x:X) RETURN x.v"),
            ["1", "2", "3"],
            "{langage}"
        );
    }
}

// ---------------------------------------------------------------------------
// Les deux bouts du motif sont déjà liés
// ---------------------------------------------------------------------------

/// `a1` mène à `b1`, `a2` à `b1` et `b2`, `a3` à aucun des deux.
const CROISES: &str = "CREATE (b1:B {w: 1}), (b2:B {w: 2}), \
                              (:A {v: 1})-[:R]->(b1), (:A {v: 3})-[:R]->(:D), \
                              (a2:A {v: 2})-[:R]->(b1), (a2)-[:R]->(b2)";

/// `v`, `w`, et s'il y a une relation de `a` vers `b`.
const RELIES: [&str; 6] = [
    "1 1 true",
    "1 2 false",
    "2 1 true",
    "2 2 true",
    "3 1 false",
    "3 2 false",
];

/// Une expression évaluée sur la ligne ignorait le bout lié : elle demandait si `a` a une
/// relation `:R`, vers qui que ce soit. `SET` l'écrivait.
#[test]
fn une_expression_verifie_les_deux_bouts() {
    let places = [
        "CREATE (:N {v: a.v, w: b.w, e: {}})",
        "CREATE (n:N {v: a.v, w: b.w}) SET n.e = {}",
        "MERGE (n:N {v: a.v, w: b.w}) ON CREATE SET n.e = {}",
        "FOREACH (i IN [1] | CREATE (:N {v: a.v, w: b.w, e: {}}))",
        "UNWIND [{}] AS e RETURN a.v, b.w, e",
        "RETURN a.v, b.w, {} AS e",
        "RETURN a.v, b.w, max({}) AS e",
        "WITH a, b, {} AS e, count(*) AS n RETURN a.v, b.w, e",
    ];
    for motif in ["(a)-[:R]->(b)", "(b)<-[:R]-(a)", "(a)-[:R]-(b)"] {
        for existe in [
            format!("EXISTS {{ MATCH {motif} }}"),
            format!("(COUNT {{ MATCH {motif} }} = 1)"),
        ] {
            for place in places {
                let requete = format!("MATCH (a:A), (b:B) {}", place.replace("{}", &existe));
                for langage in DEUX {
                    let db = base(CROISES);
                    let mut rendu = lignes(&db, langage, &requete);
                    if !place.contains("RETURN") {
                        rendu = lignes(&db, langage, "MATCH (n:N) RETURN n.v, n.w, n.e");
                    }
                    assert_eq!(rendu, RELIES, "{langage} : {requete}");
                }
            }
        }
    }
}

/// Dans un filtre aussi, à côté d'une autre condition.
#[test]
fn un_filtre_verifie_les_deux_bouts() {
    let db = base(CROISES);
    for (motif, relies) in [
        ("(a)-[:R]->(b)", ["1 1", "2 1", "2 2"]),
        ("(b)<-[:R*1..2]-(a)", ["1 1", "2 1", "2 2"]),
        ("(a)-[:R]->(z) WHERE z.w = b.w", ["1 1", "2 1", "2 2"]),
    ] {
        for existe in [
            format!("EXISTS {{ MATCH {motif} }}"),
            format!("COUNT {{ MATCH {motif} }} = 1"),
        ] {
            for (filtre, en_plus) in [
                (existe.clone(), &[][..]),
                (format!("a.v = 3 OR {existe}"), &["3 1", "3 2"]),
                (format!("a.v = 3 XOR ({existe})"), &["3 1", "3 2"]),
                (
                    format!("CASE WHEN a.v = 3 THEN b.w = 2 ELSE {existe} END"),
                    &["3 2"],
                ),
            ] {
                let requete = format!("MATCH (a:A), (b:B) WHERE {filtre} RETURN a.v, b.w");
                let attendu: Vec<&str> = relies.iter().chain(en_plus).copied().collect();
                for langage in DEUX {
                    let rendu = lignes(&db, langage, &requete);
                    assert_eq!(rendu, attendu, "{langage} : {requete}");
                }
            }
        }
    }
}

/// `()-[r]->()`, où `r` est lié : il n'y a que cette relation à trouver.
#[test]
fn une_expression_verifie_la_relation() {
    let db = base(CROISES);
    for (place, attendu) in [
        (
            "UNWIND [EXISTS { MATCH (c)-[r]->() }] AS e",
            ["1 true", "2 false", "3 false"],
        ),
        (
            "WITH c, EXISTS { MATCH (c)-[r]->() } AS e",
            ["1 true", "2 false", "3 false"],
        ),
        (
            "UNWIND [COUNT { (c)-[r:R]->() }] AS e",
            ["1 1", "2 0", "3 0"],
        ),
        (
            "UNWIND [COUNT { (c)-[r:S]->() }] AS e",
            ["1 0", "2 0", "3 0"],
        ),
        ("UNWIND [COUNT { (c)<-[r]-() }] AS e", ["1 0", "2 0", "3 0"]),
    ] {
        let requete = format!("MATCH (:A {{v: 1}})-[r:R]->(), (c:A) {place} RETURN c.v, e");
        for langage in DEUX {
            assert_eq!(
                lignes(&db, langage, &requete),
                attendu,
                "{langage} : {requete}"
            );
        }
    }
}

#[test]
fn un_bout_nul_ne_trouve_rien() {
    let db = base(CROISES);
    for motif in [
        "(a)-[:R]->(n)",
        "(n)-[:R]->(a)",
        "(a)-[r]->()",
        "(n)-[:R]->()",
    ] {
        let requete = format!(
            "MATCH (a:A) OPTIONAL MATCH (a)-[r:X]->(n) \
             UNWIND [COUNT {{ {motif} }}] AS c RETURN a.v, c"
        );
        for langage in DEUX {
            let rendu = lignes(&db, langage, &requete);
            assert_eq!(rendu, ["1 0", "2 0", "3 0"], "{langage} : {requete}");
        }
    }
}

// ---------------------------------------------------------------------------
// L'élément d'une liste
// ---------------------------------------------------------------------------

/// La sous-requête part de l'élément, ou y mène. Elle répondait toujours `false`, ou 0.
#[test]
fn une_sous_requete_lit_l_element_d_une_liste() {
    let db = base(TROIS);
    let cas: &[(&str, &[&str])] = &[
        (
            "RETURN a.v, [x IN nodes(p) | COUNT { (x)-[:R]->() }] AS e",
            &["1 [1, 0]", "2 [1, 1]"],
        ),
        (
            "RETURN a.v, [x IN nodes(p) WHERE EXISTS { MATCH (x)-[:R]->() } | x.v] AS e",
            &["1 [1]", "2 [2, NULL]"],
        ),
        (
            "RETURN a.v, [x IN nodes(p) | EXISTS { MATCH (a)-[:R]->(x) }] AS e",
            &["1 [false, true]", "2 [false, true]"],
        ),
        (
            "RETURN a.v, [x IN nodes(p) | EXISTS { MATCH (x)-[:R]->(b) }] AS e",
            &["1 [true, false]", "2 [true, false]"],
        ),
        (
            "RETURN a.v, [x IN relationships(p) | EXISTS { MATCH (b)-[x]->() }] AS e",
            &["1 [false]", "2 [false]"],
        ),
        (
            "RETURN a.v, [x IN relationships(p) | EXISTS { MATCH (b)<-[x]-() }] AS e",
            &["1 [true]", "2 [true]"],
        ),
        (
            "RETURN a.v, reduce(s = 0, x IN nodes(p) | s + COUNT { (x)-[:R]->() }) AS e",
            &["1 1", "2 2"],
        ),
        (
            "WHERE all(x IN nodes(p) WHERE EXISTS { MATCH (x)-[:R]->() }) RETURN a.v",
            &["2"],
        ),
        (
            "WHERE any(x IN nodes(p) WHERE NOT EXISTS { MATCH (x)-[:R]->() }) RETURN a.v",
            &["1"],
        ),
        (
            "WHERE a.v = 1 XOR none(x IN nodes(p) WHERE COUNT { (x)-[:R]->() } = 0) RETURN a.v",
            &["1", "2"],
        ),
        (
            "RETURN a.v, [x IN [null] | COUNT { (x)-[:R]->() }] AS e",
            &["1 [0]", "2 [0]"],
        ),
        (
            "RETURN a.v, [x IN [null] | COUNT { (a)-[x]->() }] AS e",
            &["1 [0]", "2 [0]"],
        ),
    ];
    for (suite, attendu) in cas {
        let requete = format!("MATCH p = (a:A)-[:R]->(b) {suite}");
        for langage in DEUX {
            assert_eq!(
                &lignes(&db, langage, &requete),
                attendu,
                "{langage} : {requete}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Ce qui est refusé
// ---------------------------------------------------------------------------

/// Hors d'un `WHERE` et d'une projection, seul un saut nu s'évalue ; le reste est une erreur,
/// plus une réponse fausse.
#[test]
fn ce_qui_ne_s_evalue_pas_est_refuse() {
    let db = base(TROIS);
    let saut_nu = "que pour un saut nu";
    for (suite, message) in [
        ("SET a.e = EXISTS { MATCH (a)-[:R*2]->() }", saut_nu),
        ("SET a.e = EXISTS { MATCH (a:Z)-[:R]->() }", saut_nu),
        ("SET a.e = COUNT { (:B)-[:R]->() }", saut_nu),
        ("SET a.e = COUNT { (a)-[:R]->(:B) }", saut_nu),
        ("RETURN [x IN nodes(p) | COUNT { (x:Z)-[:R]->() }]", saut_nu),
        // L'élément n'est pas du bon genre, ou rien ne le dit.
        (
            "RETURN [x IN relationships(p) | EXISTS { MATCH (x)-[:R]->() }]",
            "attend un nœud",
        ),
        (
            "RETURN [x IN nodes(p) | EXISTS { MATCH (a)-[x]->() }]",
            "attend une relation",
        ),
        (
            "RETURN [x IN [1] | COUNT { (x)-[:R]->() }]",
            "attend un nœud",
        ),
        (
            "RETURN [x IN ['a'] | COUNT { (x)-[:R]->() }]",
            "attend un nœud",
        ),
        (
            "RETURN [x IN [1] | COUNT { (faute)-[:R]->() }]",
            "part de 'faute'",
        ),
    ] {
        let requete = format!("MATCH p = (a:A)-[:R]->() {suite}");
        for langage in DEUX {
            let erreur = jouer(&db, langage, &requete).expect_err(&requete);
            assert!(erreur.contains(message), "{langage} : {requete} : {erreur}");
        }
    }
}

/// Le nœud d'une autre base : ses relations se comptent, mais son identifiant ne se compare pas
/// à celui d'un nœud d'ici.
#[test]
fn un_noeud_d_une_autre_base_n_est_pas_confondu_avec_un_noeud_d_ici() {
    let ici = base("CREATE (:Note {id: 'n'})-[:R]->(:Note {id: 'm'})");
    let ailleurs = base("CREATE (:Doc {id: 'd'})-[:CITE]->(:Doc {id: 'e'})");
    ailleurs.graph_store().create_property_index("id");
    let session = ici.session();
    session
        .execute("MATCH (n:Note {id: 'n'}) CREATE (n)-[:VERS]->(ref(\"ailleurs\", \"d\"))")
        .unwrap();
    ici.attach_bases("ici", None);
    ici.attach_base("ailleurs", &ailleurs).unwrap();

    let depuis = |sous_requete: &str| {
        let requete = format!(
            "MATCH (n:Note)-[:VERS]->(d) UNWIND [COUNT {{ {sous_requete} }}] AS c RETURN c"
        );
        jouer(&ici, "gql", &requete)
    };
    assert_eq!(depuis("(d)-[:CITE]->()").unwrap(), ["1"]);
    assert_eq!(depuis("(n)-[:VERS]->()").unwrap(), ["1"]);
    let erreur = depuis("(n)-[:VERS]->(d)").unwrap_err();
    assert!(erreur.contains("bases différentes"), "{erreur}");
}
