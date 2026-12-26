//! Le nombre de fichiers ouverts ne suit pas le nombre de types de relation ni de clés.
//!
//! Chaque type de relation a sa colonne de degrés, chaque clé à vecteurs ou à longues valeurs a
//! ses fichiers. Chacun tenait un descripteur : une base de 250 types ne s'ouvrait pas sur
//! macOS, où un processus n'a droit qu'à 256 fichiers, ni une de 1 000 sous Linux.
//!
//! Un seul test : les descripteurs se comptent pour tout le processus.
#![cfg(all(unix, feature = "cypher"))]

use obrain_common::types::{NodeId, Value};
use obrain_engine::ObrainDB;

const TYPES: usize = 600;
const CLES: usize = 60;
/// Ce qu'une base vide ouvre, plus une marge.
const PLAFOND: usize = 30;

fn ouverts() -> usize {
    std::fs::read_dir("/dev/fd").unwrap().count()
}

fn longue(k: usize) -> Value {
    Value::from(format!("{k}-").repeat(1_500))
}

fn vecteur(k: usize) -> Value {
    Value::Vector(vec![k as f32 + 1.0; 8].into())
}

fn compte(db: &ObrainDB, requete: &str) -> Value {
    db.session().execute_cypher(requete).unwrap().rows[0][0].clone()
}

fn controler(db: &ObrainDB, a: NodeId, avant: usize, quand: &str) {
    for k in 0..CLES {
        let noeud = db.get_node(a).unwrap();
        assert_eq!(
            noeud.get_property(&format!("longue{k}")),
            Some(&longue(k)),
            "{quand}"
        );
        assert_eq!(
            noeud.get_property(&format!("vecteur{k}")),
            Some(&vecteur(k)),
            "{quand}"
        );
    }
    assert_eq!(
        compte(db, "MATCH (:N)-[r]->() RETURN count(DISTINCT type(r))"),
        Value::from(TYPES as i64),
        "{quand}"
    );
    assert_eq!(
        compte(db, "MATCH (:N)-[r:T599]->() RETURN count(r)"),
        Value::from(1),
        "{quand}"
    );
    let pris = ouverts() - avant;
    assert!(pris <= PLAFOND, "{quand} : {pris} descripteurs");
}

#[test]
fn les_descripteurs_ne_suivent_ni_les_types_ni_les_cles() {
    let dossier = tempfile::tempdir().unwrap();
    let base = dossier.path().join("b");
    let avant = ouverts();
    let a;
    {
        let db = ObrainDB::open(&base).unwrap();
        a = db.create_node(&["N"]);
        let b = db.create_node(&["N"]);
        for t in 0..TYPES {
            db.create_edge(a, b, &format!("T{t}"));
        }
        for k in 0..CLES {
            db.set_node_property(a, &format!("longue{k}"), longue(k));
            db.set_node_property(a, &format!("vecteur{k}"), vecteur(k));
        }
        controler(&db, a, avant, "à l'écriture");
        // Les colonnes grandissent et se synchronisent sans descripteur tenu.
        for _ in 0..20_000 {
            db.create_node(&["M"]);
        }
        let loin = db.create_node(&["M"]);
        db.set_node_property(loin, "longue0", longue(7));
        db.set_node_property(loin, "vecteur0", vecteur(7));
        db.create_edge(loin, a, "T0");
        controler(&db, a, avant, "après croissance");
        db.close().unwrap();
    }
    {
        let db = ObrainDB::open(&base).unwrap();
        controler(&db, a, avant, "rouverte");
        assert_eq!(
            compte(&db, "MATCH (:M)-[r:T0]->(:N) RETURN count(r)"),
            Value::from(1)
        );
        db.close().unwrap();
    }
    let db = ObrainDB::open_read_only(&base).unwrap();
    controler(&db, a, avant, "en lecture seule");
}
