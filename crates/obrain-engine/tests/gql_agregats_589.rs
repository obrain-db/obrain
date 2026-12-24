//! Quatre formes d'agrégat de GQL qui rendaient un résultat faux ou une erreur (obrain#589).
//!
//! Un agrégat écrit dans un `CASE`, un paramètre dans un `HAVING`, un `GROUP BY` sur le nom que
//! le RETURN donne, et les colonnes internes rendues par un agrégat pris sur une relation de
//! longueur variable.

use std::collections::HashMap;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// Trois groupes : `a` (1 nœud), `b` (2), `c` (3). Et une chaîne `1 -[w: 1]-> 2 -[w: 2]-> 3`.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let s = db.session();
    for (groupe, combien) in [("a", 1), ("b", 2), ("c", 3)] {
        for _ in 0..combien {
            s.execute(&format!("INSERT (:N {{g: '{groupe}'}})"))
                .unwrap();
        }
    }
    s.execute("INSERT (:C {id: 1})-[:T {w: 1}]->(:C {id: 2})-[:T {w: 2}]->(:C {id: 3})")
        .unwrap();
    db
}

fn triees(mut lignes: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    lignes.sort_by_key(|ligne| format!("{ligne:?}"));
    lignes
}

fn lignes(db: &ObrainDB, requete: &str) -> Vec<Vec<Value>> {
    let rendu = db
        .session()
        .execute(requete)
        .unwrap_or_else(|e| panic!("{requete}\n{e}"));
    triees(rendu.rows)
}

fn texte(valeur: &str) -> Value {
    Value::String(valeur.into())
}

fn par_groupe(a: Value, b: Value, c: Value) -> Vec<Vec<Value>> {
    vec![
        vec![texte("a"), a],
        vec![texte("b"), b],
        vec![texte("c"), c],
    ]
}

#[test]
fn un_agregat_ecrit_dans_un_case() {
    let db = base();
    // Dans la condition : la requête de l'issue.
    assert_eq!(
        lignes(
            &db,
            "MATCH (n:N) RETURN n.g, CASE WHEN count(*) > 1 THEN 'plusieurs' ELSE 'un' END"
        ),
        par_groupe(texte("un"), texte("plusieurs"), texte("plusieurs"))
    );
    // Dans une branche, dans l'opérande, et deux agrégats dans le même CASE.
    assert_eq!(
        lignes(
            &db,
            "MATCH (n:N) RETURN n.g, CASE WHEN n.g = 'a' THEN 0 ELSE count(*) END AS x"
        ),
        par_groupe(Value::Int64(0), Value::Int64(2), Value::Int64(3))
    );
    assert_eq!(
        lignes(
            &db,
            "MATCH (n:N) RETURN n.g, CASE count(*) WHEN 1 THEN 'un' WHEN 2 THEN 'deux' ELSE 'plus' END"
        ),
        par_groupe(texte("un"), texte("deux"), texte("plus"))
    );
    assert_eq!(
        lignes(
            &db,
            "MATCH (n:N) RETURN n.g, CASE WHEN count(*) > 2 THEN count(n) * 10 ELSE count(n) END"
        ),
        par_groupe(Value::Int64(1), Value::Int64(2), Value::Int64(30))
    );
    // Sans groupe.
    assert_eq!(
        lignes(
            &db,
            "MATCH (n:N) RETURN CASE WHEN count(*) > 5 THEN 'beaucoup' ELSE 'peu' END"
        ),
        vec![vec![texte("beaucoup")]]
    );
}

#[test]
fn un_parametre_dans_un_having() {
    let db = base();
    let avec = |requete: &str, m: i64| {
        let params = HashMap::from([("m".to_string(), Value::Int64(m))]);
        let rendu = db
            .session()
            .execute_with_params(requete, params)
            .unwrap_or_else(|e| panic!("{requete}\n{e}"));
        triees(rendu.rows)
    };
    let requete = "MATCH (n:N) RETURN n.g, count(*) AS c GROUP BY n.g HAVING count(*) > $m";
    assert_eq!(
        avec(requete, 1),
        vec![
            vec![texte("b"), Value::Int64(2)],
            vec![texte("c"), Value::Int64(3)]
        ]
    );
    assert_eq!(avec(requete, 2), vec![vec![texte("c"), Value::Int64(3)]]);
    assert_eq!(avec(requete, 3), Vec::<Vec<Value>>::new());
    // Sur le nom de l'agrégat aussi.
    assert_eq!(
        avec("MATCH (n:N) RETURN n.g, count(*) AS c HAVING c >= $m", 3),
        vec![vec![texte("c"), Value::Int64(3)]]
    );
}

#[test]
fn group_by_sur_le_nom_que_le_return_donne() {
    let db = base();
    let attendu = par_groupe(Value::Int64(1), Value::Int64(2), Value::Int64(3));
    // La forme de la norme, puis celle qui passait déjà.
    assert_eq!(
        lignes(&db, "MATCH (n:N) RETURN n.g AS g, count(*) AS c GROUP BY g"),
        attendu
    );
    assert_eq!(
        lignes(
            &db,
            "MATCH (n:N) RETURN n.g AS g, count(*) AS c GROUP BY n.g"
        ),
        attendu
    );
    // Avec un HAVING et un tri sur ce nom.
    assert_eq!(
        db.session()
            .execute(
                "MATCH (n:N) RETURN n.g AS g, count(*) AS c GROUP BY g HAVING c > 1 ORDER BY g DESC"
            )
            .unwrap()
            .rows,
        vec![
            vec![texte("c"), Value::Int64(3)],
            vec![texte("b"), Value::Int64(2)]
        ]
    );
    // Une clé calculée.
    assert_eq!(
        lignes(
            &db,
            "MATCH (n:N) RETURN upper(n.g) AS g, count(*) AS c GROUP BY g"
        ),
        vec![
            vec![texte("A"), Value::Int64(1)],
            vec![texte("B"), Value::Int64(2)],
            vec![texte("C"), Value::Int64(3)]
        ]
    );
    // Une variable de l'entrée qui porte ce nom garde la priorité : `GROUP BY g` groupe par
    // nœud, un groupe par nœud.
    assert_eq!(
        lignes(&db, "MATCH (g:N) RETURN g, count(*) AS c GROUP BY g").len(),
        6
    );
}

/// `sum(e.w)` sur `-[e:T*1..2]->` se lit sur chaque chemin. La requête rendait huit colonnes :
/// celles de l'entrée et celles, internes, du chemin.
#[test]
fn un_agregat_sur_une_relation_de_longueur_variable_ne_rend_que_lui() {
    let db = base();
    let rendu = db
        .session()
        .execute("MATCH (a:C {id: 1})-[e:T*1..2]->(c) RETURN sum(e.w)")
        .unwrap();
    assert_eq!(rendu.columns.len(), 1, "{:?}", rendu.columns);
    assert!(
        rendu.columns.iter().all(|c| !c.starts_with('_')),
        "{:?}",
        rendu.columns
    );
    // Un chemin d'un saut (1), un chemin de deux sauts (1 + 2).
    assert_eq!(
        triees(rendu.rows),
        vec![vec![Value::Int64(1)], vec![Value::Int64(3)]]
    );
    // Nommé, il ne rendait déjà que lui.
    let nomme = db
        .session()
        .execute("MATCH (a:C {id: 1})-[e:T*1..2]->(c) RETURN sum(e.w) AS total")
        .unwrap();
    assert_eq!(nomme.columns, vec!["total".to_string()]);
    // Enveloppé dans un calcul, il se lit aussi sur chaque chemin.
    assert_eq!(
        lignes(
            &db,
            "MATCH (a:C {id: 1})-[e:T*1..2]->(c) RETURN sum(e.w) + 1 AS x"
        ),
        vec![vec![Value::Int64(2)], vec![Value::Int64(4)]]
    );
    // À côté d'une clé de groupe ou d'un autre agrégat, ou dans un WITH, la requête est refusée :
    // la première rendait une erreur interne, la deuxième ne rendait que le compte, la troisième
    // rendait NULL, les deux dernières sans erreur.
    for requete in [
        "MATCH (a:C {id: 1})-[e:T*1..2]->(c) RETURN c.id, sum(e.w)",
        "MATCH (a:C {id: 1})-[e:T*1..2]->(c) RETURN sum(e.w), count(*)",
        "MATCH (a:C {id: 1})-[e:T*1..2]->(c) WITH c, sum(e.w) AS poids RETURN c.id, poids",
    ] {
        let erreur = db.session().execute(requete).unwrap_err().to_string();
        assert!(
            erreur.contains("variable-length relationship") && erreur.contains("reduce("),
            "{requete}\n{erreur}"
        );
    }
    // Ce que l'erreur dit d'écrire : la somme de chaque chemin, puis celle de chaque groupe.
    assert_eq!(
        db.session()
            .execute(
                "MATCH (a:C {id: 1})-[e:T*1..2]->(c)
                 WITH c, reduce(total = 0, x IN e | total + x.w) AS poids
                 RETURN c.id, sum(poids) ORDER BY c.id"
            )
            .unwrap()
            .rows,
        vec![
            vec![Value::Int64(2), Value::Int64(1)],
            vec![Value::Int64(3), Value::Int64(3)]
        ]
    );
}

/// Une clé du groupe écrite dans un calcul qui enveloppe un agrégat se lit dans sa colonne.
#[test]
fn une_cle_du_groupe_a_cote_d_un_agregat_dans_le_meme_calcul() {
    let db = base();
    assert_eq!(
        lignes(&db, "MATCH (n:N) RETURN n.g, n.g || ':' || count(*) AS t"),
        par_groupe(texte("a:1"), texte("b:2"), texte("c:3"))
    );
    assert_eq!(
        lignes(
            &db,
            "MATCH (n:N) RETURN n.g AS g, upper(n.g) || count(*) AS t GROUP BY g"
        ),
        par_groupe(texte("A1"), texte("B2"), texte("C3"))
    );
}

/// `[x IN l | x.id]` quand `l` vient de `collect(a)` : ce sont des nœuds. La requête rendait
/// « l'identifiant 1 désigne à la fois un nœud et une arête ».
#[test]
fn une_comprehension_sur_une_liste_de_noeuds() {
    let db = base();
    let une_liste = |requete: &str| -> Vec<Value> {
        match lignes(&db, requete).as_slice() {
            [ligne] => match ligne.as_slice() {
                [Value::List(elements)] => {
                    let mut elements = elements.to_vec();
                    elements.sort_by_key(|e| format!("{e:?}"));
                    elements
                }
                autre => panic!("{requete}\n{autre:?}"),
            },
            autre => panic!("{requete}\n{autre:?}"),
        }
    };
    let un_deux = vec![Value::Int64(1), Value::Int64(2)];
    // Des nœuds, lus par une propriété ; puis filtrés ; puis des relations.
    assert_eq!(
        une_liste("MATCH (a:C)-[r:T]->(b) WITH collect(a) AS l RETURN [x IN l | x.id]"),
        un_deux
    );
    assert_eq!(
        une_liste(
            "MATCH (a:C)-[r:T]->(b) WITH collect(a) AS l RETURN [x IN l WHERE x.id > 1 | x.id]"
        ),
        vec![Value::Int64(2)]
    );
    assert_eq!(
        une_liste("MATCH (a:C)-[r:T]->(b) WITH collect(r) AS l RETURN [x IN l | x.w]"),
        un_deux
    );
    // Une liste de valeurs se lit comme avant.
    assert_eq!(
        une_liste("MATCH (a:C)-[r:T]->(b) WITH collect(a.id) AS l RETURN [x IN l | x + 0]"),
        un_deux
    );
}
