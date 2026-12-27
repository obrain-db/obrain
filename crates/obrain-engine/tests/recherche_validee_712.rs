//! Une recherche par index depuis une session ne voit que le validé, et ses propres écritures
//! (obrain#712).

#![cfg(all(
    feature = "text-index",
    feature = "vector-index",
    feature = "hybrid-search",
    feature = "cypher",
    feature = "gql"
))]

use obrain_common::types::Value;
use obrain_engine::{ObrainDB, Session};

fn jouer(session: &Session, requete: &str) -> Vec<Vec<Value>> {
    (session.execute(requete))
        .unwrap_or_else(|e| panic!("{requete} : {e}"))
        .rows
}

/// Les `k` que chaque recherche rend, dans son ordre : texte, vecteur, plus proches, fenêtre, et
/// la fenêtre écrite en prédicat.
fn chercher(session: &Session, terme: &str, axe: usize) -> [Vec<i64>; 5] {
    let vecteur = ["[1.0, 0.0, 0.0]", "[0.0, 1.0, 0.0]", "[0.0, 0.0, 1.0]"][axe];
    let k = |requete: &str| -> Vec<i64> {
        (jouer(session, requete).into_iter())
            .map(|l| match l[0] {
                Value::Int64(k) => k,
                ref autre => panic!("{requete} : {autre:?}"),
            })
            .collect()
    };
    [
        k(&format!(
            "CALL obrain.hybrid_search('Doc', 't', 'v', '{terme}') YIELD node_id \
             MATCH (d) WHERE id(d) = node_id RETURN d.k"
        )),
        k(&format!(
            "CALL db.index.vector.queryNodes('vecteurs', 1, {vecteur}) YIELD node AS d RETURN d.k"
        )),
        k(&format!(
            "CALL obrain.spatial.nearest('lieux', {axe}.0, 0.0, 1) YIELD node AS d RETURN d.k"
        )),
        k(&format!(
            "CALL obrain.spatial.within('lieux', {axe}.0, 0.0, 1000.0) YIELD node AS d RETURN d.k"
        )),
        k(&format!(
            "MATCH (d:Doc) WHERE distance(d.ou, point({axe}.0, 0.0)) <= 1000.0 RETURN d.k"
        )),
    ]
}

fn seul(k: i64) -> [Vec<i64>; 5] {
    std::array::from_fn(|_| vec![k])
}

/// `:Doc {k: 0}` sur l'axe 0, `{k: 1}` sur l'axe 1. Rien sur l'axe 2.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    jouer(
        &session,
        "INSERT (:Doc {k: 0, t: 'zero rouge', v: vector([1.0, 0.0, 0.0]), ou: point(0.0, 0.0)}), \
                (:Doc {k: 1, t: 'un rouge', v: vector([0.0, 1.0, 0.0]), ou: point(1.0, 0.0)})",
    );
    db.create_text_index("Doc", "t").unwrap();
    db.create_named_vector_index("vecteurs", "Doc", "v", Some(3), Some("cosine"), None, None)
        .unwrap();
    db.create_named_spatial_index("lieux", "Doc", "ou").unwrap();
    db
}

#[test]
fn une_transaction_ouverte_ne_change_rien_pour_les_autres() {
    let db = base();
    let (mut ecrit, lit) = (db.session(), db.session());
    assert_eq!(chercher(&lit, "zero", 0), seul(0));
    ecrit.begin_transaction().unwrap();
    for requete in [
        "INSERT (:Doc {k: 2, t: 'deux', v: vector([0.0, 0.0, 1.0]), ou: point(2.0, 0.0)})",
        "MATCH (d:Doc {k: 0}) SET d.t = 'deux', d.v = vector([0.0, 0.1, 1.0]), \
         d.ou = point(2.0, 0.0)",
        "MATCH (d:Doc {k: 1}) DELETE d",
    ] {
        jouer(&ecrit, requete);
    }
    // Ce que l'index a perdu, et ce qu'il a de trop.
    assert_eq!(chercher(&lit, "zero", 0), seul(0), "réécrit ailleurs");
    assert_eq!(chercher(&lit, "un", 1), seul(1), "supprimé ailleurs");
    let [texte, _, _, fenetre, predicat] = chercher(&lit, "deux", 2);
    assert_eq!(
        (texte, fenetre, predicat),
        (vec![], vec![], vec![]),
        "créé ailleurs"
    );
    // Celle qui écrit voit ses écritures.
    let [texte, vecteurs, _, fenetre, predicat] = chercher(&ecrit, "deux", 2);
    assert_eq!(vecteurs, [2]);
    for mut trouves in [texte, fenetre, predicat] {
        trouves.sort_unstable();
        assert_eq!(trouves, [0, 2]);
    }
    assert_eq!(chercher(&ecrit, "un", 1)[0], [0i64; 0]);

    ecrit.rollback().unwrap();
    assert_eq!(chercher(&lit, "zero", 0), seul(0), "annulé");
    assert_eq!(chercher(&lit, "un", 1), seul(1), "annulé");
    assert_eq!(chercher(&lit, "deux", 2)[0], [0i64; 0], "annulé");

    ecrit.begin_transaction().unwrap();
    jouer(&ecrit, "MATCH (d:Doc {k: 0}) REMOVE d:Doc");
    assert_eq!(
        chercher(&lit, "zero", 0),
        seul(0),
        "étiquette retirée ailleurs"
    );
    ecrit.commit().unwrap();
    assert_eq!(chercher(&lit, "zero", 0)[0], [0i64; 0], "validé");
    assert_eq!(chercher(&lit, "un", 1), seul(1));
}

/// Ce qu'une autre transaction tient garde son rang parmi les autres, au score que lui donnerait
/// l'index.
#[test]
fn le_classement_reste_celui_du_valide() {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    for k in 0..30 {
        let texte = "rouge ".repeat(1 + k % 7) + &"bleu ".repeat(k % 5);
        jouer(
            &session,
            &format!(
                "INSERT (:Doc {{k: {k}, t: '{texte}', v: vector([1.0, {}]), ou: point({k}.0, 0.0)}})",
                k as f64 / 10.0
            ),
        );
    }
    db.create_text_index("Doc", "t").unwrap();
    db.create_named_vector_index("vecteurs", "Doc", "v", Some(2), Some("cosine"), None, None)
        .unwrap();
    db.create_named_spatial_index("lieux", "Doc", "ou").unwrap();
    let lire = |quoi: &str| jouer(&db.session(), quoi);
    let recherches = [
        "CALL obrain.hybrid_search('Doc', 't', 'v', 'rouge', NULL, {k: 8, fusion: 'weighted', \
         weights: [1.0]}) YIELD node_id, score RETURN node_id",
        "CALL db.index.vector.queryNodes('vecteurs', 8, [1.0, 1.0]) YIELD node AS d, score \
         RETURN d.k, score",
        "CALL obrain.spatial.nearest('lieux', 11.2, 0.0, 8) YIELD node AS d, distance \
         RETURN d.k, distance",
    ];
    let avant = recherches.map(lire);
    assert!(avant.iter().all(|r| r.len() == 8), "{avant:?}");
    let mut autre = db.session();
    autre.begin_transaction().unwrap();
    // Une propriété sans rapport : tenus par l'autre, et inchangés dans les index.
    jouer(&autre, "MATCH (d:Doc) WHERE d.k % 2 = 0 SET d.vu = true");
    assert_eq!(recherches.map(lire), avant);
    // Puis plus rien de juste dans les index.
    jouer(
        &autre,
        "MATCH (d:Doc) WHERE d.k % 2 = 0 SET d.t = 'vert', d.v = vector([0.0, 1.0]), \
         d.ou = point(11.2, 0.0)",
    );
    let pendant = recherches.map(lire);
    assert_eq!(pendant[1..], avant[1..]);
    // Les fréquences des termes, elles, sont celles de l'index : le score bouge un peu, pas
    // l'ensemble trouvé.
    let ensemble = |r: &[Vec<Value>]| {
        let mut l: Vec<String> = r.iter().map(|l| format!("{:?}", l[0])).collect();
        l.sort();
        l
    };
    assert_eq!(ensemble(&pendant[0]), ensemble(&avant[0]));
}
