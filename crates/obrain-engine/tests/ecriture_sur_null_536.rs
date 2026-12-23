//! Une écriture sur une variable restée NULL ne fait rien (obrain#536).
//!
//! `MATCH (n) OPTIONAL MATCH (n)-[r]-() DELETE r` est la façon ordinaire de détacher un
//! nœud. Un nœud sans relation y laisse `r` à NULL : toute la requête échouait, avec
//! « Type mismatch: expected Int64 (edge ID), found Null ».
//!
//! Chaque requête est jouée en Cypher et en GQL.
#![cfg(all(feature = "cypher", feature = "gql"))]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// `(1)-[:R]->(2)`, `(1)-[:R]->(3)`, et `(4)` isolé.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher("CREATE (a:N {k: 1})-[:R]->(:N {k: 2}), (a)-[:R]->(:N {k: 3}), (:N {k: 4})")
        .unwrap();
    db
}

fn entier(db: &ObrainDB, requete: &str) -> i64 {
    match db.session().execute_cypher(requete).unwrap().rows[0][0] {
        Value::Int64(n) => n,
        ref autre => panic!("{requete} : {autre:?}"),
    }
}

/// Joue `ecriture`, qui rend une colonne, dans les deux langages. Rend le nombre de lignes, et
/// ce que `apres` compte ensuite.
fn jouer(ecriture: &str, apres: &str) -> Vec<(usize, i64)> {
    ["cypher", "gql"]
        .map(|langage| {
            let db = base();
            let rendu = db.session().execute_language(ecriture, langage, None);
            let rendu = rendu.unwrap_or_else(|e| panic!("{langage} : {ecriture} : {e}"));
            (rendu.rows.len(), entier(&db, apres))
        })
        .to_vec()
}

const NOEUDS: &str = "MATCH (n:N) RETURN count(n)";
const RELATIONS: &str = "MATCH ()-[r]->() RETURN count(r)";

#[test]
fn delete_passe_les_lignes_sans_relation() {
    // Quatre nœuds : 1 a deux relations, 2 et 3 en ont une, 4 aucune.
    assert_eq!(
        jouer(
            "MATCH (n:N) OPTIONAL MATCH (n)-[r:R]-() DELETE r RETURN n.k",
            RELATIONS
        ),
        [(5, 0); 2]
    );
    // Rien à supprimer du tout.
    assert_eq!(
        jouer(
            "MATCH (n:N {k: 4}) OPTIONAL MATCH (n)-[r:R]-(m) DELETE r, m RETURN n.k",
            NOEUDS
        ),
        [(1, 4); 2]
    );
    // Le nœud, avec ses relations s'il en a.
    for (cle, restent) in [(1, 0), (2, 1), (4, 2)] {
        let requete =
            format!("MATCH (n:N {{k: {cle}}}) OPTIONAL MATCH (n)-[r:R]-() DELETE r, n RETURN 1");
        let lignes = if cle == 1 { 2 } else { 1 };
        assert_eq!(
            jouer(&requete, RELATIONS),
            [(lignes, restent); 2],
            "{requete}"
        );
        assert_eq!(jouer(&requete, NOEUDS), [(lignes, 3); 2], "{requete}");
    }
    assert_eq!(
        jouer(
            "MATCH (n:N) OPTIONAL MATCH (n)-[:R]->(m) DETACH DELETE m RETURN n.k",
            NOEUDS
        ),
        [(5, 2); 2]
    );
}

#[test]
fn set_et_remove_passent_les_lignes_sans_cible() {
    let vus = "MATCH (n:N) WHERE n.vu = 1 RETURN count(n)";
    let sans_k = "MATCH (n:N) WHERE n.k IS NULL RETURN count(n)";
    let marques = "MATCH (n:M) RETURN count(n)";
    let poids = "MATCH ()-[r:R]->() WHERE r.w = 5 RETURN count(r)";
    for (ecriture, apres, attendu) in [
        ("SET m.vu = 1", vus, 2),
        ("SET m += {vu: 1}", vus, 2),
        ("SET m:M", marques, 2),
        ("SET r.w = 5", poids, 2),
        ("SET n.vu = 1, m.vu = 1", vus, 4),
        ("REMOVE m.k", sans_k, 2),
        ("REMOVE m:N", NOEUDS, 2),
    ] {
        let requete = format!("MATCH (n:N) OPTIONAL MATCH (n)-[r:R]->(m) {ecriture} RETURN n.k");
        assert_eq!(jouer(&requete, apres), [(5, attendu); 2], "{requete}");
    }
}

/// La valeur NULL n'est pas une entité de l'autre sorte : écrire sur un nombre reste une erreur.
#[test]
fn ecrire_sur_autre_chose_qu_une_entite_reste_refuse() {
    let db = base();
    for langage in ["cypher", "gql"] {
        for requete in [
            "UNWIND ['a', 'b'] AS x MATCH (n:N) SET x.vu = 1 RETURN n",
            "UNWIND ['a', 'b'] AS x MATCH (n:N) DELETE x RETURN n",
        ] {
            let rendu = db.session().execute_language(requete, langage, None);
            assert!(rendu.is_err(), "{langage} : {requete} : {rendu:?}");
        }
    }
    assert_eq!(entier(&db, NOEUDS), 4);
}
