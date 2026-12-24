//! GQL #636 : `LET` ouvre une requête, et sa valeur peut être une sous-requête.

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn entiers(db: &ObrainDB, requete: &str) -> Vec<Vec<i64>> {
    let r = (db.session().execute(requete)).unwrap_or_else(|e| panic!("{requete} : {e}"));
    let entier = |v: &Value| match v {
        Value::Int64(n) => *n,
        autre => panic!("{requete} : {autre:?}"),
    };
    (r.rows.iter())
        .map(|l| l.iter().map(entier).collect())
        .collect()
}

#[test]
fn let_ouvre_une_requete_ou_lit_une_sous_requete() {
    let db = ObrainDB::new_in_memory();
    (db.session())
        .execute("INSERT (:A {id: 1})-[:R]->(:B {id: 2})-[:R]->(:B {id: 3}), (:A {id: 4})")
        .unwrap();
    for (requete, attendu) in [
        ("LET x = 1 RETURN x", vec![vec![1]]),
        (
            "LET x = 1, y = 2 LET z = x + y RETURN x, y, z",
            vec![vec![1, 2, 3]],
        ),
        (
            "let i = 2 MATCH (b:B) WHERE b.id = i RETURN b.id",
            vec![vec![2]],
        ),
        ("LET l = [5, 6] FOR x IN l RETURN x", vec![vec![5], vec![6]]),
        ("LET n = COUNT { MATCH (b:B) } RETURN n", vec![vec![2]]),
        (
            "MATCH (a:A) LET n = COUNT { MATCH (a)-[:R]->()-[:R]->() } RETURN a.id, n ORDER BY a.id",
            vec![vec![1, 1], vec![4, 0]],
        ),
        (
            "MATCH (a:A) LET n = VALUE { MATCH (a)-[:R]->(b) RETURN count(b) } + 10 \
             RETURN a.id, n ORDER BY a.id",
            vec![vec![1, 11], vec![4, 10]],
        ),
        // Une sous-requête d'un `LET` lit celui d'avant.
        (
            "MATCH (a:A {id: 1}) LET k = 2 LET n = COUNT { MATCH (b:B) WHERE b.id > k } RETURN n",
            vec![vec![1]],
        ),
    ] {
        assert_eq!(entiers(&db, requete), attendu, "{requete}");
    }
    // Une variable qu'on n'a pas liée le dit toujours.
    assert!(db.session().execute("LET x = y RETURN x").is_err());
}
