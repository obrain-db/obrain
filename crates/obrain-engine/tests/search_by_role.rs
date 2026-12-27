//! `obrain.search_by_role` — « qui joue le même rôle structurel, ailleurs » :
//! (1) méthode `ObrainDB::search_by_role` ; (2) procédure CALL ; (3) filtre
//! `label` ; (4) lecture pure (read-only) ; (5) erreurs (nœud hors registre).
//!
//! Scénario : deux composants K5 ISOMORPHES mais de contenus différents
//! (labels L1 vs L2) + une étoile (centre + 4 feuilles) de forme différente.
//! Le hub d'un K5 doit retrouver les hubs de l'autre K5 à distance ≈ 0
//! (rôle identique, contenu différent), et être éloigné du centre de
//! l'étoile (rôle différent).
#![cfg(feature = "algos")]

use obrain_engine::ObrainDB;

/// Crée une K5 (clique de 5) avec le label donné ; rend les 5 ids.
fn clique5(db: &ObrainDB, label: &str) -> Vec<u64> {
    let nodes: Vec<u64> = (0..5).map(|_| db.create_node(&[label]).0).collect();
    for i in 0..5 {
        for j in (i + 1)..5 {
            db.create_edge(
                obrain_common::types::NodeId(nodes[i]),
                obrain_common::types::NodeId(nodes[j]),
                "T",
            );
        }
    }
    nodes
}

/// Crée une étoile : centre + 4 feuilles ; rend (centre, feuilles).
fn star(db: &ObrainDB, label: &str) -> (u64, Vec<u64>) {
    etoile(db, label, 4)
}

fn etoile(db: &ObrainDB, label: &str, feuilles: usize) -> (u64, Vec<u64>) {
    let centre = db.create_node(&[label]).0;
    let leaves: Vec<u64> = (0..feuilles).map(|_| db.create_node(&[label]).0).collect();
    for l in &leaves {
        db.create_edge(
            obrain_common::types::NodeId(centre),
            obrain_common::types::NodeId(*l),
            "T",
        );
    }
    (centre, leaves)
}

#[test]
fn search_by_role_retrouve_le_jumeau_structurel_cross_contenu() {
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("kb-role");
    let (k1, k2, star_centre) = {
        let db = ObrainDB::open_substrate(&path).expect("open_substrate");
        let k1 = clique5(&db, "L1");
        let k2 = clique5(&db, "L2");
        let (sc, _leaves) = star(&db, "L3");
        let rows = db.search_by_role(k1[0], 100, None).expect("search_by_role");
        // Le hub k1[0] retrouve au moins un hub de l'autre K5 (rôle identique,
        // contenu différent : labels L1 vs L2).
        let twin = rows
            .iter()
            .find(|r| k2.contains(&r.node_id))
            .expect("jumeau K2 présent");
        let sc_row = rows
            .iter()
            .find(|r| r.node_id == sc)
            .expect("étoile présente");
        assert_eq!((twin.node_id, twin.distance), (k2[0], 0.0));
        assert!(sc_row.distance > 1.0, "étoile à {}", sc_row.distance);
        (k1, k2, sc)
    };
    let _ = (k1, k2, star_centre);
}

#[test]
fn search_by_role_label_filtre_les_candidats() {
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("kb-role-label");
    let db = ObrainDB::open_substrate(&path).expect("open_substrate");
    let k1 = clique5(&db, "L1");
    let k2 = clique5(&db, "L2");
    // Depuis un hub L1, candidats restreints à L2 → tous les retours sont L2.
    let rows = db.search_by_role(k1[0], 20, Some("L2")).expect("label L2");
    assert!(!rows.is_empty(), "des candidats L2");
    for r in &rows {
        assert!(
            k2.contains(&r.node_id),
            "candidat {} doit appartenir au composant L2",
            r.node_id
        );
    }
    assert_eq!((rows[0].node_id, rows[0].distance), (k2[0], 0.0));
}

#[test]
fn call_search_by_role_expose_le_classement() {
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("kb-role-call");
    let db = ObrainDB::open_substrate(&path).expect("open_substrate");
    let k1 = clique5(&db, "L1");
    let _k2 = clique5(&db, "L2");
    let s = db.session();
    let r = s
        .execute(&format!(
            "CALL obrain.search_by_role({}, 5) YIELD node_id, distance RETURN node_id, distance",
            k1[0]
        ))
        .expect("CALL search_by_role");
    assert_eq!(r.columns[0], "node_id", "colonne node_id");
    assert!(!r.rows.is_empty(), "CALL rend des lignes");
    for row in r.rows.iter().take(5) {
        assert!(matches!(row[0], obrain_common::types::Value::Int64(_)));
        assert!(matches!(row[1], obrain_common::types::Value::Float64(_)));
    }
}

#[test]
fn search_by_role_est_une_lecture_pure() {
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("kb-role-ro");
    {
        let w = ObrainDB::open_substrate(&path).expect("open rw");
        let k1 = clique5(&w, "L1");
        let _k2 = clique5(&w, "L2");
        let rows = w.search_by_role(k1[0], 50, None).expect("rw ok");
        assert_ne!(rows.len(), 0);
    }
    let db_ro = ObrainDB::open_read_only(&path).expect("open ro");
    // On re-monte le graphe ? non : read-only, on lit l'existant. L'ancre k1[0]
    // est inconnue de ce process — retrouver son slot : c'est le premier nœud
    // créé = slot 1.
    let rows = db_ro.search_by_role(1, 50, None).expect("ro ok");
    assert!(!rows.is_empty(), "read-only rend le classement");
    let s = db_ro.session();
    let r = s
        .execute("CALL obrain.search_by_role(1, 5) YIELD node_id RETURN node_id")
        .expect("CALL read-only");
    assert!(!r.rows.is_empty(), "CALL read-only rend des lignes");
}

#[test]
fn search_by_role_noeud_invalide_erreur() {
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("kb-role-err");
    let db = ObrainDB::open_substrate(&path).expect("open_substrate");
    let _k1 = clique5(&db, "L1");
    // Slot 0 (sentinelle) et slot hors registre → erreur explicite.
    assert!(db.search_by_role(0, 10, None).is_err(), "slot 0 refusé");
    assert!(
        db.search_by_role(u64::MAX, 10, None).is_err(),
        "slot hors registre refusé"
    );
}

#[test]
fn search_by_role_respecte_la_limite() {
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("kb-role-limit");
    let db = ObrainDB::open_substrate(&path).expect("open_substrate");
    let k1 = clique5(&db, "L1");
    let rows = db.search_by_role(k1[0], 3, None).expect("limite");
    assert_eq!(rows.len(), 3, "limit appliquée");
    // Tri croissant par distance.
    let mut prev = -1.0_f32;
    for r in &rows {
        assert!(r.distance >= prev, "tri croissant par distance");
        prev = r.distance;
    }
}

/// Des équipes de tailles diverses, chacune avec son chef, ses membres et un local partagé : le
/// chef d'une équipe retrouve les autres chefs, le plus proche par la taille d'abord. Le noyau de
/// chaleur ne voyait pas l'échelle du degré.
#[test]
fn les_plus_proches_ont_la_meme_place_et_la_meme_echelle() {
    let td = tempfile::tempdir().unwrap();
    let db = ObrainDB::open_substrate(td.path().join("b")).unwrap();
    let local = db.create_node(&["Local"]);
    let chefs: Vec<u64> = [8, 9, 12, 60, 200]
        .into_iter()
        .map(|taille| {
            let (chef, _) = etoile(&db, "Equipe", taille);
            db.create_edge(obrain_common::types::NodeId(chef), local, "A");
            chef
        })
        .collect();
    let trouves: Vec<u64> = (db.search_by_role(chefs[0], 4, None).unwrap().iter())
        .map(|r| r.node_id)
        .collect();
    assert_eq!(trouves, chefs[1..]);
}

/// Un voisinage de même degré partout, mais noué ou non : le regroupement les sépare.
#[test]
fn un_triangle_n_est_pas_un_bout_d_anneau() {
    let td = tempfile::tempdir().unwrap();
    let db = ObrainDB::open_substrate(td.path().join("b")).unwrap();
    let cycle = |taille: usize| {
        let ids: Vec<_> = (0..taille).map(|_| db.create_node(&["N"])).collect();
        for i in 0..taille {
            db.create_edge(ids[i], ids[(i + 1) % taille], "T");
        }
        ids[0].0
    };
    let (premier, second, anneau) = (cycle(3), cycle(3), cycle(6));
    let r = db.search_by_role(premier, 100, None).unwrap();
    let ecart = |n| r.iter().find(|r| r.node_id == n).unwrap().distance;
    assert_eq!((ecart(second), ecart(anneau)), (0.0, 0.25));
}
