//! Public-API witness for a conversation head CAS. This is a storage test,
//! not host authentication or a durable conversation implementation.
//! The process case deliberately tests the shared-write boundary, not only
//! independent WAL reservations. A failure is an observation to investigate.
#![cfg(unix)]

use std::{
    fs,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use obrain_common::types::{NodeId, Value};
use obrain_core::graph::GraphStoreMut as _;
use obrain_substrate::{
    ReferenceTentative, SubstrateStore,
    store::{
        EcrivainOuverture, EtatPropriete, IssuePublication, ModePublication, ResolutionEffet,
        TransformationPrete,
    },
};
use sha2::{Digest, Sha256};

const HEAD: &str = "conversation_head_cas_witness_v1";
const ROOT: &str = "OBRAIN_HEAD_CAS_WITNESS_DIRECTORY";
const ROLE: &str = "OBRAIN_HEAD_CAS_WITNESS_ROLE";
const NONCE: &str = "OBRAIN_HEAD_CAS_WITNESS_NONCE";
const PREFIX: &str = "obrain-head-cas-";
const MARKER_LIMIT: u64 = 4096;
const ROUNDS: usize = 8;
const TIMEOUT: Duration = Duration::from_secs(60);

fn digest(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn initial(round: usize) -> String {
    format!("witness/v1|scope-synthetic|epoch-1|round-{round}|rev-0|genesis")
}

fn candidate(round: usize, role: &str) -> String {
    format!(
        "witness/v1|scope-synthetic|epoch-1|round-{round}|rev-1|{role}|prev-{}",
        digest(&initial(round))
    )
}

fn atomic_file(path: &Path, bytes: &[u8]) {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).unwrap();
    fs::rename(tmp, path).unwrap();
}

fn marker(root: &Path, round: usize, role: &str, phase: &str) -> PathBuf {
    root.join(format!("{round}-{role}-{phase}"))
}

fn wait_for(path: &Path) {
    let until = Instant::now() + TIMEOUT;
    while !path.exists() {
        assert!(Instant::now() < until, "timeout: {}", path.display());
        thread::sleep(Duration::from_millis(2));
    }
}

fn provision(root: &Path) -> Vec<NodeId> {
    let s = SubstrateStore::create(root.join("db")).unwrap();
    let ids: Vec<_> = (0..ROUNDS)
        .map(|r| {
            let id = s.create_node(&["HeadCasWitness"]);
            s.set_node_property(id, HEAD, Value::from(initial(r).as_str()));
            assert_eq!(
                s.capturer_precondition(id, &[HEAD])
                    .unwrap()
                    .valeur_capturee(HEAD),
                Some(&Value::from(initial(r).as_str()))
            );
            id
        })
        .collect();
    s.fsync_wal().unwrap();
    s.close().unwrap();
    let text = ids
        .iter()
        .map(|id| id.0.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    atomic_file(&root.join("nodes"), text.as_bytes());
    ids
}

// The expected value is compared against the *same opaque capture* used
// for preparation; a separate read would introduce a TOCTOU.
fn prepare_expected(
    s: &SubstrateStore,
    id: NodeId,
    expected: &str,
    proposed: &str,
) -> Option<TransformationPrete> {
    let captured = s.capturer_precondition(id, &[HEAD]).unwrap();
    if captured.valeur_capturee(HEAD) != Some(&Value::from(expected)) {
        return None;
    }
    Some(
        s.preparer_transformation(
            id,
            &[(HEAD, Value::from(proposed))],
            &captured,
            ModePublication::Strict,
        )
        .unwrap(),
    )
}

fn writer(s: &SubstrateStore, root: &Path, ids: &[NodeId], role: &str) {
    for (r, &id) in ids.iter().enumerate() {
        let expected = initial(r);
        let proposed = candidate(r, role);
        let prepared = prepare_expected(s, id, &expected, &proposed)
            .expect("both actual writers must capture exactly r0");
        // Preserve the actual attempt reference BEFORE publication, while
        // both candidates are still on private chains.
        let reference = prepared.reference_tentative();
        atomic_file(&marker(root, r, role, "ref"), &reference.to_bytes());
        atomic_file(
            &marker(root, r, role, "ready"),
            digest(&expected).as_bytes(),
        );
        wait_for(&marker(root, r, "both", "go"));
        let issue = s.publier_si_precondition_intacte(prepared);
        let status = match issue {
            Ok(IssuePublication::PublieIntegrale) => match s.fsync_wal() {
                Ok(()) => "won-and-fsynced".to_string(),
                Err(e) => format!("unknown-after-publication: {e:?}"),
            },
            Ok(IssuePublication::ConflitPrecondition) => "conflict".to_string(),
            Ok(other) => format!("unexpected-publication: {other:?}"),
            Err(e) => format!("publication-error: {e:?}"),
        };
        // Do not retry on conflict, error or ambiguous fsync.
        atomic_file(&marker(root, r, role, "result"), status.as_bytes());
    }
}

fn coordinate(root: &Path) {
    for r in 0..ROUNDS {
        for role in ["a", "b"] {
            let ready = marker(root, r, role, "ready");
            wait_for(&ready);
            assert_eq!(fs::read_to_string(ready).unwrap(), digest(&initial(r)));
        }
        atomic_file(&marker(root, r, "both", "go"), b"go");
        for role in ["a", "b"] {
            wait_for(&marker(root, r, role, "result"));
            eprintln!(
                "round={r}, writer={role}, status={}",
                fs::read_to_string(marker(root, r, role, "result")).unwrap()
            );
        }
    }
}

fn verify_cold(root: &Path, ids: &[NodeId]) {
    let s = SubstrateStore::open(root.join("db")).unwrap();
    let mut failures = Vec::new();
    for (r, &id) in ids.iter().enumerate() {
        let a = fs::read_to_string(marker(root, r, "a", "result")).unwrap();
        let b = fs::read_to_string(marker(root, r, "b", "result")).unwrap();
        let winner = match (a.as_str(), b.as_str()) {
            ("won-and-fsynced", "conflict") => Some("a"),
            ("conflict", "won-and-fsynced") => Some("b"),
            _ => None,
        };
        let observed = s.lire_etat_propriete(id, HEAD);
        eprintln!("round={r}, persisted={observed:?}");
        if let Some(winner) = winner {
            let expected = candidate(r, winner);
            match &observed {
                Ok(EtatPropriete::Presente { valeur, .. })
                    if valeur == &Value::from(expected.as_str()) => {}
                _ => failures.push(format!("round {r}: acknowledged winner not persisted")),
            }
            // Fresh capture from the reopened, independently observed store:
            // a host presenting old rev+digest cannot prepare a new write.
            if prepare_expected(&s, id, &initial(r), &candidate(r, "stale")).is_some() {
                failures.push(format!(
                    "round {r}: stale expected head not refused by capture"
                ));
            }
        } else {
            failures.push(format!(
                "round {r}: expected one durable winner, got {a} / {b}"
            ));
        }
        // Also resolve references on failed rounds; never discard a lost
        // winner's history merely because the pair violated the CAS contract.
        for role in ["a", "b"] {
            let bytes = fs::read(marker(root, r, role, "ref")).unwrap();
            let reference = ReferenceTentative::from_bytes(&bytes).unwrap();
            assert_eq!(reference.cible(), id);
            match s.resoudre_reference(&reference) {
                Ok(resolution) => {
                    assert_eq!(resolution.nb_effets(), 1);
                    let engage = resolution.effet(0).etat() == ResolutionEffet::Engage;
                    eprintln!("round={r}, writer={role}, historical_engage={engage}");
                    if let Some(winner) = winner
                        && engage != (role == winner)
                    {
                        failures.push(format!("round {r}: inconsistent historical attempt {role}"));
                    }
                }
                Err(e) => {
                    eprintln!("round={r}, writer={role}, historical_error={e:?}");
                    failures.push(format!(
                        "round {r}: cannot resolve historical attempt {role}"
                    ));
                }
            }
            // Non-Engage is NOT proof of absence, only a native conflict
            // response together with the persisted winner establishes refusal.
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn native_head_cas_two_threads_same_arc() {
    let tmp = tempfile::tempdir().unwrap();
    let ids = provision(tmp.path());
    let store = Arc::new(SubstrateStore::open(tmp.path().join("db")).unwrap());
    thread::scope(|scope| {
        for role in ["a", "b"] {
            let s = Arc::clone(&store);
            let root = tmp.path();
            let ids = &ids;
            scope.spawn(move || writer(&s, root, ids, role));
        }
        coordinate(tmp.path());
    });
    store.close().unwrap();
    drop(store);
    verify_cold(tmp.path(), &ids);
}

struct ChildGuard(Child);

impl ChildGuard {
    fn finish(&mut self) {
        let until = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert!(status.success(), "writer exited: {status}");
                return;
            }
            assert!(Instant::now() < until, "writer did not exit");
            thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

// This is an accidental-base access guard for the test launcher, not an IAM
// protocol. The parent creates a private TempDir and a fresh random marker,
// binds the root and db inode identities, and keeps ownership until children
// exit. No path is opened as an Obrain database until this guard succeeds.
fn launch_marker_path(root: &Path, nonce: &str) -> PathBuf {
    root.join(format!("launch-{nonce}"))
}

fn launch_marker_bytes(root: &Path, nonce: &str) -> Vec<u8> {
    let dir = fs::symlink_metadata(root).unwrap();
    let db = fs::symlink_metadata(root.join("db")).unwrap();
    assert!(dir.is_dir() && db.is_dir());
    assert_eq!(db.uid(), dir.uid());
    format!(
        "obrain-head-cas-launch/v1\n{nonce}\n{}\n{}:{}\n{}:{}\n",
        root.to_str().expect("test temp path must be UTF-8"),
        dir.dev(),
        dir.ino(),
        db.dev(),
        db.ino()
    )
    .into_bytes()
}

fn read_launch_file(path: &Path, owner: u32) -> Vec<u8> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .expect("test launch file missing or unreadable");
    let metadata = file.metadata().unwrap();
    assert!(metadata.is_file() && metadata.uid() == owner);
    assert!(metadata.len() <= MARKER_LIMIT);
    let mut bytes = Vec::new();
    file.take(MARKER_LIMIT + 1).read_to_end(&mut bytes).unwrap();
    assert!(bytes.len() as u64 <= MARKER_LIMIT);
    bytes
}

fn check_child_launch(raw: &Path, nonce: &str) -> (PathBuf, Vec<NodeId>) {
    assert!(
        nonce.len() == 64
            && nonce
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid test launch nonce"
    );
    assert!(raw.is_absolute());
    let root = raw.canonicalize().expect("test launch root missing");
    assert_eq!(root, raw, "test launch root must be canonical");
    let temp_parent = std::env::temp_dir().canonicalize().unwrap();
    assert_eq!(root.parent(), Some(temp_parent.as_path()));
    assert!(
        root.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(PREFIX))
    );
    let dir = fs::symlink_metadata(&root).unwrap();
    assert!(dir.is_dir() && dir.mode() & 0o077 == 0);
    let db = root.join("db");
    let db_meta = fs::symlink_metadata(&db).unwrap();
    assert!(db_meta.is_dir() && db_meta.uid() == dir.uid());
    assert_eq!(db.canonicalize().unwrap(), db);
    let actual = read_launch_file(&launch_marker_path(&root, nonce), dir.uid());
    assert_eq!(actual, launch_marker_bytes(&root, nonce));
    let bytes = read_launch_file(&root.join("nodes"), dir.uid());
    let ids: Vec<_> = std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .map(|s| NodeId(s.parse().unwrap()))
        .collect();
    assert_eq!(ids.len(), ROUNDS);
    (root, ids)
}

#[test]
fn native_head_cas_two_shared_processes() {
    // All three variables are a child launch protocol, not arbitrary base
    // selection. Any partial or malformed protocol fails closed before open.
    match (
        std::env::var_os(ROOT),
        std::env::var_os(ROLE),
        std::env::var_os(NONCE),
    ) {
        (Some(root), Some(role), Some(nonce)) => {
            let role = role.into_string().expect("invalid test role encoding");
            let nonce = nonce.into_string().expect("invalid test nonce encoding");
            let declared_writer = match role.as_str() {
                "a" => 0x5EED_0000_0000_0011,
                "b" => 0x5EED_0000_0000_0012,
                _ => panic!("invalid test role"),
            };
            let (root, ids) = check_child_launch(Path::new(&root), &nonce);
            let s = SubstrateStore::open_shared_write_pour_ecrivain(
                root.join("db"),
                EcrivainOuverture::Id(declared_writer),
            )
            .unwrap();
            writer(&s, &root, &ids, &role);
            // All successful attempts were explicitly fsynced before receipts.
            // No close while the peer is still publishing.
            wait_for(&root.join("done"));
            drop(s);
            return;
        }
        (None, None, None) => {}
        _ => panic!("incomplete test child launch protocol"),
    }
    let tmp = tempfile::Builder::new().prefix(PREFIX).tempdir().unwrap();
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let ids = provision(&root);
    let nonce = rand::random::<[u8; 32]>()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let marker = launch_marker_bytes(&root, &nonce);
    atomic_file(&launch_marker_path(&root, &nonce), &marker);
    // Keep tmp alive until both children have exited and the independent
    // cold oracle has finished. The launch marker names this root AND db.
    let mut children: Vec<_> = ["a", "b"]
        .into_iter()
        .map(|role| {
            ChildGuard(
                Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "native_head_cas_two_shared_processes",
                        "--nocapture",
                    ])
                    .env(ROOT, &root)
                    .env(ROLE, role)
                    .env(NONCE, &nonce)
                    .spawn()
                    .unwrap(),
            )
        })
        .collect();
    coordinate(&root);
    atomic_file(&root.join("done"), b"done");
    for child in &mut children {
        child.finish();
    }
    verify_cold(&root, &ids);
}
