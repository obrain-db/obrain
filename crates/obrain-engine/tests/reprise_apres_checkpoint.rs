//! La reprise après un arrêt brutal, quand le journal a regrossi depuis son dernier
//! checkpoint.
#![cfg(all(feature = "cypher", unix))]

use std::process::Command;

use obrain_engine::ObrainDB;

const ROLE: &str = "OBRAIN_TEST_REPRISE_APRES_CHECKPOINT";

/// Le dictionnaire dit où reprendre le journal, tel que le dernier flush l'a trouvé. Vidé
/// depuis, le journal a dépassé cette position : elle n'y désigne plus rien.
#[test]
fn ce_qui_suit_un_checkpoint_revient_apres_un_kill9() {
    if let Ok(base) = std::env::var(ROLE) {
        let db = ObrainDB::open(&base).unwrap();
        let creer = |de: u32, a: u32| {
            for i in de..a {
                let texte = "x".repeat((i % 40) as usize);
                (db.session())
                    .execute_cypher(&format!("CREATE (:N {{i: {i}, t: '{texte}'}})"))
                    .unwrap();
            }
        };
        creer(0, 300);
        db.checkpoint().unwrap();
        creer(300, 900);
        // SAFETY: `kill` sur soi-même : rien ne se ferme, comme un arrêt brutal.
        #[allow(unsafe_code)]
        unsafe {
            libc::kill(std::process::id() as i32, libc::SIGKILL)
        };
        unreachable!()
    }
    let dossier = tempfile::tempdir().unwrap();
    let base = dossier.path().join("base");
    let fin = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ce_qui_suit_un_checkpoint_revient_apres_un_kill9",
        ])
        .env(ROLE, &base)
        .env("OBRAIN_WAL_CHECKPOINT_BYTES", "20000")
        .status()
        .unwrap();
    assert!(!fin.success());
    let db = ObrainDB::open(&base).unwrap();
    let lignes = (db.session())
        .execute_cypher("MATCH (n:N) RETURN count(n), count(DISTINCT n.i), count(n.t)")
        .unwrap()
        .rows;
    assert_eq!(
        format!("{lignes:?}"),
        "[[Int64(900), Int64(900), Int64(900)]]"
    );
    db.close().unwrap();
}
