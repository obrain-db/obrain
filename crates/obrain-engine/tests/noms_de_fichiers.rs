//! Un fichier dont le nom vient d'un nom choisi par l'utilisateur : deux noms différents ont
//! deux fichiers, quels que soient leurs caractères.
//!
//! Tout caractère hors de `[A-Za-z0-9_-]` devenait `_`. Les types `É` et `È` partageaient donc
//! leur colonne de degrés : un parcours rendait 0 ligne, et fermer puis rouvrir la base tuait le
//! processus (deux projections du même fichier, dont l'une raccourcie sous l'autre).
#![cfg(all(feature = "gql", feature = "cypher"))]

use std::path::Path;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

fn ouvrir(chemin: &Path) -> ObrainDB {
    ObrainDB::open(chemin).unwrap_or_else(|e| panic!("ouvrir : {e}"))
}

fn compte(db: &ObrainDB, requete: &str) -> i64 {
    let r = (db.session().execute_cypher(requete)).unwrap_or_else(|e| panic!("{requete} : {e}"));
    match &r.rows[0][0] {
        Value::Int64(n) => *n,
        autre => panic!("{requete} : {autre:?}"),
    }
}

/// Des paires que l'ancien nom confondait, ou que confond un système de fichiers sans casse
/// (macOS, Windows).
const PAIRES: [(&str, &str); 5] = [
    ("É", "È"),
    ("A B", "A_B"),
    ("a/b", "a.b"),
    ("connaît", "connait"),
    ("knows", "KNOWS"),
];

#[test]
fn deux_types_ont_deux_colonnes_de_degres() {
    for (un, deux) in PAIRES {
        let dossier = tempfile::tempdir().unwrap();
        let chemin = dossier.path().join("b");
        // Le moteur lit un type sans regarder la casse : `knows` désigne les deux.
        let ensemble = un.eq_ignore_ascii_case(deux);
        let verifier = |db: &ObrainDB, quand: &str| {
            let types = "MATCH ()-[r]->() RETURN count(DISTINCT type(r))";
            assert_eq!(
                compte(db, types),
                2,
                "{un:?} et {deux:?} restent deux types"
            );
            for (nom, attendu) in [(un, 19), (deux, 1)] {
                let (attendu, feuille) = if ensemble { (20, 2) } else { (attendu, 1) };
                let depuis = format!("MATCH (a:N {{i: 0}})-[r:`{nom}`]->(b) RETURN count(b)");
                assert_eq!(
                    compte(db, &depuis),
                    attendu,
                    "{nom:?} depuis le centre, {quand}"
                );
                let vers = format!("MATCH (a)-[r:`{nom}`]->(b:N {{i: 1}}) RETURN count(a)");
                assert_eq!(
                    compte(db, &vers),
                    feuille,
                    "{nom:?} vers une feuille, {quand}"
                );
            }
        };
        {
            let db = ouvrir(&chemin);
            let s = db.session();
            s.execute_cypher("UNWIND range(0, 19) AS i CREATE (:N {i: i})")
                .unwrap();
            // Un degré par type, différent : un fichier commun mêlerait les deux.
            s.execute_cypher(&format!(
                "MATCH (a:N {{i: 0}}), (b:N) WHERE b.i > 0 CREATE (a)-[:`{un}`]->(b)"
            ))
            .unwrap();
            s.execute_cypher(&format!(
                "MATCH (a:N {{i: 0}}), (b:N {{i: 1}}) CREATE (a)-[:`{deux}`]->(b)"
            ))
            .unwrap();
            verifier(&db, "à la création");
            drop(s);
            db.close().unwrap();
        }
        for fois in ["à la réouverture", "à la deuxième"] {
            let db = ouvrir(&chemin);
            verifier(&db, fois);
            db.close().unwrap();
        }
    }
}

/// Une base écrite avec les anciens noms : ses degrés se refont, et son ancien fichier s'en va.
#[test]
fn une_colonne_a_l_ancien_nom_se_refait() {
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("b");
    {
        let db = ouvrir(&chemin);
        let s = db.session();
        s.execute_cypher("UNWIND range(0, 9) AS i CREATE (:N {i: i})")
            .unwrap();
        for t in ["TIENT", "relié à"] {
            s.execute_cypher(&format!(
                "MATCH (a:N {{i: 0}}), (b:N) WHERE b.i > 0 CREATE (a)-[:`{t}`]->(b)"
            ))
            .unwrap();
        }
        drop(s);
        db.close().unwrap();
    }
    let colonnes = || {
        let mut noms: Vec<String> = std::fs::read_dir(&chemin)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| {
                n.starts_with("substrate.degrees.node.") && n != "substrate.degrees.node.u32"
            })
            .collect();
        noms.sort();
        noms
    };
    let neufs = colonnes();
    assert_eq!(neufs.len(), 2, "{neufs:?}");
    assert_eq!(neufs[0], "substrate.degrees.node.TIENT.u32");
    let ancien = chemin.join("substrate.degrees.node.reli___.u32");
    std::fs::rename(chemin.join(&neufs[1]), &ancien).unwrap();

    let db = ouvrir(&chemin);
    let q = "MATCH (a:N {i: 0})-[r:`relié à`]->(b) RETURN count(b)";
    assert_eq!(compte(&db, q), 9);
    db.close().unwrap();
    assert_eq!(
        colonnes(),
        neufs,
        "l'ancien fichier est parti, le neuf est là"
    );
}

/// Même règle pour l'index de sous-chaînes, un fichier par propriété.
#[test]
fn deux_proprietes_ont_deux_index_de_sous_chaines() {
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("b");
    let cles = ["x-y", "x_y", "x é", "X_Y"];
    {
        let db = ouvrir(&chemin);
        let s = db.session();
        for (k, cle) in cles.iter().enumerate() {
            s.execute_cypher(&format!(
                "UNWIND range(0, 2999) AS i CREATE (:D {{`{cle}`: 'mot{k}' + toString(i) + 'fin'}})"
            ))
            .unwrap();
        }
        drop(s);
        db.close().unwrap();
    }
    for _ in 0..3 {
        let db = ouvrir(&chemin);
        for (k, cle) in cles.iter().enumerate() {
            let q = |motif: &str| {
                format!("MATCH (n:D) WHERE n.`{cle}` CONTAINS '{motif}' RETURN count(n)")
            };
            assert_eq!(compte(&db, &q(&format!("mot{k}1234fin"))), 1, "{cle}");
            assert_eq!(compte(&db, &q(&format!("mot{}1234fin", k + 1))), 0, "{cle}");
        }
        db.close().unwrap();
    }
}
