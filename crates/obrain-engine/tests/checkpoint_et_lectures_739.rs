//! obrain#739 : `wal_checkpoint` vide le WAL, et lire n'y écrit rien.

use obrain_engine::ObrainDB;

#[test]
fn wal_checkpoint_vide_le_wal_et_garde_les_donnees() {
    let dossier = tempfile::tempdir().unwrap();
    let base = dossier.path().join("base");
    let db = ObrainDB::open(&base).unwrap();
    for i in 0..200 {
        db.execute(&format!("INSERT (:N {{i: {i}}})")).unwrap();
    }
    let wal = || std::fs::metadata(base.join("substrate.wal")).unwrap().len();
    let plein = wal();
    db.wal_checkpoint().unwrap();
    assert!(wal() < plein / 20, "{} octets sur {plein}", wal());
    // Une transaction ouverte a besoin de ce que le WAL en dit : il le garde, et le dit.
    let mut s = db.session();
    s.begin_transaction().unwrap();
    s.execute("INSERT (:N {i: 200})").unwrap();
    assert!(db.wal_checkpoint().is_err());
    s.commit().unwrap();
    drop(s);
    db.wal_checkpoint().unwrap();
    db.close().unwrap();
    let db = ObrainDB::open_read_only(&base).unwrap();
    assert!(db.wal_checkpoint().is_err(), "un lecteur n'écrit rien");
    assert_eq!(db.node_count(), 201);
}

#[test]
fn une_transaction_qui_ne_fait_que_lire_n_ecrit_rien() {
    let dossier = tempfile::tempdir().unwrap();
    let base = dossier.path().join("base");
    let db = ObrainDB::open(&base).unwrap();
    db.execute("INSERT (:N {i: 1})").unwrap();
    let store = db.substrate_handle().expect("base sur disque");
    let wal = base.join("substrate.wal");
    let mesurer = || (std::fs::metadata(&wal).unwrap().len(), store.wal_fsyncs());
    let avant = mesurer();
    for _ in 0..20 {
        let mut s = db.session();
        s.begin_transaction().unwrap();
        s.execute("MATCH (n:N) RETURN n.i").unwrap();
        s.commit().unwrap();
    }
    assert_eq!(mesurer(), avant);
    // Lire puis écrire scelle, comme avant.
    let mut s = db.session();
    s.begin_transaction().unwrap();
    s.execute("MATCH (n:N) RETURN n.i").unwrap();
    s.execute("MATCH (n:N) SET n.i = 2").unwrap();
    s.commit().unwrap();
    assert!(mesurer() > avant);
}
