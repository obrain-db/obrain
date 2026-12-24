//! `gauche NEXT droite` de GQL (obrain#601) : les lignes de gauche sont l'entrée de la
//! droite, ses colonnes y sont liées, et le résultat est celui de la droite seule.
//!
//! La droite était traduite seule, puis croisée avec la gauche. L'exemple de
//! `docs/gql/basic-queries.md` rendait un produit cartésien, et
//! `… RETURN a NEXT DETACH DELETE a` supprimait tous les nœuds de la base.

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// Alix (50 ans) connaît Gus (30) et Vincent (20) ; Mia (40) n'est connue de personne.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute(
            "CREATE (a:Person {name: 'Alix', age: 50}), (b:Person {name: 'Gus', age: 30}), \
             (c:Person {name: 'Vincent', age: 20}), (d:Person {name: 'Mia', age: 40}), \
             (a)-[:KNOWS]->(b), (a)-[:KNOWS]->(c)",
        )
        .unwrap();
    db
}

/// Les colonnes, et les lignes triées.
fn jouer(db: &ObrainDB, requete: &str) -> (Vec<String>, Vec<Vec<Value>>) {
    let rendu = db
        .session()
        .execute(requete)
        .unwrap_or_else(|e| panic!("{requete}\n{e}"));
    let mut lignes = rendu.rows;
    lignes.sort_by_key(|l| format!("{l:?}"));
    (rendu.columns, lignes)
}

fn lignes(db: &ObrainDB, requete: &str) -> Vec<Vec<Value>> {
    jouer(db, requete).1
}

fn un(db: &ObrainDB, requete: &str) -> i64 {
    match lignes(db, requete).as_slice() {
        [ligne] => match ligne.as_slice() {
            [Value::Int64(n)] => *n,
            autre => panic!("{requete}\n{autre:?}"),
        },
        autre => panic!("{requete}\n{autre:?}"),
    }
}

fn t(texte: &str) -> Value {
    Value::String(texte.into())
}

fn e(entier: i64) -> Value {
    Value::Int64(entier)
}

const AMIS: &str = "MATCH (p:Person {name: 'Alix'})-[:KNOWS]->(friend)";

#[test]
fn l_exemple_du_guide_rend_l_ami_de_plus_de_25_ans() {
    let db = base();
    let (colonnes, rendues) = jouer(
        &db,
        &format!(
            "{AMIS} RETURN friend NEXT MATCH (friend) WHERE friend.age > 25 \
             RETURN friend.name, friend.age"
        ),
    );
    assert_eq!(colonnes, ["friend.name", "friend.age"]);
    assert_eq!(rendues, [[t("Gus"), e(30)]]);
}

#[test]
fn ce_que_rend_la_gauche_est_lie_a_droite() {
    let db = base();
    for (requete, attendu) in [
        // Une valeur sous son alias, rendue telle quelle puis comparée.
        (
            format!("{AMIS} RETURN friend.name AS nom NEXT RETURN nom"),
            vec![vec![t("Gus")], vec![t("Vincent")]],
        ),
        (
            format!(
                "{AMIS} RETURN friend.name AS nom \
                 NEXT MATCH (q:Person) WHERE q.name = nom RETURN q.age"
            ),
            vec![vec![e(20)], vec![e(30)]],
        ),
        // Un nœud, d'où part le motif de droite ; sous un autre nom ; avec `RETURN *`.
        (
            "MATCH (a:Person {name: 'Alix'}) RETURN a \
             NEXT MATCH (a)-[:KNOWS]->(b) RETURN a.name, b.name"
                .to_string(),
            vec![vec![t("Alix"), t("Gus")], vec![t("Alix"), t("Vincent")]],
        ),
        (
            "MATCH (a:Person {name: 'Alix'}) RETURN a AS z \
             NEXT MATCH (z)-[:KNOWS]->(b) RETURN b.name"
                .to_string(),
            vec![vec![t("Gus")], vec![t("Vincent")]],
        ),
        (
            "MATCH (a:Person {name: 'Alix'}) RETURN * \
             NEXT MATCH (a)-[:KNOWS]->(b) RETURN b.name"
                .to_string(),
            vec![vec![t("Gus")], vec![t("Vincent")]],
        ),
        // Une relation.
        (
            "MATCH (:Person {name: 'Alix'})-[r:KNOWS]->(b) RETURN r, b \
             NEXT RETURN type(r) AS type, b.name AS nom"
                .to_string(),
            vec![vec![t("KNOWS"), t("Gus")], vec![t("KNOWS"), t("Vincent")]],
        ),
        // Un agrégat, un DISTINCT, un tri borné : la droite part de ce qu'ils rendent.
        (
            "MATCH (a:Person) RETURN count(a) AS n NEXT RETURN n + 1 AS m".to_string(),
            vec![vec![e(5)]],
        ),
        (
            "MATCH (a:Person) RETURN DISTINCT a.age > 25 AS vieux \
             NEXT RETURN count(*) AS groupes"
                .to_string(),
            vec![vec![e(2)]],
        ),
        (
            "MATCH (a:Person) RETURN a ORDER BY a.age DESC LIMIT 1 \
             NEXT MATCH (a)-[:KNOWS]->(b) RETURN b.name"
                .to_string(),
            vec![vec![t("Gus")], vec![t("Vincent")]],
        ),
        // Un agrégat à droite, groupé par un nœud venu de gauche.
        (
            "MATCH (a:Person) RETURN a \
             NEXT MATCH (a)-[:KNOWS]->(b) RETURN a.name, count(b) AS n"
                .to_string(),
            vec![vec![t("Alix"), e(2)]],
        ),
        // Un OPTIONAL MATCH à droite garde la ligne de gauche.
        (
            "MATCH (a:Person {name: 'Mia'}) RETURN a \
             NEXT OPTIONAL MATCH (a)-[:KNOWS]->(b) RETURN a.name, b"
                .to_string(),
            vec![vec![t("Mia"), Value::Null]],
        ),
        // Un sous-plan corrélé à droite.
        (
            "MATCH (a:Person {name: 'Alix'}) RETURN a \
             NEXT CALL { WITH a MATCH (a)-[:KNOWS]->(b) RETURN count(b) AS n } \
             RETURN a.name, n"
                .to_string(),
            vec![vec![t("Alix"), e(2)]],
        ),
    ] {
        assert_eq!(lignes(&db, &requete), attendu, "{requete}");
    }
    // Un tri à droite sur une colonne de gauche.
    let rendu = db
        .session()
        .execute("MATCH (a:Person) RETURN a.age AS x NEXT RETURN x ORDER BY x DESC")
        .unwrap();
    assert_eq!(rendu.rows, [[e(50)], [e(40)], [e(30)], [e(20)]]);
}

#[test]
fn le_resultat_est_celui_de_la_droite_seule() {
    let db = base();
    // Ni les colonnes de gauche, ni ses lignes croisées avec celles de droite.
    let (colonnes, rendues) = jouer(&db, "RETURN 1 AS x NEXT RETURN 2 AS y");
    assert_eq!(
        (colonnes, rendues),
        (vec!["y".to_string()], vec![vec![e(2)]])
    );
    let (colonnes, rendues) = jouer(
        &db,
        "MATCH (a:Person) RETURN a NEXT MATCH (b:Person {name: 'Mia'}) RETURN b.age",
    );
    assert_eq!(colonnes, ["b.age"]);
    // Une ligne par ligne de gauche : la droite ne lit rien de la gauche, elle n'en est pas
    // moins jouée pour chacune.
    assert_eq!(rendues, vec![vec![e(40)]; 4]);
}

#[test]
fn ce_que_la_gauche_ne_rend_pas_n_est_plus_visible() {
    let db = base();
    let refus = db
        .session()
        .execute("MATCH (a:Person)-[:KNOWS]->(b) RETURN a NEXT RETURN b.name");
    assert!(refus.is_err(), "{refus:?}");
}

#[test]
fn trois_requetes_a_la_suite() {
    let db = base();
    assert_eq!(
        lignes(
            &db,
            "MATCH (a:Person {name: 'Alix'}) RETURN a \
             NEXT MATCH (a)-[:KNOWS]->(b) RETURN a, b \
             NEXT MATCH (b) WHERE b.age < 25 RETURN a.name, b.name"
        ),
        [[t("Alix"), t("Vincent")]]
    );
    // Chaque NEXT vaut le WITH qui porterait les mêmes colonnes.
    assert_eq!(
        lignes(
            &db,
            "MATCH (a:Person)-[:KNOWS]->(b) RETURN a, b.age AS age \
             NEXT MATCH (a)-[:KNOWS]->(c) WHERE c.age <> age RETURN a.name, age, c.name"
        ),
        lignes(
            &db,
            "MATCH (a:Person)-[:KNOWS]->(b) WITH a, b.age AS age \
             MATCH (a)-[:KNOWS]->(c) WHERE c.age <> age RETURN a.name, age, c.name"
        )
    );
}

#[test]
fn un_delete_apres_next_ne_supprime_que_ce_que_la_gauche_designe() {
    let db = base();
    db.session()
        .execute("MATCH (a:Person {name: 'Vincent'}) RETURN a NEXT DETACH DELETE a")
        .unwrap();
    assert_eq!(
        lignes(&db, "MATCH (n:Person) RETURN n.name"),
        [[t("Alix")], [t("Gus")], [t("Mia")]]
    );
    assert_eq!(un(&db, "MATCH ()-[r:KNOWS]->() RETURN count(r)"), 1);

    // Une relation : ses extrémités restent.
    db.session()
        .execute("MATCH ()-[r:KNOWS]->() RETURN r NEXT DELETE r")
        .unwrap();
    assert_eq!(un(&db, "MATCH ()-[r]->() RETURN count(r)"), 0);
    assert_eq!(un(&db, "MATCH (n) RETURN count(n)"), 3);

    // Aucune ligne à gauche : rien n'est supprimé.
    db.session()
        .execute("MATCH (a:Person {name: 'Personne'}) RETURN a NEXT DETACH DELETE a")
        .unwrap();
    assert_eq!(un(&db, "MATCH (n) RETURN count(n)"), 3);
}

#[test]
fn next_refuse_de_supprimer_une_cible_ambigue() {
    let db = base();
    let refus = db
        .session()
        .execute(&format!(
            "{AMIS} RETURN id(friend) AS x, p AS x NEXT DETACH DELETE x"
        ))
        .unwrap_err();
    assert!(
        refus.to_string().contains("Ambiguous variable 'x'"),
        "{refus}"
    );
    assert_eq!(
        lignes(&db, "MATCH (n:Person) RETURN n.name"),
        [[t("Alix")], [t("Gus")], [t("Mia")], [t("Vincent")]]
    );
    assert_eq!(un(&db, "MATCH ()-[r:KNOWS]->() RETURN count(r)"), 2);
}

#[test]
fn un_insert_apres_next_s_attache_aux_noeuds_de_gauche() {
    let db = base();
    // Seul : une fois par ligne de gauche, attaché au nœud de la ligne.
    db.session()
        .execute(&format!(
            "{AMIS} RETURN friend NEXT INSERT (friend)-[:VU]->(:Marque {{n: 1}})"
        ))
        .unwrap();
    assert_eq!(
        lignes(&db, "MATCH (p:Person)-[:VU]->(:Marque) RETURN p.name"),
        [[t("Gus")], [t("Vincent")]]
    );
    assert_eq!(un(&db, "MATCH (m:Marque) RETURN count(m)"), 2);
    // Suivi d'un RETURN.
    assert_eq!(
        lignes(
            &db,
            "MATCH (a:Person {name: 'Mia'}) RETURN a \
             NEXT INSERT (a)-[:VU]->(m:Marque {n: 2}) RETURN a.name, m.n"
        ),
        [[t("Mia"), e(2)]]
    );
    assert_eq!(un(&db, "MATCH (n:Person) RETURN count(n)"), 4);
}

#[test]
fn next_devant_ce_qu_il_ne_sait_pas_alimenter_est_refuse_sans_effet() {
    let db = base();
    let refus = db
        .session()
        .execute("MATCH (a:Person) RETURN a NEXT CALL db.labels() YIELD label RETURN label")
        .unwrap_err()
        .to_string();
    assert!(refus.contains("NEXT"), "{refus}");
    assert_eq!(un(&db, "MATCH (n) RETURN count(n)"), 4);
}
