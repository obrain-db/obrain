//! obrain#520 — quand le journal RDF REFUSE d'écrire, chaque écriture ciblée échoue avec
//! l'erreur du journal, la mémoire reste intacte, et ce qui était acquitté avant la panne
//! survit.
//!
//! L'échec est réel : un processus ENFANT (ce même binaire, relancé sur `enfant_echec_520`)
//! fixe sa limite de taille de fichier (`RLIMIT_FSIZE`) à la taille du journal ; toute
//! trame de plus est refusée par le système (`EFBIG`). La limite ne touche jamais le
//! processus de test, et l'enfant est le seul à l'avoir.
//!
//! L'enfant sort par `std::process::exit`, sans `close`, sans `Drop` et SANS lever la
//! limite. Les trames refusées étaient restées dans le tampon du journal et n'arrivent
//! jamais sur disque : la réouverture, dans le parent, relit EXACTEMENT l'acquitté.
#![cfg(all(feature = "sparql", feature = "rdf", feature = "wal", unix))]

use obrain_engine::{Config, GraphModel, ObrainDB};
use std::path::Path;
use std::process::Command;

const P: &str = "http://ex.org/";
const SORTIE: i32 = 87;

fn ouvrir(chemin: &Path) -> ObrainDB {
    ObrainDB::with_config(Config::persistent(chemin).with_graph_model(GraphModel::Rdf))
        .expect("ouverture")
}

/// Tout ce que la base porte sur les prédicats et graphes du test, trié.
fn contenu(db: &ObrainDB) -> Vec<String> {
    let mut v = Vec::new();
    for (graphe, motif) in [
        ("defaut", format!("?s <{P}age> ?o")),
        ("g", format!("GRAPH <{P}g> {{ ?s <{P}age> ?o }}")),
        ("h", format!("GRAPH <{P}h> {{ ?s <{P}age> ?o }}")),
        ("neuf", format!("GRAPH <{P}neuf> {{ ?s <{P}age> ?o }}")),
        ("vieux", format!("?s <{P}vieux> ?o")),
    ] {
        let r = db
            .session()
            .execute_sparql(&format!("SELECT ?s ?o WHERE {{ {motif} }}"))
            .expect("lecture");
        v.extend(r.rows.iter().map(|l| format!("{graphe}:{l:?}")));
    }
    v.sort();
    v
}

fn ecrire(db: &ObrainDB, q: &str) -> Result<(), String> {
    db.session()
        .execute_sparql(q)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// La taille du fichier de journal le plus récemment écrit sous `dossier` : le journal
/// ACTIF de cette ouverture.
fn taille_du_journal_actif(dossier: &Path) -> u64 {
    let mut recent: Option<(std::time::SystemTime, u64)> = None;
    let mut pile = vec![dossier.to_path_buf()];
    while let Some(d) = pile.pop() {
        for e in std::fs::read_dir(&d).expect("dossier") {
            let e = e.expect("entrée");
            let m = e.metadata().expect("métadonnées");
            if m.is_dir() {
                pile.push(e.path());
            } else if e.file_name().to_string_lossy().contains("wal") {
                let t = m.modified().expect("date");
                if recent.is_none_or(|(r, _)| t >= r) {
                    recent = Some((t, m.len()));
                }
            }
        }
    }
    recent.map_or(0, |(_, taille)| taille)
}

/// Fixe la limite de taille de fichier du processus COURANT (l'enfant), signal compris.
#[allow(unsafe_code)]
fn limiter_les_fichiers(octets: libc::rlim_t) {
    // SAFETY : `signal` et `setrlimit` n'ont pas de précondition de mémoire ; `l` est une
    // structure locale initialisée par `getrlimit`. Ce processus est l'enfant du test,
    // jamais le processus de test lui-même.
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        let mut l = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &raw mut l), 0);
        l.rlim_cur = octets.min(l.rlim_max);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &raw const l), 0);
    }
}

fn semer(chemin: &Path) -> Vec<String> {
    let db = ouvrir(chemin);
    for i in 1..=3 {
        ecrire(&db, &format!("INSERT DATA {{ <{P}s{i}> <{P}age> {i} . }}")).expect("semis");
    }
    ecrire(
        &db,
        &format!("INSERT DATA {{ GRAPH <{P}g> {{ <{P}n1> <{P}age> 7 . }} }}"),
    )
    .expect("semis nommé");
    let acquitte = contenu(&db);
    assert_eq!(acquitte.len(), 4);
    db.close().expect("fermeture");
    acquitte
}

/// Chaque écriture refusée, et ce que le message doit citer.
fn refusees() -> Vec<String> {
    let gros = "x".repeat(200_000);
    vec![
        format!("INSERT DATA {{ <{P}a> <{P}age> 10 . }}"),
        format!("INSERT DATA {{ <{P}a> <{P}age> \"{gros}\" . }}"),
        format!("DELETE DATA {{ <{P}s1> <{P}age> 1 . }}"),
        format!("DELETE DATA {{ GRAPH <{P}g> {{ <{P}n1> <{P}age> 7 . }} }}"),
        format!("INSERT {{ ?s <{P}vieux> ?o }} WHERE {{ ?s <{P}age> ?o }}"),
        format!("DELETE {{ ?s <{P}age> ?o }} WHERE {{ ?s <{P}age> ?o }}"),
        format!("COPY DEFAULT TO <{P}h>"),
        format!("MOVE <{P}g> TO <{P}h>"),
        "CLEAR DEFAULT".to_string(),
        format!("CREATE GRAPH <{P}neuf>"),
        format!("DROP GRAPH <{P}g>"),
    ]
}

/// Corps de l'enfant : joue les refus, vérifie chacun, puis sort selon le scénario.
fn enfant(chemin: &Path) -> ! {
    let db = ouvrir(chemin);
    // Cette ouverture n'a encore écrit aucune trame : une première écriture ACQUITTÉE
    // crée son journal actif, dont la taille fixera la limite.
    ecrire(&db, &format!("INSERT DATA {{ <{P}s4> <{P}age> 4 . }}")).expect("écriture acquittée");
    let acquitte = contenu(&db);
    assert_eq!(acquitte.len(), 5, "base de départ");

    // Une transaction préparée AVANT la limite, validée APRÈS.
    let mut tx = db.session();
    tx.begin_transaction().unwrap();
    tx.execute_sparql(&format!("INSERT DATA {{ <{P}tx> <{P}age> 50 . }}"))
        .unwrap();

    let limite = taille_du_journal_actif(chemin);
    assert!(limite > 0, "journal introuvable sous {}", chemin.display());
    limiter_les_fichiers(limite);

    for q in refusees() {
        let erreur = ecrire(&db, &q).expect_err(&format!("`{q}` devait être refusée"));
        assert!(
            erreur.contains("journal RDF"),
            "`{q}` : erreur sans cause du journal : {erreur}"
        );
        assert_eq!(contenu(&db), acquitte, "mémoire changée par `{q}`");
    }
    let erreur = tx
        .commit()
        .expect_err("un commit sans journal ne peut pas réussir");
    assert!(
        erreur.to_string().contains("journal RDF"),
        "commit : {erreur}"
    );
    assert_eq!(
        contenu(&db),
        acquitte,
        "mémoire changée par le commit refusé"
    );

    // Sortie brutale : ni `close`, ni `Drop`, et la limite n'est jamais levée.
    std::process::exit(SORTIE)
}

#[test]
fn enfant_echec_520() {
    let Ok(chemin) = std::env::var("OBRAIN520_ECHEC_CHEMIN") else {
        return; // lancé comme test ordinaire : rien à faire
    };
    enfant(Path::new(&chemin));
}

fn jouer() -> (Vec<String>, Vec<String>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let chemin = dir.path().join("t.obrain");
    let mut acquitte = semer(&chemin);
    // L'enfant acquitte `s4` avant la panne.
    acquitte.push(format!("defaut:[String(\"{P}s4\"), String(\"4\")]"));
    acquitte.sort();
    let sortie = Command::new(std::env::current_exe().expect("exe"))
        .args([
            "enfant_echec_520",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("OBRAIN520_ECHEC_CHEMIN", &chemin)
        // L'enfant ne doit écrire aucun profil de couverture avec sa limite.
        .env("LLVM_PROFILE_FILE", "/dev/null")
        .output()
        .expect("lancement de l'enfant");
    assert_eq!(
        sortie.status.code(),
        Some(SORTIE),
        "enfant : {}\n{}",
        String::from_utf8_lossy(&sortie.stdout),
        String::from_utf8_lossy(&sortie.stderr)
    );
    let rouvert = contenu(&ouvrir(&chemin));
    (acquitte, rouvert)
}

#[test]
fn un_journal_qui_refuse_ne_perd_pas_l_acquitte_et_ne_laisse_rien_de_refuse() {
    let (acquitte, rouvert) = jouer();
    assert_eq!(
        rouvert, acquitte,
        "la réouverture relit exactement l'acquitté"
    );
}
