//! Une colonne a une place par nœud, et peu de nœuds en remplissent la plupart : ce qu'elle prend
//! pour des zéros part quand la base se ferme, et rien de ce qu'elle porte.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::os::unix::fs::MetadataExt as _;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

#[test]
fn une_colonne_presque_vide_ne_prend_plus_de_disque_une_fois_la_base_fermee() {
    // L'index d'une colonne : 16 octets par nœud, soit 40 Mio de places.
    const NOEUDS: usize = 5 << 19;
    const UN_SUR: usize = 30_000;
    let texte = |n: usize| format!("{n} ").repeat(80);
    let dossier = tempfile::tempdir().unwrap();
    let base = dossier.path().join("base");
    let mut porteurs = Vec::new();
    {
        let db = ObrainDB::open(&base).unwrap();
        for n in 0..NOEUDS {
            let id = db.store().create_node(&["N"]);
            if n % UN_SUR == 0 {
                db.set_node_property(id, "corps", Value::from(texte(n)));
                porteurs.push((n, id));
            }
        }
        db.close().unwrap();
    }
    let index: Vec<_> = (std::fs::read_dir(&base).unwrap())
        .map(|f| f.unwrap())
        .filter(|f| {
            let nom = f.file_name().into_string().unwrap();
            let suite = nom.strip_prefix("substrate.blobcol.node.");
            suite.is_some_and(|s| s.split('.').next_back() == Some("idx"))
        })
        .map(|f| f.metadata().unwrap())
        .collect();
    assert!(!index.is_empty());
    for m in &index {
        assert!(
            m.len() > 36 << 20,
            "{} octets : la colonne couvre tous les nœuds",
            m.len()
        );
        let pris = m.blocks() * 512;
        assert!(
            pris < 16 << 20,
            "{pris} octets pris pour {} valeurs",
            porteurs.len()
        );
    }
    let db = ObrainDB::open(&base).unwrap();
    for (n, id) in &porteurs {
        let lu = db.get_node(*id).unwrap();
        let corps = lu.get_property("corps").and_then(Value::as_str);
        assert_eq!(corps, Some(texte(*n).as_str()));
    }
    let voisin = db.get_node(obrain_common::types::NodeId(porteurs[1].1.0 + 1));
    assert!(voisin.unwrap().get_property("corps").is_none());
}
