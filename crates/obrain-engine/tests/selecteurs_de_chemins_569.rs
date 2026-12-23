//! Les préfixes de GQL qui choisissent des chemins (obrain#569) : `ANY`, `ANY k`, `SHORTEST k`
//! et `SHORTEST k GROUPS` ne rendaient pas le bon nombre de chemins, sans erreur.
//!
//! L'énumération elle-même se confronte à la liste de tous les chemins dans
//! `obrain-substrate/tests/operators_shortest_path.rs`.
#![cfg(all(feature = "cypher", feature = "gql"))]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// Les lignes d'une requête GQL, triées, ou le message de son erreur.
fn essayer(db: &ObrainDB, langage: &str, requete: &str) -> Result<Vec<String>, String> {
    let texte = |valeur: &Value| match valeur {
        Value::String(s) => s.to_string(),
        autre => autre.to_string(),
    };
    let resultat = db.session().execute_language(requete, langage, None);
    let mut lignes: Vec<String> = (resultat.map_err(|e| e.to_string())?.rows.iter())
        .map(|ligne| ligne.iter().map(texte).collect::<Vec<_>>().join(" "))
        .collect();
    lignes.sort();
    Ok(lignes)
}

fn gql(db: &ObrainDB, requete: &str) -> Vec<String> {
    essayer(db, "gql", requete).unwrap_or_else(|e| panic!("{requete} : {e}"))
}

/// Trois chemins vont de `a` à `d` : deux de longueur 2, un de longueur 3. `z` est à part, avec
/// une boucle de deux relations.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let motif = "CREATE (a:P {n: 'a'}), (b:P {n: 'b'}), (c:P {n: 'c'}), (d:P {n: 'd'}), \
                 (e:P {n: 'e'}), (z:Z {n: 'z'}), (y:Z {n: 'y'}), \
                 (a)-[:R {w: 1}]->(b), (b)-[:R {w: 2}]->(d), (a)-[:R {w: 3}]->(c), \
                 (c)-[:R {w: 4}]->(d), (c)-[:R {w: 5}]->(e), (e)-[:R {w: 6}]->(d), \
                 (z)-[:R]->(y), (y)-[:R]->(z)";
    essayer(&db, "cypher", motif).unwrap();
    db
}

#[test]
fn un_prefixe_garde_le_nombre_de_chemins_qu_il_dit() {
    let db = base();
    for (prefixe, longueurs) in [
        ("", &["2", "2", "3"][..]),
        ("ALL", &["2", "2", "3"]),
        ("ANY", &["2"]),
        ("ANY 2", &["2", "2"]),
        ("ANY 9", &["2", "2", "3"]),
        ("ANY SHORTEST", &["2"]),
        ("ALL SHORTEST", &["2", "2"]),
        ("SHORTEST 1", &["2"]),
        ("SHORTEST 2", &["2", "2"]),
        ("SHORTEST 3", &["2", "2", "3"]),
        ("SHORTEST 4", &["2", "2", "3"]),
        ("SHORTEST 1 GROUPS", &["2", "2"]),
        ("SHORTEST 2 GROUPS", &["2", "2", "3"]),
        ("SHORTEST GROUP", &["2", "2"]),
        ("SHORTEST 2 PATHS", &["2", "2"]),
        ("ANY SHORTEST TRAIL", &["2"]),
        ("SHORTEST 3 ACYCLIC PATHS", &["2", "2", "3"]),
    ] {
        for borne in ["*1..5", "*"] {
            let relation = format!("(a:P {{n: 'a'}})-[:R{borne}]->(d:P {{n: 'd'}})");
            for requete in [
                format!("MATCH p = {prefixe} {relation} RETURN length(p)"),
                format!("MATCH {prefixe} p = {relation} RETURN length(p)"),
            ] {
                assert_eq!(gql(&db, &requete), longueurs, "{requete}");
            }
            let requete = format!("MATCH {prefixe} {relation} RETURN count(*)");
            let attendu = longueurs.len().to_string();
            assert_eq!(gql(&db, &requete), [attendu], "{requete}");
        }
    }
}

/// Un chemin est choisi pour chaque couple de bouts, et une longueur minimale compte.
#[test]
fn le_choix_se_fait_pour_chaque_couple_de_bouts() {
    let db = base();
    let requete = "MATCH p = SHORTEST 2 (a:P {n: 'a'})-[:R*]->(x:P) RETURN x.n, length(p)";
    assert_eq!(gql(&db, requete), ["b 1", "c 1", "d 2", "d 2", "e 2"]);
    let requete = "MATCH p = ANY (x:P)-[:R*]->(y:P) RETURN x.n, y.n, length(p)";
    let attendus = [
        "a b 1", "a c 1", "a d 2", "a e 2", "b d 1", "c d 1", "c e 1", "e d 1",
    ];
    assert_eq!(gql(&db, requete), attendus);
    let requete = "MATCH p = ANY SHORTEST (a:P)-[:R*3..]->(x:P) RETURN a.n, x.n, length(p)";
    assert_eq!(gql(&db, requete), ["a d 3"]);
    // Un nœud est relié à lui-même par une boucle, comme sans préfixe.
    let boucle = "(x:Z)-[:R*1..4]->(y:Z) RETURN x.n, y.n, length(p)";
    let toutes = gql(&db, &format!("MATCH p = {boucle}"));
    assert_eq!(toutes, ["y y 2", "y z 1", "z y 1", "z z 2"]);
    assert_eq!(
        gql(&db, &format!("MATCH p = ANY SHORTEST {boucle}")),
        toutes
    );
    // Trois marches vont de `z` à `y` : en une, trois ou cinq relations.
    let marches = "MATCH p = SHORTEST 3 WALK (x:Z {n: 'z'})-[:R*]->(y:Z {n: 'y'}) RETURN length(p)";
    assert_eq!(gql(&db, marches), ["1", "3", "5"]);
}

/// Un préfixe ne vaut que pour son motif.
#[test]
fn chaque_motif_a_son_prefixe() {
    let db = base();
    let requete = "MATCH p = ANY SHORTEST (a:P {n: 'a'})-[:R*]->(d:P {n: 'd'}), \
                   q = SHORTEST 2 GROUPS (x:Z {n: 'z'})-[:R*]->(y:Z {n: 'y'}) \
                   RETURN length(p), length(q)";
    assert_eq!(gql(&db, requete), ["2 1"]);
    let requete = "MATCH ANY (a:P {n: 'a'})-[:R*]->(d:P {n: 'd'}), (x:Z)-[:R]->(y:Z) \
                   RETURN d.n, x.n";
    assert_eq!(gql(&db, requete), ["d y", "d z"]);
}

/// La variable de relation est la liste des relations du chemin, ou la relation d'un motif sans
/// longueur variable, comme sans préfixe.
#[test]
fn la_variable_de_relation_se_lit() {
    let db = base();
    let bouts = "(d:P {n: 'd'})";
    for prefixe in ["ANY SHORTEST", "SHORTEST 2 GROUPS"] {
        let requete = format!("MATCH {prefixe} (:P {{n: 'e'}})-[r:R*]->{bouts} RETURN size(r), r");
        let lignes = gql(&db, &requete);
        assert_eq!(lignes.len(), 1, "{requete}");
        assert!(lignes[0].starts_with("1 [{"), "{requete} : {lignes:?}");
        assert!(lignes[0].contains("w: 6"), "{requete} : {lignes:?}");
        let requete = format!("MATCH {prefixe} (:P {{n: 'e'}})-[r:R]->{bouts} RETURN r.w, type(r)");
        assert_eq!(gql(&db, &requete), ["6 R"], "{requete}");
    }
    // `shortestPath` aussi, dans les deux langages.
    for langage in ["cypher", "gql"] {
        let requete = "MATCH p = shortestPath((a:P {n: 'e'})-[r:R*]->(b:P {n: 'd'})) \
                       RETURN length(p), size(r)";
        assert_eq!(
            essayer(&db, langage, requete).unwrap(),
            ["1 1"],
            "{langage}"
        );
    }
    let requete = "MATCH (a:P {n: 'e'}), (b:P) OPTIONAL MATCH p = shortestPath((a)-[r:R*]->(b)) \
                   RETURN b.n, size(r)";
    assert_eq!(
        essayer(&db, "cypher", requete).unwrap(),
        ["a NULL", "b NULL", "c NULL", "d 1", "e NULL"]
    );
}

/// Dans une sous-requête, et sous un `OPTIONAL MATCH`.
#[test]
fn un_prefixe_dans_une_sous_requete() {
    let db = base();
    let compte = "MATCH (a:P) RETURN a.n, COUNT { MATCH SHORTEST 2 (a)-[:R*]->(d:P {n: 'd'}) }";
    assert_eq!(gql(&db, compte), ["a 2", "b 1", "c 2", "d 0", "e 1"]);
    let requete = "MATCH (a:P) OPTIONAL MATCH p = ANY (a)-[:R*]->(d:P {n: 'd'}) \
                   RETURN a.n, length(p)";
    assert_eq!(gql(&db, requete), ["a 2", "b 1", "c 1", "d NULL", "e 1"]);
}

/// Un filtre sur les bouts passe avant la recherche : sans cela, elle va de tous les nœuds à
/// tous les autres. Un filtre sur le chemin choisi reste après.
#[test]
fn un_filtre_sur_les_bouts_passe_avant_la_recherche() {
    let db = base();
    let motif = "MATCH p = ANY SHORTEST (a:P)-[r:R*]->(d:P) \
                 WHERE a.n = 'a' AND d.n = 'd' AND length(p) = 2 AND size(r) > 0 \
                 RETURN length(p)";
    assert_eq!(gql(&db, motif), ["2"]);
    let plan = gql(&db, &format!("EXPLAIN {motif}")).join("\n");
    let rang = |texte: &str| {
        plan.find(texte)
            .unwrap_or_else(|| panic!("{texte} absent de :\n{plan}"))
    };
    let recherche = rang("ShortestPath (a -> d)");
    for avant in ["_path_length_p", "size"] {
        assert!(rang(avant) < recherche, "{avant} :\n{plan}");
    }
    for apres in ["(a.n Eq a)", "(d.n Eq d)"] {
        assert!(rang(apres) > recherche, "{apres} :\n{plan}");
    }
    // Le choix précède le filtre : le plus court chemin est de longueur 2, celui de 3 est écarté.
    let trop_long = motif.replace("length(p) = 2", "length(p) = 3");
    assert_eq!(gql(&db, &trop_long), [""; 0]);
}

/// Ce qu'un préfixe ne sait pas suivre est refusé. `ANY` était laissé de côté, sans erreur.
#[test]
fn un_motif_qu_un_prefixe_ne_suit_pas_est_refuse() {
    let db = base();
    for prefixe in ["ANY", "ANY 2", "ALL SHORTEST", "SHORTEST 2"] {
        for (motif, message) in [
            ("(a:P)-[:R]->(b)-[:R]->(c)", "UNE relation"),
            ("(a:P)", "so do ANY and SHORTEST"),
            ("((a:P)-[:R]->(b)){1,3}", "so do ANY and SHORTEST"),
            ("(a:P)-[:R* {w: 1}]->(b)", "propriétés sur la relation"),
        ] {
            let requete = format!("MATCH {prefixe} {motif} RETURN a.n");
            let erreur = essayer(&db, "gql", &requete).unwrap_err();
            assert!(erreur.contains(message), "{requete} : {erreur}");
        }
    }
    let erreur = essayer(&db, "gql", "MATCH SHORTEST 0 (a)-[:R*]->(b) RETURN a").unwrap_err();
    assert!(erreur.contains("at least 1"), "{erreur}");
}
