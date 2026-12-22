//! Trop de chemins : une erreur qui le dit, jamais un résultat tronqué (obrain#535).
//!
//! Un seul test dans ce binaire : la limite se lit dans l'environnement, à la planification.
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

#[test]
#[allow(unsafe_code)]
fn un_motif_sans_borne_trop_large_echoue_avec_une_explication() {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    session
        .execute_cypher("UNWIND range(1, 7) AS i CREATE (:N {k: i})")
        .unwrap();
    session
        .execute_cypher("MATCH (a:N), (b:N) WHERE a.k <> b.k CREATE (a)-[:R]->(b)")
        .unwrap();
    let sans_borne = "MATCH (a:N {k: 1})-[:R*]->(b:N) RETURN count(b)";
    // SAFETY du test : seul test de ce binaire, seul fil à lire cette variable.
    let limiter = |limite: &str| unsafe { std::env::set_var("OBRAIN_MAX_CHEMINS", limite) };

    limiter("20000");
    let erreur = session.execute_cypher(sans_borne).unwrap_err().to_string();
    assert!(erreur.contains("plus de 20000 chemins"), "{erreur}");
    assert!(erreur.contains("*1..5"), "{erreur}");

    // Elle ne vise que les motifs sans borne : six voisins, puis cinq, puis cinq…
    let borne = "MATCH (a:N {k: 1})-[:R*1..6]->(b:N) RETURN count(b)";
    let rendu = session.execute_cypher(borne).unwrap();
    let Value::Int64(chemins) = rendu.rows[0][0] else {
        panic!("{:?}", rendu.rows);
    };
    assert!(chemins > 20_000, "{chemins}");

    // En WALK, un cycle donne une infinité de chemins : c'est elle qui arrête la recherche.
    #[cfg(feature = "gql")]
    {
        let walk = "MATCH WALK (a:N {k: 1})-[:R*]->(b:N) RETURN count(b)";
        let erreur = session.execute(walk).unwrap_err().to_string();
        assert!(erreur.contains("plus de 20000 chemins"), "{erreur}");
    }

    // `0` la lève. Quatre nœuds suffisent alors à tout énumérer.
    limiter("0");
    session
        .execute_cypher("MATCH (n:N) WHERE n.k > 4 DETACH DELETE n")
        .unwrap();
    assert!(session.execute_cypher(sans_borne).is_ok());
    // Une valeur illisible laisse la limite ordinaire.
    limiter("beaucoup");
    assert!(session.execute_cypher(sans_borne).is_ok());
}
