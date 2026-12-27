//! Un segment de longueur variable suivi d'un saut fixe dans UN SEUL motif :
//! `(c)-[:DEPEND_DE*0..]->(x)<-[:REFUTE]-(e)`.
//!
//! C'est la forme d'une couche d'affirmations : une affirmation tombe si elle est
//! réfutée par une observation (zéro saut `DEPEND_DE`) ou si elle dépend, de proche
//! en proche, d'une affirmation réfutée. Le symétrique — saut fixe puis segment
//! variable — est fixé par `chemin_nomme_compose_189`.
//!
//! Sémantique attendue (openCypher) :
//! - `*0..` rend aussi la correspondance à zéro saut : l'affirmation réfutée elle-même ;
//! - `length(p)` = nombre d'arêtes du chemin, saut fixe compris ;
//! - `nodes(p)` = `length(p) + 1` nœuds, `relationships(p)` = `length(p)` arêtes.
//!
//! ```bash
//! cargo test -p obrain-engine --test variable_puis_saut_fixe
//! ```

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// c -DEPEND_DE-> b -DEPEND_DE-> a <-REFUTE- e ; d reste à l'écart.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    for requete in [
        "INSERT (:Claim {id: 'a'}), (:Claim {id: 'b'}), (:Claim {id: 'c'}), (:Claim {id: 'd'}), \
         (:Evidence {id: 'e'})",
        "MATCH (b:Claim {id: 'b'}), (a:Claim {id: 'a'}) INSERT (b)-[:DEPEND_DE]->(a)",
        "MATCH (c:Claim {id: 'c'}), (b:Claim {id: 'b'}) INSERT (c)-[:DEPEND_DE]->(b)",
        "MATCH (e:Evidence {id: 'e'}), (a:Claim {id: 'a'}) INSERT (e)-[:REFUTE]->(a)",
    ] {
        session
            .execute(requete)
            .unwrap_or_else(|e| panic!("{requete}\n{e}"));
    }
    db
}

fn lignes(db: &ObrainDB, requete: &str) -> Vec<Vec<Value>> {
    let mut rows = db
        .session()
        .execute(requete)
        .unwrap_or_else(|e| panic!("{requete}\n{e}"))
        .rows;
    rows.sort_by_key(|l| format!("{l:?}"));
    rows
}

fn s(texte: &str) -> Value {
    Value::from(texte)
}

fn n(entier: i64) -> Value {
    Value::Int64(entier)
}

/// Zéro saut variable puis le saut fixe : l'affirmation réfutée fait partie des exclues.
#[test]
fn zero_saut_puis_saut_fixe() {
    let db = base();
    let rows = lignes(
        &db,
        "MATCH (c:Claim)-[:DEPEND_DE*0..]->(x:Claim)<-[:REFUTE]-(:Evidence) RETURN c.id, x.id",
    );
    assert_eq!(
        rows,
        vec![
            vec![s("a"), s("a")],
            vec![s("b"), s("a")],
            vec![s("c"), s("a")],
        ]
    );
}

/// La même question posée par sa négation : seule `d` tient.
#[test]
fn ce_qui_tient_exclut_l_affirmation_refutee() {
    let db = base();
    let rows = lignes(
        &db,
        "MATCH (c:Claim) \
         WHERE NOT EXISTS { MATCH (c)-[:DEPEND_DE*0..]->(:Claim)<-[:REFUTE]-(:Evidence) } \
         RETURN c.id",
    );
    assert_eq!(rows, vec![vec![s("d")]]);
}

/// Le chemin nommé porte le segment variable ET le saut fixe.
#[test]
fn chemin_nomme_variable_puis_fixe() {
    let db = base();
    let rows = lignes(
        &db,
        "MATCH p = (d:Claim)-[:DEPEND_DE*1..]->(c:Claim)<-[:REFUTE]-(e:Evidence) \
         RETURN d.id, length(p), size(nodes(p)), size(relationships(p))",
    );
    assert_eq!(
        rows,
        vec![
            vec![s("b"), n(2), n(3), n(2)],
            vec![s("c"), n(3), n(4), n(3)],
        ]
    );
}

/// Les nœuds du chemin, dans l'ordre du motif : de l'affirmation jusqu'à l'observation.
#[test]
fn noeuds_du_chemin_dans_l_ordre() {
    let db = base();
    let rows = lignes(
        &db,
        "MATCH p = (d:Claim {id: 'c'})-[:DEPEND_DE*1..]->(:Claim)<-[:REFUTE]-(:Evidence) \
         RETURN [x IN nodes(p) | x.id]",
    );
    assert_eq!(
        rows,
        vec![vec![Value::List(
            vec![s("c"), s("b"), s("a"), s("e")].into()
        )]]
    );
}

/// Zéro saut, chemin nommé : il reste le saut fixe, longueur 1.
#[test]
fn chemin_nomme_zero_saut_puis_fixe() {
    let db = base();
    let rows = lignes(
        &db,
        "MATCH p = (c:Claim {id: 'a'})-[:DEPEND_DE*0..]->(x:Claim)<-[:REFUTE]-(:Evidence) \
         RETURN x.id, length(p), size(nodes(p))",
    );
    assert_eq!(rows, vec![vec![s("a"), n(1), n(2)]]);
}

/// La borne entre accolades dans l'arête (`{0,}`), forme documentée par
/// `docs/gql/conformance.md`, rend les mêmes lignes que `*0..`.
#[test]
fn borne_entre_accolades_dans_l_arete() {
    let db = base();
    let rows = lignes(
        &db,
        "MATCH (c:Claim)-[:DEPEND_DE{0,}]->(x:Claim)<-[:REFUTE]-(:Evidence) RETURN c.id",
    );
    assert_eq!(rows, vec![vec![s("a")], vec![s("b")], vec![s("c")]]);
}
