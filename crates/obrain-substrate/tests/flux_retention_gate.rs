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
use obrain_substrate::flux_commits::{
    AbonneDurable, CurseurFlux, FluxCommits, Lecture, LotFlux, RaisonResync,
};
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
                // The parent asserts the outcome: Fait or Differe are both legal.
                let outcome = store.as_ref().unwrap().checkpoint_elu().unwrap();
                reply(format!("CHECKPOINT {outcome:?}"));
            }
            "READ" => reply(format!(
                "READ {:?}",
                subscriber.as_ref().unwrap().prochain().unwrap()
            )),
            // Lecture qui REND l'erreur au lieu de paniquer dans l'enfant.
            "TRYREAD" => reply(format!(
                "TRYREAD {:?}",
                subscriber.as_ref().unwrap().prochain()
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

/// Paused checkpoint child plus the rendezvous files. Holds the fence.
fn paused_checkpoint(temp: &Path, point: &str) -> (Peer, std::path::PathBuf) {
    let marker = temp.join(format!("paused-{}", point.replace(':', "_")));
    let resume = temp.join(format!("resume-{}", point.replace(':', "_")));
    // Un même point peut être rejoué (plusieurs refus) : jamais de marqueur périmé.
    let _ = std::fs::remove_file(&marker);
    let _ = std::fs::remove_file(&resume);
    let pause = format!("{point}:{}:{}", marker.display(), resume.display());
    let mut checkpointer = Peer::spawn(temp, "checkpoint", 0, Some(&pause));
    checkpointer.send("CHECKPOINT");
    let deadline = Instant::now() + TIMEOUT;
    while std::fs::read_to_string(&marker).map_or(true, |pid| pid.is_empty()) {
        if Instant::now() >= deadline {
            // Un checkpoint qui REFUSE de tronquer sous activité n'atteint jamais ce
            // point : on nomme ce que l'enfant a répondu au lieu d'un timeout muet.
            let reponse = checkpointer.output.try_recv().ok();
            let statut = checkpointer.process.try_wait().ok().flatten();
            panic!(
                "checkpoint rendezvous timeout au point {point}: réponse de l'enfant \
                 {reponse:?}, statut {statut:?} (un `Differe` sous écrivain actif est le \
                 protocole, pas un point de crash)"
            );
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap(),
        checkpointer.process.id().to_string()
    );
    assert!(
        ElectionCheckpoint::tenter(&temp.join("substrate.wal")).is_none(),
        "native election is held"
    );
    (checkpointer, resume)
}

/// Durable cursor at the current end of the stream, confirmed by a subscriber.
fn confirm_current_end(temp: &Path) -> obrain_substrate::flux_commits::CurseurFlux {
    let wal = temp.join("substrate.wal");
    let captured = lot(FluxCommits::new(&wal).lire(None).unwrap()).suivant;
    AbonneDurable::ouvrir(&wal, temp.join("consumer.cursor"))
        .unwrap()
        .confirmer(captured)
        .unwrap();
    captured
}

/// #499 red/green. A peer acknowledges a commit after the elected checkpoint
/// measured the segment and before it truncates. Before the fix the commit is
/// discarded and the durable cursor reads an empty `AJour` batch (5de43c5,
/// exit 101). The checkpoint must instead be deferred, leaving the commit
/// readable from the same cursor, also after a real process restart.
#[test]
fn ack_after_size_defers_truncation_and_stays_readable() {
    let temp = fixture();
    let wal = temp.path().join("substrate.wal");
    let mut writer = Peer::spawn(temp.path(), "writer", 3, None);
    writer.ids("BEGIN");
    writer.ids("COMMIT");
    let (mut checkpointer, resume) = paused_checkpoint(temp.path(), "wal:truncate:after_size");
    let captured = confirm_current_end(temp.path());
    let base_before = lire_ancre_durable(&wal).unwrap().ancre;

    let ids = writer.ids("BEGIN");
    assert_eq!(writer.ids("COMMIT"), ids);
    let size_after_ack = std::fs::metadata(&wal).unwrap().len();

    std::fs::write(&resume, b"resume").unwrap();
    let outcome = checkpointer.receive("CHECKPOINT");
    let size_after_checkpoint = std::fs::metadata(&wal).unwrap().len();
    let base_after = lire_ancre_durable(&wal).unwrap().ancre;
    let after = FluxCommits::new(&wal).lire(Some(captured)).unwrap();
    eprintln!(
        "[gate] outcome={outcome} size {size_after_ack}->{size_after_checkpoint} base {base_before}->{base_after} after={after:?}"
    );
    assert!(
        outcome.starts_with("Differe"),
        "truncation without proven writer exclusion: {outcome}"
    );
    assert_eq!(size_after_checkpoint, size_after_ack, "nothing truncated");
    assert_eq!(base_after, base_before, "no anchor published");
    let batch = lot(after);
    assert!(
        batch.commits.iter().any(|event| event.tx == ids[0]),
        "ACK tx={} must stay readable from durable cursor {captured:?}",
        ids[0]
    );

    drop(writer);
    drop(checkpointer);
    let reopened_writer = Peer::spawn(temp.path(), "writer", 4, None);
    let mut restarted_subscriber = Peer::spawn(temp.path(), "subscriber", 0, None);
    let persisted = restarted_subscriber.command("READ");
    eprintln!("[gate] after real writer/subscriber restart: {persisted}");
    assert!(
        persisted.contains(&format!("tx: {}", ids[0])),
        "after restart: {persisted}"
    );
    restarted_subscriber.stop();
    reopened_writer.stop();
}

/// Once the chain is closed, a peer commit is held (not written into the
/// segment about to be discarded) and lands in the new segment after the
/// truncation: readable from the cursor confirmed before the checkpoint.
#[test]
fn closed_chain_holds_peer_then_relocates_it_after_truncation() {
    let temp = fixture();
    let wal = temp.path().join("substrate.wal");
    let mut writer = Peer::spawn(temp.path(), "writer", 3, None);
    writer.ids("BEGIN");
    writer.ids("COMMIT");
    let (mut checkpointer, resume) = paused_checkpoint(temp.path(), "wal:truncate:after_closure");
    let captured = confirm_current_end(temp.path());
    let size_closed = std::fs::metadata(&wal).unwrap().len();

    // BEGIN appends its pending declaration: it must wait for the new segment.
    writer.send("BEGIN");
    // Well beyond DELAI_TETE_BLOQUEE: a live closure must not be re-anchored.
    assert!(
        writer
            .output
            .recv_timeout(Duration::from_millis(500))
            .is_err(),
        "peer appended through a closed chain"
    );
    assert_eq!(std::fs::metadata(&wal).unwrap().len(), size_closed);

    std::fs::write(&resume, b"resume").unwrap();
    let outcome = checkpointer.receive("CHECKPOINT");
    assert!(outcome.starts_with("Fait"), "{outcome}");
    let ids: Vec<u64> = writer
        .receive("BEGIN")
        .split_whitespace()
        .map(|n| n.parse().unwrap())
        .collect();
    assert_eq!(writer.ids("COMMIT"), ids);
    let base_after = lire_ancre_durable(&wal).unwrap().ancre;
    assert_eq!(
        base_after, captured.lsn,
        "anchor covers exactly the closed segment"
    );
    let after = FluxCommits::new(&wal).lire(Some(captured)).unwrap();
    eprintln!("[gate] outcome={outcome} base_after={base_after} after={after:?}");
    let batch = lot(after);
    let event = batch
        .commits
        .iter()
        .find(|event| event.tx == ids[0])
        .expect("held commit readable after truncation");
    assert!(
        event.lsn >= base_after,
        "held commit lands in the new segment"
    );
    writer.stop();
    checkpointer.stop();
}

/// #499 : l'exclusion des écrivains est REFUSÉE trois fois de suite (un pair
/// acquitte un commit entre la mesure et la troncature). À chaque refus : rien
/// n'est tronqué, l'ancre ne bouge pas, la tête n'est pas fermée (le pair commit
/// aussitôt), et tout ce qui est acquitté reste lisible depuis le curseur confirmé
/// avant le premier refus, une fois chacun et dans l'ordre. Le WAL ne fait que
/// GRANDIR tant que la fenêtre ne revient pas. Dès qu'un checkpoint trouve une
/// fenêtre sûre (aucun pair en train de réserver), il aboutit : un curseur À JOUR
/// continue sans perte, et le curseur EN RETARD reçoit un `Resync` EXPLICITE —
/// c'est la seule réponse de cette PR à un historique tronqué (pas de rétention
/// fine), jamais un `AJour`.
#[test]
fn repeated_refusals_lose_nothing_keep_head_open_then_checkpoint_completes() {
    let temp = fixture();
    let wal = temp.path().join("substrate.wal");
    let mut writer = Peer::spawn(temp.path(), "writer", 3, None);
    writer.ids("BEGIN");
    writer.ids("COMMIT");
    let lagging = confirm_current_end(temp.path());
    let base_before = lire_ancre_durable(&wal).unwrap().ancre;
    let mut txs = Vec::new();
    let mut sizes = vec![std::fs::metadata(&wal).unwrap().len()];
    for round in 1..=3 {
        let (mut checkpointer, resume) = paused_checkpoint(temp.path(), "wal:truncate:after_size");
        let ids = writer.ids("BEGIN");
        assert_eq!(writer.ids("COMMIT"), ids);
        txs.push(ids[0]);
        let size_after_ack = std::fs::metadata(&wal).unwrap().len();
        std::fs::write(&resume, b"resume").unwrap();
        let outcome = checkpointer.receive("CHECKPOINT");
        assert!(outcome.starts_with("Differe"), "round {round}: {outcome}");
        assert_eq!(
            std::fs::metadata(&wal).unwrap().len(),
            size_after_ack,
            "round {round}: nothing truncated"
        );
        assert_eq!(
            lire_ancre_durable(&wal).unwrap().ancre,
            base_before,
            "round {round}: no anchor published"
        );
        checkpointer.stop();
        // La tête n'est PAS fermée : le pair commit tout de suite après le refus.
        let started = Instant::now();
        let ids = writer.ids("BEGIN");
        assert_eq!(writer.ids("COMMIT"), ids);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "round {round}: peer held after a deferral ({:?})",
            started.elapsed()
        );
        txs.push(ids[0]);
        sizes.push(std::fs::metadata(&wal).unwrap().len());
    }
    eprintln!("[gate] sizes across 3 refusals (window never returns): {sizes:?}");
    assert!(
        sizes.windows(2).all(|w| w[1] > w[0]),
        "without a safe window the WAL only grows: {sizes:?}"
    );
    let delivered = lot(FluxCommits::new(&wal).lire(Some(lagging)).unwrap());
    assert_eq!(
        delivered.commits.iter().map(|c| c.tx).collect::<Vec<_>>(),
        txs,
        "every acknowledged commit, once each, in order"
    );

    // La fenêtre sûre revient : le checkpoint mesure puis PAUSE, et AUCUN pair
    // n'écrit pendant la pause. Le curseur à jour est lu à ce point, comme dans les
    // autres témoins : le checkpoint écrit sa propre trame AVANT de mesurer (le WAL
    // passe de 1201 à 1233 octets), donc un curseur confirmé AVANT le checkpoint
    // serait en retard sur l'ancre.
    let size_before_final = std::fs::metadata(&wal).unwrap().len();
    let (mut checkpointer, resume) = paused_checkpoint(temp.path(), "wal:truncate:after_size");
    let caught_up = confirm_current_end(temp.path());
    std::fs::write(&resume, b"resume").unwrap();
    let outcome = checkpointer.receive("CHECKPOINT");
    let size_after_final = std::fs::metadata(&wal).unwrap().len();
    eprintln!("[gate] safe window: {outcome} size {size_before_final}->{size_after_final}");
    assert!(outcome.starts_with("Fait"), "safe window: {outcome}");
    assert!(
        size_after_final < size_before_final,
        "the WAL shrinks again"
    );
    assert_eq!(
        lire_ancre_durable(&wal).unwrap().ancre,
        caught_up.lsn,
        "anchor published at the confirmed end"
    );
    let next = writer.ids("BEGIN");
    assert_eq!(writer.ids("COMMIT"), next);
    let up_to_date = lot(FluxCommits::new(&wal).lire(Some(caught_up)).unwrap());
    assert_eq!(
        up_to_date.commits.iter().map(|c| c.tx).collect::<Vec<_>>(),
        vec![next[0]],
        "an up-to-date cursor continues with the next commit, once"
    );
    match FluxCommits::new(&wal).lire(Some(lagging)).unwrap() {
        Lecture::Resync(r) => assert_eq!(r.raison, RaisonResync::HistoriqueNonRetenu),
        other => panic!("a lagging cursor must get an explicit Resync, got {other:?}"),
    }
    writer.stop();
    checkpointer.stop();
}

/// #499 E5, fenêtre SIGKILL : le checkpointeur est tué entre la publication de
/// l'ancre et la troncature (`wal:truncate:after_anchor`). L'ancre du side-car est
/// alors déjà celle du segment SUIVANT alors que le fichier n'a pas été raccourci.
/// Le pair vivant et un NOUVEAU processus doivent pouvoir écrire sans attente
/// démesurée, et le flux doit livrer tous les commits acquittés depuis le curseur
/// confirmé avant le checkpoint. Un SIGKILL ne prouve rien sur une coupure de
/// courant ; ce test n'établit PAS l'atomicité d'un rollback.
#[test]
fn sigkill_between_anchor_publication_and_truncation_resumes_coherently() {
    let temp = fixture();
    let wal = temp.path().join("substrate.wal");
    let mut writer = Peer::spawn(temp.path(), "writer", 3, None);
    writer.ids("BEGIN");
    writer.ids("COMMIT");
    let captured = confirm_current_end(temp.path());
    let anchor_before = lire_ancre_durable(&wal).unwrap();
    let (mut checkpointer, _resume) = paused_checkpoint(temp.path(), "wal:truncate:after_anchor");
    let size_at_pause = std::fs::metadata(&wal).unwrap().len();
    let anchor_at_pause = lire_ancre_durable(&wal).unwrap();
    eprintln!(
        "[gate] sigkill window: anchor {anchor_before:?} -> {anchor_at_pause:?}, file {size_at_pause} bytes (not truncated), checkpointer pid {}",
        checkpointer.process.id()
    );
    checkpointer.process.kill().unwrap();
    checkpointer.process.wait().unwrap();

    // Le pair vivant retrouve la tête sans attendre indéfiniment.
    let started = Instant::now();
    let b = writer.ids("BEGIN");
    assert_eq!(writer.ids("COMMIT"), b);
    eprintln!("[gate] live peer resumed after {:?}", started.elapsed());
    // Un NOUVEAU processus reprend lui aussi.
    let mut reopened = Peer::spawn(temp.path(), "writer", 4, None);
    let c = reopened.ids("BEGIN");
    assert_eq!(reopened.ids("COMMIT"), c);

    let reading = FluxCommits::new(&wal).lire(Some(captured));
    eprintln!(
        "[gate] sigkill window: anchor now {:?}, file {} bytes, flux = {reading:?}",
        lire_ancre_durable(&wal),
        std::fs::metadata(&wal).unwrap().len()
    );
    let batch = lot(reading.expect("the stream must stay readable after a SIGKILL window"));
    assert_eq!(
        batch.commits.iter().map(|e| e.tx).collect::<Vec<_>>(),
        vec![b[0], c[0]],
        "every acknowledged commit, once each, in order"
    );
    writer.stop();
    reopened.stop();
}

/// Contrat de lecture après une fenêtre SIGKILL : rattrapage exact et ordonné,
/// ou `Resync` explicite. Jamais une erreur qui fige le flux, jamais un lot
/// partiel rendu `AJour`.
fn assert_catch_up_or_resync(label: &str, wal: &Path, from: CurseurFlux, expected: &[u64]) {
    let reading = FluxCommits::new(wal).lire(Some(from));
    eprintln!("[gate] double sigkill, read from {label} {from:?}: {reading:?}");
    match reading {
        Ok(Lecture::Lot(batch)) => {
            assert_eq!(
                batch.commits.iter().map(|e| e.tx).collect::<Vec<_>>(),
                expected,
                "{label}: every acknowledged commit, once each, in order"
            );
            assert!(batch.commits.windows(2).all(|w| w[0].lsn < w[1].lsn));
        }
        Ok(Lecture::Resync(r)) => eprintln!("[gate] {label}: explicit Resync {r:?}"),
        other => panic!("{label}: the stream is frozen after two SIGKILL windows: {other:?}"),
    }
}

/// #499 E5, contre-témoin : DEUX SIGKILL entre ancre publiée et raccourcissement
/// sur le même WAL, avec des commits acquittés entre les deux arrêts. Le second
/// side-car remplace la preuve du premier saut alors que ses trames sont encore
/// dans le fichier.
#[test]
fn two_sigkill_windows_keep_the_first_jump_readable() {
    let temp = fixture();
    let wal = temp.path().join("substrate.wal");
    let mut writer = Peer::spawn(temp.path(), "writer", 3, None);
    let a = writer.ids("BEGIN");
    assert_eq!(writer.ids("COMMIT"), a);
    let before_first = confirm_current_end(temp.path());

    let (mut first, _r1) = paused_checkpoint(temp.path(), "wal:truncate:after_anchor");
    let n1 = lire_ancre_durable(&wal).unwrap();
    let t1 = std::fs::metadata(&wal).unwrap().len();
    first.process.kill().unwrap();
    first.process.wait().unwrap();
    // Curseur exactement sur la frontière du premier saut (empreinte réelle).
    let at_first_jump = lot(FluxCommits::new(&wal).lire(Some(before_first)).unwrap()).suivant;
    let b = writer.ids("BEGIN");
    assert_eq!(writer.ids("COMMIT"), b);
    let after_first_jump = {
        let batch = lot(FluxCommits::new(&wal).lire(Some(at_first_jump)).unwrap());
        assert_eq!(
            batch.commits.iter().map(|e| e.tx).collect::<Vec<_>>(),
            vec![b[0]]
        );
        batch.suivant
    };

    let (mut second, _r2) = paused_checkpoint(temp.path(), "wal:truncate:after_anchor");
    let n2 = lire_ancre_durable(&wal).unwrap();
    let t2 = std::fs::metadata(&wal).unwrap().len();
    second.process.kill().unwrap();
    second.process.wait().unwrap();
    eprintln!(
        "[gate] double sigkill: anchor {n1:?} at {t1} bytes, then {n2:?} at {t2} bytes, file never truncated"
    );
    assert!(
        n2.ancre > n1.ancre && t2 > t1,
        "the second window really happened"
    );

    let c = writer.ids("BEGIN");
    assert_eq!(writer.ids("COMMIT"), c);
    let mut reopened = Peer::spawn(temp.path(), "writer", 4, None);
    let d = reopened.ids("BEGIN");
    assert_eq!(reopened.ids("COMMIT"), d);

    // Un NOUVEAU processus lecteur, curseur durable d'avant le premier saut.
    let mut subscriber = Peer::spawn(temp.path(), "subscriber", 0, None);
    let child = subscriber.command("TRYREAD");
    eprintln!("[gate] double sigkill, new subscriber process: {child}");
    assert!(
        !child.starts_with("Err"),
        "new subscriber process: the stream is frozen: {child}"
    );
    assert_catch_up_or_resync("before first jump", &wal, before_first, &[b[0], c[0], d[0]]);
    assert_catch_up_or_resync("at first jump", &wal, at_first_jump, &[b[0], c[0], d[0]]);
    assert_catch_up_or_resync("after first jump", &wal, after_first_jump, &[c[0], d[0]]);
    subscriber.stop();
    writer.stop();
    reopened.stop();
}

/// #499 E5, borne haute : lire PENDANT une extension légitime. Un saut existe
/// déjà dans le fichier (premier SIGKILL), un writer réel acquitte en continu,
/// puis une seconde ancre est publiée et son checkpointer tué. Aucune lecture ne
/// doit rendre un refus d'incohérence ; chaque lot prolonge le précédent.
#[test]
fn reads_during_legitimate_extension_never_refuse() {
    const COMMITS: usize = 40;
    let temp = fixture();
    let wal = temp.path().join("substrate.wal");
    let mut writer = Peer::spawn(temp.path(), "writer", 3, None);
    writer.ids("BEGIN");
    writer.ids("COMMIT");
    let from = confirm_current_end(temp.path());
    let (mut first, _r1) = paused_checkpoint(temp.path(), "wal:truncate:after_anchor");
    first.process.kill().unwrap();
    first.process.wait().unwrap();

    // BARRIÈRE : la seconde fenêtre exige un écrivain INACTIF. Sous commits continus
    // la fermeture de chaîne est refusée (`Differe`) et le point `after_anchor` n'est
    // jamais atteint : c'est le protocole, pas un délai à rallonger. L'écrivain
    // acquitte donc COMMITS/2, SIGNALE son silence, attend la reprise, puis finit.
    let (quiet_tx, quiet_rx) = mpsc::channel::<()>();
    let (resume_tx, resume_rx) = mpsc::channel::<()>();
    let extension = std::thread::spawn(move || {
        let mut acknowledged = Vec::new();
        for phase in 0..2 {
            for _ in 0..COMMITS / 2 {
                let tx = writer.ids("BEGIN");
                assert_eq!(writer.ids("COMMIT"), tx);
                acknowledged.push(tx[0]);
            }
            if phase == 0 {
                quiet_tx.send(()).unwrap();
                resume_rx.recv_timeout(TIMEOUT).expect("reprise du parent");
            }
        }
        (writer, acknowledged)
    });
    let (mut readings, mut unstable, mut longest) = (0_u32, 0_u32, Vec::<u64>::new());
    let read_once = |longest: &mut Vec<u64>| -> bool {
        match FluxCommits::new(&wal).lire(Some(from)) {
            Ok(Lecture::Lot(batch)) => {
                let seen: Vec<u64> = batch.commits.iter().map(|e| e.tx).collect();
                assert!(batch.commits.windows(2).all(|w| w[0].lsn < w[1].lsn));
                assert!(
                    seen.starts_with(longest),
                    "a later reading lost or reordered commits: {longest:?} then {seen:?}"
                );
                *longest = seen;
                true
            }
            Err(obrain_substrate::flux_commits::ErreurFlux::ObservationInstable { .. }) => false,
            other => panic!("reading during a legitimate extension: {other:?}"),
        }
    };
    let mut tally = |ok: bool| {
        if ok {
            readings += 1;
        } else {
            unstable += 1;
        }
    };
    // Phase 1 : lectures PENDANT l'extension, jusqu'au silence signalé du writer.
    loop {
        tally(read_once(&mut longest));
        match quiet_rx.try_recv() {
            Ok(()) => break,
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => panic!("writer thread ended early"),
        }
    }
    // Fenêtre sûre (writer inactif, commits acquittés) : seconde ancre publiée,
    // lecture pendant la pause, puis SIGKILL du checkpointer.
    let (mut second, _r2) = paused_checkpoint(temp.path(), "wal:truncate:after_anchor");
    tally(read_once(&mut longest));
    second.process.kill().unwrap();
    second.process.wait().unwrap();
    // Phase 2 : le writer reprend ; lectures pendant l'extension après DEUX sauts.
    resume_tx.send(()).unwrap();
    while !extension.is_finished() {
        tally(read_once(&mut longest));
    }
    let (writer, acknowledged) = extension.join().unwrap();
    tally(read_once(&mut longest));
    eprintln!(
        "[gate] extension: {readings} readings, {unstable} unstable, anchor {:?}, file {} bytes",
        lire_ancre_durable(&wal),
        std::fs::metadata(&wal).unwrap().len()
    );
    assert_eq!(
        longest, acknowledged,
        "every acknowledged commit, once, in order"
    );
    writer.stop();
}
