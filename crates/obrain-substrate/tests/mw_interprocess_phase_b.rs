//! ── PHASE B — CHECKS INTER-PROCESSUS DES DEUX PIÈCES QUI RESTAIENT
//! MONO-ÉCRIVAIN ─────────────────────────────────────────────────────────────
//!
//! L'axe APPEND (commit 672370aa) a rendu le WAL sain pour N écrivains. Deux
//! choses restaient pourtant mono-écrivain DE FAIT, et ce sont elles qui font
//! qu'un store reste « un seul écrivain » :
//!
//! 1. **CHECKPOINT** — `WalWriter::truncate()` est une paire [avancer l'ancre,
//!    tronquer] qui n'est PAS atomique. Deux checkpointeurs concurrents avancent
//!    chacun l'ancre de SA mesure, et une frame posée dans la fenêtre est
//!    emportée sans que personne ne la réécrive.
//! 2. **ALLOCATION** — `next_node_id` / `next_edge_id` sont des atomiques PAR
//!    PROCESSUS, chargés du dict. Deux écrivains partis du même dict allouent les
//!    mêmes slots, et le second écrase le `NodeRecord` du premier DANS LA ZONE
//!    mmap — CRC valides, aucune trace.
//!
//! ── POURQUOI DES PROCESSUS, ET PAS DES THREADS ─────────────────────────────
//! Le défaut d'allocation ne se voit QU'entre processus pour une raison
//! structurelle : les atomiques sont par processus. Deux threads du MÊME
//! processus se partagent `next_node_id` et n'ont jamais pu se recouvrir. Un test
//! multithread aurait donc été vert AVANT le fix — c'est exactement le piège dans
//! lequel la RFC était tombée (aucun de ses tests n'était inter-processus).
//!
//! ── HARNAIS ────────────────────────────────────────────────────────────────
//! Le binaire de test se RELANCE lui-même en enfant
//! (`std::env::current_exe()` + `--exact <ce test> --nocapture`), le rôle est
//! choisi par `MWB_ROLE`, la synchronisation passe par des lignes sur stdout et
//! par des fichiers-drapeaux. Même motif que `mw_interprocess_append.rs`,
//! `mw_interprocess_probe.rs` et `verrou_apres_drop.rs`.

use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(defauts_connus)]
use obrain_common::types::EdgeId;
use obrain_common::types::{NodeId, PropertyKey, Value};
use obrain_core::graph::{GraphStore as _, GraphStoreMut as _};
use obrain_substrate::SubstrateStore;
use obrain_substrate::wal::{WalPayload, WalRecord};
use obrain_substrate::wal_io::{
    ANCRE_INITIALE, CoordinationAppend, SyncMode, WalReader, WalWriter,
};

// ---------------------------------------------------------------------------
// Harnais inter-processus
// ---------------------------------------------------------------------------

/// Rôle d'enfant, ou `None` pour le parent.
///
/// `MWB_ROLE` SEUL fait foi. Ne JAMAIS y ajouter une autre variable : un test
/// existant (`t7`) ne passe que `MWB_ROLE` + ses propres chemins, sans
/// `MWB_DIR` ; exiger `MWB_DIR` l'a fait basculer dans la branche PARENT, et ce
/// parent a relancé un enfant, et ainsi de suite — **bombe à processus** du
/// 24/11/2026, 1 800 processus en 40 s, charge machine à 260. C'est la garde de
/// profondeur ci-dessous qui protège de cette classe d'accident, pas le rôle.
fn role() -> Option<String> {
    std::env::var("MWB_ROLE").ok()
}

/// Garde anti-récursion du harnais. Chaque `Enfant::lancer` incrémente
/// `MWB_PROFONDEUR` ; au-delà de 2, l'enfant refuse de démarrer. Un harnais qui
/// se réengendre devient donc une erreur nommée en trois processus, au lieu
/// d'une bombe à processus qui sature la machine avant qu'on la voie.
fn refuser_si_trop_profond() {
    let profondeur: u32 = std::env::var("MWB_PROFONDEUR")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    assert!(
        profondeur <= 2,
        "profondeur d'enfant {profondeur} > 2 : le harnais de test se réengendre \
         (un enfant exécute la branche PARENT). Vérifier que la branche enfant \
         est bien prise, et arrêter la machine avant qu'elle sature."
    );
}

fn env_obligatoire(cle: &str) -> String {
    std::env::var(cle).unwrap_or_else(|_| panic!("{cle} manquant dans l'enfant"))
}

fn annoncer(ligne: &str) {
    println!("{ligne}");
    std::io::stdout().flush().ok();
}

/// Attend l'existence d'un fichier-drapeau (borne : 30 s, comme le harnais de
/// l'axe append).
fn attendre_fichier(p: &Path, quoi: &str) {
    let debut = Instant::now();
    while !p.exists() {
        assert!(
            debut.elapsed() < Duration::from_secs(30),
            "attente de {quoi} ({}) : délai dépassé",
            p.display()
        );
        std::thread::sleep(Duration::from_micros(200));
    }
}

/// Délai maximal d'attente d'une ligne d'enfant. Sans borne, un enfant bloqué
/// — exactement le mode de défaillance qu'un verrou peut introduire — fige la
/// CI au lieu de la faire échouer.
const DELAI_LIGNE: Duration = Duration::from_secs(60);

struct Enfant {
    process: Child,
    lignes: std::sync::mpsc::Receiver<String>,
    _lecteur: std::thread::JoinHandle<()>,
}

impl Enfant {
    fn lancer(test: &str, vars: &[(&str, String)]) -> Self {
        let moi = std::env::current_exe().expect("current_exe");
        let mut cmd = Command::new(moi);
        cmd.args(["--exact", test, "--nocapture"])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (k, v) in vars {
            cmd.env(k, v);
        }
        // Profondeur de génération : la garde `refuser_si_trop_profond` s'en sert
        // pour arrêter net un harnais qui se réengendre.
        let profondeur: u32 = std::env::var("MWB_PROFONDEUR")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        cmd.env("MWB_PROFONDEUR", (profondeur + 1).to_string());
        let mut process = cmd.spawn().expect("lancer l'enfant");
        let sortie = process.stdout.take().expect("stdout de l'enfant");
        let (tx, rx) = std::sync::mpsc::channel();
        let lecteur = std::thread::spawn(move || {
            for ligne in std::io::BufReader::new(sortie)
                .lines()
                .map_while(Result::ok)
            {
                if tx.send(ligne).is_err() {
                    break;
                }
            }
        });
        Self {
            process,
            lignes: rx,
            _lecteur: lecteur,
        }
    }

    /// Lit stdout jusqu'à la ligne qui COMMENCE par `prefixe`, et rend le reste
    /// de cette ligne.
    fn attendre_ligne(&mut self, prefixe: &str) -> String {
        loop {
            match self.lignes.recv_timeout(DELAI_LIGNE) {
                Ok(l) => {
                    if let Some(reste) = l.strip_prefix(prefixe) {
                        return reste.trim().to_string();
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!(
                    "enfant muet depuis {DELAI_LIGNE:?} en attendant « {prefixe} » — un                      appairage ou un verrou bloqué doit échouer, pas figer la CI"
                ),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("enfant terminé sans « {prefixe} »")
                }
            }
        }
    }

    fn terminer(mut self) {
        let statut = self.process.wait().expect("attendre l'enfant");
        assert!(
            statut.success(),
            "l'enfant a échoué : {statut:?} (voir son stdout ci-dessus)"
        );
    }

    /// `SIGKILL` : c'est le scénario « crash sans flush » — aucun `Drop`,
    /// aucun flush de dictionnaire, aucun msync. Le noyau rend le `flock` du
    /// répertoire au passage, ce qui est le comportement réel d'un `kill -9`.
    fn tuer(mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn creer_store(chemin: &Path) {
    let s = SubstrateStore::create(chemin).expect("créer le store");
    // Un nœud pour que la zone Nodes EXISTE et soit dimensionnée (la croissance
    // exponentielle pré-alloue ~1 Mio, soit ~26 000 slots) : les enfants qui
    // suivent n'ont alors AUCUNE croissance de zone à faire, ce qui isole la
    // mesure sur ce qu'on veut prouver (les ids) plutôt que sur le remappage.
    let _ = s.create_node(&["MW"]);
    s.flush().expect("flush initial");
}

// ---------------------------------------------------------------------------
// Enfants
// ---------------------------------------------------------------------------

/// Enfant « écrivain » : alloue `MWB_N` nœuds sur le store partagé et annonce
/// ses ids.
fn enfant_ecrivain(dir: &Path, n: u64) -> ! {
    let s = SubstrateStore::open_shared_write(dir).expect("open_shared_write écrivain");
    let mut ids = Vec::with_capacity(n as usize);
    for _ in 0..n {
        ids.push(s.create_node(&["MW"]).0);
    }
    let liste = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    annoncer(&format!("IDS {liste}"));
    std::process::exit(0);
}

/// Enfant « rafale » : append EN CONTINU (jusqu'au fichier-drapeau d'arrêt) des
/// trames à clé unique, et écrit dans un fichier la liste EXACTE des indices pour
/// lesquels `append` a rendu `Ok`. C'est le certificat de non-perte : « Ok » est
/// la promesse que le substrat fait à son appelant, et rien ne doit pouvoir
/// l'annuler après coup.
fn enfant_rafale(wal: &Path, sortie: &Path, arret: &Path, drapeau: &Path, derniere: &Path) -> ! {
    let w = WalWriter::open(wal, SyncMode::Never, ANCRE_INITIALE).expect("ouvrir le WAL");
    w.coordination(CoordinationAppend::OAppend);
    let mut ok: Vec<u64> = Vec::new();
    let _ = std::fs::write(drapeau, b"go");
    let debut = Instant::now();
    let mut i: u64 = 0;
    // Compte des appends RÉUSSIS depuis que le parent a SIGNALÉ la fin de sa
    // dernière troncature (`derniere`) : c'est le suffixe qui survivra à l'audit.
    // On ne compte que les appends POSTÉRIEURS au signal — ceux d'avant sont déjà
    // emportés par la dernière troncature, et les dépiler ici satisferait la garde
    // `>50` sans garantir un suffixe substantiel.
    let mut depuis_derniere: u64 = 0;
    let mut acquitte = false;
    // Borne de sécurité (30 s) : une rafale ne doit jamais bloquer la suite de
    // tests si le parent meurt avant d'écrire le drapeau d'arrêt.
    while !arret.exists() && debut.elapsed() < Duration::from_secs(30) {
        let rec = WalRecord {
            lsn: 0,
            timestamp: 0,
            flags: WalRecord::FLAG_COMMIT,
            payload: WalPayload::PropSetInline {
                node_id: i as u32,
                key: format!("rafale-{i}"),
                value_bincode: vec![0u8; 8],
            },
        };
        if w.append(rec).is_ok() {
            ok.push(i);
            if derniere.exists() {
                depuis_derniere += 1;
                if !acquitte && depuis_derniere > 50 {
                    annoncer(&format!("ACK {}", depuis_derniere));
                    acquitte = true;
                }
            }
        }
        i += 1;
    }
    let corps = ok.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    std::fs::write(sortie, corps).expect("écrire le certificat");
    annoncer(&format!("OK {}", ok.len()));
    std::process::exit(0);
}

/// Enfant « écrivain qui meurt » : alloue, ANNONCE, puis se met en attente d'un
/// `SIGKILL`. Aucun flush : ni dictionnaire, ni borne, ni msync.
fn enfant_ecrivain_puis_meurt(dir: &Path, n: u64) -> ! {
    let s = SubstrateStore::open_shared_write(dir).expect("open_shared_write écrivain");
    let mut ids = Vec::with_capacity(n as usize);
    for _ in 0..n {
        ids.push(s.create_node(&["MW"]).0);
    }
    let liste = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    annoncer(&format!("IDS {liste}"));
    annoncer("PRET");
    // Boucle d'attente : le parent va nous SIGKILL.
    loop {
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---------------------------------------------------------------------------
// Utilitaires d'audit
// ---------------------------------------------------------------------------

/// Relit un WAL et rend `(clés trouvées, trou?, erreurs, lsn_min, lsn_max)`.
fn auditer_wal(wal: &Path) -> (Vec<String>, Option<(u64, u64)>, usize, u64, u64) {
    let r = WalReader::open(wal).expect("ouvrir le WAL");
    let mut cles = Vec::new();
    let mut erreurs = 0usize;
    let (mut min, mut max) = (u64::MAX, 0u64);
    let mut it = r.iter_from(0);
    for item in it.by_ref() {
        match item {
            Ok((rec, _, _)) => {
                min = min.min(rec.lsn);
                max = max.max(rec.lsn);
                if let WalPayload::PropSetInline { key, .. } = rec.payload {
                    cles.push(key);
                }
            }
            Err(_) => {
                erreurs += 1;
                break;
            }
        }
    }
    (cles, it.trou(), erreurs, min, max)
}

fn ids_depuis(csv: &str) -> Vec<u64> {
    csv.split(',')
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().expect("id entier"))
        .collect()
}

// ===========================================================================
// T1 — DEUX PROCESSUS ALLOUENT DES IDS DISTINCTS (pièce 2)
// ===========================================================================
//
// ── CE QUE CE TEST MESURE, ET POURQUOI IL EST INTER-PROCESSUS ───────────────
// Deux processus ouvrent le MÊME store en écriture partagée et allouent chacun
// 150 nœuds. Les deux ensembles d'ids doivent être DISJOINTS. Avant la pièce 2,
// les deux partaient du même dictionnaire : les deux ensembles étaient
// IDENTIQUES (1..=150) et le second écrasait le NodeRecord du premier dans la
// zone mmap — perte silencieuse, CRC valides.
#[test]
fn t1_deux_processus_allouent_des_ids_distincts() {
    if let Some(r) = role() {
        let dir = PathBuf::from(env_obligatoire("MWB_DIR"));
        let n: u64 = env_obligatoire("MWB_N").parse().unwrap();
        match r.as_str() {
            "ecrivain" => enfant_ecrivain(&dir, n),
            autre => panic!("rôle inconnu {autre}"),
        }
    }
    let td = tempfile::tempdir().unwrap();
    let dir = td.path().join("store-t1");
    creer_store(&dir);

    let a = Enfant::lancer(
        "t1_deux_processus_allouent_des_ids_distincts",
        &[
            ("MWB_ROLE", "ecrivain".into()),
            ("MWB_DIR", dir.display().to_string()),
            ("MWB_N", "150".into()),
        ],
    );
    let b = Enfant::lancer(
        "t1_deux_processus_allouent_des_ids_distincts",
        &[
            ("MWB_ROLE", "ecrivain".into()),
            ("MWB_DIR", dir.display().to_string()),
            ("MWB_N", "150".into()),
        ],
    );
    let mut a = a;
    let mut b = b;
    let ids_a = ids_depuis(&a.attendre_ligne("IDS "));
    let ids_b = ids_depuis(&b.attendre_ligne("IDS "));
    a.terminer();
    b.terminer();

    assert_eq!(ids_a.len(), 150);
    assert_eq!(ids_b.len(), 150);

    let mut union: Vec<u64> = ids_a.iter().chain(ids_b.iter()).copied().collect();
    union.sort_unstable();
    let avant = union.len();
    union.dedup();
    assert_eq!(
        union.len(),
        avant,
        "DEUX ÉCRIVAINS ONT REÇU LE MÊME SLOT : {} ids pour {} allocations — \
         l'allocation n'est pas partagée entre processus (ensemble A = {:?}, \
         ensemble B = {:?})",
        union.len(),
        2 * 150,
        &ids_a[..ids_a.len().min(8)],
        &ids_b[..ids_b.len().min(8)]
    );
    assert!(
        !ids_a.contains(&0) && !ids_b.contains(&0),
        "le slot 0 est la sentinelle nulle : il ne doit jamais être alloué"
    );

    // Et les slots alloués sont RÉELLEMENT distincts sur le disque : un nœud
    // vivant à chacun des 300 slots (aucun n'a été écrasé par un pair).
    let s = SubstrateStore::open(&dir).expect("réouverture exclusive");
    let mut vivants = 0usize;
    for id in &union {
        if s.get_node(obrain_common::types::NodeId(*id)).is_some() {
            vivants += 1;
        }
    }
    assert_eq!(
        vivants, 300,
        "les 300 slots alloués doivent porter un nœud VIVANT après réouverture \
         (un slot écrasé par un pair rendrait un nœud manquant)"
    );
}

// ===========================================================================
// T3 — L'ALLOCATION SURVIT À UN `kill -9` (pièce 2)
// ===========================================================================
//
// ── LE SCÉNARIO RÉEL ────────────────────────────────────────────────────────
// Un écrivain P est ouvert DEPUIS LONGTEMPS. Un second écrivain arrive, alloue
// 40 nœuds, et meurt en `SIGKILL` (aucun flush : ni dictionnaire, ni borne).
// P, qui n'a rien vu, alloue à son tour : il ne doit PAS réattribuer un slot du
// mort.
//
// Avant la pièce 2 : P tenait son compteur du dictionnaire chargé à SON
// ouverture, et le scan du WAL ne tourne qu'à l'ouverture — P rendait donc 1,
// c'est-à-dire le slot du nœud n°1 du mort. Après : la borne partagée a été
// avancée par le mort, et P la lit au moment d'allouer — sans relecture du
// disque, sans WAL, sans flush.
#[test]
fn t3_l_allocation_survit_a_un_kill_9() {
    if let Some(r) = role() {
        let dir = PathBuf::from(env_obligatoire("MWB_DIR"));
        let n: u64 = env_obligatoire("MWB_N").parse().unwrap();
        match r.as_str() {
            "meurt" => enfant_ecrivain_puis_meurt(&dir, n),
            autre => panic!("rôle inconnu {autre}"),
        }
    }
    let td = tempfile::tempdir().unwrap();
    let dir = td.path().join("store-t3");
    creer_store(&dir);

    // L'écrivain LONGÉVIF : ouvert AVANT le mort, et qui ne rouvrira pas.
    let p = SubstrateStore::open_shared_write(&dir).expect("écrivain longévif");

    let mut enfant = Enfant::lancer(
        "t3_l_allocation_survit_a_un_kill_9",
        &[
            ("MWB_ROLE", "meurt".into()),
            ("MWB_DIR", dir.display().to_string()),
            ("MWB_N", "40".into()),
        ],
    );
    let ids_morts = ids_depuis(&enfant.attendre_ligne("IDS "));
    enfant.attendre_ligne("PRET");
    enfant.tuer(); // SIGKILL : ni Drop, ni flush, ni msync.

    let max_mort = *ids_morts.iter().max().expect("le mort a alloué");
    assert_eq!(ids_morts.len(), 40);

    // ── L'ÉCRIVAIN LONGÉVIF ALLOUE SANS AVOIR RIEN REVU ────────────────────
    let nouvel_id = p.create_node(&["MW"]).0;
    assert!(
        nouvel_id > max_mort,
        "l'écrivain longévif a réattribué le slot {nouvel_id}, DÉJÀ occupé par un \
         nœud du processus tué (max du mort = {max_mort}) — le filigrane n'a pas \
         survécu au `kill -9`, ou l'allocation n'est pas partagée"
    );

    // Et après réouverture, le filigrane tient toujours : le prochain slot est
    // encore au-delà de tout ce qui a été servi.
    drop(p);
    let s = SubstrateStore::open(&dir).expect("réouverture");
    let apres = s.create_node(&["MW"]).0;
    assert!(
        apres > nouvel_id,
        "après réouverture, le filigrane est reparti en arrière ({apres} ≤ \
         {nouvel_id}) : les slots du processus tué seraient réattribuables"
    );
}

// ===========================================================================
// T4a — LE CHECKPOINT D'UN PAIR NE FAIT PAS RECULER LE FILIGRANE PERSISTÉ
// ===========================================================================
//
// Un pair P (longévif, rien alloué depuis son ouverture) checkpointe pendant
// qu'un second processus a alloué 40 nœuds et est mort. Le checkpoint de P
// PERSISTE le dictionnaire. Avant la pièce 2, P y écrivait SON filigrane
// périmé : la borne du disque RECULAIT, et le prochain `create_node` après
// réouverture réattribuait les slots du mort — l'écrasement silencieux,
// réintroduit par la porte de la persistance.
#[test]
fn t4a_le_checkpoint_d_un_pair_ne_fait_pas_reculer_le_filigrane_persiste() {
    if let Some(r) = role() {
        let dir = PathBuf::from(env_obligatoire("MWB_DIR"));
        let n: u64 = env_obligatoire("MWB_N").parse().unwrap();
        match r.as_str() {
            "meurt" => enfant_ecrivain_puis_meurt(&dir, n),
            autre => panic!("rôle inconnu {autre}"),
        }
    }
    let td = tempfile::tempdir().unwrap();
    let dir = td.path().join("store-t4a");
    creer_store(&dir);

    let p = SubstrateStore::open_shared_write(&dir).expect("écrivain longévif");
    let mut enfant = Enfant::lancer(
        "t4a_le_checkpoint_d_un_pair_ne_fait_pas_reculer_le_filigrane_persiste",
        &[
            ("MWB_ROLE", "meurt".into()),
            ("MWB_DIR", dir.display().to_string()),
            ("MWB_N", "40".into()),
        ],
    );
    let ids_morts = ids_depuis(&enfant.attendre_ligne("IDS "));
    enfant.attendre_ligne("PRET");
    enfant.tuer();
    let max_mort = *ids_morts.iter().max().unwrap();

    // P checkpointe : flush (qui PERSISTE le dictionnaire) + troncature du WAL.
    p.checkpoint().expect("checkpoint du pair longévif");
    drop(p);

    let s = SubstrateStore::open(&dir).expect("réouverture");
    let nouvel_id = s.create_node(&["MW"]).0;
    assert!(
        nouvel_id > max_mort,
        "après le checkpoint d'un pair, le filigrane persisté est reparti en \
         arrière : le nouveau nœud a reçu le slot {nouvel_id}, déjà occupé par un \
         nœud du processus tué (max = {max_mort}) — `persist_dict` a écrasé le \
         dictionnaire au lieu de le FUSIONNER"
    );
}

// ===========================================================================
// T4b — LE FILIGRANE EST RÉPARÉ DEPUIS LES ZONES (pièce 2)
// ===========================================================================
//
// ── POURQUOI CE TEST RETIRE LE DICT, LA BORNE ET LE WAL ─────────────────────
// C'est le SEUL scénario que le relevé des zones couvre et que rien d'autre ne
// couvre, et il est réel : les zones sont la seule copie qui survit quand le
// dictionnaire n'a jamais été écrit (crash avant flush) et que le WAL a été
// tronqué par le checkpoint d'un pair. Le retrait est donc explicite et daté
// plutôt que provoqué par une course — c'est un état de disque, pas une fenêtre.
//
// Avant la pièce 2 : plus de dictionnaire ⇒ `next_node_id = 1` ⇒ le premier
// `create_node` RÉÉCRIT le nœud du slot 1 (perte silencieuse d'un nœud vivant).
// Après : le filigrane est relevé des zones (plus grand slot ALLOUÉ et non
// tombstoné, +1) et le nouveau nœud reçoit un slot libre.
#[test]
fn t4b_le_filigrane_est_repare_des_zones() {
    if let Some(r) = role() {
        let dir = PathBuf::from(env_obligatoire("MWB_DIR"));
        let n: u64 = env_obligatoire("MWB_N").parse().unwrap();
        match r.as_str() {
            // Écrit 40 nœuds, msync les zones (comme le fait un checkpoint),
            // puis MEURT sans écrire le dictionnaire ni la borne.
            "zones_seules" => {
                let s = SubstrateStore::open_shared_write(&dir).expect("écrivain partagé");
                let mut ids = Vec::new();
                for _ in 0..n {
                    ids.push(s.create_node(&["MW"]).0);
                }
                // Les OCTETS des zones doivent être à l'abri : c'est la copie que
                // le relevé va lire. Un crash réel les laisserait dans le cache
                // du noyau, donc visibles de tout processus — on le rend explicite.
                s.writer().msync_zones().expect("msync des zones");
                let liste = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
                annoncer(&format!("IDS {liste}"));
                annoncer("PRET");
                loop {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            autre => panic!("rôle inconnu {autre}"),
        }
    }
    let td = tempfile::tempdir().unwrap();
    let dir = td.path().join("store-t4b");
    creer_store(&dir);

    let mut enfant = Enfant::lancer(
        "t4b_le_filigrane_est_repare_des_zones",
        &[
            ("MWB_ROLE", "zones_seules".into()),
            ("MWB_DIR", dir.display().to_string()),
            ("MWB_N", "40".into()),
        ],
    );
    let ids = ids_depuis(&enfant.attendre_ligne("IDS "));
    enfant.attendre_ligne("PRET");
    enfant.tuer();
    let max_mort = *ids.iter().max().unwrap();

    // ── L'ÉTAT DE DISQUE « LES ZONES SEULES » ──────────────────────────────
    // (voir le commentaire d'en-tête : ce n'est pas une course, c'est un état.)
    let dict = dir.join("substrate.dict");
    if dict.exists() {
        std::fs::remove_file(&dict).expect("retirer le dictionnaire");
    }
    let borne = dir.join("substrate.alloc");
    if borne.exists() {
        std::fs::remove_file(&borne).expect("retirer la borne partagée");
    }
    let wal = dir.join("substrate.wal");
    if wal.exists() {
        std::fs::remove_file(&wal).expect("retirer le WAL");
    }
    for f in ["substrate.wal.lsn", "substrate.wal.chk"] {
        let p = dir.join(f);
        if p.exists() {
            let _ = std::fs::remove_file(p);
        }
    }

    let s = SubstrateStore::open(&dir).expect("réouverture sur les zones seules");
    let nouvel_id = s.create_node(&["MW"]).0;
    assert!(
        nouvel_id > max_mort,
        "le filigrane n'a PAS été relevé des zones : le nouveau nœud a reçu le \
         slot {nouvel_id}, déjà occupé (max alloué = {max_mort}) — les zones \
         portent pourtant les {max_mort} nœuds vivants"
    );
}

// ===========================================================================
// T6 — DEUX CHECKPOINTS DE DEUX PROCESSUS NE FONT PAS RECULER L'ANCRE
// ===========================================================================
//
// ── LE DÉFAUT MESURÉ ────────────────────────────────────────────────────────
// `WalWriter::truncate()` calculait `nouvelle_ancre = NOTRE_ancre + taille`. Or
// « notre ancre » est celle de CE handle : chargée à l'OUVERTURE et rafraîchie
// seulement quand une anomalie y force. Le second processus d'un store
// multi-écrivains — ouvert depuis un moment, c'est le cas NORMAL — porte donc
// une ancre ANTÉRIEURE au dernier checkpoint d'un pair, et son `truncate`
// republie une valeur PLUS PETITE. L'ancre RECULE, et les LSN du nouveau segment
// recouvrent ceux du segment abandonné : exactement ce que l'ancre existe pour
// empêcher.
//
// ── POURQUOI DEUX HANDLES DANS LE MÊME PROCESSUS SUFFISENT ICI ──────────────
// Ce que le défaut exige, ce n'est pas deux PROCESSUS : c'est deux ÉTATS
// D'ANCRE différents sur le même WAL. Deux `WalWriter` ouverts à deux instants
// distincts les portent exactement (c'est aussi ce que fait `open_shared_write`,
// un handle par processus). Un seul `WalWriter` ne peut PAS reproduire le
// défaut : il rafraîchit son ancre à chaque troncature. Le reste des tests de ce
// fichier est inter-processus parce que le défaut d'ALLOCATION, lui, est
// strictement par processus.
#[test]
fn t6_deux_checkpoints_ne_font_pas_reculer_l_ancre() {
    let td = tempfile::tempdir().unwrap();
    let wal = td.path().join("substrate.wal");

    // (1) Un premier handle écrit 100 trames.
    let a = WalWriter::open(&wal, SyncMode::Never, ANCRE_INITIALE).unwrap();
    for _ in 0..100u64 {
        a.append(WalRecord {
            lsn: 0,
            timestamp: 0,
            flags: WalRecord::FLAG_COMMIT,
            payload: WalPayload::NoOp,
        })
        .unwrap();
    }
    // (2) Un SECOND handle est ouvert ICI — AVANT le premier checkpoint. Son ancre
    //     est donc celle du segment naissant, et elle ne bougera plus tant qu'il
    //     n'allouera pas : c'est l'ancre périmée du défaut.
    let b = WalWriter::open(&wal, SyncMode::Never, ANCRE_INITIALE).unwrap();

    // (3) Le premier checkpointe selon la séquence EXACTE de `checkpoint` :
    //     ancre publiée AVANT troncature, marqueur, scellement du plancher.
    let ancre1 = {
        let n = a.truncate().expect("premier checkpoint");
        let at_lsn = a.peek_lsn();
        a.append(WalRecord {
            lsn: 0,
            timestamp: 0,
            flags: WalRecord::FLAG_CHECKPOINT | WalRecord::FLAG_COMMIT,
            payload: WalPayload::Checkpoint { at_lsn },
        })
        .unwrap();
        a.sceller_segment().unwrap();
        n
    };
    assert!(
        ancre1 > ANCRE_INITIALE,
        "le premier checkpoint doit avoir avancé l'ancre (sinon le test ne          mesure rien) : {ancre1}"
    );

    // (4) Le nouveau segment reçoit des trames — sans quoi le second checkpoint
    //     n'aurait qu'un marqueur à abandonner et l'écart serait minuscule.
    for _ in 0..5u64 {
        a.append(WalRecord {
            lsn: 0,
            timestamp: 0,
            flags: WalRecord::FLAG_COMMIT,
            payload: WalPayload::NoOp,
        })
        .unwrap();
    }

    // (5) Le SECOND handle checkpointe — avec son ancre PÉRIMÉE.
    let ancre2 = b.truncate().expect("second checkpoint");

    assert!(
        ancre2 >= ancre1,
        "L'ANCRE A RECULÉ : {ancre1} → {ancre2} après le checkpoint d'un second \
         écrivain. Les LSN du nouveau segment (base {ancre2}) recouvrent donc \
         ceux du segment abandonné (base {ancre1}) — deux enregistrements \
         distincts peuvent porter le même LSN, et `at_lsn` désigne une époque \
         révolue"
    );
    // Et le side-car publié dit la même chose que l'objet vivant : la régression
    // ne doit pas non plus être seulement évitée en mémoire.
    let durable = obrain_substrate::wal_io::lire_ancre_durable(&wal).expect("ancre publiée");
    assert!(
        durable.ancre >= ancre1,
        "l'ancre PUBLIÉE est retombée à {} alors qu'elle valait {ancre1}",
        durable.ancre
    );
}

// ===========================================================================
// T7 — CHECKPOINT CONCURRENT : CE QUI EST OBSERVABLE DE L'EXTÉRIEUR
// ===========================================================================
//
// ── CE QUE CE TEST PROUVE, ET CE QU'IL NE PROUVE PAS (MESURÉ, PAS SUPPOSÉ) ──
// Il n'essaie PAS de détecter la perte d'une frame, et il faut le dire : un
// checkpoint tronque à zéro, donc les frames qu'il emporte forment toujours un
// PRÉFIXE — la perte d'une frame ne crée jamais de TROU dans les indices
// survivants, et un audit extérieur ne peut pas distinguer « emportée par le
// checkpoint » de « emportée par le checkpoint SANS avoir été réécrite ». Cette
// distinction n'est connaissable que par l'écrivain qui a posé la frame (c'est
// tout le mécanisme `taille_apres < fin` → reprise de la pièce 1) : elle est
// prouvée DÉTERMINISTEMENT par `t2_...` (seam), pas ici.
//
// Ce que T7 prouve, et qui est le contrat observable d'un WAL multi-écrivains
// sous checkpoint concurrent :
//   · aucune frame ILLISIBLE (CRC) n'est laissée derrière un checkpoint ;
//   · aucun TROU de zéros n'apparaît ;
//   · l'ensemble des frames survivantes est un SUFFIXE CONTIGU (aucune frame
//     intercalée, aucun trou d'indice) — c'est-à-dire que le WAL reste un
//     journal SÉQUENTIEL, ce qu'aucun des deux défauts d'origine ne garantissait.
//
// ── LA COURSE EST VOULUE ────────────────────────────────────────────────────
// Le parent tronque 80 fois PENDANT que l'enfant append en rafale : c'est la
// configuration réelle d'un store où un processus checkpointe pendant qu'un autre
// écrit.
#[test]
fn t7_checkpoint_concurrent_ne_laisse_ni_trou_ni_frame_illisible() {
    if let Some(r) = role() {
        let wal = PathBuf::from(env_obligatoire("MWB_WAL"));
        let sortie = PathBuf::from(env_obligatoire("MWB_SORTIE"));
        let arret = PathBuf::from(env_obligatoire("MWB_ARRET"));
        let drapeau = PathBuf::from(env_obligatoire("MWB_DRAPEAU"));
        let derniere = PathBuf::from(env_obligatoire("MWB_DERNIERE"));
        match r.as_str() {
            "rafale" => enfant_rafale(&wal, &sortie, &arret, &drapeau, &derniere),
            autre => panic!("rôle inconnu {autre}"),
        }
    }
    let td = tempfile::tempdir().unwrap();
    let wal = td.path().join("substrate.wal");
    let sortie = td.path().join("certificat-ok");
    let arret = td.path().join("arret");
    let drapeau = td.path().join("rafale-partie");
    let derniere = td.path().join("derniere-troncature");

    let mut enfant = Enfant::lancer(
        "t7_checkpoint_concurrent_ne_laisse_ni_trou_ni_frame_illisible",
        &[
            ("MWB_ROLE", "rafale".into()),
            ("MWB_WAL", wal.display().to_string()),
            ("MWB_SORTIE", sortie.display().to_string()),
            ("MWB_ARRET", arret.display().to_string()),
            ("MWB_DRAPEAU", drapeau.display().to_string()),
            ("MWB_DERNIERE", derniere.display().to_string()),
        ],
    );
    attendre_fichier(&drapeau, "la rafale");
    // Laisse la rafale remplir le WAL AVANT la première troncature : sans cela,
    // les premières troncatures tomberaient sur un fichier presque vide et le
    // test serait vacuux.
    std::thread::sleep(Duration::from_millis(30));

    // ── LE CHECKPOINTEUR CONCURRENT ────────────────────────────────────────
    // Il fait exactement ce qu'un checkpointeur ÉLU fait au WAL : avancer
    // l'ancre, tronquer, reposer le marqueur, sceller le plancher — 80 fois.
    let pair = WalWriter::open(&wal, SyncMode::Never, ANCRE_INITIALE).unwrap();
    pair.coordination(CoordinationAppend::OAppend);
    // #499 : sous une rafale ACTIVE, `truncate` peut REFUSER (`TroncatureDifferee`)
    // faute de pouvoir prouver l'exclusion des écrivains : c'est le protocole, pas
    // une défaillance. On COMPTE chaque issue ; la troncature réelle, en fenêtre
    // sûre, est exercée de façon déterministe par `t7b_…`.
    let (mut tronquees, mut differees, mut autres) = (0_u32, 0_u32, Vec::new());
    for _ in 0..80 {
        match pair.truncate() {
            Ok(_) => tronquees += 1,
            Err(obrain_substrate::SubstrateError::TroncatureDifferee { .. }) => differees += 1,
            Err(autre) => autres.push(format!("{autre:?}")),
        }
        let at_lsn = pair.peek_lsn();
        let _ = pair.append(WalRecord {
            lsn: 0,
            timestamp: 0,
            flags: WalRecord::FLAG_CHECKPOINT | WalRecord::FLAG_COMMIT,
            payload: WalPayload::Checkpoint { at_lsn },
        });
        let _ = pair.sceller_segment();
        std::thread::sleep(Duration::from_micros(200));
    }
    // La rafale continue APRÈS la dernière troncature : c'est elle qui donne le
    // suffixe contigu auditable. Au lieu d'un sommeil calendaire (40 ms) qui
    // dépend de la vitesse de la machine, on SIGNALE la fin de la dernière
    // troncature puis on attend l'ACQUITTEMENT de l'enfant — au moins 51 appends
    // réussis POSTÉRIEURS à ce signal, donc un suffixe substantiel garanti.
    std::fs::write(&derniere, b"go").expect("signaler la fin des troncatures");
    enfant.attendre_ligne("ACK ");
    std::fs::write(&arret, b"stop").expect("signaler l'arrêt");

    let n_ok: u64 = enfant.attendre_ligne("OK ").parse().expect("compte Ok");
    enfant.terminer();

    let (cles, trou, erreurs, _, _) = auditer_wal(&wal);
    assert!(trou.is_none(), "TROU de zéros dans le WAL : {trou:?}");
    assert_eq!(erreurs, 0, "frame illisible dans le WAL");

    let certificat = std::fs::read_to_string(&sortie).expect("certificat de la rafale");
    let ok: Vec<u64> = certificat
        .split(',')
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().expect("indice"))
        .collect();
    assert_eq!(ok.len() as u64, n_ok);
    assert!(ok.len() > 500, "rafale trop courte : {} appends", ok.len());

    let mut presents: Vec<u64> = cles
        .iter()
        .filter_map(|k| k.strip_prefix("rafale-"))
        .filter_map(|i| i.parse::<u64>().ok())
        .collect();
    presents.sort_unstable();
    assert!(
        presents.len() > 50,
        "trop peu de frames survivantes ({}) : le test ne mesurerait rien",
        presents.len()
    );
    // COMPTE EXACT des issues de `truncate` (jamais ignorées) : aucune autre erreur
    // que le refus nommé, et chaque refus n'a rien raccourci.
    eprintln!("[t7] truncate : {tronquees} Ok, {differees} Differe, autres {autres:?}");
    assert!(
        autres.is_empty(),
        "erreur de troncature inattendue : {autres:?}"
    );
    assert_eq!(tronquees + differees, 80);
    if tronquees > 0 {
        // Au moins une troncature a abouti : elle a emporté un PRÉFIXE.
        assert!(
            presents[0] > 0,
            "{tronquees} troncature(s) Ok mais aucun préfixe emporté : le scénario du \
             checkpoint concurrent n'a pas eu lieu"
        );
    } else {
        // 80 refus : RIEN n'a été raccourci. Toute frame acquittée survit, dès la
        // première (un refus qui emporterait un préfixe serait une perte).
        assert_eq!(
            presents[0], 0,
            "80 refus sans raccourcir, mais le préfixe manque (premier survivant {})",
            presents[0]
        );
        assert_eq!(
            presents.len(),
            ok.len(),
            "80 refus : toute frame acquittée doit survivre"
        );
    }
    let mut uniques: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let doublons: Vec<u64> = presents
        .iter()
        .copied()
        .filter(|i| !uniques.insert(*i))
        .collect();
    let attendu = presents[presents.len() - 1] - presents[0] + 1;
    let trous = attendu.saturating_sub(uniques.len() as u64);
    // ── AUCUNE FRAME EN DOUBLE ────────────────────────────────────────────
    // Défaut TROUVÉ par ce test à sa première exécution : la détection « frame
    // emportée » (`taille_apres < fin`) recouvre DEUX situations — la frame
    // détruite, et la frame intacte mais posée PLUS BAS que prévu (un pair a
    // tronqué entre notre lecture de la fin et notre `write`). Confondre les
    // deux faisait RÉÉCRIRE une frame qui n'avait jamais disparu, donc une frame
    // en double dans le journal. Ce n'est pas une perte (le rejeu est idempotent)
    // mais ce n'est plus le journal qu'on croit.
    assert!(
        doublons.is_empty(),
        "{} frame(s) écrite(s) DEUX FOIS (ex. {:?}) : la reprise a réécrit une \
         frame qui avait survécu — un journal qui écrit deux fois le même \
         enregistrement n'est plus le journal qu'on croit",
        doublons.len(),
        &doublons[..doublons.len().min(8)]
    );
    assert_eq!(
        trous,
        0,
        "le WAL n'est PLUS un journal SÉQUENTIEL : le suffixe survivant \
         {}..={} porte {trous} trou(s) d'indice ({} appends ont rendu Ok, {} \
         frames survivent) — une frame a été intercalée hors de l'ordre du journal",
        presents[0],
        presents[presents.len() - 1],
        n_ok,
        presents.len()
    );
}

/// Enfant en DEUX LOTS séparés par une barrière : 60 appends, `LOT 0`, silence
/// jusqu'au drapeau `reprise`, 60 appends, `LOT 1`, certificat. Aucun append
/// pendant le silence : c'est la fenêtre sûre de la troncature du parent.
fn enfant_deux_lots(wal: &Path, sortie: &Path, reprise: &Path) -> ! {
    let w = WalWriter::open(wal, SyncMode::Never, ANCRE_INITIALE).expect("ouvrir le WAL");
    w.coordination(CoordinationAppend::OAppend);
    let mut ok: Vec<u64> = Vec::new();
    for lot in 0..2_u64 {
        for _ in 0..60 {
            let i = ok.len() as u64;
            w.append(WalRecord {
                lsn: 0,
                timestamp: 0,
                flags: WalRecord::FLAG_COMMIT,
                payload: WalPayload::PropSetInline {
                    node_id: i as u32,
                    key: format!("rafale-{i}"),
                    value_bincode: vec![0u8; 8],
                },
            })
            .expect("append du lot : doit réussir, avant comme après la troncature");
            ok.push(i);
        }
        annoncer(&format!("LOT {lot}"));
        if lot == 0 {
            attendre_fichier(reprise, "la reprise du parent");
        }
    }
    let corps = ok.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    std::fs::write(sortie, corps).expect("écrire le certificat");
    annoncer(&format!("OK {}", ok.len()));
    std::process::exit(0);
}

/// #499 — DEUXIÈME MOITIÉ du protocole, DÉTERMINISTE : un vrai raccourcissement
/// en fenêtre sûre. L'enfant a acquitté son lot 0 et se TAIT (barrière) : aucune
/// réservation en vol, `truncate` DOIT aboutir (un refus ici est un échec, pas un
/// protocole). Puis le lot 1 s'écrit sur la chaîne rouverte : suffixe exact,
/// contigu, sans trou ni doublon, premier LSN = l'ancre publiée.
#[test]
fn t7b_troncature_en_fenetre_sure_aboutit_et_la_chaine_reprend() {
    if let Some(r) = role() {
        let wal = PathBuf::from(env_obligatoire("MWB_WAL"));
        let sortie = PathBuf::from(env_obligatoire("MWB_SORTIE"));
        let reprise = PathBuf::from(env_obligatoire("MWB_REPRISE"));
        match r.as_str() {
            "deux-lots" => enfant_deux_lots(&wal, &sortie, &reprise),
            autre => panic!("rôle inconnu {autre}"),
        }
    }
    let td = tempfile::tempdir().unwrap();
    let wal = td.path().join("substrate.wal");
    let sortie = td.path().join("certificat-ok");
    let reprise = td.path().join("reprise");
    let mut enfant = Enfant::lancer(
        "t7b_troncature_en_fenetre_sure_aboutit_et_la_chaine_reprend",
        &[
            ("MWB_ROLE", "deux-lots".into()),
            ("MWB_WAL", wal.display().to_string()),
            ("MWB_SORTIE", sortie.display().to_string()),
            ("MWB_REPRISE", reprise.display().to_string()),
        ],
    );
    enfant.attendre_ligne("LOT 0");
    let pair = WalWriter::open(&wal, SyncMode::Never, ANCRE_INITIALE).unwrap();
    pair.coordination(CoordinationAppend::OAppend);
    let avant = std::fs::metadata(&wal).unwrap().len();
    assert!(avant > 0, "le lot 0 est dans le fichier");
    let ancre = pair
        .truncate()
        .expect("fenêtre sûre (écrivain silencieux) : la troncature doit aboutir");
    let apres = std::fs::metadata(&wal).unwrap().len();
    assert!(apres < avant, "raccourci : {avant} -> {apres} octets");
    assert_eq!(
        obrain_substrate::wal_io::lire_ancre_durable(&wal).map(|a| a.ancre),
        Some(ancre),
        "l'ancre durable est celle que `truncate` a rendue"
    );
    std::fs::write(&reprise, b"go").expect("signaler la reprise");
    enfant.attendre_ligne("LOT 1");
    let n_ok: u64 = enfant.attendre_ligne("OK ").parse().expect("compte Ok");
    enfant.terminer();
    assert_eq!(n_ok, 120);

    let (cles, trou, erreurs, lsn_min, _) = auditer_wal(&wal);
    assert!(trou.is_none(), "TROU de zéros dans le WAL : {trou:?}");
    assert_eq!(erreurs, 0, "frame illisible dans le WAL");
    let mut presents: Vec<u64> = cles
        .iter()
        .filter_map(|k| k.strip_prefix("rafale-"))
        .filter_map(|i| i.parse::<u64>().ok())
        .collect();
    presents.sort_unstable();
    assert_eq!(
        presents,
        (60..120).collect::<Vec<u64>>(),
        "le lot 0 est emporté en entier, le lot 1 survit en entier, une fois, dans l'ordre"
    );
    assert_eq!(
        lsn_min, ancre,
        "la première frame du segment neuf porte l'ancre publiée (LSN monotone)"
    );
}

// ===========================================================================
// T8 — DEUX PROCESSUS POSENT DES PROPRIÉTÉS SANS ÉCRASER DE PAGE (MP-3)
// ===========================================================================
//
// ── LE DÉFAUT ───────────────────────────────────────────────────────────────
// `PropsZone::next_page_idx` / `next_heap_page_idx` sont des curseurs PAR
// PROCESSUS : calculés à l'ouverture par recherche binaire sur la frontière des
// magics, puis avancés localement (`+= 1`). Deux écrivains `open_shared_write`
// qui posent des propriétés allouent la MÊME page de `substrate.props.v2` ; le
// second écrase la page du premier — CRC valide, aucune trace — et la chaîne du
// nœud du premier pointe désormais sur une page qui appartient à un autre.
//
// C'est le défaut que `borne_allocation.rs` a fermé pour les SLOTS (t1, t3) et
// laissé ouvert pour les PAGES. Aucun test inter-processus n'écrivait de
// propriété avant celui-ci (phase B et bench_contention ne font que
// `create_node` / `create_edge`).
//
// ── CE QUE LE TEST PROUVE ───────────────────────────────────────────────────
// Chaque enfant crée `MWB_N` nœuds et pose sur chacun TROIS propriétés texte
// (< 256 o : chemin des pages v2, jamais la colonne blob) dont la valeur encode
// (rôle, indice, clé). Les deux enfants écrivent EN MÊME TEMPS. Le parent rouvre
// en exclusif et relit chaque (nœud, clé) : la valeur doit être EXACTEMENT celle
// que son écrivain a posée. Une page écrasée se lit comme une valeur manquante
// (chaîne détachée) ou comme la valeur d'un autre nœud ; les deux sont comptées
// et les premières nommées dans le message d'échec.

const CLES_T8: [&str; 3] = ["alpha", "beta", "gamma"];

/// ~120 octets : sous le seuil blob (256 o), assez pour que 200 nœuds × 3
/// propriétés occupent des centaines de pages par écrivain.
fn valeur_t8(role: &str, i: u64, cle: &str) -> String {
    format!("{role}-{i}-{cle}-{}", "x".repeat(100))
}

/// Enfant « props » : crée `n` nœuds, pose les trois propriétés sur chacun, et
/// annonce ses ids. Comme `enfant_ecrivain`, il sort sans `Drop` : ce que le
/// parent relit est ce que les pages mmap partagées et le WAL portent.
fn enfant_ecrivain_proprietes(dir: &Path, role: &str, n: u64) -> ! {
    let s = SubstrateStore::open_shared_write(dir).expect("open_shared_write écrivain props");
    let mut ids = Vec::with_capacity(n as usize);
    for i in 0..n {
        let id = s.create_node(&["MW"]);
        for cle in CLES_T8 {
            s.set_node_property(id, cle, Value::String(valeur_t8(role, i, cle).into()));
        }
        ids.push(id.0);
    }
    let liste = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    annoncer(&format!("IDS {liste}"));
    std::process::exit(0);
}

#[test]
fn t8_deux_processus_posent_des_proprietes_sans_ecraser_de_page() {
    if let Some(r) = role() {
        let dir = PathBuf::from(env_obligatoire("MWB_DIR"));
        let n: u64 = env_obligatoire("MWB_N").parse().unwrap();
        match r.as_str() {
            "props" => enfant_ecrivain_proprietes(&dir, &env_obligatoire("MWB_TAG"), n),
            autre => panic!("rôle inconnu {autre}"),
        }
    }
    const N: u64 = 200;
    let td = tempfile::tempdir().unwrap();
    let dir = td.path().join("store-t8");
    creer_store(&dir);

    let lancer = |tag: &str| {
        Enfant::lancer(
            "t8_deux_processus_posent_des_proprietes_sans_ecraser_de_page",
            &[
                ("MWB_ROLE", "props".into()),
                ("MWB_TAG", tag.into()),
                ("MWB_DIR", dir.display().to_string()),
                ("MWB_N", N.to_string()),
            ],
        )
    };
    let mut a = lancer("A");
    let mut b = lancer("B");
    let ids_a = ids_depuis(&a.attendre_ligne("IDS "));
    let ids_b = ids_depuis(&b.attendre_ligne("IDS "));
    a.terminer();
    b.terminer();
    assert_eq!(ids_a.len(), N as usize);
    assert_eq!(ids_b.len(), N as usize);

    let s = SubstrateStore::open(&dir).expect("réouverture exclusive");
    let mut ecarts: Vec<String> = Vec::new();
    for (tag, ids) in [("A", &ids_a), ("B", &ids_b)] {
        for (i, id) in ids.iter().enumerate() {
            for cle in CLES_T8 {
                let attendu = Value::String(valeur_t8(tag, i as u64, cle).into());
                let lu = s.get_node_property(NodeId(*id), &PropertyKey::new(cle));
                if lu.as_ref() != Some(&attendu) {
                    ecarts.push(format!(
                        "{tag} nœud {id} clé {cle} : {}",
                        match &lu {
                            None => "ABSENTE".to_string(),
                            Some(Value::String(v)) =>
                                format!("valeur d'un autre : {:?}", &v[..v.len().min(24)]),
                            Some(autre) => format!("{autre:?}"),
                        }
                    ));
                }
            }
        }
    }
    let n_ecarts = ecarts.len();
    assert_eq!(
        n_ecarts,
        0,
        "{n_ecarts} valeur(s) sur {} perdues ou remplacées après deux écrivains \
         concurrents : les pages de propriétés ne sont pas allouées par une borne \
         partagée (premiers écarts : {:#?})",
        2 * N as usize * CLES_T8.len(),
        &ecarts[..ecarts.len().min(6)]
    );
}

// ===========================================================================
// T8b — UN ÉCRIVAIN TUÉ -9 EN PLEINE POSE DE PAGES, PUIS UN TROISIÈME (MP-3)
// ===========================================================================
//
// La borne partagée vit dans `substrate.alloc`, mmap MAP_SHARED : les pages
// réservées par un processus tué -9 (écrites ou non) restent réservées pour
// tous — exactement comme ses slots (t3). Ce test le prouve pour les pages :
//
// 1. A écrit 200 nœuds ; D écrit `K` nœuds, les annonce, puis CONTINUE sans
//    annoncer — le parent le tue -9 pendant qu'il pose des pages et que A écrit.
// 2. Réouverture exclusive : les 200 × 3 valeurs de A et les K × 3 valeurs
//    annoncées par D sont exactes (aucune page du mort n'a été réattribuée).
// 3. Un troisième processus C ouvre en écriture partagée après la mort de D et
//    pose 50 nœuds : ses valeurs sont exactes, et celles de A et de D aussi —
//    C a alloué AU-DELÀ des pages du mort, sans relecture du disque ni WAL.

fn enfant_ecrivain_proprietes_puis_meurt(dir: &Path, role: &str, k: u64) -> ! {
    let s = SubstrateStore::open_shared_write(dir).expect("open_shared_write (mort)");
    let mut ids = Vec::with_capacity(k as usize);
    for i in 0..k {
        let id = s.create_node(&["MW"]);
        for cle in CLES_T8 {
            s.set_node_property(id, cle, Value::String(valeur_t8(role, i, cle).into()));
        }
        ids.push(id.0);
    }
    let liste = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    annoncer(&format!("IDS {liste}"));
    // Continue de poser des pages jusqu'au SIGKILL : c'est en plein milieu de
    // cette boucle que le parent nous tue.
    let mut i = k;
    loop {
        let id = s.create_node(&["MW"]);
        for cle in CLES_T8 {
            s.set_node_property(id, cle, Value::String(valeur_t8(role, i, cle).into()));
        }
        i += 1;
    }
}

/// Relit chaque (nœud, clé) attendu et rend les écarts, nommés.
fn ecarts_t8(s: &SubstrateStore, tag: &str, ids: &[u64]) -> Vec<String> {
    let mut ecarts = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        for cle in CLES_T8 {
            let attendu = Value::String(valeur_t8(tag, i as u64, cle).into());
            let lu = s.get_node_property(NodeId(*id), &PropertyKey::new(cle));
            if lu.as_ref() != Some(&attendu) {
                ecarts.push(format!("{tag} nœud {id} clé {cle} : {lu:?}"));
            }
        }
    }
    ecarts
}

#[test]
fn t8b_les_pages_d_un_ecrivain_tue_restent_reservees_et_un_troisieme_alloue_au_dela() {
    if let Some(r) = role() {
        let dir = PathBuf::from(env_obligatoire("MWB_DIR"));
        let n: u64 = env_obligatoire("MWB_N").parse().unwrap();
        let tag = env_obligatoire("MWB_TAG");
        match r.as_str() {
            "props" => enfant_ecrivain_proprietes(&dir, &tag, n),
            "props_meurt" => enfant_ecrivain_proprietes_puis_meurt(&dir, &tag, n),
            autre => panic!("rôle inconnu {autre}"),
        }
    }
    const TEST: &str =
        "t8b_les_pages_d_un_ecrivain_tue_restent_reservees_et_un_troisieme_alloue_au_dela";
    let mut td = tempfile::Builder::new()
        .prefix("obrain-t8b-")
        .tempdir()
        .unwrap();
    let dir = td.path().join("store-t8b");
    creer_store(&dir);
    let lancer = |role: &str, tag: &str, n: u64| {
        Enfant::lancer(
            TEST,
            &[
                ("MWB_ROLE", role.into()),
                ("MWB_TAG", tag.into()),
                ("MWB_DIR", dir.display().to_string()),
                ("MWB_N", n.to_string()),
            ],
        )
    };

    let mut a = lancer("props", "A", 200);
    let mut d = lancer("props_meurt", "D", 100);
    let ids_d = ids_depuis(&d.attendre_ligne("IDS "));
    d.tuer();
    let ids_a = ids_depuis(&a.attendre_ligne("IDS "));
    a.terminer();
    assert_eq!(ids_a.len(), 200);
    assert_eq!(ids_d.len(), 100);

    // #439 : la première ouverture rejoue le WAL et peut modifier le store.
    // Capturer l'état brut seulement quand la campagne le demande, après la
    // fin des deux enfants pour ne pas modifier leur ordonnancement.
    let capturer = std::env::var("OBRAIN_T8B_CAPTURE").as_deref() == Ok("1");
    if capturer {
        td.disable_cleanup(true);
        eprintln!("T8b, preuve en cas d’échec : {}", td.path().display());
        let avant = td.path().join("avant-ouverture");
        std::fs::create_dir(&avant).expect("répertoire de capture T8b");
        for entree in std::fs::read_dir(&dir).expect("fichiers du store T8b") {
            let entree = entree.expect("fichier du store T8b");
            if entree.file_type().expect("type du fichier T8b").is_file() {
                std::fs::copy(entree.path(), avant.join(entree.file_name()))
                    .expect("copie avant rejeu du WAL");
            }
        }
        std::fs::write(
            td.path().join("ids.txt"),
            format!("A {ids_a:?}\nD {ids_d:?}\n"),
        )
        .expect("identifiants annoncés par les écrivains");
    }

    {
        let s = SubstrateStore::open(&dir).expect("réouverture exclusive après le mort");
        let mut ecarts = ecarts_t8(&s, "A", &ids_a);
        ecarts.extend(ecarts_t8(&s, "D", &ids_d));
        let n_ecarts = ecarts.len();
        assert_eq!(
            n_ecarts,
            0,
            "après un kill -9 de D : {n_ecarts} valeur(s) de A ou des {} nœuds annoncés \
             par D perdues ou remplacées (premiers écarts : {:#?})",
            ids_d.len(),
            &ecarts[..ecarts.len().min(6)]
        );
    }

    // Troisième écrivain, après la mort de D : il doit allouer AU-DELÀ des pages
    // du mort (réservées dans la borne partagée), jamais par-dessus.
    let mut c = lancer("props", "C", 50);
    let ids_c = ids_depuis(&c.attendre_ligne("IDS "));
    c.terminer();
    let s = SubstrateStore::open(&dir).expect("réouverture exclusive après C");
    let mut ecarts = ecarts_t8(&s, "A", &ids_a);
    ecarts.extend(ecarts_t8(&s, "D", &ids_d));
    ecarts.extend(ecarts_t8(&s, "C", &ids_c));
    let n_ecarts = ecarts.len();
    assert_eq!(
        n_ecarts,
        0,
        "après le troisième écrivain : {n_ecarts} valeur(s) perdues ou remplacées \
         (premiers écarts : {:#?})",
        &ecarts[..ecarts.len().min(6)]
    );
    td.disable_cleanup(false);
}

/// #439, puis #648 : un écrivain qui s'ouvre ne rejoue RIEN sous un écrivain vivant.
///
/// Le rejeu réécrivait un record lu avant qu'un pair n'y publie une tête de propriétés
/// (#439), et remettait d'autres zones dans un état passé pendant que le pair y écrivait
/// (#648). Sous un pair qui a fini son propre rejeu, les zones sont à jour : on constate
/// que le seam `rejeu:insertion:noeud:avant_ecriture`, qui arrêterait l'enfant, n'est
/// jamais atteint, et que ce que le pair publie avant et après survit.
#[cfg(feature = "points-de-crash")]
#[test]
fn t8d_un_ecrivain_ne_rejoue_rien_sous_un_ecrivain_vivant() {
    if role().is_some() {
        SubstrateStore::open_shared_write(env_obligatoire("MWB_DIR"))
            .expect("ouverture partagée du pair");
        return;
    }
    let td = tempfile::tempdir().expect("tempdir");
    let dir = td.path().join("store");
    creer_store(&dir);
    let a = SubstrateStore::open_shared_write(&dir).expect("premier écrivain");
    let n = a.create_node(&["MW"]);
    let cles = ["alpha", "beta", "gamma"];
    let ecrire = |cle: &str| {
        a.set_node_property(n, cle, Value::String(valeur_t8("A", 0, cle).into()));
    };
    ecrire(cles[0]);
    let pause = td.path().join("pause");
    let b = Enfant::lancer(
        "t8d_un_ecrivain_ne_rejoue_rien_sous_un_ecrivain_vivant",
        &[
            ("MWB_ROLE", "rejoue".into()),
            ("MWB_DIR", dir.display().to_string()),
            (
                "OBRAIN_SUBSTRATE_POINT_REPRISE",
                format!(
                    "rejeu:insertion:noeud:avant_ecriture:{}:{}",
                    pause.display(),
                    // Atteint, le seam ne retient pas l'enfant : la reprise existe déjà.
                    dir.display()
                ),
            ),
        ],
    );
    ecrire(cles[1]);
    b.terminer();
    ecrire(cles[2]);
    assert!(
        !pause.exists(),
        "le WAL a été rejoué sous un écrivain vivant"
    );
    drop(a);

    let s = SubstrateStore::open(&dir).expect("réouverture exclusive");
    let ecarts = ecarts_t8(&s, "A", &[n.0]);
    assert!(ecarts.is_empty(), "{ecarts:?}");
}

/// #648 : un checkpoint ne jette pas la transaction qu'un pair ouvre entre son balayage
/// et sa troncature. Ses déclarations perdues, ses écritures passaient pour validées, et
/// un `kill -9` les laissait dans la base.
#[cfg(feature = "points-de-crash")]
#[test]
fn t8e_un_checkpoint_ne_jette_pas_une_transaction_qui_commence() {
    use obrain_common::types::TransactionId;
    if role().is_some() {
        let s = SubstrateStore::open_shared_write(env_obligatoire("MWB_DIR"))
            .expect("ouverture partagée du pair");
        let refuse = matches!(
            s.checkpoint(),
            Err(obrain_substrate::SubstrateError::CheckpointDiffere { tx: 4242, .. })
        );
        annoncer(&format!("REFUSE {refuse}"));
        return;
    }
    let td = tempfile::tempdir().expect("tempdir");
    let dir = td.path().join("store");
    creer_store(&dir);
    let a = SubstrateStore::open_shared_write(&dir).expect("premier écrivain");
    let n = a.create_node(&["MW"]);
    a.set_node_property(n, "v", Value::Int64(1));
    let (pause, reprise) = (td.path().join("pause"), td.path().join("reprise"));
    let mut b = Enfant::lancer(
        "t8e_un_checkpoint_ne_jette_pas_une_transaction_qui_commence",
        &[
            ("MWB_ROLE", "checkpointe".into()),
            ("MWB_DIR", dir.display().to_string()),
            (
                "OBRAIN_SUBSTRATE_POINT_REPRISE",
                format!(
                    "checkpoint:apres_balayage:{}:{}",
                    pause.display(),
                    reprise.display()
                ),
            ),
        ],
    );
    attendre_fichier(&pause, "la fin du balayage");
    a.set_node_property_versioned(n, "v", Value::Int64(666), TransactionId::new(4242));
    std::fs::write(&reprise, b"ok").expect("reprendre le checkpoint");
    assert_eq!(b.attendre_ligne("REFUSE ").trim(), "true");
    b.terminer();
    let wal =
        obrain_substrate::wal_io::plus_ancienne_declaration_en_vol(&dir.join("substrate.wal"), 0)
            .expect("WAL lisible");
    assert_eq!(wal.expect("la déclaration est là").tx, 4242);
    drop(a);
    // La transaction n'a jamais été validée.
    let s = SubstrateStore::open(&dir).expect("réouverture exclusive");
    assert_eq!(s.get_node_property(n, &"v".into()), Some(Value::Int64(1)));
}

// ===========================================================================
// T8c — UN IMPORT EN LOT ET UN ÉCRIVAIN UNITAIRE EN MÊME TEMPS (MP-3, revue)
// ===========================================================================
//
// t8 et t8b n'exercent que le chemin UNITAIRE (`set_node_property`). L'import
// en lot (`bulk_import_node_props`) accumule ses pages neuves de tas dans un
// tampon et les écrit d'UN bloc depuis `debut` : il suppose les index CONTIGUS.
// Avec une borne partagée, un pair peut recevoir une page entre deux des
// nôtres ; le bloc écrirait alors par-dessus la page du pair, et notre propre
// page suivante resterait à zéro (défaut relevé par la revue indépendante du
// 24/11, jamais couvert par un test jusqu'ici).
//
// Valeurs de 200 octets (sous le seuil blob, donc dans le TAS) : un paquet de
// nœuds remplit plusieurs pages de tas, ce qui donne au pair le temps d'en
// réserver entre elles.

/// Barrière de départ : sans elle, le premier enfant peut finir avant que le
/// second n'ouvre la base, et le test ne prouve plus rien (constaté : vert en
/// 0,07 s sans recouvrement). Chaque enfant ouvre, annonce « PRET », puis attend
/// le drapeau que le parent pose quand les DEUX sont prêts.
fn barriere_t8c() {
    annoncer("PRET");
    attendre_fichier(Path::new(&env_obligatoire("MWB_GO")), "le départ de t8c");
}

fn valeur_t8c(role: &str, i: u64, cle: &str) -> String {
    format!("{role}-{i}-{cle}-{}", "y".repeat(180))
}

/// Enfant « lot » : crée `n` nœuds, puis importe leurs propriétés en LOT, une
/// séquence d'identifiants consécutifs par appel (l'import exige des slots
/// contigus). Annonce les ids dans l'ordre de création.
fn enfant_import_en_lot(dir: &Path, role: &str, n: u64) -> ! {
    let s = SubstrateStore::open_shared_write(dir).expect("open_shared_write (lot)");
    barriere_t8c();
    let ids: Vec<u64> = (0..n).map(|_| s.create_node(&["MW"]).0).collect();
    let mut debut = 0usize;
    while debut < ids.len() {
        let mut fin = debut + 1;
        while fin < ids.len() && ids[fin] == ids[fin - 1] + 1 {
            fin += 1;
        }
        let paquet: Vec<Vec<(&str, Value)>> = (debut..fin)
            .map(|i| {
                CLES_T8
                    .iter()
                    .map(|cle| (*cle, Value::String(valeur_t8c(role, i as u64, cle).into())))
                    .collect()
            })
            .collect();
        s.bulk_import_node_props(ids[debut] as u32, &paquet)
            .expect("bulk_import_node_props");
        debut = fin;
    }
    let liste = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    annoncer(&format!("IDS {liste}"));
    std::process::exit(0);
}

/// Enfant « unitaire » du même format de valeurs (200 o, dans le tas).
fn enfant_unitaire_t8c(dir: &Path, role: &str, n: u64) -> ! {
    let s = SubstrateStore::open_shared_write(dir).expect("open_shared_write (unitaire)");
    barriere_t8c();
    let mut ids = Vec::with_capacity(n as usize);
    for i in 0..n {
        let id = s.create_node(&["MW"]);
        for cle in CLES_T8 {
            s.set_node_property(id, cle, Value::String(valeur_t8c(role, i, cle).into()));
        }
        ids.push(id.0);
    }
    let liste = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    annoncer(&format!("IDS {liste}"));
    std::process::exit(0);
}

#[test]
fn t8c_un_import_en_lot_et_un_ecrivain_unitaire_ne_s_ecrasent_pas() {
    if let Some(r) = role() {
        let dir = PathBuf::from(env_obligatoire("MWB_DIR"));
        let n: u64 = env_obligatoire("MWB_N").parse().unwrap();
        let tag = env_obligatoire("MWB_TAG");
        match r.as_str() {
            "lot" => enfant_import_en_lot(&dir, &tag, n),
            "unitaire" => enfant_unitaire_t8c(&dir, &tag, n),
            autre => panic!("rôle inconnu {autre}"),
        }
    }
    const TEST: &str = "t8c_un_import_en_lot_et_un_ecrivain_unitaire_ne_s_ecrasent_pas";
    let td = tempfile::tempdir().unwrap();
    let dir = td.path().join("store-t8c");
    creer_store(&dir);
    let go = td.path().join("go-t8c");
    let lancer = |role: &str, tag: &str, n: u64| {
        Enfant::lancer(
            TEST,
            &[
                ("MWB_ROLE", role.into()),
                ("MWB_TAG", tag.into()),
                ("MWB_DIR", dir.display().to_string()),
                ("MWB_N", n.to_string()),
                ("MWB_GO", go.display().to_string()),
            ],
        )
    };
    let mut l = lancer("lot", "L", 400);
    let mut u = lancer("unitaire", "U", 400);
    l.attendre_ligne("PRET");
    u.attendre_ligne("PRET");
    std::fs::write(&go, b"go").expect("poser le drapeau de départ");
    let ids_l = ids_depuis(&l.attendre_ligne("IDS "));
    let ids_u = ids_depuis(&u.attendre_ligne("IDS "));
    l.terminer();
    u.terminer();

    let s = SubstrateStore::open(&dir).expect("réouverture exclusive");
    let mut ecarts = Vec::new();
    for (tag, ids) in [("L", &ids_l), ("U", &ids_u)] {
        for (i, id) in ids.iter().enumerate() {
            for cle in CLES_T8 {
                let attendu = Value::String(valeur_t8c(tag, i as u64, cle).into());
                let lu = s.get_node_property(NodeId(*id), &PropertyKey::new(cle));
                if lu.as_ref() != Some(&attendu) {
                    ecarts.push(format!(
                        "{tag} nœud {id} clé {cle} : {}",
                        match &lu {
                            None => "ABSENTE".into(),
                            Some(Value::String(v)) => format!("{:?}", &v[..v.len().min(20)]),
                            Some(autre) => format!("{autre:?}"),
                        }
                    ));
                }
            }
        }
    }
    let n_ecarts = ecarts.len();
    assert_eq!(
        n_ecarts,
        0,
        "{n_ecarts} valeur(s) sur {} perdues ou remplacées : un lot de pages de tas \
         a été écrit d'un bloc sur des index qu'un pair avait reçus (premiers \
         écarts : {:#?})",
        2 * 400 * CLES_T8.len(),
        &ecarts[..ecarts.len().min(6)]
    );
}

// ===========================================================================
// T9 — DEUX PROCESSUS SUR LA **MÊME** ENTITÉ (MP-3b)
// ===========================================================================
//
// MP-3 a rendu sûres les propriétés d'entités DISTINCTES. La même entité reste
// non garantie : `append_entry_inner` lit la page de tête, y ajoute l'entrée en
// place (lecture-modification-écriture d'une page de 4 Kio), ou alloue une page
// neuve chaînée sur l'ancienne tête, puis le store écrit `first_prop_off`.
// Le seul verrou est `verrou_ecriture_noeud`, un `Mutex` PAR PROCESSUS : deux
// processus se croisent et l'un des deux perd son entrée, ou la tête de chaîne
// oublie un maillon. Silence total : CRC valides, aucune erreur.
//
// Ce test ne prouve pas la convergence (c'est CONV-334) : il prouve qu'aucune
// écriture n'est PERDUE quand deux processus écrivent le même nœud et la même
// arête avec des clés distinctes.

#[cfg(defauts_connus)]
const CLES_T9: u64 = 60;

/// Enfant « même entité » : pose `MWB_K` clés distinctes sur le nœud et autant
/// sur l'arête, en alternant nœud/arête pour que les deux processus se croisent
/// sur les deux chaînes.
#[cfg(defauts_connus)]
fn enfant_meme_entite(dir: &Path, role: &str, noeud: u64, arete: u64, k: u64) -> ! {
    let s = SubstrateStore::open_shared_write(dir).expect("open_shared_write (même entité)");
    for i in 0..k {
        let valeur = Value::String(format!("{role}-{i}").into());
        s.set_node_property(NodeId(noeud), &format!("{role}n{i}"), valeur.clone());
        s.set_edge_property(EdgeId(arete), &format!("{role}e{i}"), valeur);
    }
    // DIAGNOSTIC : l'enfant relit SES propres clés avant de sortir. S'il en
    // manque une, la perte a eu lieu PENDANT sa session (le pair a écrasé la
    // tête de chaîne), et ce n'est pas la réouverture qui l'a causée.
    let mut manquants = Vec::new();
    for i in 0..k {
        let attendu = Value::String(format!("{role}-{i}").into());
        if s.get_node_property(NodeId(noeud), &PropertyKey::new(format!("{role}n{i}")))
            .as_ref()
            != Some(&attendu)
        {
            manquants.push(format!("n{i}"));
        }
        if s.get_edge_property(EdgeId(arete), &PropertyKey::new(format!("{role}e{i}")))
            .as_ref()
            != Some(&attendu)
        {
            manquants.push(format!("e{i}"));
        }
    }
    annoncer(&format!("PERTES {}", manquants.join(",")));
    annoncer("FINI");
    std::process::exit(0);
}

// DÉFAUT: le verrou d'écriture est par processus, pas inter-processus — deux
// processus qui posent des clés DISTINCTES sur la même entité peuvent en perdre
// une. Cause : verrou_entite process-local. Suivi #334.
#[test]
#[cfg(defauts_connus)]
fn t9_deux_processus_ecrivent_des_cles_distinctes_sur_la_meme_entite() {
    refuser_si_trop_profond();
    if let Some(r) = role() {
        let dir = PathBuf::from(env_obligatoire("MWB_DIR"));
        let k: u64 = env_obligatoire("MWB_K").parse().unwrap();
        let noeud: u64 = env_obligatoire("MWB_NOEUD").parse().unwrap();
        let arete: u64 = env_obligatoire("MWB_ARETE").parse().unwrap();
        match r.as_str() {
            "A" | "B" => enfant_meme_entite(&dir, &r, noeud, arete, k),
            autre => panic!("rôle inconnu {autre}"),
        }
    }

    let td = tempfile::tempdir().unwrap();
    let dir = td.path().join("store-t9");
    let (noeud, arete) = {
        let s = SubstrateStore::create(&dir).expect("créer le store");
        let a = s.create_node(&["MW"]);
        let b = s.create_node(&["MW"]);
        let e = s.create_edge(a, b, "MWEDGE");
        s.flush().expect("flush initial");
        (a.0, e.0)
    };

    let lancer = |r: &str| {
        Enfant::lancer(
            "t9_deux_processus_ecrivent_des_cles_distinctes_sur_la_meme_entite",
            &[
                ("MWB_ROLE", r.into()),
                ("MWB_DIR", dir.display().to_string()),
                ("MWB_K", CLES_T9.to_string()),
                ("MWB_NOEUD", noeud.to_string()),
                ("MWB_ARETE", arete.to_string()),
            ],
        )
    };
    let mut a = lancer("A");
    let mut b = lancer("B");
    let pertes_a = a.attendre_ligne("PERTES ");
    let pertes_b = b.attendre_ligne("PERTES ");
    a.attendre_ligne("FINI");
    b.attendre_ligne("FINI");
    a.terminer();
    b.terminer();
    println!("(diagnostic) A ne relit pas ses clés : [{pertes_a}]");
    println!("(diagnostic) B ne relit pas ses clés : [{pertes_b}]");

    let s = SubstrateStore::open(&dir).expect("réouverture exclusive");
    let mut ecarts: Vec<String> = Vec::new();
    for role in ["A", "B"] {
        for i in 0..CLES_T9 {
            let attendu = Value::String(format!("{role}-{i}").into());
            let cle_n = format!("{role}n{i}");
            let lu = s.get_node_property(NodeId(noeud), &PropertyKey::new(&cle_n));
            if lu.as_ref() != Some(&attendu) {
                ecarts.push(format!("nœud clé {cle_n} : {lu:?}"));
            }
            let cle_e = format!("{role}e{i}");
            let lu = s.get_edge_property(EdgeId(arete), &PropertyKey::new(&cle_e));
            if lu.as_ref() != Some(&attendu) {
                ecarts.push(format!("arête clé {cle_e} : {lu:?}"));
            }
        }
    }
    let n_ecarts = ecarts.len();
    assert_eq!(
        n_ecarts,
        0,
        "{n_ecarts} propriété(s) sur {} perdues quand deux processus écrivent la \
         MÊME entité : le verrou d'écriture est par processus, pas \
         inter-processus (premiers écarts : {:#?})",
        4 * CLES_T9 as usize,
        &ecarts[..ecarts.len().min(8)]
    );
}

// ===========================================================================
// T9b — DEUX PROCESSUS SUR LA **MÊME CLÉ** DU MÊME NŒUD
// ===========================================================================
//
// Contrat, choisi pour être vérifiable sans décoder le WAL : sous `v2`, la
// trame `PropSetInline` n'est PAS émise (double journalisation supprimée), donc
// « dernière trame du WAL » n'est pas un oracle disponible. Ce qui reste
// observable : après martèlement concurrent de la même clé, l'écriture du
// DERNIER écrivain (le parent, en exclusif) est celle qu'on relit — aucune
// résurrection, aucune page déchirée.

fn enfant_martele(dir: &Path, role: &str, noeud: u64, n: u64) -> ! {
    let s = SubstrateStore::open_shared_write(dir).expect("open_shared_write (martèle)");
    for i in 0..n {
        s.set_node_property(
            NodeId(noeud),
            "martelee",
            Value::String(format!("{role}-{i}").into()),
        );
    }
    annoncer("FINI");
    std::process::exit(0);
}

#[test]
fn t9b_deux_processus_martelent_la_meme_cle_puis_le_dernier_ecrivain_gagne() {
    refuser_si_trop_profond();
    if let Some(r) = role() {
        let dir = PathBuf::from(env_obligatoire("MWB_DIR"));
        let noeud: u64 = env_obligatoire("MWB_NOEUD").parse().unwrap();
        let n: u64 = env_obligatoire("MWB_N").parse().unwrap();
        match r.as_str() {
            "A" | "B" => enfant_martele(&dir, &r, noeud, n),
            autre => panic!("rôle inconnu {autre}"),
        }
    }

    const N: u64 = 300;
    let td = tempfile::tempdir().unwrap();
    let dir = td.path().join("store-t9b");
    let noeud = {
        let s = SubstrateStore::create(&dir).expect("créer le store");
        let a = s.create_node(&["MW"]);
        s.flush().expect("flush initial");
        a.0
    };

    let lancer = |r: &str| {
        Enfant::lancer(
            "t9b_deux_processus_martelent_la_meme_cle_puis_le_dernier_ecrivain_gagne",
            &[
                ("MWB_ROLE", r.into()),
                ("MWB_DIR", dir.display().to_string()),
                ("MWB_NOEUD", noeud.to_string()),
                ("MWB_N", N.to_string()),
            ],
        )
    };
    let mut a = lancer("A");
    let mut b = lancer("B");
    a.attendre_ligne("FINI");
    b.attendre_ligne("FINI");
    a.terminer();
    b.terminer();

    // AVANT l'écriture finale du parent : la valeur laissée par le martèlement
    // doit être EXACTEMENT la dernière d'un des deux écrivains. Une page
    // déchirée, une valeur d'un rang antérieur ou un mélange laisserait autre
    // chose. (Sans ce contrôle, `t9b` ne prouvait rien : l'écriture finale du
    // parent écrase tout, pertes comprises — constat de relecture du 24/11.)
    {
        let s = SubstrateStore::open_read_only(&dir).expect("relecture après martèlement");
        let lu = s.get_node_property(NodeId(noeud), &PropertyKey::new("martelee"));
        let attendu = [
            Value::String(format!("A-{}", N - 1).into()),
            Value::String(format!("B-{}", N - 1).into()),
        ];
        assert!(
            lu.as_ref().is_some_and(|v| attendu.contains(v)),
            "après martèlement de la même clé, la valeur relue devrait être la dernière \
             d'un des deux écrivains (A-{} ou B-{}), obtenu : {lu:?}",
            N - 1,
            N - 1
        );
    }

    // Le DERNIER écrivain est le parent, en exclusif : sa valeur doit être celle
    // qu'on relit, quoi qu'aient fait les deux autres (pas de résurrection,
    // pas de page déchirée).
    {
        let s = SubstrateStore::open(&dir).expect("réouverture exclusive");
        s.set_node_property(NodeId(noeud), "martelee", Value::String("dernier".into()));
        s.flush().expect("flush");
    }
    let s = SubstrateStore::open_read_only(&dir).expect("relecture");
    let lu = s.get_node_property(NodeId(noeud), &PropertyKey::new("martelee"));
    assert_eq!(
        lu.as_ref(),
        Some(&Value::String("dernier".into())),
        "la valeur relue n'est pas celle du dernier écrivain : {lu:?} \
         (une écriture concurrente a ressuscité ou laissé une page déchirée)"
    );
}

// ===========================================================================
// T9c — LE DÉTENTEUR DU VERROU EST TUÉ -9 ; LE PAIR REPREND
// ===========================================================================
//
// Le verrou vit dans `substrate.alloc` : un `SIGKILL` ne le libère pas. Le pair
// doit donc le VOLER, et il ne peut le faire que sur PREUVE de mort (pid
// disparu ou réattribué) — jamais sur un délai. Sans cette preuve, le store
// resterait bloqué pour toujours après la mort d'un écrivain.
//
// Le parent écrit dans un thread avec un délai borné : si le vol ne marchait
// pas, le test ÉCHOUE avec un message clair au lieu de figer la CI.

fn enfant_ecrit_sans_fin(dir: &Path, noeud: u64) -> ! {
    let s = SubstrateStore::open_shared_write(dir).expect("open_shared_write (martèle)");
    let mut i: u64 = 0;
    loop {
        s.set_node_property(NodeId(noeud), "en_cours", Value::Int64(i as i64));
        i += 1;
    }
}

#[test]
fn t9c_un_detenteur_tue_est_vole_par_son_pair() {
    refuser_si_trop_profond();
    if let Some(_r) = role() {
        let dir = PathBuf::from(env_obligatoire("MWB_DIR"));
        let noeud: u64 = env_obligatoire("MWB_NOEUD").parse().unwrap();
        enfant_ecrit_sans_fin(&dir, noeud);
    }

    let td = tempfile::tempdir().unwrap();
    let dir = td.path().join("store-t9c");
    let noeud = {
        let s = SubstrateStore::create(&dir).expect("créer le store");
        let a = s.create_node(&["MW"]);
        s.flush().expect("flush initial");
        a.0
    };

    let pair = SubstrateStore::open_shared_write(&dir).expect("le pair ouvre en partagé");
    for tour in 0..10 {
        let enfant = Enfant::lancer(
            "t9c_un_detenteur_tue_est_vole_par_son_pair",
            &[
                ("MWB_ROLE", "martele".into()),
                ("MWB_DIR", dir.display().to_string()),
                ("MWB_NOEUD", noeud.to_string()),
            ],
        );
        // Laisse l'enfant entrer dans une écriture (donc, souvent, dans la
        // section critique), puis le tue SANS lui laisser libérer le verrou.
        std::thread::sleep(Duration::from_millis(30));
        enfant.tuer();

        // Le pair écrit la même entité : s'il ne volait pas le verrou du mort,
        // il attendrait indéfiniment.
        let (tx, rx) = std::sync::mpsc::channel();
        let dir_c = dir.clone();
        std::thread::spawn(move || {
            let s = SubstrateStore::open_shared_write(&dir_c).expect("thread du pair");
            s.set_node_property(
                NodeId(noeud),
                "apres_mort",
                Value::String(format!("pair-{tour}").into()),
            );
            // Relâcher le store AVANT le signal : la fermeture — et son éventuel
            // blocage — reste ainsi couverte par le `recv_timeout` du parent. Un
            // `join` après le signal, lui, attendrait SANS borne si `Drop` bloque.
            drop(s);
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(Duration::from_secs(15)).is_ok(),
            "tour {tour} : le pair n'a pas obtenu le verrou du détenteur tué en 15 s — \
             le vol sur preuve de mort ne fonctionne pas, le store est bloqué"
        );
    }
    drop(pair);

    let s = SubstrateStore::open(&dir).expect("réouverture exclusive");
    let lu = s.get_node_property(NodeId(noeud), &PropertyKey::new("apres_mort"));
    assert_eq!(
        lu.as_ref(),
        Some(&Value::String("pair-9".into())),
        "la dernière écriture du pair n'est pas relue : {lu:?}"
    );
}
