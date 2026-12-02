//! Pièce 0 #334 — couverture du code neuf (résolution d'identité d'écrivain), sans changer le comportement.
use obrain_substrate::SubstrateStore;
use obrain_substrate::writer_id::EcrivainOuverture;

fn base() -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "p0-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    let _ = SubstrateStore::create(&d).unwrap();
    d
}
fn is_child() -> bool {
    std::env::var("P0_CHILD").is_ok()
}
fn spawn_child(test: &str, key: &str, val: &str) {
    let exe = std::env::current_exe().unwrap();
    let mut c = std::process::Command::new(exe);
    c.args(["--exact", test, "--test-threads=1"])
        .env("P0_CHILD", "1")
        .env(key, val);
    assert!(c.status().unwrap().success(), "enfant {test} échoué");
}

#[test]
fn open_shared_write_pour_ecrivain_ouvert() {
    let d = base();
    let s =
        SubstrateStore::open_shared_write_pour_ecrivain(&d, EcrivainOuverture::Implicite).unwrap();
    assert!(!matches!(s.writer_id(), 0 | 1 | u64::MAX));
}

#[test]
fn implicite_sans_env_tire_une_identite() {
    let id = EcrivainOuverture::Implicite.resoudre().unwrap();
    assert!(!matches!(id, 0 | 1 | u64::MAX));
}

#[test]
fn implicite_env_valide() {
    if is_child() {
        assert_eq!(EcrivainOuverture::Implicite.resoudre().unwrap(), 31337);
    } else {
        spawn_child("implicite_env_valide", "OBRAIN_WRITER_ID", "31337");
    }
}

#[test]
fn implicite_env_invalide_est_erreur() {
    if is_child() {
        assert!(
            EcrivainOuverture::Implicite.resoudre().is_err(),
            "env non-u64 => Err"
        );
    } else {
        spawn_child(
            "implicite_env_invalide_est_erreur",
            "OBRAIN_WRITER_ID",
            "pas-un-u64",
        );
    }
}

#[test]
fn implicite_env_reserve_est_erreur() {
    if is_child() {
        assert!(
            EcrivainOuverture::Implicite.resoudre().is_err(),
            "env=0 reserve => Err"
        );
    } else {
        spawn_child("implicite_env_reserve_est_erreur", "OBRAIN_WRITER_ID", "0");
    }
}
