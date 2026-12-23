//! Une sous-requête lit la ligne qui la joue (obrain#525).
//!
//! `EXISTS { … }`, `COUNT { … }` et une compréhension de motif étaient traduites seules : une
//! variable externe que leur motif ne lie pas (`c` dans `EXISTS { MATCH (a)-[:R]->(b) WHERE
//! b.x = c.x }`) y valait NULL. `EXISTS` ne trouvait rien, `COUNT` rendait 0 ou le total de
//! toutes les lignes, sans erreur.
//!
//! Chaque requête est jouée en Cypher et en GQL, contre des lignes calculées à la main.
#![cfg(all(feature = "cypher", feature = "gql"))]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// ```text
/// (a1:A {id: 1, city: 'NYC'})-[:R {w: 5}]->(b1:B {x: 1})-[:S]->(:D {x: 7})-[:T]->(:E {x: 9})
/// (a2:A {id: 2, city: 'LA'}) -[:R {w: 6}]->(b2:B {x: 2})
/// (a3:A {id: 3, city: 'NYC'})
/// (:C {x: 2})
/// ```
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (:A {id: 1, city: 'NYC'})-[:R {w: 5}]->(:B {x: 1}) \
                    -[:S]->(:D {x: 7})-[:T]->(:E {x: 9}), \
                    (:A {id: 2, city: 'LA'})-[:R {w: 6}]->(:B {x: 2}), \
                    (:A {id: 3, city: 'NYC'}), (:C {x: 2})",
        )
        .unwrap();
    db
}

fn texte(valeur: &Value) -> String {
    match valeur {
        Value::String(s) => s.to_string(),
        autre => autre.to_string(),
    }
}

/// Les lignes d'une requête, triées ; une erreur fait échouer le test.
fn lignes(db: &ObrainDB, langage: &str, requete: &str) -> Vec<String> {
    let resultat = db.session().execute_language(requete, langage, None);
    let resultat = resultat.unwrap_or_else(|e| panic!("{langage} : {requete} : {e}"));
    let mut lignes: Vec<String> = (resultat.rows.iter())
        .map(|ligne| ligne.iter().map(texte).collect::<Vec<_>>().join(" "))
        .collect();
    lignes.sort();
    lignes
}

/// Chaque requête rend `attendu` dans les deux langages.
fn verifie(cas: &[(&str, &[&str])]) {
    let db = base();
    for (requete, attendu) in cas {
        for langage in ["cypher", "gql"] {
            assert_eq!(
                &lignes(&db, langage, requete),
                attendu,
                "{langage} : {requete}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Dans un WHERE
// ---------------------------------------------------------------------------

#[test]
fn exists_lit_une_variable_que_son_motif_ne_lie_pas() {
    verifie(&[
        (
            "MATCH (a:A) WHERE EXISTS { MATCH (z:B) WHERE z.x = a.id } RETURN a.id",
            &["1", "2"],
        ),
        (
            "MATCH (a:A) WHERE NOT EXISTS { MATCH (z:B) WHERE z.x = a.id } RETURN a.id",
            &["3"],
        ),
        (
            "MATCH (a:A) WHERE EXISTS { MATCH (z:B {x: a.id}) } RETURN a.id",
            &["1", "2"],
        ),
        // Une ligne par `:A`, avec la même `c`.
        (
            "MATCH (a:A), (c:C) WHERE EXISTS { MATCH (a)-[:R]->(b) WHERE b.x = c.x } RETURN a.id",
            &["2"],
        ),
        (
            "MATCH (a:A), (c:C) WHERE EXISTS { MATCH (a)-[:R]->(b {x: c.x}) } RETURN a.id",
            &["2"],
        ),
        (
            "MATCH (a:A), (c:C) WHERE EXISTS { MATCH (z:B) WHERE z.x = c.x } RETURN a.id",
            &["1", "2", "3"],
        ),
        // Les deux bouts du motif interne sont neufs.
        (
            "MATCH (a:A) WHERE EXISTS { MATCH (z:A)-[:R]->(b) \
             WHERE z.city = a.city AND z.id <> a.id } RETURN a.id",
            &["3"],
        ),
        // Une valeur, et non une entité : d'un `WITH`, d'un `UNWIND`.
        (
            "MATCH (a:A) WITH a, 2 AS lim WHERE EXISTS { MATCH (a)-[:R]->(b) WHERE b.x >= lim } \
             RETURN a.id",
            &["2"],
        ),
        (
            "UNWIND [1, 2, 3] AS i MATCH (a:A) \
             WHERE a.id = i AND EXISTS { MATCH (z:B) WHERE z.x = i } RETURN i",
            &["1", "2"],
        ),
        // Une relation, un chemin.
        (
            "MATCH (a:A)-[r:R]->(b) WHERE EXISTS { MATCH (z:A) WHERE z.id * 3 = r.w } RETURN a.id",
            &["2"],
        ),
        (
            "MATCH p = (a:A)-[:R]->(b) \
             WHERE EXISTS { MATCH (z:B) WHERE z.x = length(p) AND z.x = a.id } RETURN a.id",
            &["1"],
        ),
    ]);
}

#[test]
fn count_compte_ce_que_voit_chaque_ligne() {
    verifie(&[
        (
            "MATCH (a:A) WHERE COUNT { MATCH (z:B) WHERE z.x >= a.id } > 1 RETURN a.id",
            &["1"],
        ),
        (
            "MATCH (a:A), (c:C) \
             WHERE COUNT { MATCH (a)-[:R]->(b) WHERE b.x = c.x } = 1 RETURN a.id",
            &["2"],
        ),
        // La ligne sans correspondance compte zéro : elle n'est pas perdue.
        (
            "MATCH (a:A), (c:C) \
             WHERE COUNT { MATCH (a)-[:R]->(b) WHERE b.x = c.x } = 0 RETURN a.id",
            &["1", "3"],
        ),
        (
            "MATCH (a:A)-[r:R]->(b) \
             WHERE COUNT { MATCH (b)-[:S]->(d) WHERE d.x > r.w } = 1 RETURN a.id",
            &["1"],
        ),
    ]);
}

#[test]
fn plusieurs_sous_requetes_dans_un_meme_where() {
    verifie(&[
        (
            "MATCH (a:A) WHERE EXISTS { MATCH (z:B) WHERE z.x = a.id } \
             AND EXISTS { MATCH (z:B)-[:S]->() WHERE z.x = a.id } AND a.city = 'NYC' RETURN a.id",
            &["1"],
        ),
        (
            "MATCH (a:A) WHERE EXISTS { MATCH (z:B) WHERE z.x = a.id } \
             AND COUNT { MATCH (z:B) WHERE z.x <> a.id } = 1 RETURN a.id",
            &["1", "2"],
        ),
        (
            "MATCH (a:A) WHERE EXISTS { MATCH (z:B) WHERE z.x = a.id } \
             OR NOT EXISTS { MATCH (z:B) WHERE z.x = a.id } RETURN a.id",
            &["1", "2", "3"],
        ),
        (
            "MATCH (a:A), (c:C) WHERE EXISTS { MATCH (a)-[:R]->(b) WHERE b.x = c.x } \
             OR a.id = 3 RETURN a.id",
            &["2", "3"],
        ),
    ]);
}

#[test]
fn une_sous_requete_emboitee_lit_les_deux_lignes_qui_l_entourent() {
    verifie(&[
        (
            "MATCH (a:A) WHERE EXISTS { MATCH (a)-[:R]->(b) \
             WHERE EXISTS { MATCH (b)-[:S]->(d) WHERE d.x > a.id } } RETURN a.id",
            &["1"],
        ),
        (
            "MATCH (a:A) WHERE EXISTS { MATCH (z:B) \
             WHERE EXISTS { MATCH (y:B) WHERE y.x = a.id AND y.x = z.x } } RETURN a.id",
            &["1", "2"],
        ),
    ]);
}

/// Le filtre descendait sous la clause qui lie la variable que lit la sous-requête.
#[test]
fn le_filtre_reste_au_dessus_de_la_clause_qui_lie_ses_variables() {
    verifie(&[
        (
            "MATCH (a:A)-[:R]->(b) WHERE EXISTS { MATCH (b)-[:S]->() } RETURN a.id",
            &["1"],
        ),
        (
            "MATCH (a:A)-[:R]->(b) WHERE (b)-[:S]->() RETURN a.id",
            &["1"],
        ),
        (
            "MATCH (a:A)-[:R]->(b) WHERE NOT (b)-[:S]->() RETURN a.id",
            &["2"],
        ),
        (
            "MATCH (a:A)-[:R]->(b) WHERE EXISTS { MATCH (b) WHERE b.x = 2 } RETURN a.id",
            &["2"],
        ),
        (
            "MATCH (a:A)-[:R]->(b)-[:S]->(d) \
             WHERE EXISTS { MATCH (d)-[:T]->(e) WHERE e.x = 9 } RETURN a.id",
            &["1"],
        ),
        (
            "MATCH (a:A)-[:R]->(b), (c:C) WHERE EXISTS { MATCH (b) WHERE b.x = c.x } RETURN a.id",
            &["2"],
        ),
    ]);
}

/// Le compte se faisait par ligne externe, après la jointure : deux lignes identiques n'en
/// faisaient qu'une, avec le double du compte.
#[test]
fn deux_lignes_externes_identiques_comptent_chacune() {
    verifie(&[
        (
            "UNWIND [1, 1] AS u MATCH (a:A) \
             WHERE COUNT { MATCH (a)-[:R]->(b) } = 1 RETURN a.id",
            &["1", "1", "2", "2"],
        ),
        (
            "UNWIND [1, 1] AS u MATCH (a:A) \
             WHERE COUNT { MATCH (a)-[:R]->(b) } = 0 RETURN a.id",
            &["3", "3"],
        ),
        (
            "UNWIND [1, 1] AS u MATCH (a:A) \
             WHERE COUNT { MATCH (z:B) WHERE z.x >= a.id } = 2 RETURN a.id",
            &["1", "1"],
        ),
        (
            "UNWIND [1, 1] AS u MATCH (a:A) \
             WHERE EXISTS { MATCH (a)-[:R]->(b) } RETURN a.id",
            &["1", "1", "2", "2"],
        ),
    ]);
}

/// Les colonnes de la ligne externe ressortent telles quelles, relations comprises.
#[test]
fn une_relation_reste_une_relation_apres_un_count() {
    verifie(&[
        (
            "MATCH (a:A)-[r:R]->(b) \
             WHERE COUNT { MATCH (z:A)-[:R]->(b) } = 1 RETURN a.id, r.w * 2 + 1",
            &["1 11", "2 13"],
        ),
        // Elle est aussi la variable que les deux motifs partagent.
        (
            "MATCH (a:A)-[r:R]->(b) \
             WHERE COUNT { MATCH (a)-[r]->(c) } = 1 RETURN a.id, r.w",
            &["1 5", "2 6"],
        ),
    ]);
}

/// Une variable NULL, d'un `OPTIONAL MATCH` sans correspondance : le motif ne trouve rien.
/// Le motif nu à un saut rendait NULL, et `NOT EXISTS` perdait la ligne.
#[test]
fn une_variable_nulle_ne_trouve_rien() {
    let db = base();
    let debut = "MATCH (a:A) OPTIONAL MATCH (a)-[:R]->(b)";
    let cas: &[(&str, &[&str])] = &[
        (
            "WITH a, b WHERE NOT EXISTS { MATCH (b)-[:S]->(d) } RETURN a.id",
            &["2", "3"],
        ),
        ("WITH a, b WHERE NOT (b)-[:S]->() RETURN a.id", &["2", "3"]),
        (
            "WITH a, b WHERE NOT EXISTS { MATCH (b)-[:S]->(d)-[:T]->(e) } RETURN a.id",
            &["2", "3"],
        ),
        (
            "WITH a, b WHERE NOT EXISTS { MATCH (b)-[:S]->(d) WHERE d.x > a.id } RETURN a.id",
            &["2", "3"],
        ),
        (
            "WITH a, b WHERE NOT EXISTS { MATCH (z:B) WHERE z.x = b.x } RETURN a.id",
            &["3"],
        ),
        (
            "WITH a, b WHERE COUNT { MATCH (b)-[:S]->(d) } = 0 RETURN a.id",
            &["2", "3"],
        ),
        (
            "RETURN a.id, EXISTS { MATCH (b)-[:S]->(d) } AS e",
            &["1 true", "2 false", "3 false"],
        ),
        (
            "RETURN a.id, COUNT { MATCH (b)-[:S]->(d) } AS n",
            &["1 1", "2 0", "3 0"],
        ),
        (
            "RETURN a.id, [(b)-[:S]->(d) | d.x] AS l",
            &["1 [7]", "2 []", "3 []"],
        ),
    ];
    for (suite, attendu) in cas {
        let requete = format!("{debut} {suite}");
        for langage in ["cypher", "gql"] {
            assert_eq!(
                &lignes(&db, langage, &requete),
                attendu,
                "{langage} : {requete}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Dans une projection
// ---------------------------------------------------------------------------

#[test]
fn une_projection_calcule_la_sous_requete_de_sa_ligne() {
    verifie(&[
        (
            "MATCH (a:A) RETURN a.id, EXISTS { MATCH (z:B) WHERE z.x = a.id } AS e",
            &["1 true", "2 true", "3 false"],
        ),
        (
            "MATCH (a:A) RETURN a.id, COUNT { MATCH (z:B) WHERE z.x >= a.id } AS n",
            &["1 2", "2 1", "3 0"],
        ),
        (
            "MATCH (a:A), (c:C) \
             RETURN a.id, EXISTS { MATCH (a)-[:R]->(b) WHERE b.x = c.x } AS e",
            &["1 false", "2 true", "3 false"],
        ),
        (
            "MATCH (a:A), (c:C) \
             RETURN a.id, COUNT { MATCH (a)-[:R]->(b) WHERE b.x = c.x } AS n",
            &["1 0", "2 1", "3 0"],
        ),
        (
            "MATCH p = (a:A)-[:R]->(b) \
             RETURN a.id, COUNT { MATCH (z:B) WHERE z.x = length(p) } AS n",
            &["1 1", "2 1"],
        ),
    ]);
}

/// Un motif à plusieurs sauts compte ses chemins, pas les relations du nœud de départ.
#[test]
fn un_motif_a_plusieurs_sauts_se_compte_en_entier() {
    verifie(&[
        (
            "MATCH (a:A) RETURN a.id, COUNT { (a)-[*]->(z) } AS n",
            &["1 3", "2 1", "3 0"],
        ),
        (
            "MATCH (a:A) RETURN a.id, COUNT { MATCH (a)-[*1..2]->(z) } AS n",
            &["1 2", "2 1", "3 0"],
        ),
        (
            "MATCH (a:A) RETURN a.id, COUNT { (a)-[*2..3]->(z) } AS n",
            &["1 2", "2 0", "3 0"],
        ),
        (
            "MATCH (a:A) WHERE COUNT { (a)-[*]->(z) } > 1 RETURN a.id",
            &["1"],
        ),
        (
            "MATCH (a:A) RETURN a.id, EXISTS { (a)-[*2]->(z) } AS e",
            &["1 true", "2 false", "3 false"],
        ),
    ]);
}

#[test]
fn une_sous_requete_au_milieu_d_une_expression() {
    verifie(&[
        (
            "MATCH (a:A) RETURN a.id, \
             CASE WHEN EXISTS { MATCH (z:B) WHERE z.x = a.id } THEN 'oui' ELSE 'non' END AS e",
            &["1 oui", "2 oui", "3 non"],
        ),
        (
            "MATCH (a:A) RETURN a.id, COUNT { MATCH (z:B) WHERE z.x >= a.id } + 1 AS n",
            &["1 3", "2 2", "3 1"],
        ),
        (
            "MATCH (a:A) WITH a, COUNT { MATCH (z:B) WHERE z.x >= a.id } AS n WHERE n > 1 \
             RETURN a.id, n",
            &["1 2"],
        ),
    ]);
}

/// Où qu'elle soit dans l'expression d'une projection, la sous-requête est calculée.
#[test]
fn une_sous_requete_a_toute_place_d_une_expression() {
    let db = base();
    // Pour `a.id = 1` : 2.
    let nombre = "COUNT { MATCH (z:B) WHERE z.x >= a.id }";
    let cas: &[(&str, &str, &[&str])] = &[
        ("[0, N]", "[0, 2]", &["cypher", "gql"]),
        ("{k: N}", "{k: 2}", &["cypher", "gql"]),
        ("[10, 20, 30][N]", "30", &["cypher", "gql"]),
        // GQL n'a ni cette tranche, ni la projection de carte.
        ("[10, 20, 30][0..N]", "[10, 20]", &["cypher"]),
        ("a {.id, n: N}", "{id: 1, n: 2}", &["cypher"]),
        ("-N", "-2", &["cypher", "gql"]),
        ("coalesce(null, N)", "2", &["cypher", "gql"]),
        (
            "case N when 2 then 'deux' else 'autre' end",
            "deux",
            &["cypher", "gql"],
        ),
        (
            "case when a.id = 2 then 0 else N end",
            "2",
            &["cypher", "gql"],
        ),
        ("[x in [N] | x + 1]", "[3]", &["cypher", "gql"]),
        ("any(x in [N] where x > 1)", "true", &["cypher", "gql"]),
        ("reduce(s = N, x in [N] | s + x)", "4", &["cypher", "gql"]),
        ("[(a)-[:R]->(b) | b.x][0] + N", "3", &["cypher", "gql"]),
    ];
    for (expression, attendu, langages) in cas {
        let expression = expression.replace('N', nombre);
        let requete = format!("MATCH (a:A {{id: 1}}) RETURN {expression} AS e");
        for langage in *langages {
            assert_eq!(
                lignes(&db, langage, &requete),
                [*attendu],
                "{langage} : {requete}"
            );
        }
    }
}

/// Le corps lit la ligne depuis une liste, un `reduce`, un chemin ou une autre
/// compréhension.
#[test]
fn la_variable_externe_est_vue_partout_dans_le_corps() {
    let corps = [
        (
            "MATCH (a)-[:R]->(b) WHERE any(x IN [c.x] WHERE x = b.x)",
            "2",
        ),
        (
            "MATCH (a)-[:R]->(b) WHERE size([x IN [1, 2] WHERE x = b.x AND x = c.x | x]) > 0",
            "2",
        ),
        (
            "MATCH (a)-[:R]->(b) WHERE reduce(s = 0, x IN [b.x] | s + x * c.x) = 4",
            "2",
        ),
        (
            "MATCH (a)-[:R]->(b) WHERE [(b)-[:S]->(d) WHERE d.x > c.x | d.x + c.x] = [9]",
            "1",
        ),
        (
            "MATCH p = shortestPath((a)-[*]->(d:D)) WHERE length(p) = c.x",
            "1",
        ),
        (
            "MATCH ()-[r:R]->() WHERE r.w = a.id + c.x + 2 AND a.id < 2",
            "1",
        ),
    ];
    let db = base();
    for (corps, attendu) in corps {
        let requete = format!("MATCH (a:A), (c:C) WHERE EXISTS {{ {corps} }} RETURN a.id");
        for langage in ["cypher", "gql"] {
            assert_eq!(
                lignes(&db, langage, &requete),
                [attendu],
                "{langage} : {requete}"
            );
        }
    }
}

#[test]
fn un_corps_a_plusieurs_motifs() {
    verifie(&[
        (
            "MATCH (a:A) RETURN a.id, COUNT { MATCH (a)-[:R]->(b), (z:B) } AS n",
            &["1 2", "2 2", "3 0"],
        ),
        (
            "MATCH (a:A) RETURN a.id, COUNT { MATCH (a)-[:R]->(b), (z:B) WHERE z.x = a.id } AS n",
            &["1 1", "2 1", "3 0"],
        ),
        (
            "MATCH (a:A) \
             RETURN a.id, COUNT { MATCH (a)-[:R]->(b) MATCH (b)<-[:R]-(y:A {id: 1}) } AS n",
            &["1 1", "2 0", "3 0"],
        ),
    ]);
    // Un `OPTIONAL MATCH` ne retire rien : GQL seul en accepte un ici.
    let requete = "MATCH (a:A) WHERE EXISTS { MATCH (a)-[:R]->(b) OPTIONAL MATCH (b)-[:S]->(d) } \
                   RETURN a.id";
    assert_eq!(lignes(&base(), "gql", requete), ["1", "2"]);
}

/// Après une procédure, dans son `WHERE` et dans son `RETURN`.
#[test]
fn une_sous_requete_lit_les_colonnes_d_une_procedure() {
    verifie(&[(
        "CALL db.labels() YIELD label WHERE EXISTS { MATCH (z:B) WHERE z.x = size(label) } \
         RETURN label, COUNT { MATCH (z:B) WHERE z.x > size(label) } AS n",
        &["A 1", "B 1", "C 1", "D 1", "E 1"],
    )]);
}

// ---------------------------------------------------------------------------
// Compréhensions de motif
// ---------------------------------------------------------------------------

#[test]
fn une_comprehension_lit_la_ligne_dans_son_filtre() {
    verifie(&[
        (
            "MATCH (a:A) RETURN a.id, [(a)-[:R]->(b) WHERE b.x = a.id | b.x] AS l",
            &["1 [1]", "2 [2]", "3 []"],
        ),
        (
            "MATCH (a:A), (c:C) RETURN a.id, [(a)-[:R]->(b) WHERE b.x = c.x | b.x] AS l",
            &["1 []", "2 [2]", "3 []"],
        ),
        (
            "MATCH (a:A) RETURN a.id, [(z:B) WHERE z.x > a.id | z.x] AS l",
            &["1 [2]", "2 []", "3 []"],
        ),
        // Dans sa projection.
        (
            "MATCH (a:A), (c:C) RETURN a.id, [(a)-[:R]->(b) | b.x + c.x] AS l",
            &["1 [3]", "2 [4]", "3 []"],
        ),
    ]);
}

/// Les deux bouts du motif sont liés dehors (#368 : la requête était refusée).
#[test]
fn un_motif_dont_les_deux_bouts_viennent_de_la_ligne() {
    let couples = |valeurs: [&str; 6]| -> Vec<String> {
        ["1 1", "1 2", "2 1", "2 2", "3 1", "3 2"]
            .iter()
            .zip(valeurs)
            .map(|(couple, valeur)| format!("{couple} {valeur}"))
            .collect()
    };
    let db = base();
    for (expression, attendu) in [
        (
            "EXISTS { MATCH (a)-[:R]->(b) }",
            couples(["true", "false", "false", "true", "false", "false"]),
        ),
        (
            "COUNT { MATCH (a)-[:R]->(b) }",
            couples(["1", "0", "0", "1", "0", "0"]),
        ),
        (
            "[(a)-[r:R]->(b) | r.w]",
            couples(["[5]", "[]", "[]", "[6]", "[]", "[]"]),
        ),
        (
            "size([(a)-[r:R]->(b) | r])",
            couples(["1", "0", "0", "1", "0", "0"]),
        ),
    ] {
        let requete = format!("MATCH (a:A), (b:B) RETURN a.id, b.x, {expression} AS e");
        for langage in ["cypher", "gql"] {
            assert_eq!(
                lignes(&db, langage, &requete),
                attendu,
                "{langage} : {requete}"
            );
        }
    }
    verifie(&[(
        "MATCH (a:A), (b:B) WHERE EXISTS { MATCH (a)-[:R]->(b) } RETURN a.id, b.x",
        &["1 1", "2 2"],
    )]);
}

/// L'étiquette que le motif demande au nœud déjà lié était oubliée.
#[test]
fn le_noeud_deja_lie_garde_l_etiquette_que_le_motif_lui_demande() {
    verifie(&[
        (
            "MATCH (a:A) RETURN a.id, size([(a:Autre)-[:R]->(b) | b]) AS n",
            &["1 0", "2 0", "3 0"],
        ),
        (
            "MATCH (a:A) RETURN a.id, EXISTS { MATCH (a:Autre)-[:R]->(b) } AS e",
            &["1 false", "2 false", "3 false"],
        ),
    ]);
}

/// Un motif ne passe pas deux fois par la même relation, dans une compréhension comme dans
/// un `MATCH` (#182).
#[test]
fn une_comprehension_ne_passe_pas_deux_fois_par_la_meme_relation() {
    let db = base();
    db.session()
        .execute_cypher("MATCH (b:B {x: 1}), (a:A {id: 3}) CREATE (a)-[:R {w: 7}]->(b)")
        .unwrap();
    for (requete, attendu) in [
        // Libre : le voisin, jamais soi-même par la même relation.
        (
            "MATCH (a:A) RETURN a.id, [(a)-[:R]->()<-[:R]-(z) | z.id] AS l",
            ["1 [3]", "2 []", "3 [1]"].as_slice(),
        ),
        // Les deux bouts viennent de la ligne.
        (
            "MATCH (a:A), (z:A) WHERE size([(a)-[:R]->(b)<-[:R]-(z) | b.x]) > 0 RETURN a.id, z.id",
            &["1 3", "3 1"],
        ),
        (
            "MATCH (a:A)-[:R]->(b)<-[:R]-(z:A) RETURN a.id, z.id",
            &["1 3", "3 1"],
        ),
    ] {
        for langage in ["cypher", "gql"] {
            assert_eq!(
                &lignes(&db, langage, requete),
                attendu,
                "{langage} : {requete}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Un motif après une ligne
// ---------------------------------------------------------------------------

/// Une propriété écrite dans le motif qui vient de la ligne : le motif, traduit seul pour
/// être joint par son index, ne la connaissait pas.
#[test]
fn un_motif_dont_une_propriete_vient_de_la_ligne() {
    verifie(&[
        (
            "MATCH (a:A), (c:C) MATCH (a)-[:R]->(b {x: c.x}) RETURN a.id",
            &["2"],
        ),
        (
            "MATCH (a:A), (c:C) MATCH (a)-[:R]->(b:B {x: c.x}) RETURN a.id",
            &["2"],
        ),
        (
            "MATCH (a:A) MATCH (a)-[:R {w: a.id + 4}]->(b:B {x: a.id}) RETURN a.id",
            &["1", "2"],
        ),
        // Une constante reste une clé d'index.
        (
            "MATCH (a:A) MATCH (a)-[:R]->(b:B {x: 2}) RETURN a.id",
            &["2"],
        ),
    ]);
}
