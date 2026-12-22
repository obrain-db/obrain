//! Le `WHERE` d'un `OPTIONAL MATCH` fait partie du motif optionnel (obrain#509).
//!
//! Quand aucune correspondance ne le satisfait, la ligne de gauche reste, complétée de
//! NULL : un `OPTIONAL MATCH` ne retire jamais de ligne. Ce n'était vrai que d'un prédicat
//! qui ne lit que des variables neuves du motif ; tout autre était posé en filtre au-dessus
//! de la jointure, et retirait des lignes.
//!
//! Sauf mention, chaque requête est jouée en Cypher et en GQL.
#![cfg(all(feature = "cypher", feature = "gql"))]

use std::collections::BTreeMap;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const LANGAGES: [&str; 2] = ["cypher", "gql"];

/// ```text
/// (a1:A {id: 1, city: 'NYC'})-[:R {w: 5}]->(b1:B {x: 1})-[:S]->(:D {x: 7})
/// (a2:A {id: 2, city: 'LA'}) -[:R {w: 6}]->(b2:B {x: 2})
/// (a3:A {id: 3, city: 'NYC'})
/// (:C {x: 2})
/// ```
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (:A {id: 1, city: 'NYC'})-[:R {w: 5}]->(:B {x: 1})-[:S]->(:D {x: 7}), \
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

/// Chaque requête `debut suite` rend `attendu`, dans chacun des langages.
fn verifie(langages: &[&str], debut: &str, cas: &[(&str, &[&str])]) {
    let db = base();
    for (suite, attendu) in cas {
        let requete = format!("{debut} {suite}");
        for langage in langages {
            assert_eq!(
                &lignes(&db, langage, &requete),
                attendu,
                "{langage} : {requete}"
            );
        }
    }
}

const AUCUN: &[&str] = &["1 NULL", "2 NULL", "3 NULL"];

#[test]
fn un_where_ne_retire_pas_de_ligne() {
    verifie(
        &LANGAGES,
        "MATCH (a:A), (c:C) OPTIONAL MATCH (a)-[r:R]->(b:B)",
        &[
            // Une variable neuve.
            (
                "WHERE b.x = 2 RETURN a.id, b.x",
                &["1 NULL", "2 2", "3 NULL"],
            ),
            // La variable déjà liée, que le motif partage.
            (
                "WHERE a.city = 'NYC' RETURN a.id, b.x",
                &["1 1", "2 NULL", "3 NULL"],
            ),
            (
                "WHERE a.city = 'NYC' AND b.x > 0 RETURN a.id, b.x",
                &["1 1", "2 NULL", "3 NULL"],
            ),
            (
                "WHERE a.city = 'LA' OR b.x = 1 RETURN a.id, b.x",
                &["1 1", "2 2", "3 NULL"],
            ),
            // Une variable de gauche que le motif ne lie pas.
            (
                "WHERE b.x = c.x RETURN a.id, b.x",
                &["1 NULL", "2 2", "3 NULL"],
            ),
            ("WHERE c.x = 2 RETURN a.id, b.x", &["1 1", "2 2", "3 NULL"]),
            ("WHERE c.x = 3 RETURN a.id, b.x", AUCUN),
            (
                "WHERE r.w = a.id + c.x + 2 RETURN a.id, b.x",
                &["1 1", "2 2", "3 NULL"],
            ),
            // Aucune variable.
            ("WHERE true RETURN a.id, b.x", &["1 1", "2 2", "3 NULL"]),
            ("WHERE false RETURN a.id, b.x", AUCUN),
        ],
    );
}

#[test]
fn une_cle_sans_correspondance_sort_avec_zero() {
    verifie(
        &LANGAGES,
        "MATCH (a:A), (c:C) OPTIONAL MATCH (a)-[:R]->(b:B)",
        &[
            (
                "WHERE a.city = 'NYC' RETURN a.id, count(b) AS n",
                &["1 1", "2 0", "3 0"],
            ),
            (
                "WHERE b.x = c.x RETURN a.id, count(b) AS n",
                &["1 0", "2 1", "3 0"],
            ),
        ],
    );
}

#[test]
fn une_sous_requete_dans_le_where_lit_les_deux_cotes() {
    verifie(
        &LANGAGES,
        "MATCH (a:A), (c:C) OPTIONAL MATCH (a)-[:R]->(b:B)",
        &[
            (
                "WHERE EXISTS { MATCH (b) WHERE b.x = c.x } RETURN a.id, b.x",
                &["1 NULL", "2 2", "3 NULL"],
            ),
            (
                "WHERE EXISTS { MATCH (b)-[:S]->() } RETURN a.id, b.x",
                &["1 1", "2 NULL", "3 NULL"],
            ),
            (
                "WHERE NOT EXISTS { MATCH (b)-[:S]->() } RETURN a.id, b.x",
                &["1 NULL", "2 2", "3 NULL"],
            ),
            (
                "WHERE COUNT { MATCH (z:B) WHERE z.x >= a.id } = 1 RETURN a.id, b.x",
                &["1 NULL", "2 2", "3 NULL"],
            ),
            (
                "WHERE size([(b)-[:S]->(d) | d.x]) > 0 RETURN a.id, b.x",
                &["1 1", "2 NULL", "3 NULL"],
            ),
            // `c` ne vient que de la gauche : cette compréhension était refusée.
            (
                "WHERE size([(b)-[:S]->(d) WHERE d.x > c.x | d.x]) > 0 RETURN a.id, b.x",
                &["1 1", "2 NULL", "3 NULL"],
            ),
        ],
    );
}

/// Une propriété écrite dans le motif est une condition comme une autre.
#[test]
fn une_propriete_du_motif_qui_vient_de_la_ligne() {
    verifie(
        &LANGAGES,
        "MATCH (a:A), (c:C)",
        &[
            (
                "OPTIONAL MATCH (a)-[:R]->(b {x: c.x}) RETURN a.id, b.x",
                &["1 NULL", "2 2", "3 NULL"],
            ),
            (
                "OPTIONAL MATCH (a)-[:R {w: c.x + 3}]->(b) RETURN a.id, b.x",
                &["1 1", "2 NULL", "3 NULL"],
            ),
        ],
    );
}

#[test]
fn un_motif_sans_variable_commune_avec_la_ligne() {
    verifie(
        &LANGAGES,
        "MATCH (a:A)",
        &[
            (
                "OPTIONAL MATCH (z:B) WHERE z.x = a.id RETURN a.id, z.x",
                &["1 1", "2 2", "3 NULL"],
            ),
            (
                "OPTIONAL MATCH (z:B)-[:S]->(d) WHERE d.x > a.id + 5 RETURN a.id, z.x",
                &["1 1", "2 NULL", "3 NULL"],
            ),
        ],
    );
    // En tête de requête, la ligne de gauche est vide.
    verifie(
        &LANGAGES,
        "OPTIONAL MATCH (z:B)",
        &[
            ("WHERE z.x = 1 RETURN z.x", &["1"]),
            ("WHERE z.x = 9 RETURN z.x", &["NULL"]),
        ],
    );
}

#[test]
fn un_plus_court_chemin_optionnel_et_sa_condition() {
    verifie(
        &LANGAGES,
        "MATCH (a:A), (d:D) OPTIONAL MATCH p = shortestPath((a)-[*]->(d))",
        &[
            (
                "WHERE length(p) = 2 RETURN a.id, length(p)",
                &["1 2", "2 NULL", "3 NULL"],
            ),
            (
                "WHERE length(p) > a.id RETURN a.id, length(p)",
                &["1 2", "2 NULL", "3 NULL"],
            ),
            ("WHERE length(p) = a.id RETURN a.id, length(p)", AUCUN),
        ],
    );
}

/// Ce que le motif apporte garde sa nature : une relation, un nœud qu'on peut écrire.
#[test]
fn les_colonnes_du_motif_restent_des_entites() {
    verifie(
        &LANGAGES,
        "MATCH (a:A), (c:C) OPTIONAL MATCH (a)-[r:R]->(b:B) WHERE b.x = c.x",
        &[(
            "RETURN a.id, r.w * 2, b.x + 1",
            &["1 NULL NULL", "2 12 3", "3 NULL NULL"],
        )],
    );
    let db = base();
    db.session()
        .execute_cypher(
            "MATCH (a:A), (c:C) OPTIONAL MATCH (a)-[r:R]->(b:B) WHERE b.x = c.x \
             WITH a, b, r WHERE b IS NOT NULL SET b.t = a.id, r.t = 1",
        )
        .unwrap();
    assert_eq!(
        lignes(&db, "cypher", "MATCH (b:B) RETURN b.x, b.t"),
        ["1 NULL", "2 2"]
    );
    assert_eq!(
        lignes(&db, "cypher", "MATCH ()-[r:R]->() RETURN r.w, r.t"),
        ["5 NULL", "6 1"]
    );
}

/// Un `WHERE` par `OPTIONAL MATCH`, puis une clause qui repart de la ligne. Cypher seul : en
/// GQL, un `WHERE` suit tous les `MATCH`.
#[test]
fn chaque_optionnel_a_son_where() {
    verifie(
        &["cypher"],
        "MATCH (a:A), (c:C) OPTIONAL MATCH (a)-[:R]->(b)",
        &[
            (
                "WHERE b.x = a.id OPTIONAL MATCH (b)-[:S]->(d) WHERE d.x > c.x \
                 RETURN a.id, b.x, d.x",
                &["1 1 7", "2 2 NULL", "3 NULL NULL"],
            ),
            (
                "WHERE b.x = c.x OPTIONAL MATCH (a)-[:R]->(z) WHERE z.x < c.x \
                 RETURN a.id, b.x, z.x",
                &["1 NULL 1", "2 2 NULL", "3 NULL NULL"],
            ),
            (
                "WHERE b.x = c.x MATCH (a)-[:R]->(z) RETURN a.id, b.x, z.x",
                &["1 NULL 1", "2 2 2"],
            ),
        ],
    );
    // Dans un `CALL`, la ligne est celle du sous-plan. (GQL y ignore encore le `WHERE`, #518.)
    verifie(
        &["cypher"],
        "MATCH (a:A), (c:C)",
        &[(
            "CALL { WITH a, c OPTIONAL MATCH (a)-[:R]->(b) WHERE b.x = c.x RETURN b.x AS x } \
             RETURN a.id, x",
            &["1 NULL", "2 2", "3 NULL"],
        )],
    );
}

/// Le `WHERE` d'un `WITH`, lui, filtre les lignes ; et le `FILTER` de GQL aussi.
#[test]
fn un_filtre_de_lignes_reste_un_filtre() {
    let debut = "MATCH (a:A) OPTIONAL MATCH (a)-[:R]->(b)";
    verifie(
        &LANGAGES,
        debut,
        &[("WITH a, b WHERE b.x = 1 RETURN a.id", &["1"])],
    );
    verifie(
        &["cypher"],
        debut,
        &[("WITH * WHERE b.x = 1 RETURN a.id", &["1"])],
    );
    verifie(
        &["gql"],
        debut,
        &[
            ("FILTER b.x = 1 RETURN a.id", &["1"]),
            ("FILTER a.city = 'NYC' RETURN a.id, b.x", &["1 1", "3 NULL"]),
        ],
    );
}

/// Le raccourci qui lit un degré dans les compteurs ne voit pas les conditions du motif.
#[test]
fn un_top_k_de_degres_respecte_le_where() {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (f1:F {id: 1, vu: false}), (f2:F {id: 2, vu: true}), (f3:F {id: 3, vu: true}), \
                    (f1)-[:T]->(f2), (f1)-[:T]->(f3), (f2)-[:T]->(f3)",
        )
        .unwrap();
    for (condition, attendu) in [
        ("", ["1 2", "2 1", "3 0"]),
        ("WHERE f.vu = true", ["1 0", "2 1", "3 0"]),
        ("WHERE f.id = 3", ["1 0", "2 0", "3 0"]),
    ] {
        let requete = format!(
            "MATCH (f:F) OPTIONAL MATCH (f)-[:T]->(g:F) {condition} \
             WITH f, count(DISTINCT g) AS n RETURN f.id AS id, n ORDER BY n DESC LIMIT 10"
        );
        for langage in LANGAGES {
            assert_eq!(
                lignes(&db, langage, &requete),
                attendu,
                "{langage} : {requete}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Oracle
// ---------------------------------------------------------------------------

/// Un graphe tiré au sort, toujours le même : 14 `:A`, 9 `:B`, 3 `:C`, 40 relations.
fn graphe() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    let mut graine = 20_261_222_u64;
    let mut tire = move |borne: u64| {
        graine = graine
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (graine >> 33) % borne
    };
    for (label, combien) in [("A", 14), ("B", 9), ("C", 3)] {
        for id in 0..combien {
            let x = tire(5);
            session
                .execute_cypher(&format!("CREATE (:{label} {{id: {id}, x: {x}}})"))
                .unwrap();
        }
    }
    for _ in 0..40 {
        let (type_, vers, borne) = [("R", "B", 9), ("S", "C", 3), ("R", "A", 14)][tire(3) as usize];
        let (de, a, w) = (tire(14), tire(borne), tire(5));
        session
            .execute_cypher(&format!(
                "MATCH (a:A {{id: {de}}}), (z:{vers} {{id: {a}}}) \
                 CREATE (a)-[:{type_} {{w: {w}}}]->(z)"
            ))
            .unwrap();
    }
    db
}

/// `OPTIONAL MATCH P WHERE w` rend les lignes de `MATCH P WHERE w`, plus une ligne à NULL
/// pour chaque ligne de gauche qui n'y est pas.
#[test]
fn un_optionnel_vaut_un_match_complete_de_null() {
    let db = graphe();
    let motifs = [
        "(a)-[r:R]->(b:B)",
        "(a)-[r:R]->(b)",
        "(b:A)-[r:R]->(a)",
        "(a)-[r:R]-(b:A)",
        "(a)-[r:R]->(m)-[:S]->(b)",
        "(b:B)<-[r:R]-(m:A)",
    ];
    let conditions = [
        "true",
        "b.x = c.x",
        "a.x > 2",
        "c.x = 1",
        "a.x = c.x AND b.x > 1",
        "a.x = 0 OR b.x = c.x",
        "r.w = c.x",
        "r.w + a.x > b.x + c.x",
        "b.x IS NOT NULL AND NOT b.x = a.x",
        "EXISTS { MATCH (b)-[:S]->(c) }",
        "NOT EXISTS { MATCH (a)-[:S]->(c) }",
        "EXISTS { MATCH (q:B) WHERE q.x = a.x AND q.id = b.id }",
        "COUNT { MATCH (a)-[:R]->(q) WHERE q.x >= c.x } > 1",
        "size([(b)-[:R]->(q) WHERE q.x <> c.x | q.id]) = 0",
    ];
    let gauche = "MATCH (a:A), (c:C)";
    let mut avec_null = 0;
    for motif in motifs {
        for condition in conditions {
            let suite = format!("MATCH {motif} WHERE {condition} RETURN a.id, c.id, b.id, r.w");
            for langage in LANGAGES {
                let mut attendues = lignes(&db, langage, &format!("{gauche} {suite}"));
                // Combien de lignes pour chaque ligne de gauche.
                let mut par_ligne: BTreeMap<String, usize> =
                    (lignes(&db, langage, &format!("{gauche} RETURN a.id, c.id")).into_iter())
                        .map(|ligne| (ligne, 0))
                        .collect();
                for ligne in &attendues {
                    let cle = ligne.split(' ').take(2).collect::<Vec<_>>().join(" ");
                    *par_ligne.get_mut(&cle).expect("une ligne de gauche") += 1;
                }
                let sans = par_ligne.into_iter().filter(|(_, combien)| *combien == 0);
                attendues.extend(sans.map(|(cle, _)| format!("{cle} NULL NULL")));
                attendues.sort();
                avec_null += usize::from(attendues.iter().any(|l| l.ends_with("NULL NULL")));

                let requete = format!("{gauche} OPTIONAL {suite}");
                assert_eq!(
                    lignes(&db, langage, &requete),
                    attendues,
                    "{langage} : {requete}"
                );
            }
        }
    }
    assert!(
        avec_null > 100,
        "ANTI-VACUITÉ : {avec_null} cas seulement ont une ligne à NULL"
    );
}
