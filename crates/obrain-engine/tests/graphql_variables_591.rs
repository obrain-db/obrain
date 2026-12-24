//! GraphQL sur le graphe de propriétés, variables fournies et valeurs par défaut (#591).
#![cfg(feature = "graphql")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;
use std::collections::HashMap;

fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.execute("CREATE (:Person {name: 'Ada', age: 36}), (:Person {name: 'Bob', age: 20})")
        .unwrap();
    db
}

fn param(n: Value) -> HashMap<String, Value> {
    HashMap::from([("n".into(), n)])
}

#[test]
fn chaque_execution_lit_son_parametre() {
    let db = base();
    let session = db.session();
    let requete = "query Q($n: String) { person(name: $n) { name age } }";
    for (nom, age) in [("Ada", 36), ("Bob", 20), ("Ada", 36)] {
        let resultat = session
            .execute_language(requete, "graphql", Some(param(Value::from(nom))))
            .unwrap();
        assert_eq!(resultat.rows, [[Value::from(nom), Value::Int64(age)]]);
    }
}

#[test]
fn seul_un_parametre_absent_prend_la_valeur_par_defaut() {
    let db = base();
    let requete = r#"query Q($n: String = "Bob") { person(name: $n) { name } }"#;
    for (parametres, attendu) in [
        (None, "Bob"),
        (Some(HashMap::new()), "Bob"),
        (Some(param(Value::from("Ada"))), "Ada"),
        (Some(HashMap::new()), "Bob"),
    ] {
        let resultat = db.execute_language(requete, "graphql", parametres).unwrap();
        assert_eq!(resultat.rows, [[Value::from(attendu)]]);
    }
    let nul = db
        .execute_graphql_with_params(requete, param(Value::Null))
        .unwrap();
    assert_eq!(nul.rows.len(), 0);
}

#[test]
fn une_variable_obligatoire_est_verifiee_avant_lecriture() {
    let db = base();
    let requete = "mutation M($n: String!) { createPerson(name: $n) { name } }";
    for parametres in [None, Some(HashMap::new()), Some(param(Value::Null))] {
        let erreur = db
            .execute_language(requete, "graphql", parametres)
            .unwrap_err();
        assert!(erreur.to_string().contains("$n"), "{erreur}");
    }
    assert_eq!(
        db.execute_graphql("{ person { name } }")
            .unwrap()
            .rows
            .len(),
        2
    );
    let resultat = db
        .execute_graphql_with_params(requete, param(Value::from("Kim")))
        .unwrap();
    assert_eq!(resultat.rows, [[Value::from("Kim")]]);
}

#[test]
fn les_variables_se_resolvent_aussi_dans_un_objet_et_la_pagination() {
    let db = base();
    let requete =
        "query Q($n: Int!, $k: Int = 1) { person(where: { age_gt: $n }, first: $k) { name } }";
    let resultat = db
        .execute_graphql_with_params(requete, param(Value::Int64(25)))
        .unwrap();
    assert_eq!(resultat.rows, [[Value::from("Ada")]]);
    let resultat = db
        .execute_graphql_with_params(requete, param(Value::Int64(10)))
        .unwrap();
    assert_eq!(resultat.rows.len(), 1);
    let mut parametres = param(Value::Int64(10));
    parametres.insert("k".into(), Value::Int64(2));
    assert_eq!(
        db.execute_graphql_with_params(requete, parametres)
            .unwrap()
            .rows
            .len(),
        2
    );
}

#[test]
fn une_variable_non_declaree_est_refusee() {
    let db = base();
    let erreur = db
        .execute_graphql("{ person(name: $n) { name } }")
        .unwrap_err();
    assert!(erreur.to_string().contains("$n"), "{erreur}");
}

#[test]
fn un_argument_facultatif_absent_ne_doit_pas_deplacer_le_filtre_d_une_mutation() {
    let db = base();
    let lecture = "query Q($n: String) { person(name: $n) { name } }";
    assert_eq!(db.execute_graphql(lecture).unwrap().rows.len(), 2);

    let mutation =
        r#"mutation M($n: String) { updatePerson(name: $n, age: 20, flag: true) { name } }"#;
    let erreur = db.execute_graphql(mutation).unwrap_err();
    assert!(erreur.to_string().contains("$n"), "{erreur}");
    let resultat = db
        .execute_graphql("{ person(flag: true) { name } }")
        .unwrap();
    assert_eq!(resultat.rows.len(), 0);
}

#[test]
fn les_listes_et_les_objets_par_defaut_gardent_leurs_valeurs() {
    let db = base();
    let requete = "query Q($n: [String!]!) { person(name_in: $n) { name } }";
    for valeur in [Value::from(vec!["Bob"]), Value::from("Bob")] {
        let resultat = db
            .execute_graphql_with_params(requete, param(valeur))
            .unwrap();
        assert_eq!(resultat.rows, [[Value::from("Bob")]]);
    }
    let liste = Value::from(vec![Value::Null]);
    assert!(
        db.execute_graphql_with_params(requete, param(liste))
            .is_err()
    );

    let defaut = "query Q($n: Filtre = {age_gt: 25}) { person(where: $n) { name } }";
    assert_eq!(
        db.execute_graphql(defaut).unwrap().rows,
        [[Value::from("Ada")]]
    );
}

#[test]
fn les_variables_ne_peuvent_pas_changer_de_type_ni_etre_declarees_deux_fois() {
    let db = base();
    let requete = "query Q($n: String!) { person(name: $n) { name } }";
    assert!(
        db.execute_graphql_with_params(requete, param(Value::Int64(25)))
            .is_err()
    );
    let doublon = "query Q($n: Int, $n: String) { person(name: $n) { name } }";
    assert!(db.execute_graphql(doublon).is_err());
}

#[test]
fn la_creation_peut_omettre_une_propriete_facultative() {
    let db = base();
    let requete = r#"mutation M($n: Int) { createPerson(name: "Eve", age: $n) { name } }"#;
    assert_eq!(
        db.execute_graphql(requete).unwrap().rows,
        [[Value::from("Eve")]]
    );
}

#[test]
fn une_variable_ne_fait_pas_disparaitre_une_borne_ou_un_filtre() {
    let db = base();
    for argument in ["first", "limit", "skip", "offset", "where", "filter"] {
        let requete =
            format!("query Q($n: String) {{ person(age_gt: 0, {argument}: $n) {{ name }} }}");
        let erreur = db
            .execute_graphql_with_params(&requete, param(Value::from("x")))
            .unwrap_err();
        assert!(erreur.to_string().contains("$n"), "{requete} : {erreur}");
    }
    let requete = "query Q($n: Int = -1) { person(first: $n) { name } }";
    let erreur = db.execute_graphql(requete).unwrap_err();
    assert!(erreur.to_string().contains("$n"), "{erreur}");
    let requete = "query Q($n: Int!) { person(offset: $n) { name } }";
    assert!(
        db.execute_graphql_with_params(requete, param(Value::Int64(-1)))
            .is_err()
    );
}
