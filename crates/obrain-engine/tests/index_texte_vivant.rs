//! Un index texte suit les écritures, d'où qu'elles viennent (obrain-db/obrain#685).
//!
//! Le témoin est un index bâti à neuf sur les mêmes données : l'index entretenu doit répondre
//! comme lui.
#![cfg(all(feature = "text-index", feature = "cypher"))]

use obrain_common::types::{NodeId, Value};
use obrain_engine::ObrainDB;

const TERMES: [&str; 8] = [
    "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "partage", "ecrit",
];

/// Ce que rend `:Doc(t)` pour chaque terme, par nœud.
fn reponses(db: &ObrainDB) -> Vec<Vec<(NodeId, u64)>> {
    (TERMES.iter())
        .map(|terme| {
            let trouves = db.text_search("Doc", "t", terme, 10_000).unwrap();
            let mut lignes: Vec<(NodeId, u64)> = (trouves.into_iter())
                .map(|(id, score)| (id, score.to_bits()))
                .collect();
            lignes.sort_unstable();
            lignes
        })
        .collect()
}

/// L'index entretenu répond comme un index neuf. Rend combien de nœuds chaque terme trouve.
#[track_caller]
fn juste(db: &ObrainDB, apres: &str) -> Vec<usize> {
    let entretenu = reponses(db);
    db.rebuild_text_index("Doc", "t").unwrap();
    assert_eq!(entretenu, reponses(db), "après {apres}");
    entretenu.iter().map(Vec::len).collect()
}

fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let jouer = |requete: &str| db.session().execute_cypher(requete).unwrap();
    jouer("CREATE (:Doc {n: 1, t: 'alpha partage'}), (:Doc {n: 2, t: 'beta partage'})");
    jouer("CREATE (:Autre {n: 3, t: 'gamma partage'}), (:Doc {n: 4})");
    db.create_text_index("Doc", "t").unwrap();
    db
}

#[test]
fn une_requete_qui_ecrit_atteint_l_index() {
    let db = base();
    let trouve = |terme: &str| db.text_search("Doc", "t", terme, 10).unwrap().len();
    for (requete, attendus) in [
        (
            "MATCH (d:Doc {n: 1}) SET d.t = 'delta partage'",
            [("alpha", 0), ("delta", 1)],
        ),
        (
            "CREATE (:Doc {n: 5, t: 'epsilon'})",
            [("epsilon", 1), ("partage", 2)],
        ),
        (
            "MATCH (d:Doc {n: 4}) SET d += {t: 'zeta zeta'}",
            [("zeta", 1), ("beta", 1)],
        ),
        (
            "MERGE (d:Doc {n: 6}) ON CREATE SET d.t = 'zeta'",
            [("zeta", 2), ("beta", 1)],
        ),
        (
            "MATCH (d:Doc {n: 2}) REMOVE d.t",
            [("beta", 0), ("partage", 1)],
        ),
        (
            "MATCH (d:Doc {n: 5}) SET d.t = 7",
            [("epsilon", 0), ("zeta", 2)],
        ),
        (
            "MATCH (d:Doc {n: 6}) DETACH DELETE d",
            [("zeta", 1), ("delta", 1)],
        ),
        // L'étiquette fait entrer et sortir un nœud dont le texte ne change pas.
        ("MATCH (a:Autre) SET a:Doc", [("gamma", 1), ("partage", 2)]),
        (
            "MATCH (a:Autre) REMOVE a:Doc",
            [("gamma", 0), ("partage", 1)],
        ),
    ] {
        db.session().execute_cypher(requete).unwrap();
        for (terme, attendu) in attendus {
            assert_eq!(trouve(terme), attendu, "« {terme} » après {requete}");
        }
        juste(&db, requete);
    }
}

#[test]
fn l_api_directe_l_atteint_toujours() {
    let db = base();
    let texte = |t: &str| [("t", Value::from(t))];
    let un = db.create_node_with_props(&["Doc"], texte("alpha ecrit"));
    let deux = db.create_node_with_props(&["Autre"], texte("beta ecrit"));
    assert_eq!(juste(&db, "deux créations")[7], 1);
    assert!(db.add_node_label(deux, "Doc"));
    assert_eq!(juste(&db, "un ajout d'étiquette")[7], 2);
    db.set_node_property(un, "t", Value::from("gamma"));
    assert_eq!(juste(&db, "une mise à jour")[7], 1);
    assert!(db.remove_node_label(deux, "Doc"));
    assert_eq!(juste(&db, "un retrait d'étiquette")[7], 0);
    assert!(db.remove_node_property(un, "t"));
    assert_eq!(juste(&db, "un retrait de propriété")[2], 0);
    let trois = db.create_node_with_props(&["Doc"], texte("ecrit"));
    assert!(db.delete_node(trois));
    assert_eq!(juste(&db, "une suppression")[7], 0);
}

/// Une transaction annulée rend à l'index ce qu'il avait.
#[test]
fn une_transaction_annulee_le_laisse_comme_avant() {
    let db = base();
    let avant = reponses(&db);
    for requete in [
        "MATCH (d:Doc {n: 1}) SET d.t = 'delta'",
        "CREATE (:Doc {t: 'epsilon partage'})",
        "MATCH (d:Doc {n: 1}) DETACH DELETE d",
        "MATCH (d:Doc {n: 2}) REMOVE d:Doc",
        "MATCH (a:Autre) SET a:Doc",
        "MATCH (d:Doc {n: 2}) REMOVE d.t",
    ] {
        let mut session = db.session();
        session.begin_transaction().unwrap();
        session.execute_cypher(requete).unwrap();
        session.rollback().unwrap();
        assert_eq!(reponses(&db), avant, "après l'annulation de {requete}");
        juste(&db, requete);
    }
}

/// Ce qui s'écrit pendant que l'index se bâtit y est quand il répond.
#[test]
fn une_ecriture_pendant_la_construction_n_est_pas_perdue() {
    let db = ObrainDB::new_in_memory();
    let noeuds: Vec<NodeId> = (0..3_000)
        .map(|_| db.create_node_with_props(&["Doc"], [("t", Value::from("alpha partage"))]))
        .collect();
    std::thread::scope(|fils| {
        for part in 0..2 {
            let (db, noeuds) = (&db, &noeuds);
            fils.spawn(move || {
                for (rang, id) in noeuds
                    .iter()
                    .enumerate()
                    .filter(|(rang, _)| rang % 2 == part)
                {
                    match rang % 5 {
                        0 => db.set_node_property(*id, "t", Value::from("beta ecrit")),
                        1 => assert!(db.delete_node(*id)),
                        2 => assert!(db.remove_node_label(*id, "Doc")),
                        3 => {
                            db.create_node_with_props(&["Doc"], [("t", Value::from("delta"))]);
                        }
                        _ => {}
                    }
                }
            });
        }
        for _ in 0..12 {
            db.create_text_index("Doc", "t").unwrap();
        }
    });
    let trouves = juste(&db, "des écritures pendant douze constructions");
    // alpha : les rangs 3 et 4 sur cinq. beta : le rang 0. delta : les 600 nœuds créés.
    assert_eq!((trouves[0], trouves[1], trouves[3]), (1_200, 600, 600));
}

/// L'index écrit sur disque n'est cru que s'il décrit la base rouverte.
#[test]
fn la_reouverture_ne_croit_pas_un_index_depasse() {
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("base");
    {
        let db = ObrainDB::open(&chemin).unwrap();
        db.create_node_with_props(&["Doc"], [("t", Value::from("alpha"))]);
        db.create_text_index("Doc", "t").unwrap();
        let requete = "MATCH (d:Doc) SET d.t = 'beta'";
        db.session().execute_cypher(requete).unwrap();
        db.close().unwrap();
    }
    for ouverture in 0..2 {
        let db = ObrainDB::open(&chemin).unwrap();
        let trouve = |terme: &str| db.text_search("Doc", "t", terme, 10).unwrap().len();
        assert_eq!(
            (trouve("alpha"), trouve("beta")),
            (0, 1),
            "ouverture {ouverture}"
        );
        db.close().unwrap();
    }
}

/// Un nœud qui perd sa position sort de l'index spatial, qui relit lui aussi l'état du nœud.
#[test]
fn une_position_retiree_sort_de_l_index_spatial() {
    let db = ObrainDB::new_in_memory();
    let jouer = |requete: &str| db.session().execute_cypher(requete).unwrap().rows;
    jouer("CREATE (:Lieu {n: 1, pos: point(7.12, 43.58)})");
    jouer("CREATE (:Lieu {n: 2, pos: point(7.13, 43.58)})");
    db.create_spatial_index("Lieu", "pos").unwrap();
    let proches = || {
        let requete = "CALL obrain.spatial.nearest('Lieu:pos', 7.12, 43.58, 5) YIELD node \
                       RETURN node.n AS n ORDER BY n";
        jouer(requete).len()
    };
    assert_eq!(proches(), 2);
    jouer("MATCH (l:Lieu {n: 1}) REMOVE l.pos");
    assert_eq!(proches(), 1);
}
