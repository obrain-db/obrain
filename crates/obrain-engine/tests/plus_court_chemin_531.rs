//! `shortestPath` suit son motif (obrain#531).
//!
//! Il ignorait ses bornes (`*1..2` rendait un chemin de 3), gardait à NULL la ligne sans
//! chemin, et ne rendait que la longueur : `nodes(p)` valait NULL, `p IS NULL` était vrai.
//!
//! Chaque requête est jouée en Cypher et en GQL, contre des lignes calculées à la main.
#![cfg(all(feature = "cypher", feature = "gql"))]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// ```text
/// (1) -R-> (2) -R-> (3:M) -R {w: 2}-> (4)      (6) isolé
/// (1) -S-> (5) -S-> (4) -T-> (1)
/// ```
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (a:N {k: 1}), (b:N {k: 2}), (c:N:M {k: 3}), (d:N {k: 4}), (e:N {k: 5}), \
                    (:N {k: 6}), (a)-[:R {w: 1}]->(b), (b)-[:R {w: 1}]->(c), \
                    (c)-[:R {w: 2}]->(d), (a)-[:S]->(e), (e)-[:S]->(d), (d)-[:T]->(a)",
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

/// Les lignes d'une requête, triées, ou son erreur.
fn jouer(db: &ObrainDB, langage: &str, requete: &str) -> Result<Vec<String>, String> {
    let resultat = db.session().execute_language(requete, langage, None);
    let resultat = resultat.map_err(|e| e.to_string())?;
    let mut lignes: Vec<String> = (resultat.rows.iter())
        .map(|ligne| ligne.iter().map(texte).collect::<Vec<_>>().join(" "))
        .collect();
    lignes.sort();
    Ok(lignes)
}

/// Chaque requête rend `attendu` dans les deux langages.
fn verifie(cas: &[(&str, &[&str])]) {
    let db = base();
    for (requete, attendu) in cas {
        for langage in ["cypher", "gql"] {
            let rendu = jouer(&db, langage, requete);
            let rendu = rendu.unwrap_or_else(|e| panic!("{langage} : {requete} : {e}"));
            assert_eq!(&rendu, attendu, "{langage} : {requete}");
        }
    }
}

/// `MATCH (a:N {k: 1}), (b:N) MATCH p = … RETURN DISTINCT b.k, length(p)`.
#[test]
fn le_chemin_reste_dans_les_bornes_du_motif() {
    let db = base();
    for (motif, attendu) in [
        ("(a)-[:R*]->(b)", vec!["2 1", "3 2", "4 3"]),
        ("(a)-[:R*1..2]->(b)", vec!["2 1", "3 2"]),
        ("(a)-[:R*..1]->(b)", vec!["2 1"]),
        ("(a)-[:R]->(b)", vec!["2 1"]),
        ("(a)-[:R*3]->(b)", vec![]),
        ("(a)-[:R*0..1]->(b)", vec!["1 0", "2 1"]),
        ("(a)-[*]->(b)", vec!["2 1", "3 2", "4 2", "5 1"]),
        ("(a)-[*]-(b)", vec!["2 1", "3 2", "4 1", "5 1"]),
        ("(a)<-[*..2]-(b)", vec!["3 2", "4 1", "5 2"]),
    ] {
        for fonction in ["shortestPath", "allShortestPaths"] {
            let requete = format!(
                "MATCH (a:N {{k: 1}}), (b:N) MATCH p = {fonction}({motif}) \
                 RETURN DISTINCT b.k, length(p)"
            );
            for langage in ["cypher", "gql"] {
                let rendu = jouer(&db, langage, &requete);
                if motif.contains("*3") {
                    // `*3` est un minimum de 3 : refusé, il ignorait cette borne.
                    let refus = rendu.expect_err(&requete);
                    assert!(refus.contains("longueur minimale"), "{langage} : {refus}");
                } else {
                    assert_eq!(rendu.unwrap(), attendu, "{langage} : {requete}");
                }
            }
        }
    }
}

#[test]
fn une_ligne_sans_chemin_ne_sort_pas_d_un_match() {
    verifie(&[
        (
            "MATCH (a:N {k: 1}), (b:N {k: 6}) MATCH p = shortestPath((a)-[*]->(b)) RETURN b.k",
            &[],
        ),
        (
            "MATCH p = shortestPath((a:N {k: 1})-[:R*]->(b:N)) RETURN b.k",
            &["2", "3", "4"],
        ),
        (
            "MATCH (a:N {k: 1}), (b:N) WHERE EXISTS { MATCH p = shortestPath((a)-[:R*]->(b)) } \
             RETURN b.k",
            &["2", "3", "4"],
        ),
        // Un `OPTIONAL MATCH` la garde, à NULL.
        (
            "MATCH (a:N {k: 1}), (b:N) OPTIONAL MATCH p = shortestPath((a)-[:R*1..2]->(b)) \
             RETURN b.k, length(p), p IS NULL AS sans",
            &[
                "1 NULL true",
                "2 1 false",
                "3 2 false",
                "4 NULL true",
                "5 NULL true",
                "6 NULL true",
            ],
        ),
        (
            "MATCH (a:N {k: 1}) OPTIONAL MATCH p = shortestPath((a)-[:R*]->(b:N {k: 6})) \
             RETURN a.k, b.k, length(p)",
            &["1 NULL NULL"],
        ),
        (
            "MATCH (a:N {k: 5}) OPTIONAL MATCH p = shortestPath((a)-[:S*]->(b:N)) \
             RETURN a.k, b.k",
            &["5 4"],
        ),
    ]);
}

#[test]
fn le_chemin_se_lit_comme_celui_d_un_motif_ordinaire() {
    let de_1_a_4 = "MATCH (a:N {k: 1}), (b:N {k: 4}) MATCH p = shortestPath((a)-[:R*]->(b))";
    let db = base();
    for (suite, attendu) in [
        ("RETURN [x IN nodes(p) | x.k] AS l", "[1, 2, 3, 4]"),
        ("RETURN [r IN relationships(p) | r.w] AS l", "[1, 1, 2]"),
        ("RETURN size(nodes(p))", "4"),
        ("RETURN count(p)", "1"),
        ("RETURN p IS NULL", "false"),
        ("WHERE p IS NOT NULL RETURN length(p)", "3"),
        ("WHERE length(p) > 2 RETURN length(p)", "3"),
        (
            "WITH p AS q RETURN length(q), [x IN nodes(q) | x.k]",
            "3 [1, 2, 3, 4]",
        ),
        ("WITH collect(p) AS ps RETURN size(ps)", "1"),
    ] {
        for langage in ["cypher", "gql"] {
            let requete = format!("{de_1_a_4} {suite}");
            let rendu = jouer(&db, langage, &requete);
            assert_eq!(
                rendu.as_deref(),
                Ok(&[attendu.to_string()][..]),
                "{langage} : {requete}"
            );
        }
    }
    // Le même que rend un motif ordinaire.
    for langage in ["cypher", "gql"] {
        let ordinaire = "MATCH p = (:N {k: 1})-[:R*3..3]->(:N {k: 4}) RETURN p";
        assert_eq!(
            jouer(&db, langage, &format!("{de_1_a_4} RETURN p")),
            jouer(&db, langage, ordinaire)
        );
    }
    verifie(&[(
        "MATCH (a:N {k: 1}), (b:N) OPTIONAL MATCH p = shortestPath((a)-[:R*]->(b)) \
         RETURN b.k, [x IN nodes(p) | x.k] AS l",
        &[
            "1 NULL",
            "2 [1, 2]",
            "3 [1, 2, 3]",
            "4 [1, 2, 3, 4]",
            "5 NULL",
            "6 NULL",
        ],
    )]);
}

/// De 1 à 3 sans direction, il y a deux plus courts chemins : par 2, et par 4.
#[test]
fn tous_les_plus_courts_chemins_sortent_un_par_ligne() {
    let de_1_a_3 = |fonction: &str| {
        format!(
            "MATCH (a:N {{k: 1}}), (b:N {{k: 3}}) MATCH p = {fonction}((a)-[*]-(b)) \
             RETURN [x IN nodes(p) | x.k] AS l"
        )
    };
    verifie(&[(&de_1_a_3("allShortestPaths"), &["[1, 2, 3]", "[1, 4, 3]"])]);
    let db = base();
    for langage in ["cypher", "gql"] {
        let un = jouer(&db, langage, &de_1_a_3("shortestPath")).unwrap();
        assert!(
            un == ["[1, 2, 3]"] || un == ["[1, 4, 3]"],
            "{langage} : {un:?}"
        );
    }
}

#[test]
fn les_deux_bouts_gardent_leurs_etiquettes_et_leurs_proprietes() {
    verifie(&[
        (
            "MATCH (a:N {k: 1}), (b:N) MATCH p = shortestPath((a)-[:R*]->(b:M)) RETURN b.k",
            &["3"],
        ),
        (
            "MATCH (a:N {k: 1}), (b:N) MATCH p = shortestPath((a:M)-[:R*]->(b)) RETURN b.k",
            &[],
        ),
        (
            "MATCH p = shortestPath((a:N {k: 1})-[:R*]->(b:N:M)) RETURN b.k",
            &["3"],
        ),
        (
            "MATCH (a:N {k: 1}) MATCH p = shortestPath((a)-[*]->(:N {k: 4})) RETURN length(p)",
            &["2"],
        ),
        // Deux motifs aux bouts anonymes ne partagent pas ces bouts.
        (
            "MATCH p = shortestPath((:N {k: 1})-[*]->(:N {k: 4})) \
             MATCH q = shortestPath((:N {k: 2})-[*]->(:N {k: 3})) \
             RETURN length(p), length(q)",
            &["2 1"],
        ),
    ]);
}

/// Ce qu'il ne sait pas suivre est refusé. Il l'ignorait, et rendait d'autres chemins.
#[test]
fn un_motif_qu_il_ne_suit_pas_est_refuse() {
    let db = base();
    for (motif, raison) in [
        ("(a)-[:R*]->(x)-[:S*]->(b)", "UNE relation"),
        ("(a)-[:R* {w: 1}]->(b)", "propriétés"),
        ("(a)-[:R*2..5]->(b)", "longueur minimale"),
        ("(a)", "path pattern"),
    ] {
        let requete =
            format!("MATCH (a:N {{k: 1}}), (b:N) MATCH p = shortestPath({motif}) RETURN b.k");
        let optionnelle = requete.replace(") MATCH p", ") OPTIONAL MATCH p");
        for requete in [requete, optionnelle] {
            for langage in ["cypher", "gql"] {
                let refus = jouer(&db, langage, &requete).expect_err(&requete);
                assert!(refus.contains(raison), "{langage} : {requete} : {refus}");
            }
        }
    }
}

/// `ANY SHORTEST` et `ALL SHORTEST` de GQL sont la même recherche.
#[test]
fn les_prefixes_de_gql_suivent_les_memes_regles() {
    let db = base();
    for (requete, attendu) in [
        (
            "MATCH ANY SHORTEST (a:N {k: 1})-[:R*1..2]->(b:N) RETURN b.k",
            vec!["2", "3"],
        ),
        (
            "MATCH ANY SHORTEST (a:N {k: 1})-[:R*]->(b:N {k: 6}) RETURN b.k",
            vec![],
        ),
        (
            "MATCH ALL SHORTEST (a:N {k: 1})-[*]->(b:N {k: 4}) RETURN b.k",
            vec!["4"],
        ),
    ] {
        assert_eq!(jouer(&db, "gql", requete).unwrap(), attendu, "{requete}");
    }
}

/// Un nœud qu'une autre transaction a créé sans la valider n'existe pas encore : aucun chemin
/// ne passe par lui, comme pour un motif ordinaire.
#[test]
fn un_noeud_non_valide_n_est_sur_aucun_chemin() {
    let db = base();
    let mut ecrivain = db.session();
    ecrivain.begin_transaction().unwrap();
    ecrivain
        .execute_cypher("MATCH (a:N {k: 1}), (b:N {k: 6}) CREATE (a)-[:R]->(:N {k: 7})-[:R]->(b)")
        .unwrap();
    for (motif, longueur) in [
        ("p = shortestPath((a)-[*]->(b))", "length(p)"),
        ("p = (a)-[*..2]->(b)", "length(p)"),
    ] {
        let de_1_a_6 =
            format!("MATCH (a:N {{k: 1}}), (b:N {{k: 6}}) MATCH {motif} RETURN {longueur}");
        let lus = |session: &obrain_engine::Session| {
            let resultat = session.execute_cypher(&de_1_a_6).unwrap();
            (resultat.rows.iter())
                .map(|l| l[0].clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            lus(&ecrivain),
            [Value::Int64(2)],
            "la transaction : {motif}"
        );
        assert_eq!(lus(&db.session()), [], "une autre session : {motif}");
    }
    ecrivain.commit().unwrap();
}
