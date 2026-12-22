//! Flux de commits durables inter-processus — preuves de bout en bout.
//!
//! Chaque test crée une base JETABLE (tempdir), lance de VRAIS processus
//! écrivains (`open_shared_write`, le binaire de test se relance lui-même, motif
//! de `mp8_fenetre_rejeu.rs`) et lit le flux avec `FluxCommits` /
//! `AbonneDurable` depuis le processus parent, qui n'écrit pas.
//!
//! Commandes aux enfants (stdin) : `COMMIT`, `ANNULE`, `INACHEVE`, `FIN`.
//! Réponses (stdout) : `COMMIT <tx> <noeud>`, `ANNULE <tx>`, `INACHEVE <tx>`.

use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use obrain_common::types::{EpochId, TransactionId};
use obrain_core::graph::GraphStoreMut as _;
use obrain_substrate::SubstrateStore;
use obrain_substrate::flux_commits::{
    AbonneDurable, Arret, CommitDurable, FluxCommits, Lecture, LotFlux, RaisonResync,
};

fn role() -> Option<String> {
    std::env::var("FLUX_ROLE").ok()
}

/// Enfant écrivain : base de la numérotation `tx` propre au processus
/// (`identite << 32 | n`), comme `numeroter_pour_processus`.
fn enfant_ecrivain(dir: &Path, identite: u64) -> ! {
    let s = SubstrateStore::open_shared_write(dir).expect("open_shared_write");
    let mut n = 2u64;
    let mut prochain_tx = || {
        let tx = (identite << 32) | n;
        n += 1;
        TransactionId::new(tx)
    };
    println!("\nPRET {}", std::process::id());
    std::io::stdout().flush().ok();
    let epoque = EpochId::new(1);
    for ligne in std::io::stdin().lock().lines() {
        let ligne = ligne.expect("stdin");
        match ligne.trim() {
            "COMMIT" => {
                let tx = prochain_tx();
                let noeud = s.create_node_versioned(&["Flux"], epoque, tx);
                s.seal_commit(tx).expect("seal_commit");
                println!("COMMIT {} {}", tx.0, noeud.0);
            }
            // Ce que fait ROLLBACK côté store : les créations de la
            // transaction sont rejetées, aucun `TxCommit` n'est écrit.
            "ANNULE" => {
                let tx = prochain_tx();
                let noeud = s.create_node_versioned(&["Annule"], epoque, tx);
                s.discard_uncommitted_versions(tx);
                s.discard_entities_by_id(tx, &[noeud], &[]);
                println!("ANNULE {}", tx.0);
            }
            // Déclarée, jamais scellée : le processus sera tué -9.
            "INACHEVE" => {
                let tx = prochain_tx();
                let _ = s.create_node_versioned(&["Inacheve"], epoque, tx);
                println!("INACHEVE {}", tx.0);
            }
            "FIN" => break,
            autre => panic!("commande inconnue {autre}"),
        }
        std::io::stdout().flush().ok();
    }
    std::process::exit(0);
}

struct Enfant {
    process: Child,
    stdin: ChildStdin,
    lignes: Receiver<std::io::Result<String>>,
    lecteur: Option<JoinHandle<()>>,
}

impl Enfant {
    fn lancer(test: &str, dir: &Path, identite: u64) -> Self {
        assert!(role().is_none(), "a child must never spawn children");
        let mut process = Command::new(std::env::current_exe().expect("current_exe"))
            .args([
                "--exact",
                test,
                "--nocapture",
                "--quiet",
                "--test-threads=1",
            ])
            .env("FLUX_ROLE", "ecrivain")
            .env("FLUX_DIR", dir)
            .env("FLUX_IDENTITE", identite.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("lancer l'enfant");
        let stdin = process.stdin.take().expect("stdin");
        let stdout = process.stdout.take().expect("stdout");
        let (sender, lignes) = mpsc::channel();
        let lecteur = std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut e = Self {
            process,
            stdin,
            lignes,
            lecteur: Some(lecteur),
        };
        let pid: u32 = e.attendre("PRET").parse().expect("child PID");
        assert_eq!(pid, e.process.id());
        e
    }

    fn attendre(&mut self, prefixe: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match self
                .lignes
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(Ok(l)) => {
                    if let Some(reste) = l.strip_prefix(prefixe) {
                        return reste.trim().to_string();
                    }
                }
                autre => panic!("enfant terminé sans « {prefixe} » ({autre:?})"),
            }
        }
    }

    /// Envoie une commande et rend la charge de la réponse (même mot).
    fn cmd(&mut self, c: &str) -> Vec<u64> {
        writeln!(self.stdin, "{c}").expect("écrire à l'enfant");
        self.stdin.flush().ok();
        self.attendre(c)
            .split_whitespace()
            .map(|x| x.parse().expect("entier"))
            .collect()
    }

    /// `SIGKILL` : ni `Drop`, ni flush, ni notification.
    fn tuer(mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Drop for Enfant {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        if let Some(reader) = self.lecteur.take() {
            reader.join().expect("stdout reader");
        }
    }
}

/// Base jetable avec un nœud d'amorce ; le store est refermé.
fn base_jetable() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let td = tempfile::tempdir().unwrap();
    let dir = td.path().join("base-flux");
    {
        let s = SubstrateStore::create(&dir).expect("créer");
        let _ = s.create_node(&["Amorce"]);
        s.flush().expect("flush");
    }
    let wal = dir.join("substrate.wal");
    (td, dir, wal)
}

fn lot(l: Lecture) -> LotFlux {
    match l {
        Lecture::Lot(l) => l,
        Lecture::Resync(r) => panic!("resync inattendu : {r:?}"),
    }
}

/// Lit, exige un arrêt propre, confirme, et rend les commits.
fn relever(a: &mut AbonneDurable) -> Vec<CommitDurable> {
    let l = lot(a.prochain().expect("lecture"));
    assert_eq!(l.arret, Arret::AJour, "les écrivains sont au repos");
    a.confirmer(l.suivant).expect("confirmer");
    l.commits
}

fn txs(c: &[CommitDurable]) -> Vec<u64> {
    c.iter().map(|c| c.tx).collect()
}

macro_rules! role_enfant {
    () => {
        if role().as_deref() == Some("ecrivain") {
            let dir = PathBuf::from(std::env::var("FLUX_DIR").unwrap());
            let id = std::env::var("FLUX_IDENTITE").unwrap().parse().unwrap();
            enfant_ecrivain(&dir, id);
        }
    };
}

/// Deux écrivains de processus séparés, un abonné persistant : exactement les
/// deux commits ; l'annulée et l'inachevée sont absentes, avant comme après
/// la mort de l'inachevée.
#[test]
fn deux_ecrivains_exactement_les_commits_annulee_et_inachevee_absentes() {
    role_enfant!();
    let (td, dir, wal) = base_jetable();
    let mut ab = AbonneDurable::ouvrir(&wal, td.path().join("abonne.cur")).unwrap();
    // Base de comptage : ce que la création de la base a laissé.
    let amont = relever(&mut ab);

    let t = "deux_ecrivains_exactement_les_commits_annulee_et_inachevee_absentes";
    let mut a = Enfant::lancer(t, &dir, 1);
    let mut b = Enfant::lancer(t, &dir, 2);
    let ouverture = relever(&mut ab); // ouvertures de A et B : aucun commit publiable
    assert!(
        ouverture.is_empty(),
        "ouvrir n'est pas un commit : {ouverture:?}"
    );

    let tx_annulee = a.cmd("ANNULE")[0];
    let tx_inacheve = b.cmd("INACHEVE")[0];
    let ca = a.cmd("COMMIT");
    let cb = b.cmd("COMMIT");

    let vus = relever(&mut ab);
    assert_eq!(vus.len(), 2, "exactement deux commits publiables : {vus:?}");
    assert_eq!(
        txs(&vus),
        vec![ca[0], cb[0]],
        "ordre des LSN = ordre des commits"
    );
    assert!(vus[0].lsn < vus[1].lsn);
    assert!(!txs(&vus).contains(&tx_annulee));
    assert!(!txs(&vus).contains(&tx_inacheve));
    // Les indices nomment les nœuds déclarés (hors garantie, voir la doc).
    assert_eq!(vus[0].noeuds, vec![u32::try_from(ca[1]).unwrap()]);
    assert_eq!(vus[1].noeuds, vec![u32::try_from(cb[1]).unwrap()]);
    eprintln!(
        "[mesure] commits de création de la base avant abonné : {}",
        amont.len()
    );

    // Mort de B avec sa transaction ouverte : toujours rien de plus.
    b.tuer();
    assert!(relever(&mut ab).is_empty());
    a.cmd_fin();
    assert!(
        relever(&mut ab).is_empty(),
        "fermer proprement n'est pas un commit"
    );
}

impl Enfant {
    fn cmd_fin(mut self) {
        writeln!(self.stdin, "FIN").ok();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = self.process.try_wait().expect("wait child") {
                assert!(status.success(), "{status}");
                break;
            }
            assert!(Instant::now() < deadline, "child exit timeout");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Réveil perdu : l'abonné ne sonde pas pendant que des commits arrivent,
/// puis reprend du curseur persisté sans trou ni doublon. Réémission : relire
/// SANS confirmer redonne exactement les mêmes identités.
#[test]
fn reveil_perdu_puis_reprise_sans_trou_et_reemission_idempotente() {
    role_enfant!();
    let (td, dir, wal) = base_jetable();
    let mut ab = AbonneDurable::ouvrir(&wal, td.path().join("abonne.cur")).unwrap();
    relever(&mut ab);
    let t = "reveil_perdu_puis_reprise_sans_trou_et_reemission_idempotente";
    let mut a = Enfant::lancer(t, &dir, 3);
    let mut b = Enfant::lancer(t, &dir, 4);

    let mut ecrits = Vec::new();
    ecrits.push(a.cmd("COMMIT")[0]);
    let mut livres = txs(&relever(&mut ab));
    // Réveils PERDUS : cinq commits sans que l'abonné ne sonde.
    for _ in 0..3 {
        ecrits.push(a.cmd("COMMIT")[0]);
        ecrits.push(b.cmd("COMMIT")[0]);
    }
    ecrits.push(b.cmd("COMMIT")[0]);
    // Réémission : lire deux fois sans confirmer donne la même chose.
    let l1 = lot(ab.prochain().unwrap());
    let l2 = lot(ab.prochain().unwrap());
    assert_eq!(l1, l2, "relire depuis le même curseur réémet à l'identique");
    // Un abonné NEUF (redémarrage) lit le même lot.
    let neuf = AbonneDurable::ouvrir(&wal, td.path().join("abonne.cur")).unwrap();
    assert_eq!(lot(neuf.prochain().unwrap()), l1);
    livres.extend(txs(&relever(&mut ab)));
    assert_eq!(livres, ecrits, "aucun trou, aucun doublon, ordre conservé");
    let lsns: Vec<u64> = l1.commits.iter().map(|c| c.lsn).collect();
    assert!(lsns.windows(2).all(|w| w[0] < w[1]));
    assert!(relever(&mut ab).is_empty());
    a.cmd_fin();
    b.cmd_fin();
}

/// L'écrivain meurt (-9) juste après son commit durable, avant toute
/// notification : un abonné qui n'existait pas encore le voit quand même.
#[test]
fn redemarrage_apres_commit_avant_notification() {
    role_enfant!();
    let (td, dir, wal) = base_jetable();
    let t = "redemarrage_apres_commit_avant_notification";
    let mut a = Enfant::lancer(t, &dir, 5);
    let c = a.cmd("COMMIT");
    a.tuer(); // aucune notification n'a jamais existé
    let mut ab = AbonneDurable::ouvrir(&wal, td.path().join("abonne.cur")).unwrap();
    let vus = relever(&mut ab);
    assert_eq!(
        txs(&vus),
        vec![c[0]],
        "le commit durable est publié sans pulse"
    );
    // Idempotent après un second redémarrage de l'abonné.
    let mut ab2 = AbonneDurable::ouvrir(&wal, td.path().join("abonne.cur")).unwrap();
    assert!(relever(&mut ab2).is_empty());
}

/// Checkpoint / rotation : jamais de saut silencieux.
/// (a) abonné à jour au moment du checkpoint : continuité, le commit suivant
///     est livré une fois ;
/// (b) abonné en retard : `Resync`, puis reprise exacte depuis `reprise`.
#[test]
fn checkpoint_rotation_sans_saut_silencieux() {
    role_enfant!();
    let (td, dir, wal) = base_jetable();
    let t = "checkpoint_rotation_sans_saut_silencieux";
    let mut a = Enfant::lancer(t, &dir, 6);
    // Le parent est le pair qui checkpointe (aucune transaction en vol).
    let pair = SubstrateStore::open_shared_write(&dir).expect("pair");
    let mut ab = AbonneDurable::ouvrir(&wal, td.path().join("abonne.cur")).unwrap();
    relever(&mut ab);

    // ── (a) à jour au sens de son dernier relevé ─────────────────────────
    // MESURÉ : même un abonné qui a tout relevé reçoit une `Resync` après un
    // checkpoint. Entre son dernier relevé et la troncature, le checkpoint a
    // écrit son propre marqueur (quelques dizaines d'octets) ; la troncature
    // l'emporte, et avec elle la possibilité de prouver qu'il n'y avait rien
    // d'autre — un `TxCommit` d'un pair y aurait eu la même place. La réponse
    // sûre est la `Resync` ; la rétention (épingle de curseur) est le suivi.
    a.cmd("COMMIT");
    relever(&mut ab);
    let avant = ab.curseur().unwrap();
    let taille_avant = std::fs::metadata(&wal).unwrap().len();
    let issue = pair.checkpoint_elu().expect("checkpoint");
    assert!(issue.fait(), "le checkpoint devait tronquer : {issue:?}");
    let taille_apres = std::fs::metadata(&wal).unwrap().len();
    assert!(
        taille_apres < taille_avant,
        "{taille_avant} → {taille_apres}"
    );
    // Commit AVANT la lecture qui déclenche la `Resync` : il est dans l'état de
    // la base que la réconciliation relira, et `reprise` est capturé après lui.
    let _couvert_par_la_reconciliation = a.cmd("COMMIT");
    match ab.prochain().expect("lecture après checkpoint") {
        Lecture::Resync(r) => {
            assert_eq!(r.raison, RaisonResync::HistoriqueNonRetenu);
            let ecart = r.plus_ancien_retenu - avant.lsn;
            eprintln!("[mesure] écart curseur → nouvelle base après checkpoint : {ecart} octets");
            assert!(ecart > 0 && ecart < 256, "écart inattendu : {ecart}");
            // Le LSN a CONTINUÉ à croître malgré la troncature de l'offset.
            assert!(r.plus_ancien_retenu > avant.lsn);
            ab.confirmer(r.reprise).unwrap();
        }
        Lecture::Lot(l) => panic!("saut silencieux : {l:?}"),
    }
    assert!(
        relever(&mut ab).is_empty(),
        "le commit antérieur à `reprise` n'est pas réémis : la réconciliation le couvre"
    );
    let c2 = a.cmd("COMMIT");
    assert_eq!(
        txs(&relever(&mut ab)),
        vec![c2[0]],
        "postérieur à `reprise` : livré une fois"
    );

    // ── (b) en retard ────────────────────────────────────────────────────
    let retenu = ab.curseur().unwrap();
    a.cmd("COMMIT");
    a.cmd("COMMIT");
    let issue = pair.checkpoint_elu().expect("checkpoint 2");
    assert!(issue.fait(), "{issue:?}");
    let _c5_couvert = a.cmd("COMMIT");
    match ab.prochain().unwrap() {
        Lecture::Resync(r) => {
            assert_eq!(r.raison, RaisonResync::HistoriqueNonRetenu);
            assert_eq!(r.demande, retenu);
            assert!(r.plus_ancien_retenu > retenu.lsn);
            // Réconciliation (relire la base) puis reprise au point capturé :
            // seul le commit postérieur est livré.
            ab.confirmer(r.reprise).unwrap();
        }
        Lecture::Lot(l) => panic!("saut silencieux : {l:?}"),
    }
    assert!(relever(&mut ab).is_empty());
    let c6 = a.cmd("COMMIT");
    assert_eq!(txs(&relever(&mut ab)), vec![c6[0]]);
    // L'ancien curseur, rejoué contre le journal courant, reste refusé.
    assert!(matches!(
        FluxCommits::new(&wal).lire(Some(retenu)).unwrap(),
        Lecture::Resync(_)
    ));
    a.cmd_fin();
}
