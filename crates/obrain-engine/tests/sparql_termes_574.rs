//! SPARQL compare, trie, calcule et écrit des termes, plus leur seul texte (obrain#574).
//!
//! Une colonne ne gardait que le texte d'un terme. Un tri rangeait 10 avant 5, `"Alix"@fr`
//! perdait sa langue, et une copie par `INSERT … WHERE` écrivait autre chose que ce qu'elle lisait.
#![cfg(all(feature = "sparql", feature = "rdf"))]

use std::collections::{BTreeMap, BTreeSet};

use obrain_common::types::Value;
use obrain_core::graph::rdf::{Term, TriplePattern};
use obrain_engine::{Config, GraphModel, ObrainDB};

const PREFIXES: &str = "PREFIX : <http://e/> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>";

fn base(donnees: &str) -> ObrainDB {
    let config = Config::in_memory().with_graph_model(GraphModel::Rdf);
    let db = ObrainDB::with_config(config).unwrap();
    lignes(&db, &format!("INSERT DATA {{ {donnees} }}"));
    db
}

/// Les lignes d'une requête, dans l'ordre. NULL s'y écrit `-`, et `:a` est `<http://e/a>`.
fn essayer(db: &ObrainDB, requete: &str) -> Result<Vec<String>, String> {
    let resultat = (db.session()).execute_sparql(&format!("{PREFIXES} {requete}"));
    let resultat = resultat.map_err(|e| e.to_string())?;
    let texte = |valeur: &Value| match valeur {
        Value::Null => "-".to_string(),
        Value::String(texte) => texte.replace("http://e/", ":"),
        autre => autre.to_string(),
    };
    Ok((resultat.rows.iter())
        .map(|ligne| ligne.iter().map(texte).collect::<Vec<_>>().join(" "))
        .collect())
}

fn lignes(db: &ObrainDB, requete: &str) -> Vec<String> {
    essayer(db, requete).unwrap_or_else(|e| panic!("{requete} : {e}"))
}

/// Compare les lignes de chaque requête, dans l'ordre.
fn verifier(db: &ObrainDB, cas: &[(&str, &[&str])]) {
    for (requete, attendues) in cas {
        assert_eq!(&lignes(db, requete), attendues, "{requete}");
    }
}

/// Trois sujets : `:n` vaut 5, 7 et 10 ; deux ont un libellé, une date et un `:m`.
const TROIS: &str = r#":a :n 5 ; :l "Alix"@fr ; :m 5 ; :d "2026-01-02"^^xsd:date .
    :b :n 7 ; :l "bob" ; :m 8 ; :d "2026-12-23"^^xsd:date . :c :n 10 ; :y :b"#;

#[test]
fn un_nombre_se_compare_comme_un_nombre() {
    verifier(
        &base(TROIS),
        &[
            (
                "SELECT (MAX(?v) AS ?m) (MIN(?v) AS ?n) WHERE { ?x :n ?v }",
                &["10 5"],
            ),
            (
                "SELECT ?v WHERE { ?x :n ?v } ORDER BY ?v",
                &["5", "7", "10"],
            ),
            (
                "SELECT ?v WHERE { ?x :n ?v } ORDER BY DESC(?v)",
                &["10", "7", "5"],
            ),
            (
                "SELECT ?v WHERE { ?x :n ?v } ORDER BY (0 - ?v)",
                &["10", "7", "5"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER(?v IN (5, 10)) } ORDER BY ?x",
                &[":a", ":c"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER(?v NOT IN (5, 10)) }",
                &[":b"],
            ),
            ("SELECT ?x WHERE { ?x :y ?y FILTER(?y IN (:b)) }", &[":c"]),
            // Une division d'entiers qui ne tombe pas juste a une partie décimale.
            (
                "SELECT (?v / 2 AS ?w) WHERE { ?x :n ?v } ORDER BY ?v",
                &["2.5", "3.5", "5"],
            ),
        ],
    );
}

/// L'ordre de SPARQL : rien, un nœud anonyme, un IRI, un littéral.
#[test]
fn un_tri_range_les_termes_par_nature() {
    let db = base(r#":x :o 10 , 9.5 , "abc" , "abc"@en , :i , true , "2026-01-02"^^xsd:date"#);
    let rangees = lignes(
        &db,
        "SELECT ?o WHERE { { :x :o ?o } UNION { :x :absent ?o } UNION { BIND(1 AS ?un) } }
         ORDER BY ?o",
    );
    let attendues = ["-", ":i", "9.5", "10", "true", "2026-01-02", "abc", "abc"];
    assert_eq!(rangees, attendues);
}

#[test]
fn une_colonne_calculee_sort() {
    verifier(
        &base(TROIS),
        &[
            (
                "SELECT ?x (?v * 2 AS ?w) WHERE { ?x :n ?v } ORDER BY ?x",
                &[":a 10", ":b 14", ":c 20"],
            ),
            (
                "SELECT ?x (UCASE(?l) AS ?u) WHERE { ?x :l ?l } ORDER BY ?x",
                &[":a ALIX", ":b BOB"],
            ),
            (
                "SELECT ?x (IF(?v > 6, 'grand', 'petit') AS ?o) WHERE { ?x :n ?v } ORDER BY ?x",
                &[":a petit", ":b grand", ":c grand"],
            ),
            // Une colonne lit celles d'avant.
            (
                "SELECT (?v + 1 AS ?w) (?w * 10 AS ?z) WHERE { :a :n ?v }",
                &["6 60"],
            ),
            // Rien ne lie `?rien` : la colonne est là, sans valeur.
            ("SELECT ?rien ?v WHERE { :a :n ?v }", &["- 5"]),
            // Les colonnes sortent dans l'ordre du SELECT.
            (
                "SELECT (SUM(?v) AS ?s) ?g WHERE { ?x :n ?v BIND(1 AS ?g) } GROUP BY ?g",
                &["22 1"],
            ),
        ],
    );
}

#[test]
fn un_terme_garde_sa_langue_et_son_type() {
    verifier(
        &base(TROIS),
        &[
            (
                "SELECT ?x WHERE { ?x :l ?l FILTER(LANG(?l) = 'fr') }",
                &[":a"],
            ),
            ("SELECT ?x WHERE { ?x :l 'Alix'@fr }", &[":a"]),
            ("SELECT ?x WHERE { ?x :l 'Alix' }", &[]),
            (
                "SELECT ?x WHERE { ?x :d ?d FILTER(?d > '2026-06-01'^^xsd:date) }",
                &[":b"],
            ),
            (
                "SELECT (YEAR(?d) AS ?a) (MONTH(?d) AS ?m) (DAY(?d) AS ?j) WHERE { :b :d ?d }",
                &["2026 12 23"],
            ),
            (
                "SELECT (LANG(?l) AS ?g) (STRLEN(?l) AS ?n) WHERE { ?x :l ?l } ORDER BY ?x",
                &["fr 4", " 3"],
            ),
            (
                "SELECT ?t (COUNT(*) AS ?c) WHERE { ?x ?p ?o FILTER(isLITERAL(?o)) }
                 GROUP BY (STRAFTER(STR(DATATYPE(?o)), '#') AS ?t) ORDER BY ?t",
                &["date 2", "integer 5", "langString 1", "string 1"],
            ),
        ],
    );
}

/// Tous les objets de `:p`, tels que la base les garde.
fn objets(db: &ObrainDB, predicat: &str) -> BTreeSet<String> {
    let motif = TriplePattern {
        subject: None,
        predicate: Some(Term::iri(format!("http://e/{predicat}"))),
        object: None,
    };
    (db.rdf_store().find(&motif).iter())
        .map(|triplet| triplet.object().to_string())
        .collect()
}

/// La réserve de la revue de #578 : `2026-12-23+01:00` et `2026-12-23+02:00` sont deux jours,
/// qui ne commencent pas au même instant. La base les garde, les rend et les compare comme tels.
#[test]
fn deux_jours_de_decalages_differents_restent_deux_jours() {
    let db = base(
        r#":a :d "2026-12-23+01:00"^^xsd:date . :b :d "2026-12-23+02:00"^^xsd:date .
           :c :d "2026-12-23"^^xsd:date . :e :d "2026-12-23Z"^^xsd:date"#,
    );
    let xsd = "http://www.w3.org/2001/XMLSchema#";
    let ecrits = objets(&db, "d");
    let attendus = [
        "2026-12-23",
        "2026-12-23+01:00",
        "2026-12-23+02:00",
        "2026-12-23Z",
    ];
    let attendus = attendus.map(|jour| format!("\"{jour}\"^^<{xsd}date>"));
    assert_eq!(ecrits, BTreeSet::from(attendus));
    verifier(
        &db,
        &[
            // Dans l'ordre où ils commencent ; `:c` et `:e` commencent ensemble.
            (
                "SELECT ?x ?d WHERE { ?x :d ?d } ORDER BY ?d ?x",
                &[
                    ":b 2026-12-23+02:00",
                    ":a 2026-12-23+01:00",
                    ":c 2026-12-23",
                    ":e 2026-12-23Z",
                ],
            ),
            (
                "SELECT ?x ?y WHERE { ?x :d ?u . ?y :d ?v FILTER(?u = ?v && STR(?x) < STR(?y)) }",
                &[":c :e"],
            ),
            (
                "SELECT ?x WHERE { ?x :d ?d FILTER(?d = '2026-12-23+01:00'^^xsd:date) }",
                &[":a"],
            ),
            (
                "SELECT ?x WHERE { ?x :d ?d FILTER(?d < '2026-12-23'^^xsd:date) } ORDER BY ?x",
                &[":a", ":b"],
            ),
            // Quatre termes, même quand deux ont la même valeur.
            (
                "SELECT (COUNT(DISTINCT ?d) AS ?n) WHERE { ?x :d ?d }",
                &["4"],
            ),
            (
                "SELECT (COUNT(*) AS ?n) WHERE { ?x :d ?d FILTER(DATATYPE(?d) = xsd:date) }",
                &["4"],
            ),
            (
                "SELECT (STR(MIN(?d)) AS ?min) (STR(MAX(?d)) AS ?max) WHERE { ?x :d ?d FILTER(?x != :e) }",
                &["2026-12-23+02:00 2026-12-23"],
            ),
        ],
    );
    // Ce qui se copie est ce qui a été lu, décalage compris.
    lignes(&db, "INSERT { ?x :copie ?d } WHERE { ?x :d ?d }");
    assert_eq!(objets(&db, "copie"), ecrits);
    lignes(
        &db,
        "DELETE DATA { :a :copie '2026-12-23+02:00'^^xsd:date }",
    );
    assert_eq!(objets(&db, "copie"), ecrits, "ce n'est pas le terme de :a");
}

const TERMES: &str = r#"5, -5, 1.10, 1e3, true, "5", "Alix"@fr, "2026-12-23"^^xsd:date, "07"^^xsd:integer,
    "x"^^:type, :iri, "http://e/iri", "été", "un \"mot\"\n\\", "\u0001Ihttp://e/ruse""#;

/// Ce qui s'écrit est ce que la requête écrit, et ce qui se copie est ce qui a été lu.
#[test]
fn un_terme_ecrit_puis_copie_reste_le_meme() {
    let db = base(&format!(":a :p {TERMES}"));
    let ecrits = objets(&db, "p");
    let typee = |texte: &str, type_: &str| format!("\"{texte}\"^^<{type_}>");
    let xsd = "http://www.w3.org/2001/XMLSchema#";
    for attendu in [
        typee("5", &format!("{xsd}integer")),
        typee("-5", &format!("{xsd}integer")),
        typee("1.10", &format!("{xsd}decimal")),
        typee("1e3", &format!("{xsd}double")),
        typee("true", &format!("{xsd}boolean")),
        "\"5\"".to_string(),
        "\"Alix\"@fr".to_string(),
        typee("2026-12-23", &format!("{xsd}date")),
        typee("07", &format!("{xsd}integer")),
        typee("x", "http://e/type"),
        "<http://e/iri>".to_string(),
        "\"http://e/iri\"".to_string(),
        "\"été\"".to_string(),
        r#""un \"mot\"\n\\""#.to_string(),
        "\"\u{1}Ihttp://e/ruse\"".to_string(),
    ] {
        assert!(ecrits.contains(&attendu), "{attendu} manque : {ecrits:?}");
    }
    assert_eq!(ecrits.len(), 15);

    lignes(&db, "INSERT { ?x :copie ?o } WHERE { ?x :p ?o }");
    assert_eq!(objets(&db, "copie"), ecrits);
    // Une suppression ne vise que le terme exact.
    lignes(
        &db,
        "DELETE DATA { :a :copie '5', 'Alix', '1.1'^^xsd:decimal }",
    );
    assert_eq!(objets(&db, "copie").len(), 14, "seul \"5\", le texte, part");
    lignes(&db, "DELETE { ?x :copie ?o } WHERE { ?x :copie ?o }");
    assert_eq!(objets(&db, "copie").len(), 0);
}

#[cfg(feature = "wal")]
#[test]
fn un_terme_survit_a_la_reouverture() {
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("base.obrain");
    let ouvrir = || {
        let config = Config::persistent(&chemin).with_graph_model(GraphModel::Rdf);
        ObrainDB::with_config(config).unwrap()
    };
    let db = ouvrir();
    lignes(
        &db,
        &format!("INSERT DATA {{ :a :p {TERMES} , _:n . _:n :q 1 }}"),
    );
    lignes(&db, "INSERT { ?x :copie ?o } WHERE { ?x :p ?o }");
    let ecrits = objets(&db, "p");
    db.close().unwrap();
    drop(db);

    let db = ouvrir();
    assert_eq!(objets(&db, "p"), ecrits);
    assert_eq!(objets(&db, "copie"), ecrits);
    // Un nœud anonyme écrit maintenant n'est aucun de ceux d'avant.
    lignes(&db, "INSERT DATA { :b :p _:n . _:n :q 2 }");
    verifier(
        &db,
        &[(
            "SELECT ?x ?v WHERE { ?x :p ?n . ?n :q ?v } ORDER BY ?v",
            &[":a 1", ":b 2"],
        )],
    );
}

#[test]
fn un_noeud_anonyme_s_ecrit() {
    let db =
        base(r#":a :connait _:n . _:n :nom "Bob" . :a :aime [ :nom "Cléo" ; :de [ :nom "Dan" ] ]"#);
    verifier(
        &db,
        &[
            ("SELECT ?n WHERE { :a :connait ?q . ?q :nom ?n }", &["Bob"]),
            (
                "SELECT ?n ?m WHERE { :a :aime [ :nom ?n ; :de [ :nom ?m ] ] }",
                &["Cléo Dan"],
            ),
            (
                "SELECT ?m WHERE { [ :nom 'Cléo' ] :de ?q . ?q :nom ?m }",
                &["Dan"],
            ),
            (
                "SELECT (isBLANK(?q) AS ?b) WHERE { :a :connait ?q }",
                &["true"],
            ),
        ],
    );
    // Dans un `INSERT … WHERE`, chaque solution a le sien, et la même étiquette est le même.
    lignes(
        &db,
        "INSERT { _:f :de ?x . _:f :vu true } WHERE { ?x :nom ?n }",
    );
    verifier(
        &db,
        &[
            (
                "SELECT (COUNT(DISTINCT ?f) AS ?c) WHERE { ?f :vu true ; :de ?x . ?x :nom ?n }",
                &["3"],
            ),
            (
                "SELECT (COUNT(DISTINCT ?u) AS ?c) WHERE { ?x :nom ?n BIND(BNODE() AS ?u) }",
                &["3"],
            ),
        ],
    );
}

#[test]
fn un_groupe_se_joue_dans_l_ordre_du_texte() {
    verifier(
        &base(TROIS),
        &[
            (
                "SELECT ?x WHERE { ?x :n ?v OPTIONAL { ?x :l ?l } FILTER(!BOUND(?l)) }",
                &[":c"],
            ),
            (
                "SELECT ?x ?o WHERE { ?x :n ?v OPTIONAL { ?x :l ?l } BIND(COALESCE(?l, '?') AS ?o) }
                 ORDER BY ?x",
                &[":a Alix", ":b bob", ":c ?"],
            ),
            // Un filtre porte sur tout son groupe, où qu'il soit écrit.
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER(?z = 8) BIND(?v + 1 AS ?z) }",
                &[":b"],
            ),
            // Mais pas sur celui qui l'entoure.
            ("SELECT ?x WHERE { ?x :n ?v { FILTER(?v = 5) } }", &[]),
            // Un `OPTIONAL` seul dans son groupe ne complète que lui.
            (
                "SELECT ?x ?w WHERE { ?x :n ?v { OPTIONAL { ?x :m ?w } } } ORDER BY ?x",
                &[":a 5", ":b 8"],
            ),
            ("SELECT * WHERE { OPTIONAL { ?x :absent ?w } }", &["- -"]),
            ("SELECT ?x WHERE { ?x :n ?v VALUES ?x { } }", &[]),
            ("SELECT ?x WHERE { ?x :n ?v VALUES (?x) { (:a) (:z) } }", &[":a"]),
        ],
    );
}

#[test]
fn un_optional_lit_ce_qui_le_precede() {
    verifier(
        &base(TROIS),
        &[
            (
                "SELECT ?x ?w WHERE { ?x :n ?v OPTIONAL { ?x :m ?w FILTER(?w = ?v) } } ORDER BY ?x",
                &[":a 5", ":b -", ":c -"],
            ),
            (
                "SELECT ?x ?w WHERE { ?x :n ?v OPTIONAL { ?x :m ?w FILTER(?w > 6 && ?w > ?v) } }
                 ORDER BY ?x",
                &[":a -", ":b 8", ":c -"],
            ),
            // Dans un groupe de plus, il ne le voit pas.
            (
                "SELECT ?x ?w WHERE { ?x :n ?v OPTIONAL { { ?x :m ?w FILTER(?w = ?v) } } }
                 ORDER BY ?x",
                &[":a -", ":b -", ":c -"],
            ),
            (
                "SELECT ?x ?w WHERE { ?x :n ?v
                   OPTIONAL { ?x :m ?w FILTER EXISTS { ?y :n ?v . ?y :l 'bob' } } } ORDER BY ?x",
                &[":a -", ":b 8", ":c -"],
            ),
        ],
    );
}

#[test]
fn exists_lit_la_ligne() {
    verifier(
        &base(TROIS),
        &[
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER EXISTS { ?x :m ?w FILTER(?w = ?v) } }",
                &[":a"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER NOT EXISTS { ?x :m ?w FILTER(?w = ?v) } }
                 ORDER BY ?x",
                &[":b", ":c"],
            ),
            // Au milieu d'une expression.
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER(?v = 10 || EXISTS { ?x :m 5 }) } ORDER BY ?x",
                &[":a", ":c"],
            ),
            (
                "SELECT ?x (EXISTS { ?x :l ?l } AS ?e) WHERE { ?x :n ?v } ORDER BY ?x",
                &[":a true", ":b true", ":c false"],
            ),
            // Plus loin dans le motif : un groupe, un `OPTIONAL`, un `MINUS`, un `BIND`.
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER EXISTS { ?y :m ?w { ?z :l ?l FILTER(?v = 7) } } }",
                &[":b"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v
                   FILTER EXISTS { ?y :l 'bob' OPTIONAL { ?y :m ?w FILTER(?v = 7) }
                                   FILTER(BOUND(?w)) } }",
                &[":b"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER NOT EXISTS { ?y :m ?w MINUS { ?y :m ?v } } }",
                &[],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER EXISTS { ?y :m ?w BIND(?v + 1 AS ?z)
                                                            FILTER(?w = ?z) } }",
                &[":b"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER EXISTS { ?y :m ?w BIND(?w - 1 AS ?v) } }",
                &[":b"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v
                   FILTER EXISTS { ?x :l ?l FILTER NOT EXISTS { ?x :m ?v } } }",
                &[":b"],
            ),
            // Une sous-requête, regroupée ou non.
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER EXISTS {
                   { SELECT ?x (COUNT(?p) AS ?c) WHERE { ?x ?p ?o } GROUP BY ?x } FILTER(?c < ?v - 7)
                 } }",
                &[":c"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER EXISTS { ?x :m ?w { SELECT ?w WHERE { ?q :n ?w } } } }",
                &[":a"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER EXISTS { ?y :m ?w FILTER(?w = ?v)
                   { SELECT DISTINCT ?y WHERE { ?y :l ?l } ORDER BY ?y LIMIT 1 } } }",
                &[":a"],
            ),
            // Une union, un chemin, un graphe.
            (
                "SELECT ?x WHERE { ?x :n ?v
                   FILTER EXISTS { { ?y :m 8 FILTER(?v = 7) } UNION { ?y :m 9 } } }",
                &[":b"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER EXISTS { ?x :y+ ?y FILTER(?v = 10) } }",
                &[":c"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER EXISTS { ?x :y* ?x { ?q :m ?m FILTER(?m = ?v) } } }",
                &[":a"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER EXISTS { GRAPH ?g { ?q :m ?m FILTER(?m = ?v) } } }",
                &[],
            ),
        ],
    );
}

/// Une variable qu'un `OPTIONAL` a laissée sans valeur prend celle de la suite.
#[test]
fn une_variable_sans_valeur_s_accorde_avec_tout() {
    verifier(
        &base(
            r#":a :t 1 ; :l "Alix"@fr , "Alex"@en . :b :t 2 ; :l "Bob" . :c :t 3 .
               :a :q 10 . :b :r 20 . :c :q 30 ; :r 30 . :d :t 4 ; :q 40 ; :r 41"#,
        ),
        &[
            // Le libellé français, sinon n'importe lequel.
            (
                "SELECT ?x ?l WHERE { ?x :t ?v OPTIONAL { ?x :l ?l FILTER(LANG(?l) = 'fr') }
                                       OPTIONAL { ?x :l ?l } } ORDER BY ?x",
                &[":a Alix", ":b Bob", ":c -", ":d -"],
            ),
            (
                "SELECT ?x ?w WHERE { ?x :t ?v OPTIONAL { ?x :q ?w } ?x :r ?w } ORDER BY ?x",
                &[":b 20", ":c 30"],
            ),
            (
                "SELECT ?x ?w WHERE { { ?x :t ?v OPTIONAL { ?x :q ?w } }
                                      { ?x :t ?v OPTIONAL { ?x :r ?w } } } ORDER BY ?x",
                &[":a 10", ":b 20", ":c 30"],
            ),
            (
                "SELECT ?x ?v WHERE { VALUES (?x ?v) { (:a UNDEF) (UNDEF 2) } ?x :t ?v } ORDER BY ?x",
                &[":a 1", ":b 2"],
            ),
            // `MINUS` ne retire que ce avec quoi il partage une valeur.
            (
                "SELECT ?x WHERE { ?x :t ?v MINUS { ?y :t 1 } FILTER(?v < 3) } ORDER BY ?x",
                &[":a", ":b"],
            ),
            (
                "SELECT ?x WHERE { ?x :t ?v OPTIONAL { ?x :q ?w } MINUS { ?z :q ?w } } ORDER BY ?x",
                &[":b"],
            ),
        ],
    );
}

#[test]
fn un_regroupement_lit_ses_cles_et_ses_agregats() {
    let db = base(TROIS);
    verifier(
        &db,
        &[
            ("SELECT (SUM(?v) * 2 AS ?t) WHERE { ?x :n ?v }", &["44"]),
            ("SELECT (SUM(?v * 2) AS ?t) WHERE { ?x :n ?v }", &["44"]),
            // Deux agrégats de même nom, sur deux variables.
            (
                "SELECT ?x (SUM(?v) AS ?s) WHERE { ?x :n ?v ; :m ?w } GROUP BY ?x HAVING(SUM(?w) > 6)",
                &[":b 7"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v } GROUP BY ?x HAVING(SUM(?v) > 5) ORDER BY DESC(MAX(?v))",
                &[":c", ":b"],
            ),
            (
                "SELECT (COUNT(*) AS ?c) WHERE { ?x :n ?v } HAVING(?c > 2)",
                &["3"],
            ),
            // Une clé calculée, nommée ou non.
            (
                "SELECT ?p (COUNT(*) AS ?c) WHERE { ?x :n ?v }
                 GROUP BY (IF(?v > 6, 'haut', 'bas') AS ?p) ORDER BY ?p",
                &["bas 1", "haut 2"],
            ),
            (
                "SELECT (STRLEN(STR(?x)) AS ?n) (COUNT(*) AS ?c) WHERE { ?x :n ?v }
                 GROUP BY STRLEN(STR(?x))",
                &["10 3"],
            ),
            // Sur aucune ligne : un groupe sans clé, aucun avec.
            (
                "SELECT (SUM(?v) AS ?s) (AVG(?v) AS ?a) (MIN(?v) AS ?m) (COUNT(*) AS ?c)
                 WHERE { ?x :absent ?v }",
                &["0 0 - 0"],
            ),
            (
                "SELECT ?x (COUNT(*) AS ?c) WHERE { ?x :absent ?v } GROUP BY ?x",
                &[],
            ),
            // Une variable sans valeur ne se compte pas ; un texte ne s'additionne pas.
            (
                "SELECT (COUNT(?l) AS ?c) (COUNT(DISTINCT *) AS ?d) (AVG(?v) AS ?a)
                 WHERE { ?x :n ?v OPTIONAL { ?x :l ?l } }",
                &["2 3 7.333333333333333"],
            ),
            ("SELECT (SUM(?l) AS ?s) (SAMPLE(?l) AS ?u) WHERE { :b :l ?l }", &["- bob"]),
            (
                "SELECT (GROUP_CONCAT(?v ; SEPARATOR = ',') AS ?s) (GROUP_CONCAT(DISTINCT ?u) AS ?t)
                 WHERE { { SELECT ?v WHERE { ?x :n ?v } ORDER BY DESC(?v) } BIND(1 AS ?u) }",
                &["10,7,5 1"],
            ),
            (
                "SELECT (MIN(?d) AS ?a) (MAX(?d) AS ?b) WHERE { ?x :d ?d }",
                &["2026-01-02 2026-12-23"],
            ),
        ],
    );
}

#[test]
fn une_sous_requete_ne_montre_que_ce_qu_elle_rend() {
    verifier(
        &base(TROIS),
        &[
            // Deux `?v` qui n'ont rien à voir.
            (
                "SELECT ?x ?v WHERE { { SELECT ?x WHERE { ?x :m ?v } } ?x :n ?v } ORDER BY ?x",
                &[":a 5", ":b 7"],
            ),
            (
                "SELECT ?x WHERE { { SELECT ?x WHERE { ?x :n ?v } } FILTER(?v = 5) }",
                &[],
            ),
            (
                "SELECT * WHERE { { SELECT ?x WHERE { ?x :y ?z } } }",
                &[":c"],
            ),
            (
                "SELECT ?x ?w WHERE { ?x :n ?v { SELECT ?x (?v + 1 AS ?w) WHERE { ?x :m ?v } } }
                 ORDER BY ?x",
                &[":a 6", ":b 9"],
            ),
            (
                "SELECT ?x ?m WHERE { ?x :n ?m { SELECT (MAX(?v) AS ?m) WHERE { ?y :n ?v } } }",
                &[":c 10"],
            ),
        ],
    );
}

#[test]
fn construct_rend_des_triplets() {
    let db = base(TROIS);
    let session = db.session();
    let rendu = session.execute_sparql(&format!(
        "{PREFIXES} CONSTRUCT {{ ?y :inv ?x }} WHERE {{ ?x :y ?y }}"
    ));
    assert_eq!(rendu.unwrap().columns, ["subject", "predicate", "object"]);
    verifier(
        &db,
        &[
            (
                "CONSTRUCT { ?y :inv ?x } WHERE { ?x :y ?y }",
                &[":b :inv :c"],
            ),
            (
                "CONSTRUCT { ?x :vaut ?v . :tous :ont ?p } WHERE { ?x ?p ?v FILTER(?p = :n) }
                 ORDER BY ?v LIMIT 2",
                // `:tous :ont :n` une seule fois : le résultat est un ensemble.
                &[":a :vaut 5", ":tous :ont :n", ":b :vaut 7"],
            ),
            // Un triplet incomplet, ou dont le sujet serait un littéral, n'en est pas un.
            (
                "CONSTRUCT { ?x :nomme ?l . ?v :de ?x } WHERE { ?x :n ?v OPTIONAL { ?x :l ?l } }
                 ORDER BY ?v",
                &[":a :nomme Alix", ":b :nomme bob"],
            ),
            ("CONSTRUCT WHERE { ?x :m 5 }", &[":a :m 5"]),
            ("CONSTRUCT { } WHERE { ?x :n ?v }", &[]),
        ],
    );
    // Un nœud anonyme du gabarit : un par solution, le même dans ses deux triplets.
    let lies = lignes(
        &db,
        "CONSTRUCT { ?x :a _:n . _:n :de ?x } WHERE { ?x :n ?v } ORDER BY ?v",
    );
    let noeuds: Vec<&str> = (lies.iter())
        .flat_map(|ligne| ligne.split(' '))
        .filter(|terme| terme.starts_with("_:"))
        .collect();
    assert_eq!(noeuds.len(), 6);
    assert!(noeuds.chunks(2).all(|deux| deux[0] == deux[1]), "{lies:?}");
    assert_eq!(noeuds.iter().collect::<BTreeSet<_>>().len(), 3);
}

#[test]
fn un_decimal_peut_commencer_par_un_point() {
    verifier(
        &base(TROIS),
        &[
            ("SELECT (.5 + 1 AS ?x) WHERE {}", &["1.5"]),
            (
                "SELECT ?x WHERE { VALUES ?x { .5 -.25 .5e2 } } ORDER BY ?x",
                &["-0.25", "0.5", "50"],
            ),
            (
                "SELECT ?s WHERE { ?s :n 5. ?s :m ?v FILTER(?v > .5) }",
                &[":a"],
            ),
        ],
    );
}

#[test]
fn toutes_les_conditions_du_having_s_appliquent() {
    let db = base(TROIS);
    verifier(
        &db,
        &[
            (
                "SELECT ?s WHERE { ?s :n ?v } GROUP BY ?s HAVING (SUM(?v) > 5) (MAX(?v) < 10) ORDER BY ?s",
                &[":b"],
            ),
            (
                "SELECT (COUNT(*) AS ?n) WHERE { ?s :n ?v } HAVING (COUNT(*) > 0) (COUNT(*) < 3)",
                &[],
            ),
        ],
    );
    assert!(essayer(&db, "SELECT ?s WHERE { ?s :n ?v } GROUP BY ?s HAVING").is_err());
}

#[test]
fn describe_limite_les_solutions_avant_de_lire_leurs_triplets() {
    let db = base(TROIS);
    let mut triplets = lignes(
        &db,
        "DESCRIBE ?s WHERE { ?s :n ?v } ORDER BY DESC(?v) LIMIT 1",
    );
    triplets.sort();
    assert_eq!(triplets, [":c :n 10", ":c :y :b"]);
    let mut apres = lignes(
        &db,
        "DESCRIBE ?s WHERE { ?s :n ?v } ORDER BY ?v OFFSET 2 LIMIT 1",
    );
    apres.sort();
    assert_eq!(apres, triplets);
    verifier(&db, &[("DESCRIBE ?s WHERE { ?s :n ?v } LIMIT 0", &[])]);
}

#[test]
fn describe_rend_les_triplets_d_une_ressource() {
    let db = base(TROIS);
    let tries = |requete: &str| {
        let mut rendus = lignes(&db, requete);
        rendus.sort();
        rendus
    };
    let de_a = [":a :d 2026-01-02", ":a :l Alix", ":a :m 5", ":a :n 5"];
    let de_c = [":c :n 10", ":c :y :b"];
    assert_eq!(tries("DESCRIBE :a"), de_a);
    assert_eq!(tries("DESCRIBE ?x WHERE { ?x :n 5 }"), de_a);
    assert_eq!(
        tries("DESCRIBE :a ?x WHERE { ?x :y ?y }"),
        [&de_a[..], &de_c].concat()
    );
    // `*` : tout ce que lie le motif, ici `:c` et `:b`.
    assert_eq!(tries("DESCRIBE * WHERE { ?x :y ?y }").len(), 6);
    assert_eq!(
        tries("DESCRIBE ?x WHERE { :b :n ?v OPTIONAL { :b :absent ?x } }").len(),
        0
    );
    assert_eq!(tries("DESCRIBE :absent").len(), 0);
}

/// Le motif se relisait pour chacun de ses triplets, après avoir retiré les précédents.
#[test]
fn delete_where_retire_tout_son_motif() {
    let db = base(&format!(
        "{TROIS} . GRAPH :g {{ :a :n 5 ; :l 'g' }} GRAPH :h {{ :a :n 5 }}"
    ));
    lignes(&db, "DELETE WHERE { ?x :n ?v ; :l ?l }");
    verifier(
        &db,
        &[
            ("SELECT ?x WHERE { ?x :l ?l }", &[]),
            ("SELECT ?x WHERE { ?x :n ?v }", &[":c"]),
            (
                "SELECT ?g WHERE { GRAPH ?g { ?x :n ?v } } ORDER BY ?g",
                &[":g", ":h"],
            ),
        ],
    );
    lignes(&db, "DELETE WHERE { GRAPH :g { ?x ?p ?o } }");
    verifier(
        &db,
        &[("SELECT ?g ?x WHERE { GRAPH ?g { ?x ?p ?o } }", &[":h :a"])],
    );
}

#[test]
fn graph_nomme_les_graphes() {
    verifier(
        &base(":a :s :b . GRAPH :g { :b :s :c . :b :v 1 } GRAPH :h { :c :s :d . :c :v 2 }"),
        &[
            (
                "SELECT ?g WHERE { GRAPH ?g { } } ORDER BY ?g",
                &[":g", ":h"],
            ),
            // Le graphe par défaut n'a pas de nom : il n'en est pas.
            (
                "SELECT ?g ?x WHERE { GRAPH ?g { ?x :s ?y } } ORDER BY ?g",
                &[":g :b", ":h :c"],
            ),
            // Dans un graphe, tout se lit de lui.
            (
                "SELECT ?g ?x WHERE { GRAPH ?g { ?x :s ?y FILTER NOT EXISTS { ?x :v 1 } } }",
                &[":h :c"],
            ),
            (
                "SELECT ?g ?x WHERE { GRAPH ?g { ?x :s ?y OPTIONAL { ?x :v ?v } FILTER(?v = 1) } }",
                &[":g :b"],
            ),
            // `?g` n'est pas une variable du `MINUS` : il ne partage rien.
            (
                "SELECT ?g WHERE { GRAPH ?g { ?x :s ?y MINUS { ?z :v 1 } } } ORDER BY ?g",
                &[":g", ":h"],
            ),
            (
                "SELECT ?x WHERE { ?x :s ?y GRAPH :g { ?y :s ?z } }",
                &[":a"],
            ),
        ],
    );
}

/// SPARQL 1.1, §17.4.3.1. La compatibilité des deux arguments dépend de leur ordre.
#[test]
fn les_fonctions_de_chaine_respectent_la_langue_du_motif() {
    let db = base(":a :nom 'chat'@fr . :b :nom 'chat'@en");
    for fonction in ["STRSTARTS", "STRENDS", "CONTAINS", "STRBEFORE", "STRAFTER"] {
        for arguments in [
            "'chat'@fr, 'ch'@en",
            "'chat', 'ch'@fr",
            "123, '1'",
            "'123', 1",
            ":chat, 'ch'",
        ] {
            let requete = format!("SELECT ({fonction}({arguments}) AS ?resultat) WHERE {{}}");
            let resultat = db
                .session()
                .execute_sparql(&format!("{PREFIXES} {requete}"))
                .unwrap();
            assert_eq!(resultat.rows, [[Value::Null]], "{requete}");
        }
    }

    verifier(
        &db,
        &[
            (
                "SELECT ?x WHERE { ?x :nom ?nom FILTER(STRSTARTS(?nom, 'ch'@FR)) }",
                &[":a"],
            ),
            (
                "SELECT ?x WHERE { ?x :nom ?nom FILTER(STRENDS(?nom, 'at'^^xsd:string)) } ORDER BY ?x",
                &[":a", ":b"],
            ),
            (
                "SELECT (CONTAINS('été'@fr, 'té') AS ?ok) WHERE {}",
                &["true"],
            ),
            (
                "SELECT (STRBEFORE('chat'@fr, 'at'@fr) AS ?s) (LANG(STRBEFORE('chat'@fr, 'at')) AS ?l) WHERE {}",
                &["ch fr"],
            ),
            (
                "SELECT (STRAFTER('chat'@fr, 'ch') AS ?s) (LANG(STRAFTER('chat'@fr, 'ch'@fr)) AS ?l) WHERE {}",
                &["at fr"],
            ),
            (
                "SELECT (LANG(STRBEFORE('chat'@fr, 'absent')) AS ?l) WHERE {}",
                &[""],
            ),
            (
                "SELECT (COALESCE(STRSTARTS('chat'@fr, 'ch'@en), false) AS ?ok) WHERE {}",
                &["false"],
            ),
        ],
    );
}

#[test]
fn les_grands_entiers_se_comparent_et_se_trient_sans_arrondi() {
    let db = base(
        r#":a :n "9223372036854775809"^^xsd:integer .
           :b :n "9223372036854775808"^^xsd:integer .
           :c :n "9223372036854775807"^^xsd:integer .
           :d :n "-9223372036854775808"^^xsd:integer .
           :e :n "-9223372036854775809"^^xsd:integer .
           :f :n "-9223372036854775810"^^xsd:integer"#,
    );
    verifier(
        &db,
        &[
            (
                "SELECT ?x WHERE { ?x :n ?v } ORDER BY ?v",
                &[":f", ":e", ":d", ":c", ":b", ":a"],
            ),
            (
                "SELECT (MIN(?v) AS ?min) (MAX(?v) AS ?max) WHERE { ?x :n ?v }",
                &["-9223372036854775810 9223372036854775809"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER(?v = '+009223372036854775809'^^xsd:integer) }",
                &[":a"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER(?v < '-9223372036854775808'^^xsd:integer) } ORDER BY ?v",
                &[":f", ":e"],
            ),
            (
                "SELECT ?v WHERE { VALUES ?v { -9223372036854775809 -9223372036854775810 } FILTER(?v = -9223372036854775809) }",
                &["-9223372036854775809"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER(ABS(?v) = 9223372036854775809) } ORDER BY ?x",
                &[":a", ":e"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER(-?v = 9223372036854775808) }",
                &[":d"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER(ROUND(?v) = ?v && CEIL(?v) = ?v && FLOOR(?v) = ?v) } ORDER BY ?x",
                &[":a", ":b", ":c", ":d", ":e", ":f"],
            ),
            (
                "SELECT ?x WHERE { ?x :n ?v FILTER(?v > '9223372036854775808'^^xsd:double) }",
                &[":a"],
            ),
        ],
    );
}

/// SPARQL 1.1, §17.4.2.8. IRI et son synonyme URI lisent la même base que <…>,
/// même si la référence n'est connue qu'au moment de lire chaque ligne.
#[test]
fn iri_et_uri_resolvent_une_reference_depuis_la_base() {
    let db = base(TROIS);
    let session = db.session();
    for fonction in ["IRI", "URI"] {
        for (argument, attendu) in [
            ("'../a'", "http://e/a"),
            ("'#ici'", "http://e/x/y#ici"),
            ("'https://autre/a'", "https://autre/a"),
            ("<../b>", "http://e/b"),
            ("CONCAT('../', 'c')", "http://e/c"),
        ] {
            let requete = format!(
                "BASE <http://e/x/y> SELECT (sameTerm({fonction}({argument}), <{attendu}>) AS ?ok) WHERE {{}}"
            );
            let resultat = session.execute_sparql(&requete).unwrap();
            assert_eq!(resultat.rows, [[Value::Bool(true)]], "{requete}");
        }
        let requete = format!(
            "BASE <http://e/x/y> SELECT ?v WHERE {{ VALUES ?ref {{ '../a' '../b' }} \
             BIND({fonction}(?ref) AS ?s) ?s <../n> ?v }} ORDER BY ?v"
        );
        let resultat = session.execute_sparql(&requete).unwrap();
        assert_eq!(resultat.rows, [[Value::Int64(5)], [Value::Int64(7)]]);
        for argument in ["42", "'a'@fr", "BNODE()", "?absente"] {
            let requete =
                format!("BASE <http://e/> SELECT ({fonction}({argument}) AS ?iri) WHERE {{}}");
            let resultat = session.execute_sparql(&requete).unwrap();
            assert_eq!(resultat.rows, [[Value::Null]], "{requete}");
        }
        for arguments in ["", "'a', 'b'"] {
            let requete =
                format!("BASE <http://e/> SELECT ({fonction}({arguments}) AS ?iri) WHERE {{}}");
            assert!(session.execute_sparql(&requete).is_err(), "{requete}");
        }
    }
}

#[test]
fn les_fonctions_de_la_norme() {
    let db = base(":a :n 1");
    for (expression, attendue) in [
        ("STR(:a)", ":a"),
        ("STR(5)", "5"),
        ("LANG('a'@fr)", "fr"),
        ("DATATYPE(5) = xsd:integer", "true"),
        ("LANGMATCHES('fr-BE', 'FR')", "true"),
        ("LANGMATCHES('fr', '*')", "true"),
        ("LANGMATCHES('', '*')", "false"),
        ("LANGMATCHES('frr', 'fr')", "false"),
        ("IRI('http://e/x') = :x", "true"),
        ("isIRI(:a) && isURI(:a) && !isIRI('a')", "true"),
        ("isLITERAL('a') && !isBLANK(:a) && isBLANK(BNODE())", "true"),
        ("isNUMERIC(1.5) && !isNUMERIC('1.5')", "true"),
        ("STRDT('5', xsd:integer) + 1", "6"),
        ("STRLANG('a', 'fr') = 'a'@fr", "true"),
        ("STRLANG('a'@fr, 'en')", "-"),
        ("sameTerm(1, 1.0)", "false"),
        ("sameTerm(1, 1)", "true"),
        ("1 = 1.0", "true"),
        ("STRLEN('été')", "3"),
        ("SUBSTR('motor', 2)", "otor"),
        ("SUBSTR('motor', 2, 3)", "oto"),
        ("SUBSTR('été', 3, 9)", "é"),
        ("LANG(UCASE('a'@fr))", "fr"),
        ("LCASE('ÉTÉ')", "été"),
        (
            "STRSTARTS('abc', 'ab') && STRENDS('abc', 'bc') && CONTAINS('abc', 'b')",
            "true",
        ),
        ("STRBEFORE('a-b', '-')", "a"),
        ("STRAFTER('a-b', '-')", "b"),
        ("STRAFTER('ab', '-')", ""),
        ("ENCODE_FOR_URI('é a~')", "%C3%A9%20a~"),
        ("CONCAT('a', 'b', 'c')", "abc"),
        ("LANG(CONCAT('a'@fr, 'b'@fr))", "fr"),
        ("LANG(CONCAT('a'@fr, 'b'))", ""),
        ("REPLACE('abcd', 'b(c)', '[$1]')", "a[c]d"),
        ("REPLACE('abab', 'B', 'x', 'i')", "axax"),
        ("REPLACE('a', 'a', '\\\\$1$')", "$1$"),
        ("REPLACE('a.b', '.', '-', 'q')", "a-b"),
        ("REGEX('Alix', '^a', 'i')", "true"),
        ("REGEX('Alix', CONCAT('^', 'a'))", "false"),
        ("REGEX('Alix', '^a', CONCAT('i', ''))", "true"),
        ("ABS(-3) + CEIL(1.2) + FLOOR(1.8) + ROUND(2.5)", "9"),
        (
            "ROUND(-2.5) + ABS(-1.5) + CEIL(2) + FLOOR(2) + ROUND(2)",
            "5.5",
        ),
        ("7 / 2", "3.5"),
        ("6 / 2", "3"),
        ("6 / 0", "-"),
        ("6.0 / 0", "-"),
        ("9223372036854775807 + 1", "-"),
        ("-(-3)", "3"),
        ("+3 - 1 * 2", "1"),
        ("'5' + 1", "6"),
        ("'a' + 1", "-"),
        ("HOURS('2026-12-23T10:30:15+02:00'^^xsd:dateTime)", "10"),
        (
            "MINUTES('10:30:15'^^xsd:time) + SECONDS('10:30:15'^^xsd:time)",
            "45",
        ),
        ("SECONDS('10:30:15.5'^^xsd:time)", "15.5"),
        ("TZ('2026-12-23T10:30:15-05:30'^^xsd:dateTime)", "-05:30"),
        ("TZ('2026-12-23T10:30:15Z'^^xsd:dateTime)", "Z"),
        ("TZ('2026-12-23T10:30:15'^^xsd:dateTime)", ""),
        (
            "TIMEZONE('10:30:15+02:00'^^xsd:time) = 'PT2H'^^xsd:duration",
            "true",
        ),
        ("YEAR(NOW()) > 2000 && NOW() = NOW()", "true"),
        ("RAND() < 1 && RAND() != RAND()", "true"),
        (
            "STRLEN(STRUUID()) = 36 && STRSTARTS(STR(UUID()), 'urn:uuid:')",
            "true",
        ),
        ("MD5('abc')", "900150983cd24fb0d6963f7d28e17f72"),
        ("SHA1('abc')", "a9993e364706816aba3e25717850c26c9cd0d89d"),
        ("SUBSTR(SHA256('abc'), 1, 8)", "ba7816bf"),
        ("SUBSTR(SHA384('abc'), 1, 8)", "cb00753f"),
        ("SUBSTR(SHA512('abc'), 1, 8)", "ddaf35a1"),
        // Une erreur d'un côté n'en est pas toujours une.
        ("?rien = 1 || true", "true"),
        ("true || ?rien = 1", "true"),
        ("?rien = 1 && false", "false"),
        ("?rien = 1 && true", "-"),
        ("!(?rien = 1)", "-"),
        ("COALESCE(?rien, 1/0, 'ici')", "ici"),
        ("COALESCE(?rien)", "-"),
        ("BOUND(?rien)", "false"),
        ("IF(?rien, 1, 2)", "-"),
        ("IF('', 1, 2)", "2"),
        ("1 IN (?rien, 1)", "true"),
        ("2 IN (?rien, 1)", "-"),
        ("2 IN ()", "false"),
        ("2 NOT IN (1, 3)", "true"),
        ("'a' < 'b' && 1 <= 1 && 2 >= 1 && 1 != 2", "true"),
        ("'a' < 1", "-"),
        ("'a' = 1", "false"),
        ("'2026-01-02'^^xsd:date < '2026-01-10'^^xsd:date", "true"),
        ("xsd:integer('5') + 1", "6"),
        ("xsd:integer(5.9) + xsd:integer(true) + xsd:integer(1)", "7"),
        ("xsd:integer('abc')", "-"),
        ("xsd:integer(1e30)", "-"),
        ("DATATYPE(xsd:decimal(5)) = xsd:decimal", "true"),
        (
            "xsd:double('1.5') + xsd:float(1) + xsd:decimal(true) + xsd:double(false)",
            "3.5",
        ),
        ("xsd:decimal(1e0 / 3) > 0.3", "true"),
        ("xsd:decimal('INF'^^xsd:double)", "-"),
        (
            "xsd:boolean('1') && xsd:boolean(2) && !xsd:boolean('false')",
            "true",
        ),
        ("xsd:boolean('oui')", "-"),
        ("xsd:string(5) = '5'", "true"),
        (
            "xsd:date('2026-12-23T10:00:00'^^xsd:dateTime)",
            "2026-12-23",
        ),
        // Le jour garde le décalage de l'instant.
        (
            "xsd:date('2026-12-23T23:30:00+02:00'^^xsd:dateTime)",
            "2026-12-23+02:00",
        ),
        (
            "STR(xsd:date('2026-12-23T10:00:00Z'^^xsd:dateTime))",
            "2026-12-23Z",
        ),
        (
            "DATATYPE(xsd:date('2026-12-23T23:30:00-05:00'^^xsd:dateTime)) = xsd:date",
            "true",
        ),
        (
            "'2026-12-23+01:00'^^xsd:date = '2026-12-23+02:00'^^xsd:date",
            "false",
        ),
        (
            "'2026-12-23+01:00'^^xsd:date > '2026-12-23+02:00'^^xsd:date",
            "true",
        ),
        (
            "'2026-12-23Z'^^xsd:date = '2026-12-23+00:00'^^xsd:date",
            "true",
        ),
        ("DAY('2026-12-23-05:00'^^xsd:date)", "23"),
        ("xsd:time('2026-12-23T10:00:00'^^xsd:dateTime)", "10:00:00"),
        ("YEAR(xsd:dateTime('2026-12-23T10:00:00Z'))", "2026"),
        ("xsd:date(:a)", "-"),
        ("DATATYPE(:a)", "-"),
        ("LANG(:a)", "-"),
        ("STR(BNODE())", "-"),
    ] {
        let requete = format!("SELECT ({expression} AS ?r) WHERE {{ }}");
        assert_eq!(lignes(&db, &requete), [attendue], "{expression}");
    }
}

/// `BASE` était lu, puis ignoré : `<a>` ne désignait rien.
#[test]
fn un_iri_relatif_part_de_la_base() {
    let db = base(TROIS);
    let session = db.session();
    for (requete, attendue) in [
        (
            "BASE <http://e/x/y> SELECT ?v WHERE { <../a> <../n> ?v }",
            5,
        ),
        (
            "BASE <http://e/> PREFIX p: <> SELECT ?v WHERE { p:b <n> ?v }",
            7,
        ),
        (
            "BASE <http://e/> SELECT ?v WHERE { ?x <n> ?v FILTER(?x = <c>) }",
            10,
        ),
    ] {
        let rendues = session.execute_sparql(requete).unwrap().rows;
        assert_eq!(rendues, [[Value::Int64(attendue)]], "{requete}");
    }
}

/// SPARQL n'a pas de paramètres : une valeur donnée pour `$v` était ignorée, sans erreur.
#[test]
fn un_parametre_du_nom_d_une_variable_est_refuse() {
    let db = base(TROIS);
    let session = db.session();
    let jouer = |requete: &str, nom: &str| {
        let params = std::collections::HashMap::from([(nom.to_string(), Value::Int64(5))]);
        let directe = session.execute_sparql_with_params(requete, params.clone());
        let nommee = session.execute_language(requete, "sparql", Some(params));
        assert_eq!(directe.is_ok(), nommee.is_ok(), "{requete}");
        directe.map(|resultat| resultat.rows.len())
    };
    let requete = "SELECT ?x WHERE { ?x <http://e/n> ?v FILTER(?v = $seuil) }";
    let erreur = jouer(requete, "seuil").unwrap_err().to_string();
    assert!(erreur.contains("$seuil est la variable ?seuil"), "{erreur}");
    assert!(jouer(requete, "v").is_err());
    let requete = "SELECT ?x WHERE { ?x <http://e/n> ?v }";
    assert_eq!(jouer(requete, "autre").unwrap(), 3);
}

/// Une lecture trop longue s'arrête à son échéance, au milieu d'une jointure, d'un tri, d'un
/// agrégat ou d'un chemin. Une écriture va au bout.
#[test]
fn une_lecture_s_arrete_a_son_echeance() {
    use std::time::{Duration, Instant};

    let config = Config::in_memory()
        .with_graph_model(GraphModel::Rdf)
        .with_query_timeout(Duration::from_millis(20));
    let db = ObrainDB::with_config(config).unwrap();
    let store = db.rdf_store();
    let noeud = |i: usize| Term::iri(format!("http://e/{i}"));
    for i in 0..1000 {
        for (predicat, objet) in [("n", noeud(i + 1)), ("m", noeud(i))] {
            let predicat = Term::iri(format!("http://e/{predicat}"));
            store.insert(obrain_core::graph::rdf::Triple::new(
                noeud(i),
                predicat,
                objet,
            ));
        }
    }
    let produit = "?a :n ?b . ?c :n ?d . ?e :n ?f";
    for requete in [
        // Une jointure générale : un million de paires, dont aucune ne convient.
        "SELECT * WHERE { ?a :n ?b OPTIONAL { ?c :m ?d FILTER(?b = ?a) } }".to_string(),
        "SELECT * WHERE { ?a :n ?b FILTER EXISTS { ?c :m ?d FILTER(?b = ?a) } }".to_string(),
        format!("SELECT * WHERE {{ {produit} }} ORDER BY ?b"),
        format!("SELECT (COUNT(*) AS ?n) WHERE {{ {produit} }}"),
        // Depuis chaque nœud, tous ceux qui le suivent.
        "SELECT (COUNT(*) AS ?n) WHERE { ?a :n+ ?b }".to_string(),
        "SELECT (COUNT(*) AS ?n) WHERE { ?a (:n/:m)* ?b . ?c :m ?a }".to_string(),
    ] {
        let debut = Instant::now();
        let erreur = essayer(&db, &requete).expect_err(&requete);
        assert!(erreur.contains("timeout"), "{requete} : {erreur}");
        let duree = debut.elapsed();
        assert!(duree < Duration::from_secs(5), "{requete} : {duree:?}");
    }
    // Le compte se lit dans le magasin : une lecture, elle, aurait la même échéance.
    let ecriture = "INSERT { ?a :o ?d } WHERE { ?a :n ?b . ?c :n ?d FILTER(?c = :1 && ?a != ?c) }";
    let debut = Instant::now();
    assert_eq!(lignes(&db, ecriture), [""; 0]);
    let duree = debut.elapsed();
    assert!(duree > Duration::from_millis(20), "trop courte : {duree:?}");
    assert_eq!(
        objets(&db, "o"),
        BTreeSet::from(["<http://e/2>".to_string()])
    );
    let ecrits = TriplePattern {
        subject: None,
        predicate: Some(Term::iri("http://e/o")),
        object: None,
    };
    assert_eq!(store.find(&ecrits).len(), 999);
}

/// `ASK` rend un booléen, sur une ligne, que son motif ait une solution ou non (#592).
#[test]
fn ask_rend_un_booleen() {
    let db = base(TROIS);
    verifier(
        &db,
        &[
            ("ASK { ?x :n 5 }", &["true"]),
            ("ASK { ?x :n ?v }", &["true"]),
            ("ASK { ?x :n 600 }", &["false"]),
            ("ASK { ?x :n ?v FILTER(?v > 500) }", &["false"]),
            ("ASK { }", &["true"]),
            ("ASK { ?x :n ?v } VALUES ?v { 600 700 }", &["false"]),
            ("ASK { ?x :n ?v } VALUES ?v { 600 5 }", &["true"]),
        ],
    );
}

/// `0.1 + 0.2` vaut `0.3` : un décimal se calcule exactement, un double reste un double (#592).
#[test]
fn un_decimal_se_calcule_exactement() {
    let db = base(TROIS);
    for (expression, attendu) in [
        ("0.1 + 0.2", "0.3"),
        ("0.1 + 0.2 = 0.3", "true"),
        ("1.1 * 1.1 = 1.21", "true"),
        ("1 - 0.9 = 0.1", "true"),
        ("0.1e0 + 0.2e0 = 0.3e0", "false"),
        // Un décimal et un double se comparent en doubles.
        ("0.1 = 1e-1", "true"),
        ("DATATYPE(1.5 + 1.5) = xsd:decimal", "true"),
        ("DATATYPE(1 / 2) = xsd:decimal", "true"),
        ("DATATYPE(-(1.5)) = xsd:decimal", "true"),
        ("DATATYPE(1.5 + 1e0) = xsd:double", "true"),
        ("DATATYPE(ROUND(1.5)) = xsd:decimal", "true"),
        ("STR(1.5 + 1.5)", "3.0"),
        ("1.5 + 1.5", "3"),
        ("1 / 2", "0.5"),
        ("ROUND(-2.5)", "-2"),
        ("CEIL(0.1 + 0.2)", "1"),
        ("xsd:integer(2.9)", "2"),
        ("ABS(-1.5)", "1.5"),
        // Un quotient sans fin garde les chiffres d'un double, et se rend comme un nombre.
        ("1 / 3", "0.3333333333333333"),
        ("IF(0.0, 'vrai', 'faux')", "faux"),
    ] {
        let requete = format!("SELECT ({expression} AS ?s) WHERE {{ }}");
        verifier(&db, &[(&requete, &[attendu])]);
    }
    let db = base(":a :p 0.1 . :b :p 0.2 . :c :p 0.3 . :d :p 0.30 .");
    verifier(
        &db,
        &[
            ("SELECT (SUM(?p) AS ?s) WHERE { ?x :p ?p }", &["0.9"]),
            (
                "SELECT (AVG(?p) = 0.225 AS ?s) WHERE { ?x :p ?p }",
                &["true"],
            ),
            // Un décimal calculé rejoint le même décimal écrit.
            (
                "SELECT ?x WHERE { BIND(0.1 + 0.2 AS ?p) ?x :p ?p }",
                &[":c"],
            ),
            (
                "SELECT ?x WHERE { ?x :p ?p FILTER(?p = 0.1 + 0.2) } ORDER BY ?x",
                &[":c", ":d"],
            ),
        ],
    );
}

/// Un double divisé par zéro est infini ; un entier et un décimal sont une erreur (#592).
#[test]
fn seul_un_double_se_divise_par_zero() {
    let db = base(TROIS);
    for (expression, attendu) in [
        ("STR(1.0e0 / 0)", "INF"),
        ("STR(-1.0e0 / 0)", "-INF"),
        ("STR(0e0 / 0)", "NaN"),
        ("STR(1 / 0e0)", "INF"),
        ("COALESCE(1 / 0, 'erreur')", "erreur"),
        ("COALESCE(1.0 / 0, 'erreur')", "erreur"),
        ("1e0 / 0 > 1e300", "true"),
    ] {
        let requete = format!("SELECT ({expression} AS ?s) WHERE {{ }}");
        verifier(&db, &[(&requete, &[attendu])]);
    }
}

/// `VALUES` après le motif et ses modificateurs (#592).
#[test]
fn values_peut_finir_la_requete() {
    let db = base(":a :p 1 . :b :p 2 . :c :p 3 . :c :p 2 .");
    verifier(
        &db,
        &[
            ("SELECT ?x WHERE { ?x :p ?v } VALUES ?v { 1 }", &[":a"]),
            // La borne vient après.
            (
                "SELECT ?x ?v WHERE { ?x :p ?v } ORDER BY DESC(?v) LIMIT 1 VALUES ?v { 1 }",
                &[":a 1"],
            ),
            (
                "SELECT ?x ?v WHERE { ?x :p ?v } ORDER BY ?x ?v VALUES (?x ?v) { (:c UNDEF) (:b 2) }",
                &[":b 2", ":c 2", ":c 3"],
            ),
            // Joint après le groupe : le compte n'en dépend pas.
            (
                "SELECT ?x (COUNT(?v) AS ?n) WHERE { ?x :p ?v } GROUP BY ?x ORDER BY ?x VALUES ?x { :c :a }",
                &[":a 1", ":c 2"],
            ),
            (
                "SELECT ?x WHERE { { SELECT ?x WHERE { ?x :p ?v } VALUES ?v { 3 } } }",
                &[":c"],
            ),
            (
                "SELECT ?v WHERE { } ORDER BY ?v VALUES ?v { 7 8 }",
                &["7", "8"],
            ),
        ],
    );
    for (requete, triplets) in [
        (
            "CONSTRUCT { ?x :q ?v } WHERE { ?x :p ?v } VALUES ?v { 2 }",
            2,
        ),
        ("DESCRIBE ?x WHERE { ?x :p ?v } VALUES ?v { 3 }", 2),
        ("DESCRIBE ?x VALUES ?x { :a }", 1),
        (
            "DESCRIBE ?x WHERE { ?x :p ?v } ORDER BY ?x LIMIT 1 VALUES ?v { 3 }",
            2,
        ),
    ] {
        assert_eq!(lignes(&db, requete).len(), triplets, "{requete}");
    }
}

/// Une forme que la base ne sait pas jouer est une erreur, plus une fausse réponse.
#[test]
fn ce_qui_n_est_pas_pris_en_charge_est_refuse() {
    let db = base(TROIS);
    for (requete, extrait) in [
        ("SELECT ?x FROM :g WHERE { ?x :n ?v }", "FROM"),
        ("ASK FROM NAMED :g { ?x :n ?v }", "FROM"),
        ("CONSTRUCT { ?x :n 1 } FROM :g WHERE { ?x :n ?v }", "FROM"),
        ("DESCRIBE :a FROM :g", "FROM"),
        (
            "SELECT ?x WHERE { SERVICE :ailleurs { ?x :n ?v } }",
            "SERVICE",
        ),
        ("SELECT ?x WHERE { ?x :n ?v FILTER(:f(?v)) }", "http://e/f"),
        ("SELECT (xsd:byte(5) AS ?b) WHERE { }", "XMLSchema#byte"),
        ("SELECT (FOO(1) AS ?b) WHERE { }", "FOO"),
        ("SELECT ?x WHERE { ?x inconnu:n ?v }", "inconnu:"),
        ("SELECT (STRLEN('a', 'b') AS ?b) WHERE { }", "2 argument(s)"),
        (
            "SELECT (REGEX('a', '(') AS ?b) WHERE { }",
            "expression régulière",
        ),
        (
            "SELECT (REPLACE('a', 'a', 'b', 'z') AS ?b) WHERE { }",
            "expression régulière",
        ),
        (
            "SELECT ?x WHERE { ?x :n ?v FILTER(COUNT(?v) > 1) }",
            "agrégat",
        ),
        (
            "SELECT ?x WHERE { ?x :n ?v BIND(SUM(?v) AS ?s) }",
            "agrégat",
        ),
        ("SELECT * WHERE { ?x :n ?v } GROUP BY ?x", "SELECT *"),
        (
            "SELECT ?v WHERE { ?x :n ?v } GROUP BY ?x",
            "?v n'est ni une clé",
        ),
        (
            "SELECT ?x (COUNT(*) AS ?c) WHERE { ?x :n ?v }",
            "?x n'est ni une clé",
        ),
        (
            "SELECT (SUM(?s) AS ?t) (?v AS ?u) WHERE { ?x :n ?v ; :m ?s }",
            "?v n'est ni",
        ),
        (
            "SELECT ?x (?v AS ?x) WHERE { ?x :n ?v }",
            "?x a déjà une valeur",
        ),
        (
            "SELECT ?x (COUNT(*) AS ?x) WHERE { ?x :n ?v } GROUP BY ?x",
            "?x a déjà une valeur",
        ),
        (
            "SELECT ?x WHERE { ?x :n ?v BIND(1 AS ?v) }",
            "?v a déjà une valeur",
        ),
        (
            "CONSTRUCT { ?x :n 1 } WHERE { ?x :n ?v } GROUP BY ?x",
            "CONSTRUCT",
        ),
        (
            "CONSTRUCT WHERE { ?x :n ?v FILTER(?v > 1) }",
            "triples only",
        ),
        (
            "INSERT DATA { ?x :n 1 }",
            "INSERT DATA ne prend pas de variable (?x)",
        ),
        (
            "DELETE DATA { :a :n ?v }",
            "DELETE DATA ne prend pas de variable (?v)",
        ),
        ("DELETE DATA { _:b :n 1 }", "nœud anonyme"),
        ("DELETE { ?x :n _:b } WHERE { ?x :n ?v }", "nœud anonyme"),
        ("DELETE WHERE { ?x :n ?v FILTER(?v > 5) }", "DELETE WHERE"),
        ("DELETE WHERE { GRAPH ?g { ?x :n ?v } }", "GRAPH ?variable"),
        // Dans un `EXISTS`, aussi : avant la première ligne.
        (
            "SELECT ?x WHERE { ?x :absent ?v FILTER(1 = 2 || EXISTS { ?x :n ?w FILTER(:f(?w)) }) }",
            "http://e/f",
        ),
    ] {
        let erreur = essayer(&db, requete).expect_err(requete);
        assert!(erreur.contains(extrait), "{requete} : {erreur}");
    }
    // Rien n'a été écrit.
    verifier(
        &db,
        &[("SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }", &["10"])],
    );
}

/// Un argument de GraphQL n'écrit ni langue, ni type, ni IRI : un texte s'y compare au texte du
/// terme, et un nombre à un nombre.
#[cfg(feature = "graphql")]
#[test]
fn graphql_compare_le_texte_d_un_terme() {
    let config = Config::in_memory().with_graph_model(GraphModel::Rdf);
    let db = ObrainDB::with_config(config).unwrap();
    let session = db.session();
    let donnees = "PREFIX : <http://example.org/> INSERT DATA {
        :a a :Person ; :name 'Alix'@fr ; :age 30 ; :home :paris .
        :b a :Person ; :name 'Bob' ; :age 9 ; :home :rome }";
    session.execute_sparql(donnees).unwrap();
    for (requete, attendues) in [
        (r#"{ person(name: "Alix") { name age } }"#, "[Alix 30]"),
        (r#"{ person(name: "Bob") { age } }"#, "[9]"),
        (
            r#"{ person(home: "http://example.org/paris") { name } }"#,
            "[Alix]",
        ),
        ("{ person(age: 9) { name } }", "[Bob]"),
        (r#"{ person(name: "alix") { name } }"#, ""),
    ] {
        let rendues = session.execute_graphql_rdf(requete).unwrap().rows;
        let texte = |valeur: &Value| match valeur {
            Value::String(texte) => texte.to_string(),
            autre => autre.to_string(),
        };
        let ligne = |ligne: &Vec<Value>| {
            let valeurs: Vec<String> = ligne.iter().map(texte).collect();
            format!("[{}]", valeurs.join(" "))
        };
        let rendues: String = rendues.iter().map(ligne).collect();
        assert_eq!(rendues, attendues, "{requete}");
    }
}

/// `EXPLAIN` montre un terme comme la requête l'écrit.
#[test]
fn explain_montre_les_termes() {
    let requete = "EXPLAIN SELECT ?x WHERE { ?x :n ?v FILTER(?x != :a)
                   OPTIONAL { ?x :l ?l FILTER(?l = 'Alix'@fr) } }";
    // `EXPLAIN` vient avant les préfixes.
    let requete = requete.replacen("EXPLAIN", &format!("EXPLAIN {PREFIXES}"), 1);
    let plan = base(TROIS).session().execute_sparql(&requete).unwrap().rows[0][0].to_string();
    for extrait in ["x Ne <http://e/a>", "condition: l Eq \"Alix\"@fr"] {
        assert!(plan.contains(extrait), "{extrait} : {plan}");
    }
}

// ---------------------------------------------------------------------------
// Des motifs au hasard, contre leur définition
// ---------------------------------------------------------------------------

/// Une solution : la valeur de chaque variable qui en a une (SPARQL 1.1, section 18.1).
type Solution = BTreeMap<char, i64>;

const VARIABLES: [char; 4] = ['a', 'b', 'c', 'd'];

fn s_accordent(l: &Solution, r: &Solution) -> bool {
    (l.iter()).all(|(nom, valeur)| r.get(nom).is_none_or(|autre| autre == valeur))
}

fn reunies(l: &Solution, r: &Solution) -> Solution {
    (r.iter().chain(l))
        .map(|(nom, valeur)| (*nom, *valeur))
        .collect()
}

enum Motif {
    /// Un `VALUES`, avec des trous.
    Table(Vec<char>, Vec<Solution>),
    Union(Box<Motif>, Box<Motif>),
    Groupe(Vec<Element>),
}

enum Element {
    Motif(Motif),
    Optional(Motif, Option<Filtre>),
    Minus(Motif),
    /// `BIND(?x + 1 AS ?y)`.
    Bind(char, char),
    Filtre(Filtre),
    Existe(bool, Motif, Option<Filtre>),
}

/// `?x op ?y`. Une variable sans valeur est une erreur, qui ne garde rien.
#[derive(Clone, Copy)]
struct Filtre(char, &'static str, char);

impl Filtre {
    fn garde(self, solution: &Solution) -> bool {
        let Self(x, op, y) = self;
        let (Some(x), Some(y)) = (solution.get(&x), solution.get(&y)) else {
            return false;
        };
        match op {
            "=" => x == y,
            "<" => x < y,
            _ => x != y,
        }
    }

    fn texte(self) -> String {
        format!("FILTER(?{} {} ?{})", self.0, self.1, self.2)
    }
}

fn garde(filtre: &Option<Filtre>, solution: &Solution) -> bool {
    filtre.is_none_or(|filtre| filtre.garde(solution))
}

impl Motif {
    /// Ses solutions, par la définition de chaque opérateur (section 18.5). `dehors` : ce que vaut
    /// la ligne d'un `EXISTS`, où chaque variable du motif prend sa valeur (section 18.6).
    fn solutions(&self, dehors: &Solution) -> Vec<Solution> {
        let elements = match self {
            Self::Table(_, lignes) => {
                return (lignes.iter())
                    .filter(|ligne| s_accordent(ligne, dehors))
                    .cloned()
                    .collect();
            }
            Self::Union(l, r) => return [l.solutions(dehors), r.solutions(dehors)].concat(),
            Self::Groupe(elements) => elements,
        };
        let mut solutions = vec![Solution::new()];
        for element in elements {
            solutions = match element {
                Element::Motif(motif) => {
                    let droite = motif.solutions(dehors);
                    (solutions.iter())
                        .flat_map(|l| accords(l, &droite, &None, dehors))
                        .collect()
                }
                Element::Optional(motif, filtre) => {
                    let droite = motif.solutions(dehors);
                    (solutions.into_iter())
                        .flat_map(|l| {
                            let accords = accords(&l, &droite, filtre, dehors);
                            if accords.is_empty() { vec![l] } else { accords }
                        })
                        .collect()
                }
                Element::Minus(motif) => {
                    let droite = motif.solutions(dehors);
                    let retire = |l: &Solution, r: &Solution| {
                        s_accordent(l, r) && l.keys().any(|nom| r.contains_key(nom))
                    };
                    solutions.retain(|l| !droite.iter().any(|r| retire(l, r)));
                    solutions
                }
                Element::Bind(x, y) => {
                    for solution in &mut solutions {
                        if let Some(valeur) = reunies(solution, dehors).get(x) {
                            solution.insert(*y, valeur + 1);
                        }
                    }
                    solutions.retain(|solution| s_accordent(solution, dehors));
                    solutions
                }
                Element::Filtre(_) | Element::Existe(..) => solutions,
            };
        }
        // Un filtre porte sur tout son groupe.
        for element in elements {
            match element {
                Element::Filtre(filtre) => {
                    solutions.retain(|solution| filtre.garde(&reunies(solution, dehors)));
                }
                Element::Existe(voulu, motif, filtre) => solutions.retain(|solution| {
                    let ligne = reunies(solution, dehors);
                    let dedans = motif.solutions(&ligne);
                    accords(&ligne, &dedans, filtre, &Solution::new()).is_empty() != *voulu
                }),
                _ => {}
            }
        }
        solutions
    }

    fn texte(&self) -> String {
        match self {
            Self::Table(noms, lignes) => {
                let entete: Vec<String> = noms.iter().map(|nom| format!("?{nom}")).collect();
                let ligne = |ligne: &Solution| {
                    let valeur = |nom| ligne.get(nom).map_or("UNDEF".into(), i64::to_string);
                    let valeurs: Vec<String> = noms.iter().map(valeur).collect();
                    format!("({})", valeurs.join(" "))
                };
                let lignes: Vec<String> = lignes.iter().map(ligne).collect();
                format!("VALUES ({}) {{ {} }}", entete.join(" "), lignes.join(" "))
            }
            Self::Union(l, r) => format!("{{ {} }} UNION {{ {} }}", l.texte(), r.texte()),
            Self::Groupe(elements) => {
                let elements: Vec<String> = elements.iter().map(Element::texte).collect();
                elements.join(" ")
            }
        }
    }
}

/// Les solutions de `droite` qui s'accordent avec `l`, réunies à elle.
fn accords(
    l: &Solution,
    droite: &[Solution],
    filtre: &Option<Filtre>,
    dehors: &Solution,
) -> Vec<Solution> {
    (droite.iter())
        .filter(|r| s_accordent(l, r))
        .map(|r| reunies(l, r))
        .filter(|jointe| garde(filtre, &reunies(jointe, dehors)))
        .collect()
}

impl Element {
    fn texte(&self) -> String {
        let avec = |motif: &Motif, filtre: &Option<Filtre>| {
            let filtre = filtre.map_or(String::new(), Filtre::texte);
            match motif {
                Motif::Groupe(_) => format!("{{ {{ {} }} {filtre} }}", motif.texte()),
                _ => format!("{{ {} {filtre} }}", motif.texte()),
            }
        };
        match self {
            Self::Motif(motif) => format!("{{ {} }}", motif.texte()),
            Self::Optional(motif, filtre) => format!("OPTIONAL {}", avec(motif, filtre)),
            Self::Minus(motif) => format!("MINUS {}", avec(motif, &None)),
            Self::Bind(x, y) => format!("BIND(?{x} + 1 AS ?{y})"),
            Self::Filtre(filtre) => filtre.texte(),
            Self::Existe(voulu, motif, filtre) => {
                let non = if *voulu { "" } else { "NOT " };
                format!("FILTER {non}EXISTS {}", avec(motif, filtre))
            }
        }
    }
}

struct Hasard(u64);

impl Hasard {
    fn tirer(&mut self, borne: usize) -> usize {
        self.0 = (self.0)
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(self.0 >> 33).unwrap() % borne
    }

    fn variable(&mut self) -> char {
        VARIABLES[self.tirer(4)]
    }

    fn filtre(&mut self) -> Filtre {
        let op = ["=", "<", "!="][self.tirer(3)];
        Filtre(self.variable(), op, self.variable())
    }

    fn table(&mut self) -> Motif {
        let premiere = self.tirer(4);
        let noms: Vec<char> = (0..=self.tirer(2))
            .map(|i| VARIABLES[(premiere + i) % 4])
            .collect();
        let lignes = (0..=self.tirer(4))
            .map(|_| {
                (noms.iter())
                    .filter_map(|nom| match self.tirer(5) {
                        0 => None,
                        valeur => Some((*nom, i64::try_from(valeur % 3).unwrap())),
                    })
                    .collect()
            })
            .collect();
        Motif::Table(noms, lignes)
    }

    fn motif(&mut self, profondeur: usize) -> Motif {
        match self.tirer(5) {
            _ if profondeur == 0 => self.table(),
            0 => self.table(),
            1 => {
                let (l, r) = (self.motif(profondeur - 1), self.motif(profondeur - 1));
                Motif::Union(Box::new(l), Box::new(r))
            }
            _ => self.groupe(profondeur),
        }
    }

    fn groupe(&mut self, profondeur: usize) -> Motif {
        let mut elements = vec![Element::Motif(self.table())];
        for _ in 0..=self.tirer(3) {
            let motif = self.motif(profondeur - 1);
            let filtre = (self.tirer(2) == 0).then(|| self.filtre());
            // La variable d'un `BIND` ne doit pas encore être écrite dans le groupe.
            let ecrit: String = elements.iter().map(Element::texte).collect();
            let libre = (VARIABLES.iter()).find(|nom| !ecrit.contains(&format!("?{nom}")));
            elements.push(match (self.tirer(8), libre) {
                (0 | 1, _) | (5, None) => Element::Motif(motif),
                (2 | 3, _) => Element::Optional(motif, filtre),
                (4, _) => Element::Minus(motif),
                (5, Some(libre)) => Element::Bind(self.variable(), *libre),
                (6, _) => Element::Filtre(self.filtre()),
                _ => Element::Existe(self.tirer(2) == 0, motif, filtre),
            });
        }
        Motif::Groupe(elements)
    }
}

/// Plus de mille motifs emboîtés, sur des valeurs avec des trous.
#[test]
fn un_motif_rend_ce_que_dit_sa_definition() {
    let db = base(":z :z :z");
    let mut hasard = Hasard(0x0574);
    let mut avec_solutions = 0;
    for tour in 0..1500 {
        let motif = hasard.groupe(1 + tour % 3);
        let texte = motif.texte();
        let solutions = motif.solutions(&Solution::new());
        let mut attendues: Vec<String> = (solutions.iter())
            .map(|solution| {
                let valeurs = (VARIABLES.iter()).map(|nom| match solution.get(nom) {
                    Some(valeur) => valeur.to_string(),
                    None => "-".to_string(),
                });
                valeurs.collect::<Vec<_>>().join(" ")
            })
            .collect();
        attendues.sort();
        let mut rendues = lignes(&db, &format!("SELECT ?a ?b ?c ?d WHERE {{ {texte} }}"));
        rendues.sort();
        assert_eq!(rendues, attendues, "tour {tour} : {texte}");
        avec_solutions += usize::from(!solutions.is_empty());
    }
    assert!(avec_solutions > 500, "{avec_solutions}");
}
