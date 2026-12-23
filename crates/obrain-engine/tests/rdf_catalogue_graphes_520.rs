//! obrain#520 — `CREATE GRAPH` / `DROP GRAPH` : contrôle d'existence, journal et
//! changement du catalogue sont indivisibles ; doublon et absence, avec et sans
//! `SILENT` ; refus dans une transaction explicite ; reprise après réouverture.
//!
//! Bases persistantes TEMPORAIRES uniquement. Aucune panne réelle : l'échec du journal
//! est couvert, au niveau du catalogue, par `obrain-core` (callback fallible).
#![cfg(all(feature = "sparql", feature = "rdf"))]

use obrain_engine::{Config, GraphModel, ObrainDB};
use std::path::Path;

const P: &str = "http://ex.org/";

fn ouvrir(chemin: &Path) -> ObrainDB {
    ObrainDB::with_config(Config::persistent(chemin).with_graph_model(GraphModel::Rdf))
        .expect("ouverture")
}

fn sparql(db: &ObrainDB, q: &str) -> Result<(), String> {
    db.session()
        .execute_sparql(q)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn existe(db: &ObrainDB, nom: &str) -> bool {
    // Un `CREATE` sans SILENT échoue si le graphe existe (et le crée sinon : sans
    // conséquence sur une base jetable, mais il ne faut pas le rappeler ensuite).
    sparql(db, &format!("CREATE GRAPH <{P}{nom}>")).is_err()
}

#[test]
fn create_graph_doublon_avec_et_sans_silent() {
    let dir = tempfile::tempdir().unwrap();
    let chemin = dir.path().join("t.obrain");
    let db = ouvrir(&chemin);
    sparql(&db, &format!("CREATE GRAPH <{P}g>")).expect("première création");
    let e = sparql(&db, &format!("CREATE GRAPH <{P}g>")).expect_err("doublon");
    assert!(e.contains("already exists"), "{e}");
    sparql(&db, &format!("CREATE SILENT GRAPH <{P}g>")).expect("SILENT sur doublon");
    db.close().unwrap();
    drop(db);
    let db = ouvrir(&chemin);
    assert!(
        existe(&db, "g"),
        "le graphe créé doit survivre à la réouverture"
    );
}

#[test]
fn drop_graph_absence_avec_et_sans_silent() {
    let dir = tempfile::tempdir().unwrap();
    let chemin = dir.path().join("t.obrain");
    let db = ouvrir(&chemin);
    let e = sparql(&db, &format!("DROP GRAPH <{P}absent>")).expect_err("absence");
    assert!(e.contains("does not exist"), "{e}");
    sparql(&db, &format!("DROP SILENT GRAPH <{P}absent>")).expect("SILENT sur absence");
    sparql(&db, &format!("CREATE GRAPH <{P}g>")).unwrap();
    sparql(&db, &format!("DROP GRAPH <{P}g>")).expect("suppression");
    let e = sparql(&db, &format!("DROP GRAPH <{P}g>")).expect_err("deuxième suppression");
    assert!(e.contains("does not exist"), "{e}");
    db.close().unwrap();
    drop(db);
    let db = ouvrir(&chemin);
    // Le graphe supprimé ne revient pas à la réouverture.
    let e = sparql(&db, &format!("DROP GRAPH <{P}g>")).expect_err("absent après réouverture");
    assert!(e.contains("does not exist"), "{e}");
}

#[test]
fn drop_default_est_durable() {
    let dir = tempfile::tempdir().unwrap();
    let chemin = dir.path().join("t.obrain");
    let db = ouvrir(&chemin);
    sparql(&db, &format!("INSERT DATA {{ <{P}s> <{P}p> 1 . }}")).unwrap();
    sparql(&db, "DROP DEFAULT").unwrap();
    db.close().unwrap();
    drop(db);
    let db = ouvrir(&chemin);
    let r = db
        .session()
        .execute_sparql("SELECT ?s WHERE { ?s ?p ?o }")
        .unwrap();
    assert!(r.rows.is_empty(), "DROP DEFAULT perdu : {:?}", r.rows);
}

#[test]
fn create_et_drop_sont_refuses_dans_une_transaction_explicite() {
    let dir = tempfile::tempdir().unwrap();
    let chemin = dir.path().join("t.obrain");
    let db = ouvrir(&chemin);
    sparql(&db, &format!("CREATE GRAPH <{P}existant>")).unwrap();
    {
        let mut s = db.session();
        s.begin_transaction().unwrap();
        let e = s
            .execute_sparql(&format!("CREATE GRAPH <{P}g>"))
            .expect_err("CREATE refusé")
            .to_string();
        assert!(e.contains("transaction explicite"), "{e}");
        let e = s
            .execute_sparql(&format!("DROP GRAPH <{P}existant>"))
            .expect_err("DROP refusé")
            .to_string();
        assert!(e.contains("transaction explicite"), "{e}");
        s.rollback().unwrap();
    }
    // Aucun effet : `g` n'existe pas (le créer hors transaction réussit), `existant` reste.
    sparql(&db, &format!("CREATE GRAPH <{P}g>")).expect("g n'existait pas");
    assert!(existe(&db, "existant"));
    db.close().unwrap();
    drop(db);
    let db = ouvrir(&chemin);
    assert!(existe(&db, "g") && existe(&db, "existant"));
}

#[test]
fn deux_creations_concurrentes_du_meme_graphe_n_en_reussissent_qu_une() {
    for tour in 0..10 {
        let dir = tempfile::tempdir().unwrap();
        let db = ouvrir(&dir.path().join("t.obrain"));
        let gagnants: usize = std::thread::scope(|sc| {
            let fils: Vec<_> = (0..6)
                .map(|_| sc.spawn(|| sparql(&db, &format!("CREATE GRAPH <{P}g>")).is_ok()))
                .collect();
            fils.into_iter()
                .map(|f| usize::from(f.join().unwrap()))
                .sum()
        });
        assert_eq!(gagnants, 1, "tour {tour} : une seule création doit réussir");
        let gagnants: usize = std::thread::scope(|sc| {
            let fils: Vec<_> = (0..6)
                .map(|_| sc.spawn(|| sparql(&db, &format!("DROP GRAPH <{P}g>")).is_ok()))
                .collect();
            fils.into_iter()
                .map(|f| usize::from(f.join().unwrap()))
                .sum()
        });
        assert_eq!(
            gagnants, 1,
            "tour {tour} : une seule suppression doit réussir"
        );
    }
}
