//! Le cache CSR doit être invalidé par une écriture d'un PAIR.
//!
//! L'époque des features est un atome PAR PROCESSUS : elle ne voit pas ce qu'un autre
//! écrivain fait dans la même base (mesuré :
//! `feature_epoch_ne_voit_pas_les_ecritures_d_un_pair`). `csr_cached` compte donc les
//! ajouts des pairs au WAL.
//!
//! Sans cette part de la clé, une base ouverte en écriture partagée
//! sert un CSR périmé en silence : HKS, Ricci, pas de chaleur, résistance
//! effective et géodésiques calculent sur une topologie qui n'existe plus.
use obrain_core::graph::GraphStoreMut;
use obrain_substrate::store::SubstrateStore;
use std::sync::Arc;

fn base(td: &tempfile::TempDir) -> std::path::PathBuf {
    let chemin = td.path().join("kb");
    let s = SubstrateStore::create(&chemin).unwrap();
    let a = s.create_node(&["N"]);
    let b = s.create_node(&["N"]);
    s.create_edge(a, b, "LIEN");
    s.flush().unwrap();
    drop(s);
    chemin
}

#[test]
fn sans_ecriture_le_cache_sert_le_meme_arc() {
    let td = tempfile::tempdir().unwrap();
    let chemin = base(&td);
    let s = SubstrateStore::open(&chemin).unwrap();
    let c1 = s.csr_cached();
    let c2 = s.csr_cached();
    assert!(
        Arc::ptr_eq(&c1, &c2),
        "deux appels sans écriture doivent rendre le MÊME Arc : sinon le cache ne sert à rien"
    );
}

#[test]
fn une_ecriture_d_un_pair_invalide_le_cache() {
    let td = tempfile::tempdir().unwrap();
    let chemin = base(&td);
    let a = SubstrateStore::open_shared_write(&chemin).unwrap();
    let b = SubstrateStore::open_shared_write(&chemin).unwrap();

    let avant = a.csr_cached();
    let n1 = b.create_node(&["N"]);
    let n2 = b.create_node(&["N"]);
    b.create_edge(n1, n2, "LIEN");
    let apres = a.csr_cached();

    assert!(
        !Arc::ptr_eq(&avant, &apres),
        "l'écriture d'un PAIR n'a pas invalidé le cache de A : le CSR servi est périmé, \
         et rien ne le signale"
    );
}

/// Un checkpoint ramène le WAL à zéro, et les mêmes écritures à la même taille : la clé ne
/// doit pas redevenir celle d'avant (obrain#292).
#[test]
fn un_wal_tronque_puis_revenu_a_la_meme_taille() {
    let td = tempfile::tempdir().unwrap();
    let chemin = base(&td);
    let a = SubstrateStore::open_shared_write(&chemin).unwrap();
    let lecteur = SubstrateStore::open_read_only(&chemin).unwrap();
    let b = SubstrateStore::open_shared_write(&chemin).unwrap();
    let (n1, n2) = (b.create_node(&["N"]), b.create_node(&["N"]));
    // La première relation d'un nœud n'a pas de maillon à journaliser, les suivantes si.
    b.create_edge(n1, n2, "LIEN");
    b.checkpoint().unwrap();
    let wal = chemin.join("substrate.wal");
    let mut tailles = std::collections::BTreeSet::new();
    for tour in 0..5 {
        b.create_edge(n1, n2, "LIEN");
        tailles.insert(wal.metadata().unwrap().len());
        std::thread::sleep(std::time::Duration::from_millis(30));
        for (qui, s) in [("pair", &a), ("lecteur", &lecteur)] {
            // Vu, puis posé : le second appel est celui que le cache garde.
            s.csr_cached();
            std::thread::sleep(std::time::Duration::from_millis(30));
            let garde = s.csr_cached();
            assert_eq!(garde.edges.len(), tour + 3, "{qui}, tour {tour}");
            assert!(Arc::ptr_eq(&garde, &s.csr_cached()), "{qui} : pas gardé");
        }
        b.checkpoint().unwrap();
    }
    assert_eq!(tailles.len(), 1, "le WAL devait revenir à la même taille");
}
