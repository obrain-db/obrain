//! #648. Vérifier ce que lit un autre processus ouvert en écriture partagée
//! pendant puis après l'annulation d'une transaction sur des entités existantes.
#![cfg(feature = "wal")]

use std::path::Path;
use std::process::Command;

use obrain_engine::{ObrainDB, Session};

const BASE: &str = "OBRAIN_648_BASE";

/// Propriétés du nœud et de la relation, nœuds marqués, nœud et relation
/// encore présents. Énumérer les entités pour éviter les compteurs en cache.
fn vue(s: &Session) -> (i64, i64, usize, usize, usize) {
    let valeur = |q| {
        let r = s.execute(q).unwrap();
        assert_eq!(r.row_count(), 1, "{q}");
        r.rows[0][0].as_int64().unwrap()
    };
    let lignes = |q| s.execute(q).unwrap().row_count();
    (
        valeur("MATCH (n:Cible) RETURN n.v"),
        valeur("MATCH ()-[r:PORTE]->() RETURN r.v"),
        lignes("MATCH (n:Marque) RETURN n"),
        lignes("MATCH (n:Victime) RETURN n"),
        lignes("MATCH ()-[r:LIEN]->() RETURN r"),
    )
}

const MODE: &str = "OBRAIN_648_MODE";
const LECTEUR: &str = "lecture_seule";
const PAIR: &str = "ecriture_partagee";
const VALIDE: (i64, i64, usize, usize, usize) = (1, 2, 1, 1, 1);
const MODIFIE: (i64, i64, usize, usize, usize) = (7, 8, 2, 0, 0);

/// L'enfant ouvre sa propre poignée pendant que le parent attend sa sortie.
/// Aucun délai ni synchronisation fondée sur l'ordonnancement des processus.
fn vue_du_pair(chemin: &Path, mode: &str) -> String {
    let sortie = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "apres_commit_et_rollback", "--nocapture"])
        .env(BASE, chemin)
        .env(MODE, mode)
        .output()
        .unwrap();
    assert!(sortie.status.success(), "enfant {mode} : {sortie:?}");
    String::from_utf8(sortie.stdout)
        .unwrap()
        .lines()
        .find_map(|ligne| ligne.strip_prefix("VUE="))
        .expect("le second processus doit avoir lu les cinq valeurs")
        .to_owned()
}

#[test]
fn apres_commit_et_rollback() {
    if let Some(chemin) = std::env::var_os(BASE) {
        let pair = match std::env::var(MODE).unwrap().as_str() {
            LECTEUR => ObrainDB::open_read_only(chemin).unwrap(),
            PAIR => ObrainDB::open_shared_write(chemin).unwrap(),
            autre => panic!("mode inconnu {autre}"),
        };
        println!("\nVUE={:?}", vue(&pair.session()));
        pair.close().unwrap();
        return;
    }
    for mode in [LECTEUR, PAIR] {
        scenario(mode, false);
        scenario(mode, true);
    }
}

/// Mesure séparée du contrat après clôture. Les deux modes passent sur
/// des bases indépendantes afin que fermer un pair ne change pas le WAL
/// que l'autre doit lire.
#[test]
#[ignore = "obrain#648, cinq lectures sales mesurées pendant la transaction sur 10130b05"]
fn pendant_la_transaction() {
    let vues = [LECTEUR, PAIR].map(|mode| (mode, scenario(mode, false)));
    assert_eq!(
        vues,
        [
            (LECTEUR, format!("{VALIDE:?}")),
            (PAIR, format!("{VALIDE:?}"))
        ]
    );
}

fn scenario(mode: &str, valider: bool) -> String {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");
    {
        let db = ObrainDB::open_substrate(&chemin).unwrap();
        db.session()
            .execute(
                "INSERT (:Cible {v: 1}), (:Marque), (:Victime), \
                 (:A)-[:PORTE {v: 2}]->(:B), (:C)-[:LIEN]->(:D)",
            )
            .unwrap();
        db.checkpoint().unwrap();
        db.close().unwrap();
    }
    let db = ObrainDB::open_shared_write(&chemin).unwrap();
    let mut s = db.session();
    assert_eq!(vue(&s), VALIDE);
    assert_eq!(vue_du_pair(&chemin, mode), format!("{VALIDE:?}"));

    s.begin_transaction().unwrap();
    for q in [
        "MATCH (n:Cible) SET n.v = 7",
        "MATCH ()-[r:PORTE]->() SET r.v = 8",
        "MATCH (n:Cible) SET n:Marque",
        "MATCH (n:Victime) DELETE n",
        "MATCH ()-[r:LIEN]->() DELETE r",
    ] {
        s.execute(q).unwrap();
    }
    assert_eq!(vue(&s), MODIFIE, "l'auteur lit ses écritures");
    let pendant = vue_du_pair(&chemin, mode);
    let attendu = if valider {
        s.commit().unwrap();
        MODIFIE
    } else {
        s.rollback().unwrap();
        VALIDE
    };
    assert_eq!(vue(&s), attendu, "après clôture chez l'auteur");
    assert_eq!(
        vue_du_pair(&chemin, mode),
        format!("{attendu:?}"),
        "après clôture chez le pair {mode}"
    );
    db.close().unwrap();
    pendant
}
