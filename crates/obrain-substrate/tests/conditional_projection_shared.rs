//! Deterministic complement to the unmodified two-process CAS witness.
//! Two independent long-lived writer views of one disposable store. Neither
//! view is recreated between capture and the peer's publication.
#![cfg(unix)]

use obrain_common::types::{NodeId, Value};
use obrain_core::graph::GraphStoreMut as _;
use obrain_substrate::{
    SubstrateStore,
    store::{EcrivainOuverture, EtatPropriete, IssuePublication, ModePublication, ResolutionEffet},
};

const HEAD: &str = "conditional_head";
const NEW: &str = "conditional_dependency_declared_by_peer";

fn fixture() -> (tempfile::TempDir, NodeId, NodeId) {
    let dir = tempfile::tempdir().unwrap();
    let db = SubstrateStore::create(dir.path()).unwrap();
    let a = db.create_node(&["ConditionalProjectionWitness"]);
    let b = db.create_node(&["ConditionalProjectionWitness"]);
    for id in [a, b] {
        db.set_node_property(id, HEAD, Value::from("r0"));
    }
    db.close().unwrap();
    drop(db);
    (dir, a, b)
}

fn writer(dir: &tempfile::TempDir, id: u64) -> SubstrateStore {
    SubstrateStore::open_shared_write_pour_ecrivain(dir.path(), EcrivainOuverture::Id(id)).unwrap()
}

fn zone_lengths(dir: &tempfile::TempDir) -> (u64, u64) {
    let len = |name| std::fs::metadata(dir.path().join(name)).unwrap().len();
    (len("substrate.props.v2"), len("substrate.props.heap.v2"))
}

#[test]
fn old_projection_refuses_stale_and_peer_declared_dependency() {
    let (dir, stale, absent) = fixture();
    let a = writer(&dir, 0x5EED_0000_0000_0021);
    let b = writer(&dir, 0x5EED_0000_0000_0022);

    let pre = a.capturer_precondition(stale, &[HEAD]).unwrap();
    let stale_attempt = a
        .preparer_transformation(
            stale,
            &[(HEAD, Value::from("stale"))],
            &pre,
            ModePublication::Strict,
        )
        .unwrap();
    let pre = a.capturer_precondition(absent, &[HEAD, NEW]).unwrap();
    assert!(pre.valeur_capturee(NEW).is_none());
    let absent_attempt = a
        .preparer_transformation(
            absent,
            &[(HEAD, Value::from("must-not-publish"))],
            &pre,
            ModePublication::Strict,
        )
        .unwrap();

    // Force actual growth of BOTH files after a's last access. No writer
    // reopens and no manual remapping is performed by the test.
    let (props_before, heap_before) = zone_lengths(&dir);
    let mut grown = None;
    for n in 0..64 {
        let text = format!("peer-r1-{n}:{}", "x".repeat(2200));
        let pre = b.capturer_precondition(stale, &[HEAD]).unwrap();
        let prepared = b
            .preparer_transformation(
                stale,
                &[(HEAD, Value::from(text.as_str()))],
                &pre,
                ModePublication::Strict,
            )
            .unwrap();
        let reference = prepared.reference_tentative();
        assert_eq!(
            b.publier_si_precondition_intacte(prepared).unwrap(),
            IssuePublication::PublieIntegrale
        );
        let (props_after, heap_after) = zone_lengths(&dir);
        if props_after > props_before && heap_after > heap_before {
            grown = Some((text, reference));
            break;
        }
    }
    let (text, reference) = grown.expect("both zones must grow in the bounded fixture");
    b.fsync_wal().unwrap();

    // NEW was absent from both the captured node and the old writer's local
    // key registry. Only b interns and publishes it; a must see that change
    // without performing a write to its registry.
    let pre = b.capturer_precondition(absent, &[NEW]).unwrap();
    assert!(pre.valeur_capturee(NEW).is_none());
    let prepared = b
        .preparer_transformation(
            absent,
            &[(NEW, Value::from(text.as_str()))],
            &pre,
            ModePublication::Strict,
        )
        .unwrap();
    let new_reference = prepared.reference_tentative();
    assert_eq!(
        b.publier_si_precondition_intacte(prepared).unwrap(),
        IssuePublication::PublieIntegrale
    );
    b.fsync_wal().unwrap();

    assert_eq!(
        a.publier_si_precondition_intacte(stale_attempt).unwrap(),
        IssuePublication::ConflitPrecondition
    );
    assert_eq!(
        a.publier_si_precondition_intacte(absent_attempt).unwrap(),
        IssuePublication::ConflitPrecondition
    );
    assert!(matches!(
        a.lire_etat_propriete(absent, NEW).unwrap(),
        EtatPropriete::Presente { valeur, .. } if valeur == Value::from(text.as_str())
    ));
    for reference in [&reference, &new_reference] {
        let res = a.resoudre_reference(reference).unwrap();
        assert_eq!(res.nb_effets(), 1);
        assert_eq!(res.effet(0).etat(), ResolutionEffet::Engage);
    }
    drop(a);
    drop(b);

    // Independent cold reader, exact content and no partial loser effects.
    let cold = SubstrateStore::open(dir.path()).unwrap();
    assert!(matches!(
        cold.lire_etat_propriete(stale, HEAD).unwrap(),
        EtatPropriete::Presente { valeur, .. } if valeur == Value::from(text.as_str())
    ));
    assert!(matches!(
        cold.lire_etat_propriete(absent, HEAD).unwrap(),
        EtatPropriete::Presente { valeur, .. } if valeur == Value::from("r0")
    ));
    assert!(matches!(
        cold.lire_etat_propriete(absent, NEW).unwrap(),
        EtatPropriete::Presente { valeur, .. } if valeur == Value::from(text.as_str())
    ));
}
