//! Témoin consommateur sur VRAI `SubstrateStore` (#499, 84c40a50).
//!
//! Protocole : sur `Resync`, capturer `reprise` AVANT de relire l'état du store
//! (reconstruction), puis confirmer `reprise`. Effets identifiés par l'id de nœud
//! stable, appariés à leur transaction. Arrêts SIMULÉS par abandon d'objets en
//! mémoire puis réouverture réelle des fichiers (pas de `kill -9`).

use std::collections::BTreeMap;
use std::path::Path;

use obrain_common::types::{EpochId, TransactionId};
use obrain_core::graph::{GraphStore as _, GraphStoreMut as _};
use obrain_substrate::SubstrateStore;
use obrain_substrate::flux_commits::{AbonneDurable, FluxCommits, Lecture, LotFlux, Resync};

const ETIQUETTE: &str = "Temoin";
/// Espace d'identifiants de test : jamais `SYSTEM` (= 1), jamais 0.
const BASE_TX: u64 = 7 << 32;

fn tx(k: u64) -> u64 {
    let t = BASE_TX | k;
    assert_ne!(
        TransactionId::new(t),
        TransactionId::SYSTEM,
        "précondition : tx ≠ SYSTEM"
    );
    t
}

/// Crée un nœud dans une transaction explicite committée ; rend (tx, nœud).
fn creer_committe(store: &SubstrateStore, k: u64) -> (u64, u32) {
    let t = tx(k);
    let n = store.create_node_versioned(&[ETIQUETTE], EpochId::new(1), TransactionId::new(t));
    store.seal_commit(TransactionId::new(t)).unwrap();
    (t, n.0 as u32)
}

/// Le lot contient-il EXACTEMENT ce commit, avec ce nœud et lui seul ?
fn contient_paire(lot: &LotFlux, (t, n): (u64, u32)) -> bool {
    lot.commits.iter().any(|c| c.tx == t && c.noeuds == vec![n])
}

fn lire_compte(p: &Path) -> BTreeMap<u32, u32> {
    let Ok(texte) = std::fs::read_to_string(p) else {
        return BTreeMap::new();
    };
    let mut m = BTreeMap::new();
    for l in texte.lines() {
        *m.entry(l.trim().parse().unwrap()).or_insert(0) += 1;
    }
    m
}

/// Effet appliqué PAR LE FLUX : projection ET journal. La reconstruction ne
/// réécrit jamais le journal : c'est lui qui compte les applications.
fn ajouter_effet(p: &Path, id: u32) {
    use std::io::Write;
    for chemin in [p.to_path_buf(), p.with_extension("journal")] {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&chemin)
            .unwrap();
        writeln!(f, "{id}").unwrap();
        f.sync_all().unwrap();
    }
}

fn appliquer_lot(p: &Path, lot: &LotFlux, dedup: bool) {
    for c in &lot.commits {
        for id in &c.noeuds {
            if !dedup || !lire_compte(p).contains_key(id) {
                ajouter_effet(p, *id);
            }
        }
    }
}

/// Remplacement atomique de la projection par l'état relu du store.
fn reconstruire(p: &Path, ids: &[u32]) {
    use std::io::Write;
    let tmp = p.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp).unwrap();
    for id in ids {
        writeln!(f, "{id}").unwrap();
    }
    f.sync_all().unwrap();
    std::fs::rename(&tmp, p).unwrap();
}

/// État relu depuis le store durable : nouvelle ouverture, nœuds de l'étiquette.
fn snapshot(dir: &Path) -> Vec<u32> {
    let lecteur = SubstrateStore::open_shared_write(dir).unwrap();
    let mut ids: Vec<u32> = lecteur
        .nodes_by_label(ETIQUETTE)
        .into_iter()
        .map(|n| n.0 as u32)
        .collect();
    ids.sort_unstable();
    ids
}

fn lot(l: Lecture, etape: &str) -> LotFlux {
    match l {
        Lecture::Lot(lot) => lot,
        Lecture::Resync(r) => panic!("{etape} : lot attendu, Resync {r:?}"),
    }
}

fn resync(l: Lecture, etape: &str) -> Resync {
    match l {
        Lecture::Resync(r) => r,
        Lecture::Lot(lot) => panic!("{etape} : Resync explicite attendu, lot silencieux {lot:?}"),
    }
}

#[derive(Clone, Copy)]
struct Options {
    reconstruit: bool,
    dedup: bool,
}

const OK: Options = Options {
    reconstruit: true,
    dedup: true,
};

struct Rapport {
    projection: BTreeMap<u32, u32>,
    journal: BTreeMap<u32, u32>,
    store: Vec<u32>,
    resyncs: usize,
}

fn scenario(dir: &Path, o: Options) -> Rapport {
    let wal = dir.join("substrate.wal");
    let curseur = dir.join("consumer.cursor");
    let proj = dir.join("projection.txt");
    let mut resyncs = 0usize;
    drop(SubstrateStore::create(dir).unwrap());
    let w = SubstrateStore::open_shared_write(dir).unwrap();

    // A : lu, appliqué, confirmé.
    let a = creer_committe(&w, 1);
    {
        let mut ab = AbonneDurable::ouvrir(&wal, &curseur).unwrap();
        let l = lot(ab.prochain().unwrap(), "A");
        assert!(
            contient_paire(&l, a),
            "A : paire tx/nœud {a:?} absente de {:?}",
            l.commits
        );
        appliquer_lot(&proj, &l, o.dedup);
        ab.confirmer(l.suivant).unwrap();
    }

    // B : capturé, effet persisté, arrêt AVANT confirmation.
    let b = creer_committe(&w, 2);
    {
        let ab = AbonneDurable::ouvrir(&wal, &curseur).unwrap();
        let l = lot(ab.prochain().unwrap(), "B");
        assert!(
            contient_paire(&l, b),
            "B : paire {b:?} absente de {:?}",
            l.commits
        );
        appliquer_lot(&proj, &l, o.dedup);
    }
    // B réémise : réouverture SANS rotation.
    {
        let mut ab = AbonneDurable::ouvrir(&wal, &curseur).unwrap();
        let l = lot(ab.prochain().unwrap(), "réémission B");
        assert!(contient_paire(&l, b), "réémission : paire {b:?} absente");
        appliquer_lot(&proj, &l, o.dedup);
        ab.confirmer(l.suivant).unwrap();
    }

    // D : committé, jamais lu, puis checkpoint ÉLU n°1.
    let d = creer_committe(&w, 4);
    assert!(w.checkpoint_elu().unwrap().fait(), "checkpoint élu n°1");

    // Rotation 1 : Resync explicite, capture de la reprise AVANT toute relecture.
    let ab = AbonneDurable::ouvrir(&wal, &curseur).unwrap();
    let r1 = resync(ab.prochain().unwrap(), "rotation 1");
    resyncs += 1;
    let reprise1 = r1.reprise;
    drop(ab);

    // E : committé APRÈS la capture, AVANT la relecture.
    let e = creer_committe(&w, 5);
    let vu = lot(FluxCommits::new(&wal).lire(None).unwrap(), "ordre E");
    let lsn_e = vu
        .commits
        .iter()
        .find(|c| c.tx == e.0)
        .map(|c| c.lsn)
        .expect("E dans le WAL");
    assert!(
        lsn_e >= reprise1.lsn,
        "ordre : capture ({}) avant E ({lsn_e})",
        reprise1.lsn
    );

    // Checkpoint ÉLU n°2 entre la capture et le rattrapage.
    assert!(w.checkpoint_elu().unwrap().fait(), "checkpoint élu n°2");

    // Relecture du store (reconstruction).
    let ids1 = snapshot(dir);
    for (_, n) in [a, b, d, e] {
        assert!(
            ids1.contains(&n),
            "relecture : nœud {n} absent du store {ids1:?}"
        );
    }
    if o.reconstruit {
        reconstruire(&proj, &ids1);
    }

    // Rattrapage depuis reprise1 : la rotation n°2 doit donner un second Resync.
    let mut ab = AbonneDurable::ouvrir(&wal, &curseur).unwrap();
    ab.confirmer(reprise1).unwrap();
    let r2 = resync(ab.prochain().unwrap(), "rotation 2");
    resyncs += 1;
    let reprise2 = r2.reprise;
    if o.reconstruit {
        reconstruire(&proj, &snapshot(dir));
    }
    ab.confirmer(reprise2).unwrap();

    // C : committé APRÈS la relecture, livré par le flux depuis reprise2.
    let c = creer_committe(&w, 3);
    let l = lot(ab.prochain().unwrap(), "C");
    assert!(
        contient_paire(&l, c),
        "C : paire {c:?} absente de {:?}",
        l.commits
    );
    let lsn_c = l.commits.iter().find(|x| x.tx == c.0).unwrap().lsn;
    assert!(
        lsn_c >= reprise2.lsn,
        "ordre : relecture/reprise ({}) avant C ({lsn_c})",
        reprise2.lsn
    );
    appliquer_lot(&proj, &l, o.dedup);
    ab.confirmer(l.suivant).unwrap();
    drop(w);

    Rapport {
        projection: lire_compte(&proj),
        journal: lire_compte(&proj.with_extension("journal")),
        store: snapshot(dir),
        resyncs,
    }
}

fn verifier(r: &Rapport) -> Result<(), String> {
    if r.resyncs != 2 {
        return Err(format!("Resync explicites = {}, attendu 2", r.resyncs));
    }
    let cles: Vec<u32> = r.projection.keys().copied().collect();
    if cles != r.store {
        return Err(format!("projection {cles:?} != store {:?}", r.store));
    }
    for (id, n) in &r.journal {
        if *n != 1 {
            return Err(format!(
                "nœud {id} appliqué {n} fois par le flux, attendu 1"
            ));
        }
    }
    Ok(())
}

#[test]
fn positif_store_reel_capture_b_relecture_c_deux_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let r = scenario(dir.path(), OK);
    eprintln!(
        "[positif] projection={:?} journal={:?} store={:?}",
        r.projection, r.journal, r.store
    );
    verifier(&r).unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn negatif_sans_reconstruction() {
    let dir = tempfile::tempdir().unwrap();
    let r = scenario(
        dir.path(),
        Options {
            reconstruit: false,
            ..OK
        },
    );
    let verdict = verifier(&r);
    eprintln!("[négatif reconstruction] {verdict:?}");
    assert!(verdict.is_err(), "le vérificateur doit voir la perte");
}

#[test]
fn negatif_sans_dedup() {
    let dir = tempfile::tempdir().unwrap();
    let r = scenario(dir.path(), Options { dedup: false, ..OK });
    let verdict = verifier(&r);
    eprintln!("[négatif dedup] {verdict:?}");
    assert!(
        verdict.is_err(),
        "le vérificateur doit voir le double compte"
    );
}

// ---------------------------------------------------------------------------
// Multi-processus : le consommateur est un VRAI processus (enfant de ce test),
// tué par SIGKILL après persistance de l'effet et AVANT confirmation.
// L'écrivain (ce processus) reste vivant. Pas d'assertion de coupure de courant.
// ---------------------------------------------------------------------------

const VAR_ROLE: &str = "OBRAIN499_ROLE";
const VAR_DIR: &str = "OBRAIN499_DIR";
const VAR_DEDUP: &str = "OBRAIN499_DEDUP";
const VAR_ETAPE: &str = "OBRAIN499_ETAPE";

/// Corps du processus consommateur. Sans variable d'environnement : no-op.
/// - rôle `barriere` : applique le lot, persiste l'effet (fsync), signale, puis attend d'être tué ;
/// - rôle `ordinaire` : applique le lot, confirme, sort.
///
/// Écrit le lot reçu dans `lot_<etape>.txt` (lignes `tx noeud`).
#[test]
fn zz_enfant_consommateur() {
    let Ok(role) = std::env::var(VAR_ROLE) else {
        return;
    };
    let dir = std::path::PathBuf::from(std::env::var(VAR_DIR).unwrap());
    let etape = std::env::var(VAR_ETAPE).unwrap();
    let dedup = std::env::var(VAR_DEDUP).map(|v| v == "1").unwrap_or(true);
    if role == "compose" {
        let reconstruit = std::env::var(VAR_RECONSTRUIT)
            .map(|v| v == "1")
            .unwrap_or(true);
        enfant_compose(&dir, reconstruit);
        return;
    }
    let mut ab =
        AbonneDurable::ouvrir(dir.join("substrate.wal"), dir.join("consumer.cursor")).unwrap();
    let l = lot(ab.prochain().unwrap(), "enfant");
    let mut texte = String::new();
    for c in &l.commits {
        for n in &c.noeuds {
            texte.push_str(&format!("{} {} {}\n", c.tx, n, c.lsn));
        }
    }
    std::fs::write(dir.join(format!("lot_{etape}.txt")), texte).unwrap();
    appliquer_lot(&dir.join("projection.txt"), &l, dedup);
    if role == "barriere" {
        std::fs::write(dir.join("barriere.signal"), b"ok").unwrap();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }
    ab.confirmer(l.suivant).unwrap();
}

fn lancer_consommateur(dir: &Path, role: &str, etape: &str, dedup: bool) -> std::process::Child {
    std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "zz_enfant_consommateur",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(VAR_ROLE, role)
        .env(VAR_DIR, dir)
        .env(VAR_ETAPE, etape)
        .env(VAR_DEDUP, if dedup { "1" } else { "0" })
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

fn paires_du_lot(dir: &Path, etape: &str) -> Vec<(u64, u32)> {
    std::fs::read_to_string(dir.join(format!("lot_{etape}.txt")))
        .unwrap_or_default()
        .lines()
        .map(|l| {
            let mut it = l.split(' ');
            (
                it.next().unwrap().parse().unwrap(),
                it.next().unwrap().parse().unwrap(),
            )
        })
        .collect()
}

/// A confirmé ; B persisté puis consommateur tué avant confirmation ; C committé ;
/// rattrapage par un NOUVEAU processus. `dedup_rattrapage = false` = négatif.
/// Paire (transaction, nœud) d'un commit.
type Paire = (u64, u32);
/// Rapport final et les paires A, B, C du scénario multiprocessus.
type ScenarioMulti = (Rapport, Paire, Paire, Paire);

fn scenario_multiprocessus(dir: &Path, dedup_rattrapage: bool) -> ScenarioMulti {
    drop(SubstrateStore::create(dir).unwrap());
    let w = SubstrateStore::open_shared_write(dir).unwrap();

    let a = creer_committe(&w, 1);
    assert!(
        lancer_consommateur(dir, "ordinaire", "a", true)
            .wait()
            .unwrap()
            .success(),
        "A : consommateur"
    );

    let b = creer_committe(&w, 2);
    let mut barriere = lancer_consommateur(dir, "barriere", "b", true);
    let signal = dir.join("barriere.signal");
    let t0 = std::time::Instant::now();
    while !signal.exists() {
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(60),
            "barrière B jamais atteinte"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    barriere.kill().unwrap(); // SIGKILL : après persistance de l'effet, avant confirmation
    barriere.wait().unwrap();

    let c = creer_committe(&w, 3);
    assert!(
        lancer_consommateur(dir, "ordinaire", "c", dedup_rattrapage)
            .wait()
            .unwrap()
            .success(),
        "rattrapage : consommateur"
    );
    drop(w);

    let rapport = Rapport {
        projection: lire_compte(&dir.join("projection.txt")),
        journal: lire_compte(&dir.join("projection.journal")),
        store: snapshot(dir),
        resyncs: 0,
    };
    (rapport, a, b, c)
}

fn verifier_multiprocessus(r: &Rapport) -> Result<(), String> {
    let cles: Vec<u32> = r.projection.keys().copied().collect();
    if cles != r.store {
        return Err(format!("projection {cles:?} != store {:?}", r.store));
    }
    for (id, n) in &r.journal {
        if *n != 1 {
            return Err(format!(
                "nœud {id} appliqué {n} fois par le flux, attendu 1"
            ));
        }
    }
    Ok(())
}

#[test]
fn multiprocessus_arret_avant_confirmation_effet_unique() {
    let dir = tempfile::tempdir().unwrap();
    let (r, a, b, c) = scenario_multiprocessus(dir.path(), true);
    let lot_b = paires_du_lot(dir.path(), "b");
    let lot_c = paires_du_lot(dir.path(), "c");
    eprintln!(
        "[multi positif] projection={:?} journal={:?} store={:?}",
        r.projection, r.journal, r.store
    );
    eprintln!("[multi positif] lot barrière={lot_b:?} lot rattrapage={lot_c:?}");
    assert!(
        lot_b.contains(&b),
        "B absente du lot de la barrière : {lot_b:?}"
    );
    assert!(
        lot_c.contains(&b),
        "réémission de B absente du rattrapage : {lot_c:?}"
    );
    assert!(lot_c.contains(&c), "C absente du rattrapage : {lot_c:?}");
    let _ = a;
    verifier_multiprocessus(&r).unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn multiprocessus_negatif_sans_dedup() {
    let dir = tempfile::tempdir().unwrap();
    let (r, _a, b, _c) = scenario_multiprocessus(dir.path(), false);
    let lot_c = paires_du_lot(dir.path(), "c");
    assert!(lot_c.contains(&b), "réémission de B absente : {lot_c:?}");
    let verdict = verifier_multiprocessus(&r);
    eprintln!("[multi négatif dedup] {verdict:?}");
    assert!(
        verdict.is_err(),
        "le vérificateur doit voir le double compte"
    );
}

// ---------------------------------------------------------------------------
// Composition : SIGKILL avant confirmation (PID/fin attestés) + deux checkpoints
// élus réels. Le NOUVEAU processus consommateur prend Resync, capture la reprise,
// puis un second checkpoint élu APRÈS la capture force un second Resync avant C.
// Projection par append + fsync (aucune qualification rename ni panne électrique).
// ---------------------------------------------------------------------------

const VAR_RECONSTRUIT: &str = "OBRAIN499_RECONSTRUIT";

fn attendre_fichier(p: &Path) {
    let t0 = std::time::Instant::now();
    while !p.exists() {
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(60),
            "attente de {p:?} expirée"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Signal atomique (tmp + rename) : le lecteur ne voit jamais un contenu partiel.
fn ecrire_signal(p: &Path, contenu: &str) {
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, contenu).unwrap();
    std::fs::rename(&tmp, p).unwrap();
}

fn enfant_compose(dir: &Path, reconstruit: bool) {
    let proj = dir.join("projection.txt");
    let mut ab =
        AbonneDurable::ouvrir(dir.join("substrate.wal"), dir.join("consumer.cursor")).unwrap();

    // Rotation 1 : Resync explicite ; reprise capturée AVANT toute relecture.
    let r1 = resync(ab.prochain().unwrap(), "compose rotation 1");
    let reprise1 = r1.reprise;
    ecrire_signal(
        &dir.join("reprise1.txt"),
        &format!("{} {}", reprise1.lsn, std::process::id()),
    );

    // Le parent committe E puis fait le checkpoint élu n°2 APRÈS la capture.
    attendre_fichier(&dir.join("go1.signal"));
    let ids1 = snapshot(dir);
    ecrire_signal(
        &dir.join("snapshot1.txt"),
        &ids1
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(" "),
    );
    if reconstruit {
        reconstruire(&proj, &ids1);
    }

    // Rattrapage depuis reprise1 : la rotation n°2 doit imposer un second Resync.
    ab.confirmer(reprise1).unwrap();
    let r2 = resync(ab.prochain().unwrap(), "compose rotation 2");
    let reprise2 = r2.reprise;
    if reconstruit {
        reconstruire(&proj, &snapshot(dir));
    }
    ab.confirmer(reprise2).unwrap();
    ecrire_signal(
        &dir.join("reprise2.txt"),
        &format!("{} | r1={:?} | r2={:?}", reprise2.lsn, r1.raison, r2.raison),
    );

    // Le parent committe C après la seconde relecture.
    attendre_fichier(&dir.join("go2.signal"));
    let l = lot(ab.prochain().unwrap(), "compose C");
    let mut texte = String::new();
    for c in &l.commits {
        for n in &c.noeuds {
            texte.push_str(&format!("{} {} {}\n", c.tx, n, c.lsn));
        }
    }
    std::fs::write(dir.join("lot_compose_c.txt"), texte).unwrap();
    appliquer_lot(&proj, &l, true);
    ab.confirmer(l.suivant).unwrap();
}

struct Compose {
    rapport: Rapport,
    d: (u64, u32),
    e: (u64, u32),
    tous_les_lots: Vec<(u64, u32)>,
    snapshot1: Vec<u32>,
}

fn scenario_compose(dir: &Path, reconstruit: bool) -> Compose {
    use std::os::unix::process::ExitStatusExt as _;
    let wal = dir.join("substrate.wal");
    drop(SubstrateStore::create(dir).unwrap());
    let w = SubstrateStore::open_shared_write(dir).unwrap();

    let a = creer_committe(&w, 1);
    assert!(
        lancer_consommateur(dir, "ordinaire", "a", true)
            .wait()
            .unwrap()
            .success(),
        "A : consommateur"
    );

    // B : persisté par le PID barrière, tué par SIGKILL avant confirmation.
    let b = creer_committe(&w, 2);
    let mut barriere = lancer_consommateur(dir, "barriere", "b", true);
    let pid_barriere = barriere.id();
    attendre_fichier(&dir.join("barriere.signal"));
    barriere.kill().unwrap();
    let fin = barriere.wait().unwrap();
    eprintln!("[compose] barrière PID {pid_barriere} : fin {fin:?}");
    assert_eq!(fin.signal(), Some(9), "la barrière doit finir par SIGKILL");

    // D : committé, jamais lu par le flux. Checkpoint élu n°1 : B devient ancien.
    let d = creer_committe(&w, 4);
    assert!(w.checkpoint_elu().unwrap().fait(), "checkpoint élu n°1");
    let apres1 = lot(
        FluxCommits::new(&wal).lire(None).unwrap(),
        "après checkpoint 1",
    );
    assert!(
        !contient_paire(&apres1, b) && !contient_paire(&apres1, d),
        "B/D encore retenus après checkpoint 1 : {:?}",
        apres1.commits
    );

    // Nouveau PID consommateur.
    let mut enfant = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "zz_enfant_consommateur",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(VAR_ROLE, "compose")
        .env(VAR_DIR, dir)
        .env(VAR_ETAPE, "compose")
        .env(VAR_RECONSTRUIT, if reconstruit { "1" } else { "0" })
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid_compose = enfant.id();
    assert_ne!(pid_compose, pid_barriere, "nouveau PID attendu");

    attendre_fichier(&dir.join("reprise1.txt"));
    let s1 = std::fs::read_to_string(dir.join("reprise1.txt")).unwrap();
    let reprise1: u64 = s1.split(' ').next().unwrap().parse().unwrap();

    // E : après la capture, avant la relecture ; puis checkpoint élu n°2 APRÈS capture.
    let e = creer_committe(&w, 5);
    let vu = lot(FluxCommits::new(&wal).lire(None).unwrap(), "ordre E");
    let lsn_e = vu
        .commits
        .iter()
        .find(|c| c.tx == e.0)
        .map(|c| c.lsn)
        .expect("E dans le WAL");
    assert!(
        lsn_e >= reprise1,
        "ordre : capture ({reprise1}) avant E ({lsn_e})"
    );
    assert!(
        w.checkpoint_elu().unwrap().fait(),
        "checkpoint élu n°2 (après capture)"
    );
    ecrire_signal(&dir.join("go1.signal"), "go");

    attendre_fichier(&dir.join("reprise2.txt"));
    let s2 = std::fs::read_to_string(dir.join("reprise2.txt")).unwrap();
    let reprise2: u64 = s2.split(' ').next().unwrap().parse().unwrap();

    // C : après la seconde relecture.
    let c = creer_committe(&w, 3);
    ecrire_signal(&dir.join("go2.signal"), "go");
    let fin_compose = enfant.wait().unwrap();
    assert!(
        fin_compose.success(),
        "consommateur compose : {fin_compose:?}"
    );

    let lot_c: Vec<(u64, u32, u64)> = std::fs::read_to_string(dir.join("lot_compose_c.txt"))
        .unwrap()
        .lines()
        .map(|l| {
            let v: Vec<&str> = l.split(' ').collect();
            (
                v[0].parse().unwrap(),
                v[1].parse().unwrap(),
                v[2].parse().unwrap(),
            )
        })
        .collect();
    let lsn_c = lot_c
        .iter()
        .find(|x| (x.0, x.1) == c)
        .map(|x| x.2)
        .expect("C dans le rattrapage");
    assert!(
        lsn_c >= reprise2,
        "ordre : reprise2 ({reprise2}) avant C ({lsn_c})"
    );
    eprintln!(
        "[compose] PID compose {pid_compose} | reprise1={s1} lsn_e={lsn_e} | reprise2={s2} | lsn_c={lsn_c}"
    );
    drop(w);

    let mut tous_les_lots = paires_du_lot(dir, "a");
    tous_les_lots.extend(paires_du_lot(dir, "b"));
    tous_les_lots.extend(lot_c.iter().map(|x| (x.0, x.1)));
    let snapshot1 = std::fs::read_to_string(dir.join("snapshot1.txt"))
        .unwrap()
        .split(' ')
        .map(|s| s.parse().unwrap())
        .collect();
    let rapport = Rapport {
        projection: lire_compte(&dir.join("projection.txt")),
        journal: lire_compte(&dir.join("projection.journal")),
        store: snapshot(dir),
        resyncs: 2,
    };
    let _ = a;
    Compose {
        rapport,
        d,
        e,
        tous_les_lots,
        snapshot1,
    }
}

#[test]
fn multiprocessus_compose_sigkill_deux_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let k = scenario_compose(dir.path(), true);
    let r = &k.rapport;
    eprintln!(
        "[compose positif] projection={:?} journal={:?} store={:?} snapshot1={:?} lots={:?}",
        r.projection, r.journal, r.store, k.snapshot1, k.tous_les_lots
    );
    for x in [k.d, k.e] {
        assert!(
            !k.tous_les_lots.contains(&x),
            "{x:?} ne devait venir que du snapshot"
        );
        assert!(k.snapshot1.contains(&x.1), "{x:?} absent du snapshot");
    }
    verifier_multiprocessus(r).unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn multiprocessus_compose_negatif_sans_reconstruction() {
    let dir = tempfile::tempdir().unwrap();
    let k = scenario_compose(dir.path(), false);
    let r = &k.rapport;
    let verdict = verifier_multiprocessus(r);
    eprintln!(
        "[compose négatif reconstruction] {verdict:?} projection={:?} store={:?}",
        r.projection, r.store
    );
    assert!(verdict.is_err(), "le vérificateur doit voir la perte");
    for x in [k.d, k.e] {
        assert!(
            !k.tous_les_lots.contains(&x),
            "{x:?} ne devait venir que du snapshot"
        );
        assert!(
            r.store.contains(&x.1) && !r.projection.contains_key(&x.1),
            "{x:?} : perte attendue"
        );
    }
}
