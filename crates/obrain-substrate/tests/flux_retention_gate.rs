//! Qualification gate, not a retention implementation.
//! All stores are disposable. Children have one explicit role and never spawn.
//! Commands/ACKs order operations; polling only observes rendezvous/exit deadlines.
#![cfg(all(unix, feature = "points-de-crash"))]

use std::io::{BufRead as _, Write as _};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use obrain_common::types::{EpochId, TransactionId};
use obrain_core::graph::GraphStoreMut as _;
use obrain_substrate::SubstrateStore;
use obrain_substrate::flux_commits::{AbonneDurable, FluxCommits, Lecture, LotFlux};
use obrain_substrate::wal_io::{ElectionCheckpoint, lire_ancre_durable};

const TIMEOUT: Duration = Duration::from_secs(20);

fn lot(result: Lecture) -> LotFlux {
    match result {
        Lecture::Lot(batch) => batch,
        other => panic!("expected a batch: {other:?}"),
    }
}

fn reply(message: impl std::fmt::Display) {
    // The leading newline separates the protocol from libtest's status prefix.
    println!("\nWIRE {message}");
    std::io::stdout().flush().unwrap();
}

#[test]
fn child_entry() {
    let Ok(role) = std::env::var("RETENTION_ROLE") else {
        return;
    };
    assert!(matches!(
        role.as_str(),
        "writer" | "checkpoint" | "subscriber"
    ));
    let directory = std::path::PathBuf::from(std::env::var_os("RETENTION_DIR").unwrap());
    let identity: u64 = std::env::var("RETENTION_ID").unwrap().parse().unwrap();
    let store =
        (role != "subscriber").then(|| SubstrateStore::open_shared_write(&directory).unwrap());
    if let Some(store) = &store {
        store.definir_seuil_checkpoint(0);
    }
    let mut subscriber = (role == "subscriber").then(|| {
        AbonneDurable::ouvrir(
            directory.join("substrate.wal"),
            directory.join("consumer.cursor"),
        )
        .unwrap()
    });
    let mut serial = 2;
    let mut pending = None;
    reply(format!("READY {} {role}", std::process::id()));
    for line in std::io::stdin().lock().lines() {
        match line.unwrap().as_str() {
            "BEGIN" => {
                assert_eq!(role, "writer");
                assert!(pending.is_none());
                let tx = TransactionId::new((identity << 32) | serial);
                serial += 1;
                let node = store.as_ref().unwrap().create_node_versioned(
                    &["RetentionGate"],
                    EpochId::new(1),
                    tx,
                );
                pending = Some((tx, node));
                reply(format!("BEGIN {} {}", tx.0, node.0));
            }
            "COMMIT" => {
                let (tx, node) = pending.take().unwrap();
                store.as_ref().unwrap().seal_commit(tx).unwrap();
                reply(format!("COMMIT {} {}", tx.0, node.0));
            }
            "CHECKPOINT" => {
                assert_eq!(role, "checkpoint");
                let outcome = store.as_ref().unwrap().checkpoint_elu().unwrap();
                assert!(outcome.fait(), "{outcome:?}");
                reply(format!("CHECKPOINT {outcome:?}"));
            }
            "READ" => reply(format!(
                "READ {:?}",
                subscriber.as_ref().unwrap().prochain().unwrap()
            )),
            "ACK" => {
                let subscriber = subscriber.as_mut().unwrap();
                let batch = lot(subscriber.prochain().unwrap());
                subscriber.confirmer(batch.suivant).unwrap();
                reply(format!("ACK {:?}", batch.suivant));
            }
            "STOP" => {
                reply("STOP");
                // Explicit exit avoids implicit store drop/flush in the fixture.
                std::process::exit(0);
            }
            command => panic!("invalid command {command}"),
        }
    }
}

struct Peer {
    process: Child,
    input: ChildStdin,
    output: Receiver<String>,
    reader: Option<JoinHandle<()>>,
}

impl Peer {
    fn spawn(directory: &Path, role: &str, identity: u64, pause: Option<&str>) -> Self {
        assert!(
            std::env::var_os("RETENTION_ROLE").is_none(),
            "no nested children"
        );
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "child_entry",
                "--nocapture",
                "--quiet",
                "--test-threads=1",
            ])
            .env("RETENTION_ROLE", role)
            .env("RETENTION_DIR", directory)
            .env("RETENTION_ID", identity.to_string())
            .env_remove("OBRAIN_SUBSTRATE_POINT_REPRISE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(pause) = pause {
            command.env("OBRAIN_SUBSTRATE_POINT_REPRISE", pause);
        }
        let mut process = command.spawn().unwrap();
        let input = process.stdin.take().unwrap();
        let stdout = process.stdout.take().unwrap();
        let (sender, output) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some(message) = line.strip_prefix("WIRE ")
                    && sender.send(message.to_owned()).is_err()
                {
                    break;
                }
            }
        });
        let mut peer = Self {
            process,
            input,
            output,
            reader: Some(reader),
        };
        let ready = peer.receive("READY");
        assert_eq!(ready, format!("{} {role}", peer.process.id()));
        eprintln!("[gate] role={role} pid={}", peer.process.id());
        peer
    }

    fn send(&mut self, command: &str) {
        writeln!(self.input, "{command}").unwrap();
        self.input.flush().unwrap();
    }

    fn receive(&mut self, expected: &str) -> String {
        let message = self
            .output
            .recv_timeout(TIMEOUT)
            .expect("bounded child response");
        let (tag, body) = message.split_once(' ').unwrap_or((&message, ""));
        assert_eq!(tag, expected, "pid={} {message}", self.process.id());
        body.to_owned()
    }

    fn command(&mut self, command: &str) -> String {
        self.send(command);
        self.receive(command)
    }

    fn ids(&mut self, command: &str) -> Vec<u64> {
        self.command(command)
            .split_whitespace()
            .map(|n| n.parse().unwrap())
            .collect()
    }

    fn stop(mut self) {
        self.command("STOP");
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            assert!(Instant::now() < deadline, "bounded child exit");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        if let Some(reader) = self.reader.take() {
            reader.join().unwrap();
        }
    }
}

fn fixture() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let store = SubstrateStore::create(temp.path()).unwrap();
    store.create_node(&["Seed"]);
    store.flush().unwrap();
    drop(store);
    temp
}

#[test]
fn allocation_a_b_ack_b_a_and_real_subscriber_restart() {
    let temp = fixture();
    let wal = temp.path().join("substrate.wal");
    let mut a = Peer::spawn(temp.path(), "writer", 1, None);
    let mut b = Peer::spawn(temp.path(), "writer", 2, None);
    let mut subscriber = Peer::spawn(temp.path(), "subscriber", 0, None);
    subscriber.command("ACK");
    let a_ids = a.ids("BEGIN");
    let b_ids = b.ids("BEGIN");
    assert!(a_ids[0] < b_ids[0] && a_ids[1] < b_ids[1]);
    assert_eq!(b.ids("COMMIT"), b_ids);
    eprintln!(
        "[gate] ACK order=1 B pid={} tx={} node={}",
        b.process.id(),
        b_ids[0],
        b_ids[1]
    );
    assert_eq!(a.ids("COMMIT"), a_ids);
    eprintln!(
        "[gate] ACK order=2 A pid={} tx={} node={}",
        a.process.id(),
        a_ids[0],
        a_ids[1]
    );
    let batch = lot(FluxCommits::new(&wal).lire(None).unwrap());
    assert_eq!(
        batch.commits.iter().map(|c| c.tx).collect::<Vec<_>>(),
        vec![b_ids[0], a_ids[0]]
    );
    assert!(batch.commits[0].lsn < batch.commits[1].lsn);
    eprintln!("[gate] ordered commits={:?}", batch.commits);
    let unacknowledged = subscriber.command("READ");
    let old_pid = subscriber.process.id();
    subscriber.stop();
    let mut restarted = Peer::spawn(temp.path(), "subscriber", 0, None);
    assert_ne!(old_pid, restarted.process.id());
    assert_eq!(
        restarted.command("READ"),
        unacknowledged,
        "exact replay after OS restart"
    );
    restarted.command("ACK");
    let cursor = AbonneDurable::ouvrir(&wal, temp.path().join("consumer.cursor"))
        .unwrap()
        .curseur()
        .unwrap();
    restarted.stop();
    let mut restarted_again = Peer::spawn(temp.path(), "subscriber", 0, None);
    assert!(
        lot(FluxCommits::new(&wal).lire(Some(cursor)).unwrap())
            .commits
            .is_empty()
    );
    let c_ids = a.ids("BEGIN");
    a.ids("COMMIT");
    let next = lot(FluxCommits::new(&wal).lire(Some(cursor)).unwrap());
    assert_eq!(next.commits.len(), 1);
    assert_eq!(next.commits[0].tx, c_ids[0]);
    assert!(
        restarted_again
            .command("READ")
            .contains(&format!("tx: {}", c_ids[0]))
    );
    eprintln!("[gate] persisted ACK={cursor:?}, next={:?}", next.commits);
    restarted_again.stop();
    a.stop();
    b.stop();
}

#[test]
fn checkpoint_size_boundary_can_erase_a_later_ack() {
    checkpoint_race(false);
}

/// Red contract gate, explicitly invoked when collecting the blocker receipt.
#[test]
#[ignore = "known checkpoint/append race on #499; run explicitly to qualify the contract"]
fn checkpoint_boundary_must_not_silently_drop_ack() {
    checkpoint_race(true);
}

fn checkpoint_race(require_safe: bool) {
    let temp = fixture();
    let wal = temp.path().join("substrate.wal");
    let marker = temp.path().join("paused");
    let resume = temp.path().join("resume");
    let pause = format!(
        "wal:truncate:after_size:{}:{}",
        marker.display(),
        resume.display()
    );
    let mut writer = Peer::spawn(temp.path(), "writer", 3, None);
    writer.ids("BEGIN");
    writer.ids("COMMIT");
    let mut checkpointer = Peer::spawn(temp.path(), "checkpoint", 0, Some(&pause));
    checkpointer.send("CHECKPOINT");
    let deadline = Instant::now() + TIMEOUT;
    while !marker.exists() {
        assert!(Instant::now() < deadline, "checkpoint rendezvous timeout");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap(),
        checkpointer.process.id().to_string()
    );
    assert!(
        ElectionCheckpoint::tenter(&wal).is_none(),
        "native election is held"
    );

    // Candidate copy is complete and durable up to the exact sampled boundary.
    let bytes = std::fs::read(&wal).unwrap();
    assert!(bytes.len() < 65_536, "bounded fixture");
    let archive = temp.path().join("candidate.wal");
    std::fs::write(&archive, &bytes).unwrap();
    std::fs::File::open(&archive).unwrap().sync_all().unwrap();
    std::fs::File::open(temp.path())
        .unwrap()
        .sync_all()
        .unwrap();
    let captured = lot(FluxCommits::new(&wal).lire(None).unwrap()).suivant;
    let base_before = lire_ancre_durable(&wal).unwrap().ancre;
    AbonneDurable::ouvrir(&wal, temp.path().join("consumer.cursor"))
        .unwrap()
        .confirmer(captured)
        .unwrap();

    // The checkpoint fence must NOT be assumed to exclude this peer.
    let ids = writer.ids("BEGIN");
    assert_eq!(writer.ids("COMMIT"), ids);
    let committed = lot(FluxCommits::new(&wal).lire(Some(captured)).unwrap());
    assert_eq!(committed.commits.len(), 1);
    assert_eq!(committed.commits[0].tx, ids[0]);
    let size_after_ack = std::fs::metadata(&wal).unwrap().len();
    eprintln!(
        "[gate] elected pid={} writer pid={} sampled={} after_ack={} base_before={} cursor={captured:?} ACK={:?}",
        checkpointer.process.id(),
        writer.process.id(),
        bytes.len(),
        size_after_ack,
        base_before,
        committed.commits
    );

    std::fs::write(&resume, b"resume").unwrap();
    eprintln!("[gate] {}", checkpointer.receive("CHECKPOINT"));
    let size_after_checkpoint = std::fs::metadata(&wal).unwrap().len();
    let base_after = lire_ancre_durable(&wal).unwrap().ancre;
    assert!(size_after_checkpoint < size_after_ack);
    assert_eq!(
        base_after, captured.lsn,
        "anchor used the sampled size, not the later ACK"
    );
    assert_eq!(std::fs::read(&archive).unwrap(), bytes);
    assert!(
        lot(FluxCommits::new(&archive).lire(None).unwrap())
            .commits
            .iter()
            .all(|c| c.tx != ids[0])
    );
    let after = FluxCommits::new(&wal).lire(Some(captured)).unwrap();
    let continuity_safe = match &after {
        Lecture::Resync(_) => true,
        Lecture::Lot(batch) => batch.commits.iter().any(|event| event.tx == ids[0]),
    };
    eprintln!(
        "[gate] truncated_to={size_after_checkpoint} base_after={base_after} after={after:?}"
    );
    // This asserts the observed defect, not the desired retention contract.
    // A proposed archive+boundary would silently skip this acknowledged commit.
    assert!(
        lot(after).commits.is_empty(),
        "the acknowledged event disappeared"
    );
    // Kill and wait, not mere handle recreation. No process destructor flush.
    drop(writer);
    drop(checkpointer);
    let reopened_writer = Peer::spawn(temp.path(), "writer", 4, None);
    let mut restarted_subscriber = Peer::spawn(temp.path(), "subscriber", 0, None);
    let persisted = restarted_subscriber.command("READ");
    eprintln!("[gate] after real writer/subscriber restart: {persisted}");
    assert!(persisted.contains("commits: []"));
    restarted_subscriber.stop();
    reopened_writer.stop();
    if require_safe {
        assert!(
            continuity_safe,
            "retention contract violated: ACK tx={} LSN={} disappeared; durable cursor {} resumed AJour without Resync, also after process restart",
            ids[0], committed.commits[0].lsn, captured.lsn
        );
    }
}
