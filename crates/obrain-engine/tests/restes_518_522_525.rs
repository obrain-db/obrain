//! Ce qui restait des issues obrain#518, #522 et #525 : un `CALL { … }` sans `RETURN`, une
//! clause qui lit ce que d'autres lignes écrivent encore, et `VALUE { … }`.
#![cfg(all(feature = "cypher", feature = "gql"))]

use obrain_common::types::Value;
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

/// Les lignes d'une requête, triées, ou le message de son erreur.
fn essayer(db: &ObrainDB, langage: &str, requete: &str) -> Result<Vec<String>, String> {
    let resultat = db.session().execute_language(requete, langage, None);
    let mut lignes: Vec<String> = (resultat.map_err(|e| e.to_string())?.rows.iter())
        .map(|ligne| ligne.iter().map(texte).collect::<Vec<_>>().join(" "))
        .collect();
    lignes.sort();
    Ok(lignes)
}

fn lignes(db: &ObrainDB, langage: &str, requete: &str) -> Vec<String> {
    essayer(db, langage, requete).unwrap_or_else(|e| panic!("{langage} : {requete} : {e}"))
}

fn refusee(db: &ObrainDB, langage: &str, requete: &str, message: &str) {
    match essayer(db, langage, requete) {
        Ok(lignes) => panic!("{langage} : {requete} : {lignes:?}"),
        Err(e) => assert!(e.contains(message), "{langage} : {requete} : {e}"),
    }
}

// --- CALL { … } sans RETURN (#518, #522) -------------------------------------------------------

fn deux_a() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    lignes(
        &db,
        "cypher",
        "CREATE (:A {i: 1}), (:A {i: 2}), (:B {k: 1}), (:B {k: 2}), (:B {k: 3})",
    );
    db
}

/// La ligne externe ressort une fois, que le corps en rende aucune, une, ou trois.
#[test]
fn un_call_sans_retour_garde_ses_lignes() {
    for (langages, corps, ecrits) in [
        (LES_DEUX, "WITH a CREATE (:Z {i: a.i})", "2"),
        (LES_DEUX, "WITH a MATCH (b:B) CREATE (:Z {i: b.k})", "6"),
        (LES_DEUX, "WITH a MATCH (b:Absent) CREATE (:Z)", "0"),
        (
            LES_DEUX,
            "WITH a UNWIND [1, 2, 3] AS x CREATE (:Z {i: x})",
            "6",
        ),
        (LES_DEUX, "WITH a FOREACH (x IN [1, 2] | CREATE (:Z))", "4"),
        (LES_DEUX, "WITH a MERGE (:Z {i: 1})", "1"),
        (LES_DEUX, "CREATE (:Z)", "2"),
        (CYPHER, "WITH a CALL { WITH a CREATE (:Z) }", "2"),
        (CYPHER, "WITH a CREATE (:Z) UNION WITH a CREATE (:Z)", "4"),
        (GQL, "WITH a UNWIND [1, 2] AS x CREATE (:Z) FINISH", "4"),
    ] {
        for langage in langages {
            let db = deux_a();
            let requete = format!("MATCH (a:A) CALL {{ {corps} }} RETURN count(a), sum(a.i)");
            assert_eq!(
                lignes(&db, langage, &requete),
                ["2 3"],
                "{langage} : {corps}"
            );
            let z = lignes(&db, langage, "MATCH (z:Z) RETURN count(z)");
            assert_eq!(z, [ecrits], "{langage} : {corps}");
        }
    }
    // Il ouvre la requête : une ligne.
    for langage in LES_DEUX {
        let db = deux_a();
        let requete = "CALL { UNWIND [1, 2, 3] AS x CREATE (:Z) } RETURN 1";
        assert_eq!(lignes(&db, langage, requete), ["1"], "{langage}");
        assert_eq!(lignes(&db, langage, "MATCH (z:Z) RETURN count(z)"), ["3"]);
    }
}

/// Le corps d'un `CALL` accepte en Cypher toutes les clauses d'une requête.
#[test]
fn un_call_cypher_ecrit_comme_une_requete() {
    let db = deux_a();
    for (corps, attendu) in [
        ("WITH a MERGE (m:M {i: a.i}) RETURN m.i AS r", "2 3"),
        ("WITH a REMOVE a.x SET a.y = a.i RETURN a.y AS r", "2 3"),
        (
            "WITH a FOREACH (x IN [1] | SET a.z = x) RETURN a.z AS r",
            "2 2",
        ),
        (
            "WITH a CALL { WITH a RETURN a.i * 10 AS d } RETURN d AS r",
            "2 30",
        ),
        (
            "WITH a MATCH (m:M {i: a.i}) DELETE m RETURN a.i AS r",
            "2 3",
        ),
        ("WITH 5 AS cinq RETURN cinq AS r", "2 10"),
        ("WITH a AS a RETURN a.i AS r", "2 3"),
        ("WITH * RETURN a.i AS r", "2 3"),
    ] {
        let requete = format!("MATCH (a:A) CALL {{ {corps} }} RETURN count(r), sum(r)");
        assert_eq!(lignes(&db, "cypher", &requete), [attendu], "{corps}");
    }
    assert_eq!(lignes(&db, "cypher", "MATCH (m:M) RETURN count(m)"), ["0"]);
}

/// Ce que le `WITH` d'import laissait de côté sans erreur est refusé.
#[test]
fn un_import_ne_renomme_ni_ne_calcule() {
    let db = deux_a();
    for corps in [
        "WITH a AS b RETURN b.i AS r",
        "WITH a, a.i AS i RETURN i AS r",
        "WITH a, 1 AS un RETURN un AS r",
        "WITH a.i AS i RETURN i AS r",
    ] {
        let requete = format!("MATCH (a:A) CALL {{ {corps} }} RETURN r");
        refusee(&db, "cypher", &requete, "n'importe que des variables");
    }
    refusee(
        &db,
        "cypher",
        "MATCH (a:A) CALL { WITH a CREATE (:Z) UNION WITH a RETURN 1 AS r } RETURN a",
        "doivent toutes avoir un RETURN",
    );
    refusee(
        &db,
        "cypher",
        "MATCH (a:A) CALL { } RETURN a",
        "at least one clause",
    );
}

// --- Lire ce que d'autres lignes écrivent (#522) -----------------------------------------------

/// Plus de lignes qu'un lot n'en porte (2 048), toutes vers le même nœud `:P`.
fn deux_mille_cent_vers_un() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    for requete in [
        "CREATE (:P {k: 1})",
        "MATCH (b:P) UNWIND range(1, 2100) AS i CREATE (:X {k: i})-[:S]->(b)",
    ] {
        lignes(&db, "cypher", requete);
    }
    db
}

/// `b.t` est écrit par chaque ligne : la clause suivante lit la dernière valeur, partout.
#[test]
fn une_clause_lit_apres_toutes_les_ecritures() {
    let db = deux_mille_cent_vers_un();
    for (langages, suite, attendu) in [
        (LES_DEUX, "RETURN count(DISTINCT b.t), min(b.t)", "1 2100"),
        (LES_DEUX, "RETURN b.t AS t, count(*) AS n", "2100 2100"),
        (LES_DEUX, "WITH b.t AS t RETURN count(DISTINCT t)", "1"),
        (LES_DEUX, "WITH DISTINCT b.t AS t RETURN count(*)", "1"),
        (LES_DEUX, "WITH b WHERE b.t < 2100 RETURN count(*)", "0"),
        (
            LES_DEUX,
            "WITH b, x ORDER BY b.t RETURN count(DISTINCT b.t)",
            "1",
        ),
        (
            LES_DEUX,
            "WITH properties(b) AS p RETURN count(DISTINCT p.t)",
            "1",
        ),
        (CYPHER, "WITH b {.t} AS p RETURN count(DISTINCT p.t)", "1"),
        (LES_DEUX, "WITH b['t'] AS t RETURN count(DISTINCT t)", "1"),
        (
            LES_DEUX,
            "WITH CASE WHEN b.t < 2100 THEN 1 ELSE 0 END AS avant RETURN sum(avant)",
            "0",
        ),
        (CYPHER, "UNWIND [b.t] AS t RETURN count(DISTINCT t)", "1"),
        (LES_DEUX, "WITH b AS c RETURN count(DISTINCT c.t)", "1"),
        (LES_DEUX, "RETURN b.t LIMIT 1", "2100"),
        // Un tri lit la projection qu'il trie, et ce qu'elle lit.
        (LES_DEUX, "RETURN DISTINCT b.t AS t ORDER BY t", "2100"),
        (LES_DEUX, "RETURN b.t AS t ORDER BY t LIMIT 1", "2100"),
        (LES_DEUX, "RETURN x.k AS k ORDER BY b.t, k LIMIT 1", "1"),
        (
            LES_DEUX,
            "WITH b.t AS t ORDER BY t LIMIT 5 RETURN count(DISTINCT t)",
            "1",
        ),
        (
            CYPHER,
            "WITH b MATCH (b)<-[:S]-(y:X {k: 1}) RETURN count(DISTINCT b.t)",
            "1",
        ),
    ] {
        for langage in langages {
            let requete = format!("MATCH (x:X)-[:S]->(b:P) SET b.t = x.k {suite}");
            assert_eq!(
                lignes(&db, langage, &requete),
                [attendu],
                "{langage} : {suite}"
            );
        }
    }
    // Le nœud entier, tel que la dernière écriture le laisse.
    for langage in LES_DEUX {
        let requete = "MATCH (x:X)-[:S]->(b:P) SET b.t = x.k RETURN DISTINCT b";
        let rendus = lignes(&db, langage, requete);
        assert_eq!(rendus.len(), 1, "{langage} : {rendus:?}");
        assert!(rendus[0].contains("t: 2100"), "{langage} : {rendus:?}");
    }
}

/// D'autres écritures que `SET`, et des écritures dans un sous-plan.
#[test]
fn une_clause_attend_toute_sorte_d_ecriture() {
    let db = deux_mille_cent_vers_un();
    for (ecriture, suite, attendu) in [
        (
            "FOREACH (i IN [1] | SET b.f = x.k)",
            "RETURN count(DISTINCT b.f)",
            "1",
        ),
        (
            "CALL { WITH x, b SET b.g = x.k }",
            "RETURN count(DISTINCT b.g)",
            "1",
        ),
        (
            "MERGE (m:M {k: 1}) SET m.v = x.k",
            "RETURN count(DISTINCT m.v)",
            "1",
        ),
        (
            "MERGE (m:M {k: 2}) ON CREATE SET m.v = 1 ON MATCH SET m.v = m.v + 1",
            "RETURN count(DISTINCT m.v), min(m.v)",
            "1 2100",
        ),
        (
            "MERGE (b)-[r:T]->(b) SET r.w = x.k",
            "RETURN count(DISTINCT r.w)",
            "1",
        ),
        (
            "FOREACH (_ IN CASE WHEN x.k = 2100 THEN [1] ELSE [] END | SET b:Fin)",
            "WITH b WHERE b:Fin RETURN count(*)",
            "2100",
        ),
    ] {
        let requete = format!("MATCH (x:X)-[:S]->(b:P) {ecriture} {suite}");
        assert_eq!(lignes(&db, "cypher", &requete), [attendu], "{requete}");
    }
}

/// Une ligne par entité : la sienne suffit, et le flux ne s'arrête pas.
#[test]
fn une_entite_par_ligne_se_lit_au_fil_de_l_eau() {
    let db = deux_mille_cent_vers_un();
    for (requete, attendu) in [
        ("MATCH (x:X) SET x.t = x.k RETURN sum(x.t)", "2206050"),
        (
            "MATCH (x:X) SET x.t = x.k + 1 WITH x WHERE x.t = x.k + 1 RETURN count(*)",
            "2100",
        ),
        (
            "MATCH (x:X)-[s:S]->() SET s.w = x.k RETURN count(DISTINCT s.w)",
            "2100",
        ),
        (
            "UNWIND range(1, 2100) AS i CREATE (n:N {i: i}) SET n.j = n.i RETURN sum(n.j)",
            "2206050",
        ),
    ] {
        assert_eq!(lignes(&db, "cypher", requete), [attendu], "{requete}");
    }
}

/// Une chaîne d'expansions qui lit ce que sa base écrit : chaque ligne voit toutes les autres.
#[test]
fn une_chaine_voit_toutes_les_relations_ecrites() {
    for langage in LES_DEUX {
        let db = ObrainDB::new_in_memory();
        lignes(&db, "cypher", "CREATE (:P {k: 1})");
        lignes(
            &db,
            "cypher",
            "UNWIND range(1, 2100) AS i CREATE (:X {k: i})",
        );
        let requete = "MATCH (x:X) MATCH (a:P) CREATE (a)-[:R]->(n:N) CREATE (n)-[:T]->(:Z) \
                       WITH a, x WHERE x.k <= 2 MATCH (a)-[:R]->(m)-[:T]->(z) \
                       RETURN x.k AS k, count(*) AS n";
        assert_eq!(
            lignes(&db, langage, requete),
            ["1 2100", "2 2100"],
            "{langage}"
        );
        // Et ce que l'agrégat lit au bout de la chaîne.
        let requete = "MATCH (x:X) MATCH (a:P) SET a.t = x.k WITH a, x WHERE x.k = 1 \
                       MATCH (a)-[:R]->(m)-[:T]->(z) RETURN min(a.t), max(a.t)";
        assert_eq!(lignes(&db, langage, requete), ["2100 2100"], "{langage}");
    }
}

// --- VALUE { … } (#525) ------------------------------------------------------------------------

/// Trois `:A` ; les deux premiers mènent chacun à un `:B`.
fn trois_a() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    lignes(
        &db,
        "cypher",
        "CREATE (:A {id: 1})-[:R {w: 5}]->(:B {x: 1}), \
                (:A {id: 2})-[:R {w: 6}]->(:B {x: 2}), (:A {id: 3})",
    );
    db
}

/// `VALUE { … }` rend la valeur que son corps a pour la ligne, ou NULL s'il n'a rien.
#[test]
fn value_se_calcule_pour_sa_ligne() {
    let db = trois_a();
    for (corps, attendu) in [
        (
            "MATCH (a)-[r:R]->(b) RETURN sum(r.w)",
            ["1 5", "2 6", "3 NULL"],
        ),
        (
            "MATCH (a)-[:R]->(b) RETURN b.x AS v",
            ["1 1", "2 2", "3 NULL"],
        ),
        (
            "MATCH (a)-[:R]->(b) WHERE b.x > 1 RETURN b.x",
            ["1 NULL", "2 2", "3 NULL"],
        ),
        (
            "MATCH (a)-[:R]->(b) RETURN sum(b.x) + 1",
            ["1 2", "2 3", "3 NULL"],
        ),
        (
            "MATCH (a)-[:R]->(b) RETURN DISTINCT b.x",
            ["1 1", "2 2", "3 NULL"],
        ),
        ("MATCH (a)-[:R]->(b) RETURN count(*)", ["1 1", "2 1", "3 0"]),
        ("MATCH (a)-[:R]->(b) RETURN count(b)", ["1 1", "2 1", "3 0"]),
        (
            "MATCH (a)-[:R]->(b) RETURN count(b.absent)",
            ["1 0", "2 0", "3 0"],
        ),
        (
            "OPTIONAL MATCH (a)-[:R]->(b) RETURN count(b)",
            ["1 1", "2 1", "3 0"],
        ),
        (
            "MATCH (b:B) WHERE b.x >= a.id RETURN count(b)",
            ["1 2", "2 1", "3 0"],
        ),
        (
            "MATCH (b:B) WHERE b.x >= a.id RETURN count(DISTINCT 1)",
            ["1 1", "2 1", "3 0"],
        ),
        (
            "MATCH (b:B) RETURN count(b) LIMIT 0",
            ["1 NULL", "2 NULL", "3 NULL"],
        ),
        ("MATCH (b:B) RETURN max(b.x)", ["1 2", "2 2", "3 2"]),
        (
            "MATCH (b:B) RETURN b.x ORDER BY b.x DESC LIMIT 1",
            ["1 2", "2 2", "3 2"],
        ),
        (
            "MATCH (a)-[:R]->(b) WITH b.x * 2 AS d RETURN d + 1",
            ["1 3", "2 5", "3 NULL"],
        ),
        ("RETURN a.id + 10", ["1 11", "2 12", "3 13"]),
        ("FOR e IN [1, a.id] RETURN sum(e)", ["1 2", "2 3", "3 4"]),
        (
            "MATCH (a)-[:R]->(b) RETURN VALUE { MATCH (c:B) WHERE c.x = b.x RETURN c.x * 100 }",
            ["1 100", "2 200", "3 NULL"],
        ),
    ] {
        let requete = format!("MATCH (a:A) RETURN a.id, VALUE {{ {corps} }} AS v");
        assert_eq!(lignes(&db, "gql", &requete), attendu, "{corps}");
    }
}

#[test]
fn value_se_lit_dans_une_expression_et_dans_un_filtre() {
    let db = trois_a();
    let v = "VALUE { MATCH (a)-[:R]->(b) RETURN b.x }";
    for (requete, attendu) in [
        (
            format!("MATCH (a:A) RETURN 1 + {v}"),
            vec!["2", "3", "NULL"],
        ),
        (
            format!("MATCH (a:A) RETURN CASE WHEN a.id = 1 THEN {v} ELSE 0 END"),
            vec!["0", "0", "1"],
        ),
        (format!("MATCH (a:A) WHERE {v} = 2 RETURN a.id"), vec!["2"]),
        (
            format!("MATCH (a:A) WHERE {v} IS NULL RETURN a.id"),
            vec!["3"],
        ),
        (
            format!("MATCH (a:A) WHERE {v} > 0 AND EXISTS {{ (a)-[:R]->() }} RETURN a.id"),
            vec!["1", "2"],
        ),
        (
            format!("MATCH (a:A) WITH a, {v} AS v WHERE v > 1 RETURN a.id, v"),
            vec!["2 2"],
        ),
        (
            "MATCH (a:A) WITH a, VALUE { MATCH (a)-[:R]->(b) RETURN b } AS b RETURN a.id, b.x"
                .to_string(),
            vec!["1 1", "2 2", "3 NULL"],
        ),
        (
            "RETURN VALUE { MATCH (b:B) RETURN count(b) } AS n, EXISTS { MATCH (b:B) } AS e"
                .to_string(),
            vec!["2 true"],
        ),
    ] {
        assert_eq!(lignes(&db, "gql", &requete), attendu, "{requete}");
    }
    // L'ordre des lignes, que `lignes` ne garde pas.
    let requete = format!("MATCH (a:A) RETURN a.id ORDER BY {v} DESC");
    let resultat = db
        .session()
        .execute_language(&requete, "gql", None)
        .unwrap();
    let ordre: Vec<String> = resultat.rows.iter().map(|ligne| texte(&ligne[0])).collect();
    assert_eq!(ordre, ["3", "2", "1"]);
}

/// Deux lignes n'ont pas UNE valeur, et ce que `VALUE` ne sait pas faire se dit.
#[test]
fn value_refuse_ce_qui_n_est_pas_une_valeur() {
    let db = trois_a();
    for (corps, message) in [
        ("MATCH (b:B) RETURN b.x", "plusieurs lignes"),
        ("MATCH (b:B) RETURN b.absent", "plusieurs lignes"),
        ("MATCH (b:B) RETURN b.x, b.y", "one column"),
        ("MATCH (b:B) RETURN *", "one column"),
        ("MATCH (b:B) SET b.z = 1 RETURN b.x", "cannot write"),
        ("CALL { CREATE (:Z) } RETURN 1", "cannot write"),
        ("MATCH (b:B) FINISH", "one column"),
    ] {
        let requete = format!("MATCH (a:A) RETURN VALUE {{ {corps} }} AS v");
        refusee(&db, "gql", &requete, message);
    }
    assert_eq!(lignes(&db, "gql", "MATCH (n) RETURN count(n)"), ["5"]);
    // Dans un `SET`, elle était refusée elle aussi, quelle qu'elle soit (#588).
    lignes(
        &db,
        "gql",
        "MATCH (a:A) SET a.v = VALUE { MATCH (b:B) RETURN count(b) + 1 }",
    );
    assert_eq!(
        lignes(&db, "gql", "MATCH (a:A) RETURN a.v"),
        ["3", "3", "3"]
    );
}
