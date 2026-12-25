//! L'import natif doit refuser le lot entier avant d'inscrire les noms
//! ou d'écrire le préfixe valide. Les nœuds du lot occupent les slots 1..=n.
#![cfg(feature = "wal")]

use obrain_common::types::{EdgeId, NodeId};
use obrain_engine::ObrainDB;

fn verifier_refus(labels: &[&str], src: &[u32], dst: &[u32], types: &[&str]) {
    for emprunt in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        {
            let db = ObrainDB::open_substrate(dir.path()).unwrap();
            let importer = |noms: &[&str], de: &[u32], vers: &[u32], liens: &[&str]| {
                if emprunt {
                    db.bulk_import_refs(noms, de, vers, liens)
                } else {
                    let noms: Vec<_> = noms.iter().map(|s| (*s).to_owned()).collect();
                    let liens: Vec<_> = liens.iter().map(|s| (*s).to_owned()).collect();
                    db.bulk_import(&noms, de, vers, &liens)
                }
            };
            let wal = db.substrate_handle().unwrap().writer().wal();
            let avant = wal.offset();
            assert_eq!(importer(&[], &[], &[], &[]).unwrap(), (0, 0));
            let resultat = importer(labels, src, dst, types);
            assert!(
                resultat.is_err(),
                "emprunt={emprunt}, {src:?} → {dst:?}, types={types:?} : {resultat:?}"
            );
            assert_eq!((db.node_count(), db.edge_count()), (0, 0));
            assert_eq!((db.label_count(), db.edge_type_count()), (0, 0));
            assert_eq!(wal.offset(), avant);

            // Le refus laisse la base disponible pour un lot corrigé.
            let ok = importer(&["A", "B"], &[2, 1], &[1, 1], &["R", "S"]).unwrap();
            assert_eq!(ok, (2, 2));
            db.checkpoint().unwrap();
            db.close().unwrap();
        }
        let db = ObrainDB::open_read_only(dir.path()).unwrap();
        assert_eq!((db.node_count(), db.edge_count()), (2, 2));
        assert_eq!((db.label_count(), db.edge_type_count()), (2, 2));
        for (id, src, nom) in [(1, 2, "R"), (2, 1, "S")] {
            let lien = db.get_edge(EdgeId(id)).unwrap();
            assert_eq!((lien.src, lien.dst), (NodeId(src), NodeId(1)));
            assert_eq!(lien.edge_type.as_str(), nom);
        }
    }
}

#[test]
fn aucune_colonne_ne_peut_raccourcir_le_lot() {
    let labels = ["X", "Y"];
    verifier_refus(&labels, &[1], &[2, 1], &["T", "U"]);
    verifier_refus(&labels, &[1, 2], &[2], &["T", "U"]);
    verifier_refus(&labels, &[1, 2], &[2, 1], &["T"]);
}

#[test]
fn le_slot_zero_est_une_sentinelle() {
    verifier_refus(&["X", "Y"], &[1, 0], &[2, 1], &["T", "U"]);
    verifier_refus(&["X", "Y"], &[1, 2], &[2, 0], &["T", "U"]);
}

#[test]
fn une_extremite_hors_du_lot_ne_laisse_pas_de_prefixe() {
    verifier_refus(&["X", "Y"], &[1, 3], &[2, 1], &["T", "U"]);
    verifier_refus(&["X", "Y"], &[1, 2], &[2, 3], &["T", "U"]);
}

#[test]
fn une_arete_sans_aucun_noeud_est_refusee() {
    verifier_refus(&[], &[1], &[1], &["T"]);
}
