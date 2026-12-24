//! obrain#520 (garde) — une mise à jour SPARQL que le moteur ne sait pas cibler est
//! REFUSÉE avant tout effet, et `CLEAR` / `DROP` n'effacent pas malgré un `ROLLBACK`.
//!
//! Deux graphes aux données DIFFÉRENTES : le graphe par défaut porte `s1…s5 age 1…5`, le
//! graphe nommé `<g>` porte les MÊMES sujets avec `age 11…15`. Un redirigement vers le
//! mauvais graphe changerait donc l'un ou l'autre, et chaque test compare le contenu
//! exact des deux, immédiatement et après réouverture indépendante.
#![cfg(all(feature = "sparql", feature = "rdf"))]

use obrain_engine::{Config, GraphModel, ObrainDB};
use std::path::Path;

const P: &str = "http://ex.org/";

fn ouvrir(chemin: &Path) -> ObrainDB {
    ObrainDB::with_config(Config::persistent(chemin).with_graph_model(GraphModel::Rdf))
        .expect("ouverture")
}

fn paires(db: &ObrainDB, predicat: &str, graphe: Option<&str>) -> Vec<String> {
    let motif = format!("?s <{P}{predicat}> ?o");
    let q = match graphe {
        None => format!("SELECT ?s ?o WHERE {{ {motif} }}"),
        Some(g) => format!("SELECT ?s ?o WHERE {{ GRAPH <{P}{g}> {{ {motif} }} }}"),
    };
    let r = db.session().execute_sparql(&q).expect("lecture");
    let mut v: Vec<String> = r
        .rows
        .iter()
        .map(|l| {
            l.iter()
                .map(|x| format!("{x:?}"))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    v.sort();
    v
}

#[derive(Debug, PartialEq, Eq, Clone)]
struct Etat {
    age: Vec<String>,
    age_g: Vec<String>,
    vieux: Vec<String>,
    vieux_g: Vec<String>,
}

fn etat(db: &ObrainDB) -> Etat {
    Etat {
        age: paires(db, "age", None),
        age_g: paires(db, "age", Some("g")),
        vieux: paires(db, "vieux", None),
        vieux_g: paires(db, "vieux", Some("g")),
    }
}

fn vide() -> Vec<String> {
    Vec::new()
}

fn base_a_deux_graphes() -> (tempfile::TempDir, std::path::PathBuf, ObrainDB, Etat) {
    let dir = tempfile::tempdir().expect("tempdir");
    let chemin = dir.path().join("t.obrain");
    let db = ouvrir(&chemin);
    for i in 1..=5 {
        db.session()
            .execute_sparql(&format!("INSERT DATA {{ <{P}s{i}> <{P}age> {i} . }}"))
            .unwrap();
        db.session()
            .execute_sparql(&format!(
                "INSERT DATA {{ GRAPH <{P}g> {{ <{P}s{i}> <{P}age> {} . }} }}",
                10 + i
            ))
            .unwrap();
    }
    let depart = etat(&db);
    assert_eq!(depart.age.len(), 5);
    assert_eq!(depart.age_g.len(), 5);
    assert_ne!(
        depart.age, depart.age_g,
        "les deux graphes doivent différer"
    );
    (dir, chemin, db, depart)
}

/// Refusée avant effet : erreur rendue, états identiques, et après réouverture.
fn refusee(requete: &str, fragment_du_message: &str) {
    let (_dir, chemin, db, depart) = base_a_deux_graphes();
    let err = db
        .session()
        .execute_sparql(requete)
        .expect_err(&format!("`{requete}` devait être refusée"));
    let message = err.to_string();
    assert!(
        message.contains(fragment_du_message),
        "message inattendu pour `{requete}` : {message}"
    );
    assert_eq!(etat(&db), depart, "`{requete}` a modifié l'état");
    db.close().unwrap();
    drop(db);
    assert_eq!(
        etat(&ouvrir(&chemin)),
        depart,
        "`{requete}` : état après réouverture"
    );
}

#[test]
fn with_graphe_est_refuse_avant_tout_effet() {
    refusee(
        &format!("WITH <{P}g> DELETE {{ ?s <{P}age> ?o }} WHERE {{ ?s <{P}age> ?o }}"),
        "WITH",
    );
    refusee(
        &format!("WITH <{P}g> INSERT {{ ?s <{P}vieux> ?o }} WHERE {{ ?s <{P}age> ?o }}"),
        "WITH",
    );
    refusee(
        &format!(
            "WITH <{P}g> DELETE {{ ?s <{P}age> ?o }} INSERT {{ ?s <{P}vieux> ?o }} \
             WHERE {{ ?s <{P}age> ?o }}"
        ),
        "WITH",
    );
}

#[test]
fn using_est_refuse_avant_tout_effet() {
    for requete in [
        format!("DELETE {{ ?s <{P}age> ?o }} USING <{P}g> WHERE {{ ?s <{P}age> ?o }}"),
        format!("DELETE {{ ?s <{P}age> ?o }} USING NAMED <{P}g> WHERE {{ ?s <{P}age> ?o }}"),
        format!("INSERT {{ ?s <{P}vieux> ?o }} USING <{P}g> WHERE {{ ?s <{P}age> ?o }}"),
    ] {
        // Refusée par le moteur (message « USING ») ou par l'analyseur : jamais appliquée.
        let (_dir, chemin, db, depart) = base_a_deux_graphes();
        assert!(db.session().execute_sparql(&requete).is_err(), "{requete}");
        assert_eq!(etat(&db), depart, "{requete}");
        db.close().unwrap();
        drop(db);
        assert_eq!(
            etat(&ouvrir(&chemin)),
            depart,
            "{requete} après réouverture"
        );
    }
}

#[test]
fn graph_variable_dans_un_gabarit_est_refuse_avant_tout_effet() {
    refusee(
        &format!("INSERT {{ GRAPH ?g {{ ?s <{P}vieux> ?o }} }} WHERE {{ ?s <{P}age> ?o }}"),
        "GRAPH ?variable",
    );
    refusee(
        &format!("DELETE {{ GRAPH ?g {{ ?s <{P}age> ?o }} }} WHERE {{ ?s <{P}age> ?o }}"),
        "GRAPH ?variable",
    );
}

#[test]
fn graph_explicite_du_gabarit_n_ecrit_que_dans_ce_graphe() {
    let (_dir, chemin, db, depart) = base_a_deux_graphes();
    db.session()
        .execute_sparql(&format!(
            "INSERT {{ GRAPH <{P}g> {{ ?s <{P}vieux> ?o }} }} WHERE {{ ?s <{P}age> ?o }}"
        ))
        .unwrap();
    let apres = etat(&db);
    assert_eq!(apres.age, depart.age, "défaut intact");
    assert_eq!(apres.age_g, depart.age_g, "valeurs de <g> intactes");
    assert_eq!(apres.vieux, vide(), "rien dans le graphe par défaut");
    // Les liaisons viennent du graphe par défaut (1…5), l'écriture va dans <g>.
    assert_eq!(apres.vieux_g.len(), 5);
    assert!(
        apres.vieux_g.iter().any(|l| l.ends_with("|Int64(1)")),
        "{apres:?}"
    );
    db.close().unwrap();
    drop(db);
    assert_eq!(etat(&ouvrir(&chemin)), apres);
}

// ------------------------------------------------------------ CLEAR / DROP en transaction

fn en_transaction(requete: &str, valider: bool) -> (Etat, Etat, Etat, Result<(), String>) {
    let (_dir, chemin, db, depart) = base_a_deux_graphes();
    let mut resultat = Ok(());
    {
        let mut s = db.session();
        s.begin_transaction().unwrap();
        if let Err(e) = s.execute_sparql(requete) {
            resultat = Err(e.to_string());
        }
        if valider && resultat.is_ok() {
            s.commit().unwrap();
        } else {
            s.rollback().unwrap();
        }
    }
    let memoire = etat(&db);
    db.close().unwrap();
    drop(db);
    (depart, memoire, etat(&ouvrir(&chemin)), resultat)
}

#[test]
fn clear_en_transaction_est_annule_par_rollback_en_memoire_et_apres_reouverture() {
    for requete in ["CLEAR DEFAULT".to_string(), format!("CLEAR GRAPH <{P}g>")] {
        let (depart, memoire, rouvert, resultat) = en_transaction(&requete, false);
        assert_eq!(resultat, Ok(()), "{requete}");
        assert_eq!(memoire, depart, "`{requete}` : mémoire après ROLLBACK");
        assert_eq!(rouvert, depart, "`{requete}` : après réouverture");
    }
}

#[test]
fn clear_valide_ne_vide_que_le_graphe_vise_et_survit_a_la_reouverture() {
    let (depart, memoire, rouvert, resultat) = en_transaction("CLEAR DEFAULT", true);
    assert_eq!(resultat, Ok(()));
    assert_eq!(memoire.age, vide());
    assert_eq!(
        memoire.age_g, depart.age_g,
        "<g> non visé doit rester intact"
    );
    assert_eq!(
        rouvert, memoire,
        "CLEAR DEFAULT validé perdu ou annulé à la réouverture"
    );

    let (depart, memoire, rouvert, resultat) = en_transaction(&format!("CLEAR GRAPH <{P}g>"), true);
    assert_eq!(resultat, Ok(()));
    assert_eq!(memoire.age_g, vide());
    assert_eq!(
        memoire.age, depart.age,
        "le graphe par défaut non visé doit rester intact"
    );
    assert_eq!(rouvert, memoire);
}

#[test]
fn drop_et_clear_all_en_transaction_sont_refuses_avant_effet() {
    for (requete, fragment) in [
        (format!("DROP GRAPH <{P}g>"), "DROP"),
        ("DROP DEFAULT".to_string(), "DROP"),
        ("CLEAR ALL".to_string(), "CLEAR ALL"),
    ] {
        let (depart, memoire, rouvert, resultat) = en_transaction(&requete, true);
        let message =
            resultat.expect_err(&format!("`{requete}` devait être refusé en transaction"));
        assert!(message.contains(fragment), "{requete} : {message}");
        assert_eq!(memoire, depart, "`{requete}` a modifié la mémoire");
        assert_eq!(rouvert, depart, "`{requete}` : après réouverture");
    }
}

#[test]
fn clear_et_drop_hors_transaction_gardent_leur_effet_et_ne_touchent_que_leur_graphe() {
    let (_dir, chemin, db, depart) = base_a_deux_graphes();
    db.session()
        .execute_sparql(&format!("CLEAR GRAPH <{P}g>"))
        .unwrap();
    let apres = etat(&db);
    assert_eq!(apres.age_g, vide());
    assert_eq!(apres.age, depart.age);
    db.close().unwrap();
    drop(db);
    let rouvert = ouvrir(&chemin);
    assert_eq!(etat(&rouvert), apres);
    rouvert.session().execute_sparql("DROP DEFAULT").unwrap();
    assert_eq!(etat(&rouvert).age, vide());
}
