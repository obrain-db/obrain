//! `ON CREATE SET` et `ON MATCH SET` jouent un vrai `SET` (obrain#551).
//!
//! `MERGE` ne lisait que le nom de la clé et la valeur : `ON CREATE SET u.n = 5` écrivait `n`
//! sur le nœud créé, `ON CREATE SET t:Neuf` et `t += $carte` n'écrivaient rien, sans erreur.
#![cfg(all(feature = "cypher", feature = "gql"))]

use std::collections::{BTreeMap, HashMap};

use obrain_common::types::{PropertyKey, Value};
use obrain_engine::{ObrainDB, Session};

const DEUX: &[&str] = &["cypher", "gql"];
/// La grammaire GQL n'accepte que `variable.cle = valeur` dans ces deux actions.
const CYPHER: &[&str] = &["cypher"];

fn jouer(session: &Session, langage: &str, requete: &str) -> Result<Vec<Vec<Value>>, String> {
    let carte = BTreeMap::from([(PropertyKey::new("p"), Value::Int64(8))]);
    let parametres = HashMap::from([
        ("carte".to_string(), Value::Map(carte.into())),
        ("cinq".to_string(), Value::Int64(5)),
    ]);
    let rendu = session.execute_language(requete, langage, Some(parametres));
    Ok(rendu.map_err(|e| e.to_string())?.rows)
}

/// Le graphe entier : une ligne par nœud puis par relation, ses étiquettes ou son type, et ses
/// propriétés triées. Une clé gardée à NULL s'y verrait.
fn graphe(session: &Session) -> String {
    let mut entites = Vec::new();
    for lecture in [
        "MATCH (n) RETURN labels(n), properties(n)",
        "MATCH ()-[r]->() RETURN type(r), properties(r)",
    ] {
        for ligne in jouer(session, "cypher", lecture).unwrap() {
            let nom = match &ligne[0] {
                Value::List(etiquettes) => (etiquettes.iter())
                    .map(|e| e.as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
                    .join(":"),
                autre => autre.as_str().unwrap().to_string(),
            };
            let Value::Map(carte) = &ligne[1] else {
                panic!("{ligne:?}");
            };
            let mut proprietes: Vec<String> = (carte.iter())
                .map(|(k, v)| format!("{}={v}", k.as_str()))
                .collect();
            proprietes.sort();
            entites.push(format!("{nom}({})", proprietes.join(" ")));
        }
    }
    entites.sort();
    entites.join(" ")
}

/// Joue des écritures sur une base neuve, et compare le graphe après chacune.
fn verifier(langages: &[&str], ecritures: &[(&str, &str)]) {
    for langage in langages {
        let db = ObrainDB::new_in_memory();
        let session = db.session();
        for (ecriture, attendu) in ecritures {
            jouer(&session, langage, ecriture)
                .unwrap_or_else(|e| panic!("{langage} : {ecriture} : {e}"));
            assert_eq!(&graphe(&session), attendu, "{langage} : {ecriture}");
        }
    }
}

#[test]
fn une_action_ecrit_sur_la_variable_nommee() {
    let noeud = "MATCH (u:U) MERGE (t:T {id: 1}) \
                 ON CREATE SET u.cree = 1, t.n = 2 ON MATCH SET u.vu = 3, t.n = 4";
    verifier(
        DEUX,
        &[
            ("CREATE (:U {k: 0})", "U(k=0)"),
            (noeud, "T(id=1 n=2) U(cree=1 k=0)"),
            (noeud, "T(id=1 n=4) U(cree=1 k=0 vu=3)"),
        ],
    );
    let relation = "MATCH (u:U), (v:V) MERGE (u)-[r:R]->(v) \
                    ON CREATE SET r.n = 1, u.n = 10, v.n = 20 ON MATCH SET r.n = 2, v.n = 30";
    verifier(
        DEUX,
        &[
            ("CREATE (:U), (:V)", "U() V()"),
            (relation, "R(n=1) U(n=10) V(n=20)"),
            (relation, "R(n=2) U(n=10) V(n=30)"),
        ],
    );
}

/// Un compteur : l'action lit l'entité trouvée ou créée, et ce qu'elle vient d'y écrire.
#[test]
fn une_action_lit_l_entite() {
    let noeud = "MERGE (t:T {id: 1}) ON CREATE SET t.n = 1, t.dix = t.n * 10 \
                 ON MATCH SET t.n = t.n + 1, t.dix = t.n * 10";
    verifier(
        DEUX,
        &[
            (noeud, "T(dix=10 id=1 n=1)"),
            (noeud, "T(dix=20 id=1 n=2)"),
            (noeud, "T(dix=30 id=1 n=3)"),
        ],
    );
    let relation = "MATCH (u:U) MERGE (u)-[r:R]->(u) ON CREATE SET r.n = 1, u.n = u.n + 1 \
                    ON MATCH SET r.n = r.n + 1";
    verifier(
        DEUX,
        &[
            ("CREATE (:U {n: 0})", "U(n=0)"),
            (relation, "R(n=1) U(n=1)"),
            (relation, "R(n=2) U(n=1)"),
        ],
    );
}

#[test]
fn etiquettes_et_cartes_s_ecrivent() {
    verifier(
        CYPHER,
        &[
            ("CREATE (:U {k: 7})", "U(k=7)"),
            (
                "MATCH (u:U) MERGE (t:T {id: 1}) ON CREATE SET t:Neuf, t += $carte, u:Lu",
                "T:Neuf(id=1 p=8) U:Lu(k=7)",
            ),
            (
                "MATCH (u:U) MERGE (t:T {id: 1}) ON MATCH SET t:Vu, t += u, t.n = size(labels(t))",
                "T:Neuf:Vu(id=1 k=7 n=3 p=8) U:Lu(k=7)",
            ),
            (
                "MERGE (t:T {id: 1}) ON MATCH SET t = {id: 1, a: $cinq}",
                "T:Neuf:Vu(a=5 id=1) U:Lu(k=7)",
            ),
            (
                "MATCH (u:U) MERGE (t:T {id: 1}) ON MATCH SET t = u, t.id = 1",
                "T:Neuf:Vu(id=1 k=7) U:Lu(k=7)",
            ),
        ],
    );
    // `=` remplace tout, propriétés du motif comprises.
    verifier(
        CYPHER,
        &[(
            "MERGE (t:T {id: 1}) ON CREATE SET t = {a: 1}, t.b = 2",
            "T(a=1 b=2)",
        )],
    );
    verifier(
        CYPHER,
        &[
            ("CREATE (:U), (:V)", "U() V()"),
            (
                "MATCH (u:U), (v:V) MERGE (u)-[r:R]->(v) ON CREATE SET r += $carte, r.a = 1",
                "R(a=1 p=8) U() V()",
            ),
            (
                "MATCH (u:U), (v:V) MERGE (u)-[r:R]->(v) ON MATCH SET r = {b: 2}",
                "R(b=2) U() V()",
            ),
        ],
    );
}

/// NULL retire la clé, comme dans `SET`. `MERGE` gardait une clé à NULL.
#[test]
fn null_retire_la_cle() {
    verifier(
        DEUX,
        &[
            (
                "MERGE (t:T {id: 1}) ON CREATE SET t.a = null, t.b = 1, t.c = 2",
                "T(b=1 c=2 id=1)",
            ),
            (
                "MERGE (t:T {id: 1}) ON MATCH SET t.b = null, t.absente = null",
                "T(c=2 id=1)",
            ),
            (
                "MATCH (t:T) MERGE (t)-[r:R {k: 1}]->(t) ON CREATE SET r.a = null, r.b = 1",
                "R(b=1 k=1) T(c=2 id=1)",
            ),
            (
                "MATCH (t:T) MERGE (t)-[r:R {k: 1}]->(t) ON MATCH SET r.b = null",
                "R(k=1) T(c=2 id=1)",
            ),
        ],
    );
    verifier(
        CYPHER,
        &[
            (
                "MERGE (t:T {id: 1}) ON CREATE SET t.id = null, t += {a: 1, b: null}",
                "T(a=1)",
            ),
            (
                "MERGE (t:T {a: 1}) ON MATCH SET t += {a: null, c: 3}",
                "T(c=3)",
            ),
        ],
    );
}

/// Chaque ligne fait toutes ses écritures avant la suivante, qu'elle crée ou qu'elle trouve.
#[test]
fn les_lignes_ecrivent_dans_l_ordre() {
    verifier(
        DEUX,
        &[
            ("CREATE (:C {crees: 0, vus: 0})", "C(crees=0 vus=0)"),
            (
                "UNWIND [1, 2, 1, 3] AS i MATCH (c:C) MERGE (t:T {id: i}) \
                 ON CREATE SET c.crees = c.crees + 1, c.dernier = 'créé', t.n = 0 \
                 ON MATCH SET c.vus = c.vus + 1, c.dernier = 'vu', t.n = t.n + 1",
                "C(crees=3 dernier=créé vus=1) T(id=1 n=1) T(id=2 n=0) T(id=3 n=0)",
            ),
        ],
    );
    // `m` désigne le nœud que `MERGE` trouve : elle voit ce qui vient d'y être écrit.
    verifier(
        DEUX,
        &[
            ("CREATE (:T {id: 1, a: 1})", "T(a=1 id=1)"),
            (
                "MATCH (m:T) MERGE (n:T {id: 1}) ON MATCH SET n.a = 2, n.b = m.a",
                "T(a=2 b=2 id=1)",
            ),
            (
                "MATCH (m:T) MERGE (n:T {id: 1}) ON MATCH SET m.a = 3, n.b = 9, n.c = m.a",
                "T(a=3 b=9 c=3 id=1)",
            ),
        ],
    );
}

#[test]
fn une_action_se_joue_aussi_au_milieu_d_une_requete() {
    verifier(
        CYPHER,
        &[
            (
                "FOREACH (i IN [1, 2, 1] | \
                 MERGE (t:T {id: i}) ON CREATE SET t:Neuf, t.n = 0 ON MATCH SET t.n = t.n + 1)",
                "T:Neuf(id=1 n=1) T:Neuf(id=2 n=0)",
            ),
            (
                "MATCH (t:T {id: 1}) MERGE (u:U {id: 5}) ON CREATE SET t.vu = true WITH t, u \
                 MERGE (t)-[r:R]->(u) ON CREATE SET u.n = t.n, r.n = 7 SET r.fin = u.n + 1",
                "R(fin=2 n=7) T:Neuf(id=1 n=1 vu=true) T:Neuf(id=2 n=0) U(id=5 n=1)",
            ),
        ],
    );
    // Le témoin de la création ne sort pas de `RETURN *`.
    let db = ObrainDB::new_in_memory();
    let requete = "MERGE (t:T {id: 1}) ON CREATE SET t:Neuf RETURN *";
    let rendu = db.session().execute_language(requete, "cypher", None);
    assert_eq!(rendu.unwrap().columns, ["t"]);
}

/// Une contrainte juge l'entité telle que la création la pose, ou que l'action la laisse.
#[test]
fn les_contraintes_voient_les_actions() {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    for contrainte in [
        "CREATE CONSTRAINT nom_present FOR (t:T) REQUIRE t.nom IS NOT NULL",
        "CREATE CONSTRAINT code_unique FOR (t:T) REQUIRE t.code IS UNIQUE",
    ] {
        session.execute_cypher(contrainte).unwrap();
    }
    // Écrit après une étiquette, `nom` est pourtant là dès la création.
    let creer = "MERGE (t:T {id: 1}) ON CREATE SET t:Neuf, t.nom = 'a', t += {code: 1}";
    session.execute_cypher(creer).unwrap();
    let avant = "T:Neuf(code=1 id=1 nom=a)";
    assert_eq!(graphe(&session), avant);
    for refusee in [
        "MERGE (t:T {id: 2}) ON CREATE SET t:Neuf",
        "MERGE (t:T {id: 2}) ON CREATE SET t += {nom: 'b', code: 1}",
        "MERGE (t:T {id: 2}) ON CREATE SET t.nom = 'b', t.code = size(labels(t))",
    ] {
        session.execute_cypher(refusee).expect_err(refusee);
        assert_eq!(graphe(&session), avant, "{refusee}");
    }
}

/// Une action qui échoue défait aussi la création, et une transaction annulée défait tout.
#[test]
fn rien_ne_reste_d_une_action_annulee() {
    let db = ObrainDB::new_in_memory();
    let mut session = db.session();
    jouer(&session, "cypher", "CREATE (:U {n: 0})").unwrap();
    for refusee in [
        "MATCH (u:U) MERGE (t:T {id: 1}) ON CREATE SET u.n = 1 / 0",
        "MATCH (u:U) MERGE (t:T {id: 1}) ON CREATE SET u.n = 1, t += $cinq",
        "MATCH (u:U) MERGE (t:T {id: 1}) ON CREATE SET u.n = 1, t.x = absente.y",
    ] {
        jouer(&session, "cypher", refusee).expect_err(refusee);
        assert_eq!(graphe(&session), "U(n=0)", "{refusee}");
    }
    session.begin_transaction().unwrap();
    let ecriture = "MATCH (u:U) MERGE (t:T {id: 1}) ON CREATE SET u.n = 1, t:Neuf, t.a = u.n";
    jouer(&session, "cypher", ecriture).unwrap();
    assert_eq!(graphe(&session), "T:Neuf(a=1 id=1) U(n=1)");
    session.rollback().unwrap();
    assert_eq!(graphe(&session), "U(n=0)");
}
