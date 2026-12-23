//! obrain#520 point 4 — une transaction explicite lit ses PROPRES opérations en attente :
//! `SELECT`, et le `WHERE` de `INSERT/DELETE … WHERE`, voient ses insertions et ne voient
//! plus ses suppressions ; une autre session ne voit rien avant le `COMMIT`.
//!
//! Chaque cas : base persistante temporaire neuve (`s1…s5 age 1…5` par défaut, les mêmes
//! sujets avec `age 11…15` dans `<g>`), contenu exact comparé, puis réouverture.
#![cfg(all(feature = "sparql", feature = "rdf"))]

use obrain_engine::{Config, GraphModel, ObrainDB, Session};
use std::path::Path;

const P: &str = "http://ex.org/";

fn ouvrir(chemin: &Path) -> ObrainDB {
    ObrainDB::with_config(Config::persistent(chemin).with_graph_model(GraphModel::Rdf))
        .expect("ouverture")
}

fn lignes(s: &Session, q: &str) -> Vec<String> {
    let r = s.execute_sparql(q).unwrap_or_else(|e| panic!("{q} -> {e}"));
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

fn paires(s: &Session, predicat: &str, graphe: Option<&str>) -> Vec<String> {
    let motif = format!("?s <{P}{predicat}> ?o");
    lignes(
        s,
        &match graphe {
            None => format!("SELECT ?s ?o WHERE {{ {motif} }}"),
            Some(g) => format!("SELECT ?s ?o WHERE {{ GRAPH <{P}{g}> {{ {motif} }} }}"),
        },
    )
}

/// `sujet|valeur` tel que rendu : `String("…/sN")|String("V")`.
fn sv(sujet: &str, valeur: i64) -> String {
    format!("String(\"{P}{sujet}\")|String(\"{valeur}\")")
}

fn attendu(sujets: &[(&str, i64)]) -> Vec<String> {
    let mut v: Vec<String> = sujets.iter().map(|(s, o)| sv(s, *o)).collect();
    v.sort();
    v
}

const BASE: [(&str, i64); 5] = [("s1", 1), ("s2", 2), ("s3", 3), ("s4", 4), ("s5", 5)];

fn base() -> (tempfile::TempDir, std::path::PathBuf, ObrainDB) {
    let dir = tempfile::tempdir().expect("tempdir");
    let chemin = dir.path().join("t.obrain");
    let db = ouvrir(&chemin);
    let s = db.session();
    for i in 1..=5 {
        s.execute_sparql(&format!("INSERT DATA {{ <{P}s{i}> <{P}age> {i} . }}"))
            .unwrap();
        s.execute_sparql(&format!(
            "INSERT DATA {{ GRAPH <{P}g> {{ <{P}s{i}> <{P}age> {} . }} }}",
            10 + i
        ))
        .unwrap();
    }
    assert_eq!(paires(&s, "age", None), attendu(&BASE));
    drop(s);
    (dir, chemin, db)
}

fn rouvrir(db: ObrainDB, chemin: &Path) -> ObrainDB {
    db.close().unwrap();
    drop(db);
    ouvrir(chemin)
}

fn w() -> String {
    format!("WHERE {{ ?s <{P}age> ?o }}")
}

#[test]
fn le_select_voit_les_insertions_et_les_suppressions_en_attente_et_pas_les_autres_sessions() {
    let (_d, chemin, db) = base();
    let autre = db.session();
    let mut s = db.session();
    s.begin_transaction().unwrap();
    s.execute_sparql(&format!("INSERT DATA {{ <{P}s9> <{P}age> 9 . }}"))
        .unwrap();
    s.execute_sparql(&format!("DELETE DATA {{ <{P}s1> <{P}age> 1 . }}"))
        .unwrap();
    let propre = attendu(&[("s2", 2), ("s3", 3), ("s4", 4), ("s5", 5), ("s9", 9)]);
    assert_eq!(
        paires(&s, "age", None),
        propre,
        "la transaction ne lit pas ses écritures"
    );
    assert_eq!(
        paires(&autre, "age", None),
        attendu(&BASE),
        "fuite vers une autre session"
    );
    s.commit().unwrap();
    assert_eq!(paires(&autre, "age", None), propre);
    let db = rouvrir(db, &chemin);
    assert_eq!(
        paires(&db.session(), "age", None),
        propre,
        "COMMIT perdu à la réouverture"
    );
}

#[test]
fn rollback_efface_ce_que_la_transaction_lisait() {
    let (_d, chemin, db) = base();
    let mut s = db.session();
    s.begin_transaction().unwrap();
    s.execute_sparql(&format!("INSERT DATA {{ <{P}s9> <{P}age> 9 . }}"))
        .unwrap();
    s.execute_sparql(&format!("DELETE DATA {{ <{P}s1> <{P}age> 1 . }}"))
        .unwrap();
    s.rollback().unwrap();
    assert_eq!(paires(&s, "age", None), attendu(&BASE));
    let db = rouvrir(db, &chemin);
    assert_eq!(paires(&db.session(), "age", None), attendu(&BASE));
}

#[test]
fn inserer_puis_supprimer_le_meme_triplet_le_laisse_absent_a_la_lecture_et_au_commit() {
    let (_d, chemin, db) = base();
    let mut s = db.session();
    s.begin_transaction().unwrap();
    s.execute_sparql(&format!("INSERT DATA {{ <{P}s9> <{P}age> 9 . }}"))
        .unwrap();
    s.execute_sparql(&format!("DELETE DATA {{ <{P}s9> <{P}age> 9 . }}"))
        .unwrap();
    assert_eq!(
        paires(&s, "age", None),
        attendu(&BASE),
        "s9 devait être absent"
    );
    s.commit().unwrap();
    let db = rouvrir(db, &chemin);
    assert_eq!(paires(&db.session(), "age", None), attendu(&BASE));
}

#[test]
fn le_where_d_une_mise_a_jour_voit_les_insertions_en_attente() {
    for valider in [true, false] {
        let (_d, chemin, db) = base();
        let mut s = db.session();
        s.begin_transaction().unwrap();
        s.execute_sparql(&format!("INSERT DATA {{ <{P}s9> <{P}age> 9 . }}"))
            .unwrap();
        s.execute_sparql(&format!("INSERT {{ ?s <{P}vieux> ?o }} {}", w()))
            .unwrap();
        let avec_s9 = attendu(&[
            ("s1", 1),
            ("s2", 2),
            ("s3", 3),
            ("s4", 4),
            ("s5", 5),
            ("s9", 9),
        ]);
        assert_eq!(paires(&s, "vieux", None), avec_s9, "le WHERE n'a pas vu s9");
        if valider {
            s.commit().unwrap();
        } else {
            s.rollback().unwrap();
        }
        let db = rouvrir(db, &chemin);
        let r = db.session();
        if valider {
            assert_eq!(paires(&r, "vieux", None), avec_s9, "COMMIT perdu");
            assert_eq!(paires(&r, "age", None), avec_s9);
        } else {
            assert_eq!(paires(&r, "vieux", None), Vec::<String>::new());
            assert_eq!(paires(&r, "age", None), attendu(&BASE));
        }
    }
}

#[test]
fn le_where_d_une_mise_a_jour_ne_voit_plus_les_suppressions_en_attente() {
    let (_d, chemin, db) = base();
    let mut s = db.session();
    s.begin_transaction().unwrap();
    s.execute_sparql(&format!("DELETE DATA {{ <{P}s1> <{P}age> 1 . }}"))
        .unwrap();
    s.execute_sparql(&format!("INSERT {{ ?s <{P}vieux> ?o }} {}", w()))
        .unwrap();
    let sans_s1 = attendu(&[("s2", 2), ("s3", 3), ("s4", 4), ("s5", 5)]);
    assert_eq!(
        paires(&s, "vieux", None),
        sans_s1,
        "le WHERE a lu s1 supprimé"
    );
    s.commit().unwrap();
    let db = rouvrir(db, &chemin);
    let r = db.session();
    assert_eq!(paires(&r, "vieux", None), sans_s1);
    assert_eq!(paires(&r, "age", None), sans_s1);
}

#[test]
fn delete_where_emporte_aussi_ce_que_la_transaction_vient_d_inserer() {
    let (_d, chemin, db) = base();
    let mut s = db.session();
    s.begin_transaction().unwrap();
    s.execute_sparql(&format!("INSERT DATA {{ <{P}s9> <{P}age> 9 . }}"))
        .unwrap();
    s.execute_sparql(&format!("DELETE WHERE {{ ?s <{P}age> ?o }}"))
        .unwrap();
    assert_eq!(
        paires(&s, "age", None),
        Vec::<String>::new(),
        "s9 a survécu à DELETE WHERE"
    );
    s.commit().unwrap();
    let db = rouvrir(db, &chemin);
    let r = db.session();
    assert_eq!(
        paires(&r, "age", None),
        Vec::<String>::new(),
        "s9 persisté malgré DELETE WHERE"
    );
    // Le graphe nommé, non visé, est intact.
    assert_eq!(
        paires(&r, "age", Some("g")),
        attendu(&[("s1", 11), ("s2", 12), ("s3", 13), ("s4", 14), ("s5", 15)])
    );
}

#[test]
fn les_operations_en_attente_d_un_graphe_ne_sont_vues_que_dans_ce_graphe() {
    let (_d, chemin, db) = base();
    let g_base = [("s1", 11), ("s2", 12), ("s3", 13), ("s4", 14), ("s5", 15)];
    let mut s = db.session();
    s.begin_transaction().unwrap();
    s.execute_sparql(&format!(
        "INSERT DATA {{ GRAPH <{P}g> {{ <{P}s9> <{P}age> 19 . }} }}"
    ))
    .unwrap();
    s.execute_sparql(&format!(
        "DELETE DATA {{ GRAPH <{P}g> {{ <{P}s1> <{P}age> 11 . }} }}"
    ))
    .unwrap();
    let g_propre = attendu(&[("s2", 12), ("s3", 13), ("s4", 14), ("s5", 15), ("s9", 19)]);
    assert_eq!(
        paires(&s, "age", Some("g")),
        g_propre,
        "<g> ne lit pas ses écritures"
    );
    assert_eq!(
        paires(&s, "age", None),
        attendu(&BASE),
        "le défaut ne doit pas bouger"
    );
    // GRAPH ?g : voit les opérations en attente de <g>.
    let tous = lignes(
        &s,
        &format!("SELECT ?s ?o WHERE {{ GRAPH ?g {{ ?s <{P}age> ?o }} }}"),
    );
    assert!(
        tous.iter().any(|l| l.contains("s9")),
        "GRAPH ?g ne voit pas s9 : {tous:?}"
    );
    assert!(
        !tous.iter().any(|l| l.contains("\"11\"")),
        "GRAPH ?g voit s1/11 supprimé"
    );
    s.rollback().unwrap();
    assert_eq!(paires(&s, "age", Some("g")), attendu(&g_base));
    let db = rouvrir(db, &chemin);
    let r = db.session();
    assert_eq!(paires(&r, "age", Some("g")), attendu(&g_base));
    assert_eq!(paires(&r, "age", None), attendu(&BASE));
}

#[test]
fn un_gabarit_a_graphe_explicite_lit_les_insertions_en_attente_et_n_ecrit_que_la_ou_il_doit() {
    let (_d, chemin, db) = base();
    let mut s = db.session();
    s.begin_transaction().unwrap();
    s.execute_sparql(&format!("INSERT DATA {{ <{P}s9> <{P}age> 9 . }}"))
        .unwrap();
    s.execute_sparql(&format!(
        "INSERT {{ GRAPH <{P}g> {{ ?s <{P}vieux> ?o }} }} {}",
        w()
    ))
    .unwrap();
    s.commit().unwrap();
    let db = rouvrir(db, &chemin);
    let r = db.session();
    assert_eq!(
        paires(&r, "vieux", Some("g")),
        attendu(&[
            ("s1", 1),
            ("s2", 2),
            ("s3", 3),
            ("s4", 4),
            ("s5", 5),
            ("s9", 9)
        ])
    );
    assert_eq!(paires(&r, "vieux", None), Vec::<String>::new());
    assert_eq!(
        paires(&r, "age", Some("g")),
        attendu(&[("s1", 11), ("s2", 12), ("s3", 13), ("s4", 14), ("s5", 15)])
    );
}
