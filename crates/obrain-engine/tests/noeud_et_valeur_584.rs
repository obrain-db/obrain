//! Un nœud n'est égal à aucun nombre (obrain#584).
//!
//! Dans une colonne, un nœud n'est que son identifiant : `MATCH (p) WHERE p = 1` comparait
//! deux entiers, et rendait le nœud qui porte l'identifiant 1. Quand le plan prouve qu'un côté
//! d'une comparaison est une entité et que l'autre n'en est pas une, la comparaison vaut ce
//! qu'elle doit : faux pour `=`, vrai pour `<>`, NULL pour un ordre, et NULL dès qu'un des
//! deux est NULL.
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// Deux nœuds `A` (`id` 7 et 8), une relation `R` de l'un à l'autre, un nœud `B`.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher("CREATE (a:A {id: 7})-[:R]->(b:A {id: 8}), (:B {id: 9})")
        .unwrap();
    db
}

fn lignes(db: &ObrainDB, langue: &str, requete: &str) -> Vec<Vec<Value>> {
    let rendu = db
        .session()
        .execute_language(requete, langue, None)
        .unwrap_or_else(|e| panic!("{langue} : {requete}\n{e}"));
    let mut lignes = rendu.rows;
    lignes.sort_by_key(|l| format!("{l:?}"));
    lignes
}

fn cypher(db: &ObrainDB, requete: &str) -> Vec<Vec<Value>> {
    lignes(db, "cypher", requete)
}

fn un(db: &ObrainDB, requete: &str) -> i64 {
    match cypher(db, requete).as_slice() {
        [ligne] => match ligne.as_slice() {
            [Value::Int64(n)] => *n,
            autre => panic!("{requete}\n{autre:?}"),
        },
        autre => panic!("{requete}\n{autre:?}"),
    }
}

/// Les identifiants internes des deux nœuds `A` : ceux qu'un entier pouvait désigner.
fn identifiants(db: &ObrainDB) -> Vec<i64> {
    cypher(db, "MATCH (p:A) RETURN id(p)")
        .into_iter()
        .map(|ligne| match ligne.as_slice() {
            [Value::Int64(n)] => *n,
            autre => panic!("{autre:?}"),
        })
        .collect()
}

const VRAI: Value = Value::Bool(true);
const FAUX: Value = Value::Bool(false);
const NUL: Value = Value::Null;

#[test]
fn un_noeud_n_est_egal_a_aucun_entier() {
    let db = base();
    for i in identifiants(&db) {
        // Le filtre ne garde rien, dans les deux sens de l'écriture.
        assert_eq!(
            un(&db, &format!("MATCH (p:A) WHERE p = {i} RETURN count(*)")),
            0
        );
        assert_eq!(
            un(&db, &format!("MATCH (p:A) WHERE {i} = p RETURN count(*)")),
            0
        );
        // Et la valeur rendue est fausse pour chaque nœud, pas seulement filtrée.
        assert_eq!(
            cypher(&db, &format!("MATCH (p:A) RETURN p = {i}, p <> {i}")),
            vec![vec![FAUX, VRAI], vec![FAUX, VRAI]]
        );
        // `NOT (p = i)` garde tout : faux, pas NULL.
        assert_eq!(
            un(
                &db,
                &format!("MATCH (p:A) WHERE NOT (p = {i}) RETURN count(*)")
            ),
            2
        );
        assert_eq!(
            un(&db, &format!("MATCH (p:A) WHERE p <> {i} RETURN count(*)")),
            2
        );
        // L'identifiant, lui, se compare toujours.
        assert_eq!(
            un(
                &db,
                &format!("MATCH (p:A) WHERE id(p) = {i} RETURN count(*)")
            ),
            1
        );
    }
}

#[test]
fn ni_a_un_texte_ni_a_une_liste_ni_a_un_parametre() {
    let db = base();
    for valeur in [
        "'1'",
        "1.0",
        "true",
        "[1]",
        "{id: 7}",
        "p.id",
        "id(p)",
        "date('2026-12-24')",
    ] {
        assert_eq!(
            un(
                &db,
                &format!("MATCH (p:A) WHERE p = {valeur} RETURN count(*)")
            ),
            0,
            "{valeur}"
        );
        assert_eq!(
            un(
                &db,
                &format!("MATCH (p:A) WHERE p <> {valeur} RETURN count(*)")
            ),
            2,
            "{valeur}"
        );
    }
    let s = db.session();
    for i in identifiants(&db) {
        let parametres = std::collections::HashMap::from([("x".to_string(), Value::Int64(i))]);
        let rendu = s
            .execute_language(
                "MATCH (p:A) WHERE p = $x RETURN count(*)",
                "cypher",
                Some(parametres.clone()),
            )
            .unwrap();
        assert_eq!(rendu.rows, vec![vec![Value::Int64(0)]], "{i}");
        let rendu = s
            .execute_language(
                "MATCH (p:A) WHERE id(p) = $x RETURN count(*)",
                "cypher",
                Some(parametres),
            )
            .unwrap();
        assert_eq!(rendu.rows, vec![vec![Value::Int64(1)]], "{i}");
    }
}

#[test]
fn il_n_y_a_pas_d_ordre_entre_un_noeud_et_un_nombre() {
    let db = base();
    assert_eq!(
        cypher(&db, "MATCH (p:A) RETURN p < 1, p <= 1, p > 1, p >= 1"),
        vec![vec![NUL, NUL, NUL, NUL], vec![NUL, NUL, NUL, NUL]]
    );
    for op in ["<", "<=", ">", ">="] {
        assert_eq!(
            un(
                &db,
                &format!("MATCH (p:A) WHERE p {op} 1000000 RETURN count(*)")
            ),
            0,
            "{op}"
        );
    }
}

#[test]
fn un_noeud_n_est_dans_aucune_liste_de_nombres() {
    let db = base();
    let [a, b] = identifiants(&db)[..] else {
        panic!("deux nœuds A attendus");
    };
    assert_eq!(
        un(
            &db,
            &format!("MATCH (p:A) WHERE p IN [{a}, {b}] RETURN count(*)")
        ),
        0
    );
    assert_eq!(
        cypher(
            &db,
            &format!("MATCH (p:A) RETURN p IN [{a}, {b}], p IN [], p IN [{a}, null]")
        ),
        vec![vec![FAUX, FAUX, NUL], vec![FAUX, FAUX, NUL]]
    );
    // Les identifiants, eux, se cherchent toujours dans la liste.
    assert_eq!(
        un(
            &db,
            &format!("MATCH (p:A) WHERE id(p) IN [{a}, {b}] RETURN count(*)")
        ),
        2
    );
    // Une liste passée en paramètre ne porte pas de nœud non plus.
    let parametres = std::collections::HashMap::from([(
        "ids".to_string(),
        Value::List(vec![Value::Int64(a), Value::Int64(b)].into()),
    )]);
    let s = db.session();
    let compte = |requete: &str| {
        (s.execute_language(requete, "cypher", Some(parametres.clone())))
            .unwrap_or_else(|e| panic!("{requete}\n{e}"))
            .rows
    };
    assert_eq!(
        compte("MATCH (p:A) WHERE p IN $ids RETURN count(*)"),
        vec![vec![Value::Int64(0)]]
    );
    assert_eq!(
        compte("MATCH (p:A) WHERE id(p) IN $ids RETURN count(*)"),
        vec![vec![Value::Int64(2)]]
    );
}

#[test]
fn ce_qui_est_nul_reste_nul() {
    let db = base();
    assert_eq!(
        cypher(
            &db,
            "OPTIONAL MATCH (q:Absent) RETURN q = 1, q <> 1, q < 1, q IN [1], q IN []"
        ),
        vec![vec![NUL, NUL, NUL, NUL, NUL]]
    );
    assert_eq!(
        cypher(&db, "MATCH (p:A) RETURN p = null, p <> null, p IN null"),
        vec![vec![NUL, NUL, NUL], vec![NUL, NUL, NUL]]
    );
}

#[test]
fn un_noeud_n_est_pas_une_relation() {
    let db = base();
    // Le nœud et la relation peuvent porter le même identifiant : ils ne sont pas égaux.
    assert_eq!(
        un(
            &db,
            "MATCH (p:A)-[r:R]->(q) WHERE p = r OR q = r RETURN count(*)"
        ),
        0
    );
    assert_eq!(
        un(
            &db,
            "MATCH (p:A)-[r:R]->(q) WHERE p <> r AND q <> r RETURN count(*)"
        ),
        1
    );
    assert_eq!(
        cypher(&db, "MATCH (p:A)-[r:R]->(q) RETURN p = r, r = p, p <> r"),
        vec![vec![FAUX, FAUX, VRAI]]
    );
}

/// Ce que la réécriture ne touche pas : deux nœuds se comparent toujours, et un nœud se
/// cherche toujours dans une liste de nœuds.
#[test]
fn deux_noeuds_se_comparent_toujours() {
    let db = base();
    assert_eq!(un(&db, "MATCH (p:A), (q:A) WHERE p = q RETURN count(*)"), 2);
    assert_eq!(
        un(&db, "MATCH (p:A), (q:A) WHERE p <> q RETURN count(*)"),
        2
    );
    assert_eq!(
        un(&db, "MATCH (p:A)-[:R]->(q) WHERE p <> q RETURN count(*)"),
        1
    );
    assert_eq!(
        un(
            &db,
            "MATCH (p:A) WITH collect(p) AS tous MATCH (q) WHERE q IN tous RETURN count(*)"
        ),
        2
    );
    assert_eq!(
        un(
            &db,
            "MATCH (p:A) WITH collect(p) AS tous MATCH (q:B) WHERE q IN tous RETURN count(*)"
        ),
        0
    );
    // Deux relations aussi. Dans deux `MATCH` : un seul n'y lie pas deux fois la même.
    assert_eq!(
        un(
            &db,
            "MATCH ()-[r:R]->() MATCH ()-[s:R]->() WHERE r = s RETURN count(*)"
        ),
        1
    );
    assert_eq!(
        un(
            &db,
            "MATCH ()-[r:R]->() MATCH ()-[s:R]->() WHERE r <> s RETURN count(*)"
        ),
        0
    );
}

/// Une valeur sortie d'une liste n'est pas un nœud : la comparer à un nœud est faux, et la
/// comparer à son identifiant le retrouve.
#[test]
fn un_element_de_liste_n_est_pas_un_noeud() {
    let db = base();
    let [a, b] = identifiants(&db)[..] else {
        panic!("deux nœuds A attendus");
    };
    assert_eq!(
        un(
            &db,
            &format!("UNWIND [{a}, {b}] AS x MATCH (p:A) WHERE p = x RETURN count(*)")
        ),
        0
    );
    assert_eq!(
        un(
            &db,
            &format!("UNWIND [{a}, {b}] AS x MATCH (p:A) WHERE id(p) = x RETURN count(*)")
        ),
        2
    );
}

#[test]
fn en_gql_aussi() {
    let db = base();
    for i in identifiants(&db) {
        assert_eq!(
            lignes(
                &db,
                "gql",
                &format!("MATCH (p:A) WHERE p = {i} RETURN count(*)")
            ),
            vec![vec![Value::Int64(0)]]
        );
        assert_eq!(
            lignes(&db, "gql", &format!("MATCH (p:A) RETURN p = {i}, p <> {i}")),
            vec![vec![FAUX, VRAI], vec![FAUX, VRAI]]
        );
        assert_eq!(
            lignes(
                &db,
                "gql",
                &format!("MATCH (p:A) WHERE id(p) = {i} RETURN count(*)")
            ),
            vec![vec![Value::Int64(1)]]
        );
    }
}

/// L'entité n'a pas besoin d'être une variable nue : ce qu'une expression rend est comparé de
/// la même façon. Le nœud qui porte l'identifiant `i` n'est égal à `i` sous aucune écriture.
#[test]
fn une_expression_qui_rend_un_noeud_non_plus() {
    let db = base();
    for i in identifiants(&db) {
        for requete in [
            // Le premier qui n'est pas nul.
            format!("MATCH (p:A) WHERE coalesce(p, p) = {i} RETURN count(*)"),
            // Une branche d'un CASE.
            format!("MATCH (p:A) WHERE CASE WHEN p.id > 0 THEN p END = {i} RETURN count(*)"),
            // L'élément d'une liste de nœuds, par son rang ou par `head`.
            format!(
                "MATCH (p:A) WITH collect(p) AS tous UNWIND tous AS q WITH [q] AS l WHERE l[0] = {i} RETURN count(*)"
            ),
            format!("MATCH (p:A) WITH [p] AS l WHERE head(l) = {i} RETURN count(*)"),
            // Le champ d'une carte.
            format!("MATCH (p:A) WITH {{n: p}} AS carte WHERE carte.n = {i} RETURN count(*)"),
            // Et dans l'autre sens : un nombre n'est dans aucune liste de nœuds.
            format!("MATCH (p:A) WHERE {i} IN [p] RETURN count(*)"),
            format!("MATCH (p:A) WITH [p] + [p] AS l WHERE {i} IN l RETURN count(*)"),
        ] {
            assert_eq!(un(&db, &requete), 0, "{requete}");
        }
    }
    // Ce que ces expressions rendent reste un nœud, égal à lui-même.
    for requete in [
        "MATCH (a:A)-[r:R]->(b:A) WHERE startNode(r) = a AND endNode(r) = b RETURN count(*)",
        "MATCH (p:A {id: 7}) WHERE coalesce(p, p) = p RETURN count(*)",
        "MATCH (p:A {id: 7}) WHERE CASE WHEN p.id > 0 THEN p END = p RETURN count(*)",
        "MATCH (p:A {id: 7}) WITH p, [p] AS l WHERE head(l) = p AND l[0] = p RETURN count(*)",
        "MATCH (p:A {id: 7}) WITH p, {n: p} AS carte WHERE carte.n = p RETURN count(*)",
        "MATCH (p:A {id: 7}) WHERE p IN [p] RETURN count(*)",
    ] {
        assert_eq!(un(&db, requete), 1, "{requete}");
    }
    // Et une valeur se compare toujours à une valeur, quelle que soit l'écriture.
    for requete in [
        "MATCH (p:A) WHERE coalesce(p.id, 0) = 7 RETURN count(*)",
        "MATCH (p:A) WITH coalesce(p.id, 0) AS rang WHERE rang = 7 RETURN count(*)",
        "MATCH (p:A) WITH collect(p.id) AS rangs WHERE 7 IN rangs AND head(rangs) IN [7, 8] RETURN count(*)",
        "UNWIND [{id: 7}] AS ligne MATCH (p:A) WHERE p.id = ligne.id RETURN count(*)",
        "MATCH (p:A) WITH p AS q WHERE q.id = 7 RETURN count(*)",
    ] {
        assert_eq!(un(&db, requete), 1, "{requete}");
    }
}

/// `startNode(r)` et `endNode(r)` rendent l'identifiant du nœud, un entier (obrain#180,
/// `start_end_node.rs`). Il se compare à un nœud comme à un identifiant lu plus tôt : ces
/// comparaisons se jouent comme avant, dans les deux langages.
#[test]
fn le_bout_d_une_relation_reste_un_identifiant() {
    let db = base();
    let depart = un(&db, "MATCH (a:A {id: 7}) RETURN id(a)");
    let arrivee = un(&db, "MATCH (b:A {id: 8}) RETURN id(b)");
    for (requete, attendu) in [
        // Face à un identifiant.
        (
            format!("MATCH ()-[r:R]->() WHERE startNode(r) = {depart} RETURN count(*)"),
            1,
        ),
        (
            format!("MATCH ()-[r:R]->() WHERE endNode(r) = {arrivee} RETURN count(*)"),
            1,
        ),
        (
            format!("MATCH ()-[r:R]->() WHERE startNode(r) = {arrivee} RETURN count(*)"),
            0,
        ),
        (
            format!(
                "MATCH ()-[r:R]->() WHERE startNode(r) IN [{depart}] AND endNode(r) <> {depart} RETURN count(*)"
            ),
            1,
        ),
        (
            format!("MATCH ()-[r:R]->() WHERE {arrivee} = endNode(r) RETURN count(*)"),
            1,
        ),
        // Face à un nœud, ou à son identifiant.
        (
            "MATCH (a:A)-[r:R]->(b:A) WHERE startNode(r) = a AND endNode(r) = b AND startNode(r) <> b RETURN count(*)"
                .to_string(),
            1,
        ),
        (
            "MATCH (a:A)-[r:R]->(b:A) WHERE startNode(r) = id(a) AND endNode(r) = id(b) RETURN count(*)"
                .to_string(),
            1,
        ),
        (
            "MATCH (a:A)-[r:R]->(b:A) WHERE endNode(r) = a RETURN count(*)".to_string(),
            0,
        ),
    ] {
        for langue in ["cypher", "gql"] {
            let rendu = lignes(&db, langue, &requete);
            assert_eq!(rendu, [[Value::Int64(attendu)]], "{langue} : {requete}");
        }
    }
}
