//! Créer un chemin de plusieurs relations : chacune part de l'arrivée de la précédente
//! (obrain-db/obrain#526).
//!
//! En GQL, un `CREATE` ou un `INSERT` posé après une autre clause faisait partir toutes
//! les relations du premier nœud : `(a)-[:S]->(b)-[:T]->(c)` créait `(a)-[:T]->(c)`, sans
//! erreur.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher --test creation_de_chemin_526
//! ```
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const DEUX: &[&str] = &["cypher", "gql"];

/// `(:A {k: 'a'})` et `(:B {k: 'b'})`, sans relation.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher("CREATE (:A {k: 'a'}), (:B {k: 'b'})")
        .unwrap();
    db
}

/// Les relations de la base, `départ-TYPE->arrivée`, triées ; un nœud y est nommé par sa
/// clé `k`.
fn relations(db: &ObrainDB) -> Vec<String> {
    let texte = |v: &Value| match v {
        Value::String(s) => s.to_string(),
        autre => autre.to_string(),
    };
    let mut relations: Vec<String> = db
        .session()
        .execute_cypher("MATCH (x)-[r]->(y) RETURN x.k, type(r), y.k")
        .unwrap()
        .rows
        .iter()
        .map(|l| format!("{}-{}->{}", texte(&l[0]), texte(&l[1]), texte(&l[2])))
        .collect();
    relations.sort();
    relations
}

/// La requête, seule sur une base neuve, crée ces relations, et rien d'autre.
#[track_caller]
fn cree(langages: &[&str], requete: &str, attendues: &[&str]) {
    for langage in langages {
        let db = base();
        db.session()
            .execute_language(requete, langage, None)
            .unwrap_or_else(|e| panic!("{langage} : {requete}\n{e}"));
        assert_eq!(relations(&db), attendues, "{langage} : {requete}");
    }
}

#[test]
fn chaque_relation_part_de_l_arrivee_de_la_precedente() {
    cree(
        DEUX,
        "MATCH (a:A) CREATE (a)-[:S]->(:V {k: 'v'})-[:T]->(:W {k: 'w'})",
        &["a-S->v", "v-T->w"],
    );
    cree(
        DEUX,
        "MATCH (a:A) CREATE (a)-[:S]->(v:V {k: 'v'})-[:T]->(w:W {k: 'w'})-[:U]->(:X {k: 'x'})",
        &["a-S->v", "v-T->w", "w-U->x"],
    );
    // Le départ est neuf lui aussi.
    cree(
        DEUX,
        "MATCH (a:A) CREATE (:U {k: 'u'})-[:S]->(:V {k: 'v'})-[:T]->(:W {k: 'w'})",
        &["u-S->v", "v-T->w"],
    );
    cree(
        &["gql"],
        "MATCH (a:A) INSERT (a)-[:S]->(:V {k: 'v'})-[:T]->(:W {k: 'w'})",
        &["a-S->v", "v-T->w"],
    );
    cree(
        DEUX,
        "MATCH (a:A) WITH a CREATE (a)-[:S]->(:V {k: 'v'})-[:T]->(:W {k: 'w'})",
        &["a-S->v", "v-T->w"],
    );
    cree(
        DEUX,
        "UNWIND ['1', '2'] AS i CREATE (:U {k: 'u' + i})-[:S]->(:V {k: 'v' + i})-[:T]->(:W {k: 'w' + i})",
        &["u1-S->v1", "u2-S->v2", "v1-T->w1", "v2-T->w2"],
    );
}

/// Un nœud anonyme à l'arrivée d'une relation entrante n'était pas retrouvé : erreur.
#[test]
fn les_sens_se_melangent() {
    cree(
        DEUX,
        "MATCH (a:A) CREATE (a)<-[:S]-(:V {k: 'v'})",
        &["v-S->a"],
    );
    cree(
        DEUX,
        "MATCH (a:A) CREATE (a)-[:S]->(:V {k: 'v'})<-[:T]-(:W {k: 'w'})",
        &["a-S->v", "w-T->v"],
    );
    cree(
        DEUX,
        "MATCH (a:A) CREATE (a)<-[:S]-(:V {k: 'v'})<-[:T]-(:W {k: 'w'})-[:U]->(:X {k: 'x'})",
        &["v-S->a", "w-T->v", "w-U->x"],
    );
}

/// Un nœud déjà lié peut être au milieu ou au bout du chemin.
#[test]
fn un_noeud_deja_lie_peut_etre_plus_loin() {
    cree(
        DEUX,
        "MATCH (a:A), (b:B) CREATE (a)-[:S]->(:V {k: 'v'})-[:T]->(b)",
        &["a-S->v", "v-T->b"],
    );
    cree(
        DEUX,
        "MATCH (a:A), (b:B) CREATE (a)-[:S]->(b)-[:T]->(:W {k: 'w'})",
        &["a-S->b", "b-T->w"],
    );
    cree(
        DEUX,
        "MATCH (a:A), (b:B) CREATE (a)-[:S]->(b)<-[:T]-(a)",
        &["a-S->b", "a-T->b"],
    );
}

/// Le corps d'un `FOREACH` passe par la même traduction.
#[test]
fn dans_un_foreach() {
    cree(
        DEUX,
        "MATCH (a:A) FOREACH (i IN ['1', '2'] | \
           CREATE (a)-[:S]->(:V {k: 'v' + i})-[:T]->(:W {k: 'w' + i}))",
        &["a-S->v1", "a-S->v2", "v1-T->w1", "v2-T->w2"],
    );
}

/// Deux chemins dans la même clause, et un chemin qui repart d'un nœud du premier.
#[test]
fn plusieurs_chemins_dans_la_clause() {
    cree(
        DEUX,
        "MATCH (a:A), (b:B) CREATE (a)-[:S]->(v:V {k: 'v'})-[:T]->(:W {k: 'w'}), \
           (v)-[:U]->(b)-[:U]->(:X {k: 'x'})",
        &["a-S->v", "b-U->x", "v-T->w", "v-U->b"],
    );
}
