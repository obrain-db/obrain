//! Ce que le guide GQL écrit se joue (obrain#590).
//!
//! Des formes que `docs/gql` donne et qui ne se jouaient pas : une contrainte déclarée par
//! GQL (aucune ne passait, `FOR` étant un mot-clé), `HAVING` écrit après `GROUP BY` et avant
//! `ORDER BY`, `HAVING` sur un agrégat ou sur une clé du groupe (seul le nom d'un agrégat du
//! RETURN était lu), `GROUP BY` sans agrégat (ignoré), et le commentaire `//`.

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn lignes(db: &ObrainDB, requete: &str) -> Vec<Vec<Value>> {
    db.session()
        .execute(requete)
        .unwrap_or_else(|e| panic!("{requete}\n{e}"))
        .rows
}

fn refuse(db: &ObrainDB, requete: &str) -> String {
    match db.session().execute(requete) {
        Err(e) => e.to_string(),
        Ok(rendu) => panic!("{requete}\naccepté : {:?}", rendu.rows),
    }
}

fn texte(valeur: &str) -> Value {
    Value::String(valeur.into())
}

#[test]
fn une_contrainte_d_unicite_declaree_par_gql_est_tenue() {
    let db = ObrainDB::new_in_memory();
    lignes(
        &db,
        "CREATE CONSTRAINT person_email FOR (p:Person) REQUIRE p.email IS UNIQUE",
    );
    lignes(&db, "INSERT (:Person {email: 'a@x.test'})");
    lignes(&db, "INSERT (:Person {email: 'b@x.test'})");
    refuse(&db, "INSERT (:Person {email: 'a@x.test'})");
    // Rien n'a été écrit par l'insertion refusée.
    assert_eq!(
        lignes(&db, "MATCH (p:Person) RETURN count(p)"),
        vec![vec![Value::Int64(2)]]
    );
    // La déclarer deux fois est une erreur, sauf avec `IF NOT EXISTS`, avant ou après le nom.
    refuse(
        &db,
        "CREATE CONSTRAINT person_email FOR (p:Person) REQUIRE p.email IS UNIQUE",
    );
    lignes(
        &db,
        "CREATE CONSTRAINT IF NOT EXISTS person_email FOR (p:Person) REQUIRE p.email IS UNIQUE",
    );
    lignes(
        &db,
        "CREATE CONSTRAINT person_email IF NOT EXISTS FOR (p:Person) REQUIRE p.email IS UNIQUE",
    );
    // Elle se retire par son nom, et l'insertion repasse.
    lignes(&db, "DROP CONSTRAINT person_email");
    lignes(&db, "INSERT (:Person {email: 'a@x.test'})");
    assert_eq!(
        lignes(&db, "MATCH (p:Person) RETURN count(p)"),
        vec![vec![Value::Int64(3)]]
    );
}

#[test]
fn les_autres_natures_aussi_et_sous_les_deux_formes() {
    // Clé composée : le couple est unique, chaque colonne ne l'est pas.
    let db = ObrainDB::new_in_memory();
    lignes(
        &db,
        "CREATE CONSTRAINT person_key FOR (p:Person) REQUIRE (p.first, p.last) IS NODE KEY",
    );
    lignes(&db, "INSERT (:Person {first: 'Alix', last: 'A'})");
    lignes(&db, "INSERT (:Person {first: 'Alix', last: 'B'})");
    refuse(&db, "INSERT (:Person {first: 'Alix', last: 'A'})");

    // Propriété requise, par `IS NOT NULL` puis par `EXISTS`.
    for nature in ["p.name IS NOT NULL", "p.name EXISTS"] {
        let db = ObrainDB::new_in_memory();
        lignes(
            &db,
            &format!("CREATE CONSTRAINT person_name FOR (p:Person) REQUIRE {nature}"),
        );
        lignes(&db, "INSERT (:Person {name: 'Alix'})");
        refuse(&db, "INSERT (:Person {age: 3})");
    }

    // La forme `ON (…)`, et une contrainte sans nom.
    let db = ObrainDB::new_in_memory();
    lignes(&db, "CREATE CONSTRAINT FOR (p:Person) ON (p.email) UNIQUE");
    lignes(&db, "INSERT (:Person {email: 'a@x.test'})");
    refuse(&db, "INSERT (:Person {email: 'a@x.test'})");
}

/// Trois services, de 1, 2 et 3 personnes.
fn services() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    for (service, combien) in [("a", 1), ("b", 2), ("c", 3)] {
        for rang in 0..combien {
            lignes(
                &db,
                &format!(
                    "INSERT (:Person {{dept: '{service}', salary: {}}})",
                    10 * (rang + 1)
                ),
            );
        }
    }
    db
}

#[test]
fn having_filtre_les_groupes_avant_le_tri_et_la_limite() {
    let db = services();
    let attendu = vec![
        vec![texte("c"), Value::Int64(3)],
        vec![texte("b"), Value::Int64(2)],
    ];
    // À la place de SQL, comme l'écrit le guide.
    assert_eq!(
        lignes(
            &db,
            "MATCH (p:Person) RETURN p.dept, count(p) AS n GROUP BY p.dept HAVING n > 1 ORDER BY n DESC"
        ),
        attendu
    );
    // En fin de requête, la place acceptée jusque-là : même résultat.
    assert_eq!(
        lignes(
            &db,
            "MATCH (p:Person) RETURN p.dept, count(p) AS n GROUP BY p.dept ORDER BY n DESC HAVING n > 1"
        ),
        attendu
    );
    // La limite compte les groupes gardés, pas ceux d'avant le filtre : le premier par ordre
    // croissant, parmi ceux de plus d'une personne, est `b`.
    for requete in [
        "MATCH (p:Person) RETURN p.dept, count(p) AS n GROUP BY p.dept HAVING n > 1 ORDER BY n LIMIT 1",
        "MATCH (p:Person) RETURN p.dept, count(p) AS n GROUP BY p.dept ORDER BY n LIMIT 1 HAVING n > 1",
        "MATCH (p:Person) RETURN p.dept, count(p) AS n GROUP BY p.dept HAVING count(p) > 1 ORDER BY n LIMIT 1",
    ] {
        assert_eq!(
            lignes(&db, requete),
            vec![vec![texte("b"), Value::Int64(2)]],
            "{requete}"
        );
    }
    // L'exemple du guide, avec une moyenne.
    assert_eq!(
        lignes(
            &db,
            "MATCH (p:Person)
             RETURN p.dept, avg(p.salary) AS avg_salary, count(p) AS headcount
             GROUP BY p.dept
             HAVING avg(p.salary) > 12
             ORDER BY avg_salary DESC"
        ),
        vec![
            vec![texte("c"), Value::Float64(20.0), Value::Int64(3)],
            vec![texte("b"), Value::Float64(15.0), Value::Int64(2)],
        ]
    );
    assert!(
        refuse(
            &db,
            "MATCH (p:Person) RETURN p.dept, count(p) AS n GROUP BY p.dept HAVING n > 1 ORDER BY n HAVING n > 2"
        )
        .contains("HAVING is written twice")
    );
}

#[test]
fn deux_barres_ouvrent_un_commentaire() {
    let db = services();
    assert_eq!(
        lignes(
            &db,
            "// combien de personnes\nMATCH (p:Person) // toutes\nRETURN count(p) // un nombre"
        ),
        vec![vec![Value::Int64(6)]]
    );
    // Dans un texte, deux barres restent deux barres.
    assert_eq!(
        lignes(&db, "RETURN 'http://exemple.test' AS adresse // la même"),
        vec![vec![texte("http://exemple.test")]]
    );
}

/// Les services et leur effectif, triés.
fn effectifs(db: &ObrainDB, requete: &str) -> Vec<(String, i64)> {
    let mut rendu: Vec<(String, i64)> = lignes(db, requete)
        .into_iter()
        .map(|ligne| match ligne.as_slice() {
            [Value::String(service), Value::Int64(n)] => (service.to_string(), *n),
            autre => panic!("{requete}\n{autre:?}"),
        })
        .collect();
    rendu.sort();
    rendu
}

/// La condition d'un `HAVING` lit un agrégat qu'elle écrit elle-même, une clé du groupe par
/// son expression, ou par le nom que le RETURN lui donne. Seul le nom d'un agrégat du RETURN
/// passait : un agrégat rendait « fonction inconnue : count », une clé ne rendait aucune ligne.
#[test]
fn having_lit_un_agregat_ou_une_cle_du_groupe() {
    let db = services();
    let b_et_c = vec![("b".to_string(), 2), ("c".to_string(), 3)];
    for requete in [
        // Les deux exemples du guide.
        "MATCH (p:Person) RETURN p.dept, count(p) AS n GROUP BY p.dept HAVING count(p) > 1",
        "MATCH (p:Person) RETURN p.dept, count(p) AS n GROUP BY p.dept HAVING avg(p.salary) > 12",
        // Un agrégat que le RETURN n'écrit pas, et un calcul sur deux agrégats.
        "MATCH (p:Person) RETURN p.dept, count(p) AS n HAVING max(p.salary) >= 20",
        "MATCH (p:Person) RETURN p.dept, count(p) AS n HAVING sum(p.salary) / count(p) > 12",
        // Une clé du groupe, par son expression puis par son nom.
        "MATCH (p:Person) RETURN p.dept, count(p) AS n GROUP BY p.dept HAVING p.dept <> 'a'",
        "MATCH (p:Person) RETURN p.dept AS d, count(p) AS n GROUP BY p.dept HAVING d <> 'a'",
        "MATCH (p:Person) RETURN p.dept AS d, count(p) AS n HAVING d <> 'a' AND count(p) > 0",
        // Une clé calculée.
        "MATCH (p:Person) RETURN lower(p.dept) AS d, count(p) AS n HAVING lower(p.dept) <> 'a'",
    ] {
        assert_eq!(effectifs(&db, requete), b_et_c, "{requete}");
    }
    // L'agrégat du `HAVING` n'est pas rendu : les colonnes sont celles du RETURN.
    for (requete, colonnes) in [
        (
            "MATCH (p:Person) RETURN p.dept, count(p) AS n GROUP BY p.dept HAVING max(p.salary) > 0",
            2,
        ),
        (
            "MATCH (p:Person) RETURN count(p) HAVING max(p.salary) > 0",
            1,
        ),
        (
            "MATCH (p:Person) RETURN count(p), sum(p.salary) HAVING count(p) > 5",
            2,
        ),
    ] {
        let rendu = db.session().execute(requete).unwrap();
        assert_eq!(
            rendu.columns.len(),
            colonnes,
            "{requete}\n{:?}",
            rendu.columns
        );
        assert!(
            rendu.columns.iter().all(|c| !c.contains("_having")),
            "{requete}\n{:?}",
            rendu.columns
        );
        assert!(!rendu.rows.is_empty(), "{requete}");
    }
    // Sans groupe : un seul, que la condition garde ou non.
    assert_eq!(
        lignes(&db, "MATCH (p:Person) RETURN count(p) HAVING count(p) > 5"),
        vec![vec![Value::Int64(6)]]
    );
    assert_eq!(
        lignes(&db, "MATCH (p:Person) RETURN count(p) HAVING count(p) > 6"),
        Vec::<Vec<Value>>::new()
    );
    // Un agrégat écrit dans un `CASE` se lit aussi (obrain#589).
    assert_eq!(
        effectifs(
            &db,
            "MATCH (p:Person) RETURN p.dept, count(p) AS n HAVING CASE WHEN count(p) > 1 THEN true ELSE false END"
        ),
        b_et_c
    );
    // Ce qui ne se lit pas est refusé en le disant.
    assert!(
        refuse(&db, "MATCH (p:Person) RETURN * HAVING count(p) > 1")
            .contains("need named RETURN items")
    );
}

/// `GROUP BY` et `HAVING` valent sans agrégat dans le RETURN : ils étaient ignorés sans un mot,
/// et la requête rendait une ligne par personne.
#[test]
fn group_by_et_having_valent_sans_agregat() {
    let db = services();
    let un_par_service = |requete: &str| {
        let mut rendu = lignes(&db, requete);
        rendu.sort_by_key(|ligne| format!("{ligne:?}"));
        rendu
    };
    assert_eq!(
        un_par_service("MATCH (p:Person) RETURN p.dept GROUP BY p.dept"),
        vec![vec![texte("a")], vec![texte("b")], vec![texte("c")]]
    );
    assert_eq!(
        un_par_service("MATCH (p:Person) RETURN p.dept AS d GROUP BY p.dept HAVING count(p) > 1"),
        vec![vec![texte("b")], vec![texte("c")]]
    );
    assert_eq!(
        un_par_service("MATCH (p:Person) RETURN p.dept AS d HAVING d = 'a'"),
        vec![vec![texte("a")]]
    );
    // Le tri et la limite s'appliquent aux groupes.
    assert_eq!(
        lignes(
            &db,
            "MATCH (p:Person) RETURN p.dept AS d GROUP BY p.dept ORDER BY d DESC LIMIT 2"
        ),
        vec![vec![texte("c")], vec![texte("b")]]
    );
    // Sans `GROUP BY` ni `HAVING`, rien ne change : une ligne par personne.
    assert_eq!(lignes(&db, "MATCH (p:Person) RETURN p.dept").len(), 6);
}
