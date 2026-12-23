//! obrain#520 — `INSERT/DELETE … WHERE`, `COPY`, `MOVE` et `ADD` SPARQL : leurs effets
//! survivent à la réouverture, un `ROLLBACK` les annule, et un `SILENT` sur une source
//! absente ne vide rien.
//!
//! Chaque cas ouvre une base RDF persistante TEMPORAIRE neuve, pose cinq sujets
//! `<s1…s5> <age> 1…5`, exécute la mise à jour, relit le CONTENU (sujets et valeurs, pas
//! seulement un nombre), ferme, rouvre de façon indépendante et relit.
#![cfg(all(feature = "sparql", feature = "rdf"))]

use obrain_engine::{Config, GraphModel, ObrainDB};
use std::path::Path;

const P: &str = "http://ex.org/";

fn ouvrir(chemin: &Path) -> ObrainDB {
    ObrainDB::with_config(Config::persistent(chemin).with_graph_model(GraphModel::Rdf))
        .expect("ouverture")
}

/// Les paires (sujet, valeur) d'un prédicat dans le graphe par défaut (`None`) ou nommé,
/// triées, sous forme de texte.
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
        .map(|ligne| {
            ligne
                .iter()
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
    vieux: Vec<String>,
    age_g: Vec<String>,
    vieux_g: Vec<String>,
}

fn etat(db: &ObrainDB) -> Etat {
    Etat {
        age: paires(db, "age", None),
        vieux: paires(db, "vieux", None),
        age_g: paires(db, "age", Some("g")),
        vieux_g: paires(db, "vieux", Some("g")),
    }
}

fn vide() -> Vec<String> {
    Vec::new()
}

fn semer(db: &ObrainDB) {
    for i in 1..=5 {
        db.session()
            .execute_sparql(&format!("INSERT DATA {{ <{P}s{i}> <{P}age> {i} . }}"))
            .expect("semis");
    }
}

fn base_neuve() -> (tempfile::TempDir, std::path::PathBuf, ObrainDB, Etat) {
    let dir = tempfile::tempdir().expect("tempdir");
    let chemin = dir.path().join("t.obrain");
    let db = ouvrir(&chemin);
    semer(&db);
    let depart = etat(&db);
    assert_eq!(depart.age.len(), 5);
    (dir, chemin, db, depart)
}

/// Exécute `requetes`, relit, ferme, rouvre, relit : les deux états doivent être égaux.
fn apres_reouverture(requetes: &[String]) -> (Etat, Etat, Etat) {
    let (_dir, chemin, db, depart) = base_neuve();
    for q in requetes {
        db.session()
            .execute_sparql(q)
            .unwrap_or_else(|e| panic!("{q} -> {e}"));
    }
    let immediat = etat(&db);
    db.close().expect("fermeture");
    drop(db);
    let rouvert = etat(&ouvrir(&chemin));
    (depart, immediat, rouvert)
}

fn w() -> String {
    format!("WHERE {{ ?s <{P}age> ?o }}")
}

#[test]
fn insert_where_survit_a_la_reouverture() {
    let (depart, immediat, rouvert) =
        apres_reouverture(&[format!("INSERT {{ ?s <{P}vieux> ?o }} {}", w())]);
    assert_eq!(immediat.age, depart.age);
    assert_eq!(immediat.vieux.len(), 5, "contenu immédiat : {immediat:?}");
    assert_eq!(rouvert, immediat, "INSERT … WHERE perdu à la réouverture");
}

#[test]
fn delete_insert_where_survit_a_la_reouverture() {
    let (_, immediat, rouvert) = apres_reouverture(&[format!(
        "DELETE {{ ?s <{P}age> ?o }} INSERT {{ ?s <{P}vieux> ?o }} {}",
        w()
    )]);
    assert_eq!(immediat.age, vide());
    assert_eq!(immediat.vieux.len(), 5);
    assert_eq!(
        rouvert, immediat,
        "DELETE/INSERT … WHERE annulé à la réouverture"
    );
}

#[test]
fn delete_where_survit_a_la_reouverture() {
    let (_, immediat, rouvert) = apres_reouverture(&[format!("DELETE WHERE {{ ?s <{P}age> ?o }}")]);
    assert_eq!(immediat.age, vide());
    assert_eq!(rouvert, immediat);
}

#[test]
fn insert_where_filtre_ne_persiste_que_les_lignes_retenues() {
    let (_, immediat, rouvert) = apres_reouverture(&[format!(
        "INSERT {{ ?s <{P}vieux> ?o }} WHERE {{ ?s <{P}age> ?o . FILTER(?o > 3) }}"
    )]);
    assert_eq!(immediat.vieux.len(), 2, "lignes retenues : {immediat:?}");
    assert_eq!(rouvert, immediat);
}

#[test]
fn copy_survit_a_la_reouverture() {
    let (depart, immediat, rouvert) = apres_reouverture(&[format!("COPY DEFAULT TO <{P}g>")]);
    assert_eq!(immediat.age, depart.age);
    assert_eq!(immediat.age_g, depart.age, "contenu copié : {immediat:?}");
    assert_eq!(rouvert, immediat, "COPY perdu à la réouverture");
}

#[test]
fn add_survit_a_la_reouverture() {
    let (depart, immediat, rouvert) = apres_reouverture(&[format!("ADD DEFAULT TO <{P}g>")]);
    assert_eq!(immediat.age_g, depart.age);
    assert_eq!(rouvert, immediat, "ADD perdu à la réouverture");
}

#[test]
fn move_survit_a_la_reouverture() {
    let (depart, immediat, rouvert) = apres_reouverture(&[format!("MOVE DEFAULT TO <{P}g>")]);
    assert_eq!(immediat.age, vide());
    assert_eq!(immediat.age_g, depart.age);
    assert_eq!(rouvert, immediat, "MOVE annulé à la réouverture");
}

#[test]
fn move_depuis_un_graphe_nomme_le_fait_disparaitre_apres_reouverture() {
    let (_dir, chemin, db, depart) = base_neuve();
    db.session()
        .execute_sparql(&format!("COPY DEFAULT TO <{P}g>"))
        .unwrap();
    db.session()
        .execute_sparql(&format!("MOVE <{P}g> TO <{P}h>"))
        .unwrap();
    let lire_h = |db: &ObrainDB| paires(db, "age", Some("h"));
    assert_eq!(lire_h(&db), depart.age);
    assert_eq!(paires(&db, "age", Some("g")), vide());
    db.close().unwrap();
    drop(db);
    let db = ouvrir(&chemin);
    assert_eq!(lire_h(&db), depart.age);
    assert_eq!(paires(&db, "age", Some("g")), vide(), "source non retirée");
    assert_eq!(paires(&db, "age", None), depart.age);
}

#[test]
fn le_graphe_du_gabarit_est_celui_ou_l_on_ecrit() {
    let (_, immediat, rouvert) = apres_reouverture(&[format!(
        "INSERT {{ GRAPH <{P}g> {{ ?s <{P}vieux> ?o }} }} {}",
        w()
    )]);
    assert_eq!(immediat.vieux_g.len(), 5, "écrit dans <g> : {immediat:?}");
    assert_eq!(immediat.vieux, vide(), "rien dans le graphe par défaut");
    assert_eq!(rouvert, immediat);
}

// ---------------------------------------------------------------- SILENT, source absente

#[test]
fn silent_sur_source_absente_ne_vide_pas_la_destination() {
    for requete in [
        format!("COPY SILENT <{P}absent> TO <{P}g>"),
        format!("MOVE SILENT <{P}absent> TO <{P}g>"),
        format!("ADD SILENT <{P}absent> TO <{P}g>"),
        format!("COPY SILENT <{P}absent> TO DEFAULT"),
        format!("MOVE SILENT <{P}absent> TO DEFAULT"),
    ] {
        let (_dir, chemin, db, depart) = base_neuve();
        // Destination NON vide : le graphe nommé <g> reçoit une copie.
        db.session()
            .execute_sparql(&format!("COPY DEFAULT TO <{P}g>"))
            .unwrap();
        let avant = etat(&db);
        db.session().execute_sparql(&requete).expect(&requete);
        assert_eq!(etat(&db), avant, "{requete} a modifié l'état");
        db.close().unwrap();
        drop(db);
        let rouvert = etat(&ouvrir(&chemin));
        assert_eq!(
            rouvert, avant,
            "{requete} : destination vidée après réouverture"
        );
        assert_eq!(rouvert.age, depart.age);
    }
}

#[test]
fn sans_silent_une_source_absente_est_une_erreur_sans_effet() {
    let (_dir, chemin, db, _) = base_neuve();
    db.session()
        .execute_sparql(&format!("COPY DEFAULT TO <{P}g>"))
        .unwrap();
    let avant = etat(&db);
    for requete in [
        format!("COPY <{P}absent> TO <{P}g>"),
        format!("MOVE <{P}absent> TO <{P}g>"),
        format!("ADD <{P}absent> TO <{P}g>"),
    ] {
        assert!(db.session().execute_sparql(&requete).is_err(), "{requete}");
    }
    assert_eq!(etat(&db), avant);
    db.close().unwrap();
    drop(db);
    assert_eq!(etat(&ouvrir(&chemin)), avant);
}

#[test]
fn source_egale_destination_ne_change_rien_apres_reouverture() {
    for requete in [
        "COPY DEFAULT TO DEFAULT".to_string(),
        "MOVE DEFAULT TO DEFAULT".to_string(),
        "ADD DEFAULT TO DEFAULT".to_string(),
        format!("COPY <{P}g> TO <{P}g>"),
        format!("MOVE <{P}g> TO <{P}g>"),
    ] {
        let (_dir, chemin, db, _) = base_neuve();
        db.session()
            .execute_sparql(&format!("COPY DEFAULT TO <{P}g>"))
            .unwrap();
        let avant = etat(&db);
        db.session().execute_sparql(&requete).expect(&requete);
        assert_eq!(etat(&db), avant, "{requete}");
        db.close().unwrap();
        drop(db);
        assert_eq!(etat(&ouvrir(&chemin)), avant, "{requete} après réouverture");
    }
}

// ---------------------------------------------------------------- transactions

fn en_transaction(requetes: &[String], valider: bool) -> (Etat, Etat, Etat, Etat) {
    let (_dir, chemin, db, depart) = base_neuve();
    {
        let mut s = db.session();
        s.begin_transaction().unwrap();
        for q in requetes {
            s.execute_sparql(q).unwrap_or_else(|e| panic!("{q} -> {e}"));
        }
        if valider {
            s.commit().unwrap();
        } else {
            s.rollback().unwrap();
        }
    }
    let memoire = etat(&db);
    db.close().unwrap();
    drop(db);
    let rouvert = etat(&ouvrir(&chemin));
    (depart.clone(), depart, memoire, rouvert)
}

#[test]
fn rollback_annule_les_mises_a_jour_par_motif_et_les_graphes_en_memoire_et_apres_reouverture() {
    for requete in [
        format!("INSERT {{ ?s <{P}vieux> ?o }} {}", w()),
        format!(
            "DELETE {{ ?s <{P}age> ?o }} INSERT {{ ?s <{P}vieux> ?o }} {}",
            w()
        ),
        format!("DELETE WHERE {{ ?s <{P}age> ?o }}"),
        format!("COPY DEFAULT TO <{P}g>"),
        format!("ADD DEFAULT TO <{P}g>"),
        format!("MOVE DEFAULT TO <{P}g>"),
        format!("INSERT {{ GRAPH <{P}g> {{ ?s <{P}vieux> ?o }} }} {}", w()),
    ] {
        let (_, depart, memoire, rouvert) = en_transaction(std::slice::from_ref(&requete), false);
        assert_eq!(memoire, depart, "ROLLBACK de `{requete}` : état en mémoire");
        assert_eq!(
            rouvert, depart,
            "ROLLBACK de `{requete}` : après réouverture"
        );
    }
}

#[test]
fn commit_rend_durables_les_mises_a_jour_par_motif_et_les_graphes() {
    let cas: Vec<(String, Box<dyn Fn(&Etat, &Etat)>)> = vec![
        (
            format!("INSERT {{ ?s <{P}vieux> ?o }} {}", w()),
            Box::new(|_d, e| assert_eq!(e.vieux.len(), 5)),
        ),
        (
            format!(
                "DELETE {{ ?s <{P}age> ?o }} INSERT {{ ?s <{P}vieux> ?o }} {}",
                w()
            ),
            Box::new(|_d, e| {
                assert_eq!(e.age, vide());
                assert_eq!(e.vieux.len(), 5);
            }),
        ),
        (
            format!("DELETE WHERE {{ ?s <{P}age> ?o }}"),
            Box::new(|_d, e| assert_eq!(e.age, vide())),
        ),
        (
            format!("COPY DEFAULT TO <{P}g>"),
            Box::new(|d, e| assert_eq!(e.age_g, d.age)),
        ),
        (
            format!("ADD DEFAULT TO <{P}g>"),
            Box::new(|d, e| assert_eq!(e.age_g, d.age)),
        ),
        (
            format!("MOVE DEFAULT TO <{P}g>"),
            Box::new(|d, e| {
                assert_eq!(e.age, vide());
                assert_eq!(e.age_g, d.age);
            }),
        ),
    ];
    for (requete, verifier) in cas {
        let (depart, _, memoire, rouvert) = en_transaction(std::slice::from_ref(&requete), true);
        verifier(&depart, &memoire);
        assert_eq!(
            rouvert, memoire,
            "COMMIT de `{requete}` perdu à la réouverture"
        );
    }
}

#[test]
fn copy_est_refuse_si_la_source_ou_la_destination_a_des_operations_en_attente() {
    let (_dir, chemin, db, depart) = base_neuve();
    {
        let mut s = db.session();
        s.begin_transaction().unwrap();
        s.execute_sparql(&format!("INSERT DATA {{ <{P}s9> <{P}age> 9 . }}"))
            .unwrap();
        for requete in [
            format!("COPY DEFAULT TO <{P}g>"),
            format!("MOVE DEFAULT TO <{P}g>"),
            format!("ADD DEFAULT TO <{P}g>"),
        ] {
            assert!(
                s.execute_sparql(&requete).is_err(),
                "`{requete}` devait être refusé : la source a des opérations en attente"
            );
        }
        s.rollback().unwrap();
    }
    assert_eq!(
        etat(&db),
        Etat {
            vieux: vec![],
            age_g: vec![],
            vieux_g: vec![],
            ..etat(&db)
        }
    );
    assert_eq!(etat(&db).age, depart.age);
    db.close().unwrap();
    drop(db);
    assert_eq!(etat(&ouvrir(&chemin)), depart);
}

/// `COPY`, `MOVE` et `ADD` refusent aussi quand c'est un graphe NOMMÉ, source ou
/// destination, qui a des opérations en attente. Le refus ne change rien : après
/// `ROLLBACK` et réouverture, le contenu est celui du départ.
#[test]
fn copy_est_refuse_si_un_graphe_nomme_a_des_operations_en_attente() {
    let (_dir, chemin, db, _) = base_neuve();
    db.session()
        .execute_sparql(&format!(
            "INSERT DATA {{ GRAPH <{P}g> {{ <{P}n1> <{P}age> 7 . }} }}"
        ))
        .unwrap();
    let depart = etat(&db);
    {
        let mut s = db.session();
        s.begin_transaction().unwrap();
        s.execute_sparql(&format!(
            "INSERT DATA {{ GRAPH <{P}g> {{ <{P}n2> <{P}age> 8 . }} }}"
        ))
        .unwrap();
        for requete in [
            format!("COPY <{P}g> TO DEFAULT"),
            format!("MOVE <{P}g> TO DEFAULT"),
            format!("ADD <{P}g> TO DEFAULT"),
            format!("COPY DEFAULT TO <{P}g>"),
            format!("ADD DEFAULT TO <{P}g>"),
        ] {
            assert!(
                s.execute_sparql(&requete).is_err(),
                "`{requete}` devait être refusé : le graphe nommé a des opérations en attente"
            );
        }
        s.rollback().unwrap();
    }
    assert_eq!(etat(&db), depart);
    db.close().unwrap();
    drop(db);
    assert_eq!(etat(&ouvrir(&chemin)), depart);
}

/// `COPY` vers un graphe nommé DÉJÀ rempli le vide d'abord, puis y pose la source ;
/// le journal le dit, donc la réouverture relit le même contenu.
#[test]
fn copy_vers_un_graphe_nomme_rempli_le_remplace_apres_reouverture() {
    let (_dir, chemin, db, _) = base_neuve();
    db.session()
        .execute_sparql(&format!(
            "INSERT DATA {{ GRAPH <{P}g> {{ <{P}ancien> <{P}age> 99 . <{P}vieux1> <{P}vieux> 1 . }} }}"
        ))
        .unwrap();
    db.session()
        .execute_sparql(&format!("COPY DEFAULT TO <{P}g>"))
        .unwrap();
    let immediat = etat(&db);
    assert_eq!(
        immediat.age_g, immediat.age,
        "la destination reçoit la source"
    );
    assert_eq!(immediat.vieux_g, vide(), "l'ancien contenu a disparu");
    db.close().unwrap();
    drop(db);
    assert_eq!(etat(&ouvrir(&chemin)), immediat);
}

/// `DELETE DATA` dans un graphe nommé, hors transaction, retire ce triplet et lui seul,
/// y compris après réouverture. Un graphe absent ne fait rien et n'est pas créé.
#[test]
fn delete_data_dans_un_graphe_nomme_survit_a_la_reouverture() {
    let (_dir, chemin, db, _) = base_neuve();
    db.session()
        .execute_sparql(&format!(
            "INSERT DATA {{ GRAPH <{P}g> {{ <{P}n1> <{P}age> 1 . <{P}n2> <{P}age> 2 . }} }}"
        ))
        .unwrap();
    db.session()
        .execute_sparql(&format!(
            "DELETE DATA {{ GRAPH <{P}g> {{ <{P}n1> <{P}age> 1 . }} }}"
        ))
        .unwrap();
    db.session()
        .execute_sparql(&format!(
            "DELETE DATA {{ GRAPH <{P}absent> {{ <{P}n1> <{P}age> 1 . }} }}"
        ))
        .unwrap();
    let immediat = etat(&db);
    assert_eq!(immediat.age_g.len(), 1);
    assert!(immediat.age_g[0].contains("n2"), "{:?}", immediat.age_g);
    assert_eq!(immediat.age.len(), 5, "le graphe par défaut est intact");
    assert_eq!(
        paires(&db, "age", Some("absent")).len(),
        0,
        "le graphe absent n'est pas créé"
    );
    db.close().unwrap();
    drop(db);
    assert_eq!(etat(&ouvrir(&chemin)), immediat);
}

/// Les gabarits d'un `DELETE/INSERT … WHERE` peuvent viser un graphe nommé, et le motif
/// peut lire `GRAPH ?g` : l'écriture va dans le graphe du gabarit, et la réouverture
/// relit le même contenu.
#[test]
fn modify_avec_graphe_dans_les_gabarits_et_motif_graph_variable() {
    let (_dir, chemin, db, _) = base_neuve();
    db.session()
        .execute_sparql(&format!(
            "INSERT DATA {{ GRAPH <{P}g> {{ <{P}n1> <{P}age> 1 . }} }}"
        ))
        .unwrap();
    db.session()
        .execute_sparql(&format!(
            "INSERT {{ GRAPH <{P}g> {{ ?s <{P}vieux> ?o }} }} WHERE {{ ?s <{P}age> ?o }}"
        ))
        .unwrap();
    assert_eq!(etat(&db).vieux_g.len(), 5);
    db.session()
        .execute_sparql(&format!(
            "DELETE {{ GRAPH <{P}g> {{ ?s <{P}vieux> ?o }} }} \
             INSERT {{ ?s <{P}vieux> ?o }} WHERE {{ GRAPH ?g {{ ?s <{P}vieux> ?o }} }}"
        ))
        .unwrap();
    let immediat = etat(&db);
    assert_eq!(immediat.vieux_g, vide(), "supprimé du graphe nommé");
    assert_eq!(immediat.vieux.len(), 5, "réécrit dans le graphe par défaut");
    db.close().unwrap();
    drop(db);
    assert_eq!(etat(&ouvrir(&chemin)), immediat);
}

/// `WITH <g>` et un graphe-variable dans un gabarit sont refusés AVANT tout effet : rien
/// n'est écrit, ni en mémoire, ni après réouverture.
#[test]
fn modify_avec_with_ou_graphe_variable_est_refuse_sans_effet() {
    let (_dir, chemin, db, depart) = base_neuve();
    for requete in [
        format!(
            "WITH <{P}g> DELETE {{ ?s <{P}age> ?o }} INSERT {{ ?s <{P}vieux> ?o }} WHERE {{ ?s <{P}age> ?o }}"
        ),
        format!("INSERT {{ GRAPH ?g {{ ?s <{P}vieux> ?o }} }} WHERE {{ ?s <{P}age> ?o }}"),
    ] {
        let erreur = db.session().execute_sparql(&requete);
        assert!(erreur.is_err(), "`{requete}` devait être refusé");
        assert_eq!(etat(&db), depart, "effet d'une requête refusée : {requete}");
    }
    db.close().unwrap();
    drop(db);
    assert_eq!(etat(&ouvrir(&chemin)), depart);
}
