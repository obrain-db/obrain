//! Une écriture n'a lieu que sur un nœud ou une relation PROUVÉS par le plan
//! (obrain-db/obrain#511).
//!
//! Complète `ecritures_bonne_entite_511` : là où le plan ne dit rien d'un nom, la
//! requête est refusée avant d'avoir commencé, au lieu de viser « un nœud, faute de
//! mieux » ou la relation que le nom a désignée plus haut. Seules les colonnes d'une
//! procédure qui déclare rendre des nœuds (ici la recherche spatiale) sont prouvées,
//! par sa signature ; un NULL qui vient d'un `OPTIONAL MATCH` reste accepté, puisque
//! la clause le type.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher,algos --test garde_cibles_511
//! ```
#![cfg(all(feature = "cypher", feature = "algos"))]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const DEUX: &[&str] = &["cypher", "gql"];
/// `CALL … YIELD … SET` : la grammaire GQL du moteur ne lit pas un `SET` après un `YIELD`.
const CYPHER: &[&str] = &["cypher"];

fn compter(db: &ObrainDB, requete: &str) -> i64 {
    match &db.session().execute_cypher(requete).unwrap().rows[0][0] {
        Value::Int64(n) => *n,
        autre => panic!("{requete} : {autre:?}"),
    }
}

/// Trois nœuds `:Lieu` indexés (recherche spatiale), un nœud `:X` et une relation
/// `(:X)-[:R {c: 1}]->(:X)` : des nœuds et une relation de mêmes numéros.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    for i in 0..3u32 {
        let lon = f64::from(i) / 1_000.0 + 2.0;
        db.create_node_with_props(
            &["Lieu"],
            [(
                "pos",
                Value::List(vec![Value::Float64(lon), Value::Float64(48.0)].into()),
            )],
        );
    }
    db.session()
        .execute_cypher("CREATE (:X {k: 'a'})-[:R {c: 1}]->(:X {k: 'b'})")
        .unwrap();
    db.execute("CREATE INDEX lieux_pos FOR (n:Lieu) ON (n.pos) USING SPATIAL")
        .expect("DDL SPATIAL");
    db
}

/// Le graphe tel que `base` le crée : rien de marqué, rien ajouté, rien supprimé.
fn intact(db: &ObrainDB, contexte: &str) {
    for (requete, attendu) in [
        ("MATCH (n) RETURN count(n)", 5),
        ("MATCH ()-[r:R]->() RETURN count(r)", 1),
        ("MATCH (n) WHERE n.t IS NOT NULL RETURN count(n)", 0),
        ("MATCH ()-[r]->() WHERE r.t IS NOT NULL RETURN count(r)", 0),
        ("MATCH (n:Y) RETURN count(n)", 0),
        ("MATCH ()-[r:R]->() WHERE r.c = 1 RETURN count(r)", 1),
    ] {
        assert_eq!(compter(db, requete), attendu, "{contexte} : {requete}");
    }
}

const PROCHES: &str = "CALL obrain.spatial.nearest('lieux_pos', 2.0, 48.0, 2)";

/// La colonne `node` d'une procédure spatiale est prouvée nœud par sa signature :
/// SET, REMOVE, étiquette et DELETE y sont acceptés, dans les deux langages.
#[test]
fn la_colonne_node_d_une_procedure_spatiale_s_ecrit() {
    for langage in CYPHER {
        for (requete, verifs) in [
            (
                format!("{PROCHES} YIELD node AS q SET q.t = 1"),
                vec![("MATCH (n:Lieu) WHERE n.t = 1 RETURN count(n)", 2)],
            ),
            (
                format!("{PROCHES} YIELD node AS q SET q:Y"),
                vec![("MATCH (n:Y) RETURN count(n)", 2)],
            ),
            (
                format!("{PROCHES} YIELD node AS q DETACH DELETE q"),
                vec![("MATCH (n:Lieu) RETURN count(n)", 1)],
            ),
            (
                format!("{PROCHES} YIELD node AS q WITH q SET q.t = 1"),
                vec![("MATCH (n:Lieu) WHERE n.t = 1 RETURN count(n)", 2)],
            ),
        ] {
            let db = base();
            db.session()
                .execute_language(&requete, langage, None)
                .unwrap_or_else(|e| panic!("[{langage}] {requete}\n{e}"));
            for (verif, attendu) in verifs {
                assert_eq!(compter(&db, verif), attendu, "[{langage}] {requete}");
            }
            // Les relations et le nœud `:X` n'ont pas bougé.
            assert_eq!(compter(&db, "MATCH ()-[r:R]->() RETURN count(r)"), 1);
            assert_eq!(compter(&db, "MATCH (n:X) RETURN count(n)"), 2);
        }
    }
}

/// Une autre colonne de la même procédure (`distance`, un nombre) et ce qui en
/// dérive ne désignent aucune entité : refusé avant tout effet.
#[test]
fn une_colonne_de_procedure_qui_n_est_pas_un_noeud_est_refusee() {
    for langage in CYPHER {
        for ecriture in [
            "SET q.t = 1",
            "REMOVE q.t",
            "SET q:Y",
            "DELETE q",
            "DETACH DELETE q",
        ] {
            let requete = format!("{PROCHES} YIELD distance AS q {ecriture}");
            let db = base();
            let Err(erreur) = db.session().execute_language(&requete, langage, None) else {
                panic!("[{langage}] acceptée : {requete}");
            };
            assert!(
                erreur.to_string().contains("n'est pas prouvé"),
                "[{langage}] {requete}\n{erreur}"
            );
            intact(&db, &format!("[{langage}] {requete}"));
        }
        // Un détour par WITH ne rend pas la preuve.
        let requete = format!("{PROCHES} YIELD node, distance WITH distance AS q SET q.t = 1");
        let db = base();
        assert!(
            db.session()
                .execute_language(&requete, langage, None)
                .is_err(),
            "[{langage}] acceptée : {requete}"
        );
        intact(&db, &format!("[{langage}] {requete}"));
    }
}

/// Un nom que le plan ne lie pas, ou qui a désigné une relation plus haut et porte
/// maintenant autre chose, n'est ni « un nœud » ni « une relation » par défaut.
#[test]
fn un_nom_que_le_plan_ne_prouve_pas_est_refuse() {
    for (requete, raison) in [
        // `r` a désigné une relation ; il est ensuite une valeur calculée.
        (
            "MATCH (a:X)-[r:R]->(b:X) WITH sign(r.c) AS r DELETE r",
            "est une valeur",
        ),
        // Un NULL écrit dans la requête.
        (
            "MATCH (n:X) WITH null AS q SET q.t = 1",
            "vaut toujours NULL",
        ),
        (
            "MATCH (n:X) WITH null AS q DETACH DELETE q",
            "vaut toujours NULL",
        ),
    ] {
        for langage in DEUX {
            let db = base();
            let Err(erreur) = db.session().execute_language(requete, langage, None) else {
                panic!("[{langage}] acceptée : {requete}");
            };
            assert!(
                erreur.to_string().contains(raison),
                "[{langage}] {requete}\n{erreur}"
            );
            intact(&db, &format!("[{langage}] {requete}"));
        }
    }
}

/// Les noms qu'un `OPTIONAL MATCH` lie sont typés par la clause, que la ligne ait une
/// valeur ou NULL : l'écriture y est planifiée et vise la bonne sorte. (Écrire sur
/// un NULL échoue à l'exécution, avant comme après ce changement : hors de ce test.)
#[test]
fn les_noms_d_un_optional_match_restent_prouves() {
    for langage in DEUX {
        let db = base();
        db.session()
            .execute_language(
                "MATCH (a:X {k: 'a'}) OPTIONAL MATCH (a)-[r:R]->(b) SET r.t = 1",
                langage,
                None,
            )
            .unwrap_or_else(|e| panic!("[{langage}] {e}"));
        assert_eq!(
            compter(&db, "MATCH ()-[r:R]->() WHERE r.t = 1 RETURN count(r)"),
            1,
            "[{langage}]"
        );
        assert_eq!(
            compter(&db, "MATCH (n) WHERE n.t IS NOT NULL RETURN count(n)"),
            0,
            "[{langage}]"
        );
        let db = base();
        db.session()
            .execute_language(
                "MATCH (a:X {k: 'a'}) OPTIONAL MATCH (a)-[r:R]->(b) SET b:Y",
                langage,
                None,
            )
            .unwrap_or_else(|e| panic!("[{langage}] {e}"));
        assert_eq!(compter(&db, "MATCH (n:Y {k: 'b'}) RETURN count(n)"), 1);
        assert_eq!(compter(&db, "MATCH (n:Y) RETURN count(n)"), 1);
    }
}

/// Le plan prouve `r` et `b` dans un `MATCH` ordinaire : les écritures y restent ce
/// qu'elles étaient, sur la bonne sorte.
#[test]
fn les_cibles_prouvees_par_un_motif_s_ecrivent_sur_la_bonne_sorte() {
    for langage in DEUX {
        let db = base();
        db.session()
            .execute_language("MATCH (a:X)-[r:R]->(b:X) SET r.t = 1", langage, None)
            .unwrap();
        assert_eq!(
            compter(&db, "MATCH ()-[r:R]->() WHERE r.t = 1 RETURN count(r)"),
            1,
            "[{langage}]"
        );
        assert_eq!(
            compter(&db, "MATCH (n) WHERE n.t IS NOT NULL RETURN count(n)"),
            0,
            "[{langage}]"
        );
        let db = base();
        db.session()
            .execute_language("MATCH (a:X)-[r:R]->(b:X) SET b.t = 1", langage, None)
            .unwrap();
        assert_eq!(
            compter(&db, "MATCH (n:X) WHERE n.t = 1 RETURN count(n)"),
            1,
            "[{langage}]"
        );
        assert_eq!(
            compter(
                &db,
                "MATCH ()-[r]->() WHERE r.t IS NOT NULL RETURN count(r)"
            ),
            0,
            "[{langage}]"
        );
    }
}
