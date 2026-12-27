//! (obrain#721) Avant d'écrire une entité, une transaction la tient face aux autres processus, et
//! apprend s'ils l'ont changée depuis qu'elle lit.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use obrain_common::types::{NodeId, TransactionId};
use obrain_core::graph::GraphStoreMut;
use obrain_substrate::SubstrateStore;

const TENU: Result<(), &str> = Err("is being written by another process");
const CHANGE: Result<(), &str> =
    Err("was changed by another process since this transaction started");

fn vue(store: &Arc<SubstrateStore>) -> Arc<dyn GraphStoreMut> {
    (Arc::clone(store).vue_validee(Arc::new(AtomicU64::new(0)))).unwrap()
}

fn valider(store: &SubstrateStore, tx: TransactionId) {
    store.finalize_version_epochs(tx, obrain_common::types::EpochId::new(1));
    store.seal_commit(tx).unwrap();
}

#[test]
fn le_premier_tient_et_l_autre_apprend_ce_qu_il_a_manque() {
    let dossier = tempfile::tempdir().unwrap();
    let base = dossier.path().join("base");
    let (x, y) = {
        let s = SubstrateStore::create(&base).unwrap();
        let ids = (s.create_node(&["Doc"]), s.create_node(&["Doc"]));
        s.close().unwrap();
        ids
    };
    let ouvrir = || Arc::new(SubstrateStore::open_shared_write(&base).unwrap());
    let (a, b) = (ouvrir(), ouvrir());
    let (chez_a, chez_b) = (vue(&a), vue(&b));
    let (tx_a, tx_b) = (TransactionId::new(1_001), TransactionId::new(2_002));
    let depart = |s: &Arc<dyn GraphStoreMut>| s.position_des_pairs().unwrap();
    let (debut_a, debut_b) = (depart(&chez_a), depart(&chez_b));

    assert_eq!(chez_a.tenir_noeud(x, tx_a, debut_a), Ok(()));
    assert_eq!(chez_a.tenir_noeud(x, tx_a, debut_a), Ok(()), "déjà tenu");
    assert_eq!(chez_b.tenir_noeud(x, tx_b, debut_b), TENU);
    assert_eq!(
        chez_b.tenir_noeud(y, tx_b, debut_b),
        Ok(()),
        "un autre nœud"
    );

    valider(&a, tx_a);
    assert_eq!(chez_b.tenir_noeud(x, tx_b, debut_b), CHANGE);
    // Une transaction qui commence maintenant lit ce que l'autre a validé.
    let suivante = TransactionId::new(2_003);
    assert_eq!(chez_b.tenir_noeud(x, suivante, depart(&chez_b)), Ok(()));
}

#[test]
fn une_transaction_annulee_n_a_rien_change() {
    let dossier = tempfile::tempdir().unwrap();
    let base = dossier.path().join("base");
    SubstrateStore::create(&base).unwrap().close().unwrap();
    let ouvrir = || Arc::new(SubstrateStore::open_shared_write(&base).unwrap());
    let (a, b) = (ouvrir(), ouvrir());
    let x: NodeId = a.create_node(&["Doc"]);
    let (chez_a, chez_b) = (vue(&a), vue(&b));
    let debut = chez_b.position_des_pairs().unwrap();
    let tx = TransactionId::new(1_001);
    (chez_a.tenir_noeud(x, tx, chez_a.position_des_pairs().unwrap())).unwrap();
    assert_eq!(
        chez_b.tenir_noeud(x, TransactionId::new(2_002), debut),
        TENU
    );
    a.rollback_transaction_properties(tx);
    a.discard_uncommitted_versions(tx);
    assert_eq!(
        chez_b.tenir_noeud(x, TransactionId::new(2_002), debut),
        Ok(())
    );
}
