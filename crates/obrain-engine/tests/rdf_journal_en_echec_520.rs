//! obrain#520 — quand le journal RDF REFUSE d'écrire, chaque écriture ciblée échoue avec
//! l'erreur du journal, la mémoire reste intacte, et ce qui était acquitté avant la panne
//! survit.
//!
//! L'échec est réel : un processus ENFANT (ce même binaire, relancé sur `enfant_echec_520`)
//! fixe sa limite de taille de fichier (`RLIMIT_FSIZE`) à ZÉRO une fois le jeu de données
//! semé : toute écriture sur disque est refusée par le système (`EFBIG`). La limite ne
//! touche jamais le processus de test, et l'enfant est le seul à l'avoir.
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

/// Corps de l'enfant : limite nulle, refus vérifiés un à un, puis sortie brutale.
fn enfant(chemin: &Path) -> ! {
    let db = ouvrir(chemin);
    let acquitte = contenu(&db);
    assert_eq!(acquitte.len(), 4, "base de départ");

    // Une transaction préparée AVANT la limite, validée APRÈS.
    let mut tx = db.session();
    tx.begin_transaction().unwrap();
    tx.execute_sparql(&format!("INSERT DATA {{ <{P}tx> <{P}age> 50 . }}"))
        .unwrap();

    limiter_les_fichiers(0);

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
    // Avec une limite nulle, le commit échoue soit au journal RDF, soit au scellement du
    // WAL qui le précède : dans les deux cas par le refus d'écrire du système.
    let texte = erreur.to_string();
    assert!(
        texte.contains("journal RDF") || texte.contains("File too large"),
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
    let acquitte = semer(&chemin);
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

// ---------------------------------------------------------------------------
// Un SEUL `DELETE DATA` refusé, puis la panne levée (incident du journal refusé).
// ---------------------------------------------------------------------------

/// L'enfant a acquitté l'écriture qui suit la panne.
const ECRITURE_SUIVANTE_ACQUITTEE: i32 = 87;
/// Le journal a refusé l'écriture qui suit la panne, avec son erreur explicite.
const ECRITURE_SUIVANTE_REFUSEE: i32 = 88;

/// Corps de l'enfant : la limite de fichier est NULLE, un `DELETE DATA` est refusé, la
/// limite est levée, puis une écriture sur un sujet neuf est tentée et la base fermée.
fn enfant_un_seul_delete(chemin: &Path) -> ! {
    let db = ouvrir(chemin);
    let depart = contenu(&db);
    assert_eq!(depart.len(), 4, "jeu de départ");

    limiter_les_fichiers(0);
    let erreur = ecrire(&db, &format!("DELETE DATA {{ <{P}s1> <{P}age> 1 . }}"))
        .expect_err("le DELETE DATA devait être refusé par le journal");
    assert!(erreur.contains("journal RDF"), "erreur du refus : {erreur}");
    assert_eq!(contenu(&db), depart, "la mémoire a changé malgré le refus");

    limiter_les_fichiers(libc::RLIM_INFINITY);
    let suite = ecrire(&db, &format!("INSERT DATA {{ <{P}z> <{P}age> 77 . }}"));
    let code = match suite {
        Ok(()) => ECRITURE_SUIVANTE_ACQUITTEE,
        Err(erreur) => {
            assert!(
                erreur.contains("journal RDF"),
                "l'écriture suivante ne peut échouer que par une erreur de journal : {erreur}"
            );
            ECRITURE_SUIVANTE_REFUSEE
        }
    };
    // Fermeture normale : son résultat dépend du correctif et n'est pas l'objet du test.
    let _ = db.close();
    std::process::exit(code)
}

#[test]
fn enfant_un_seul_delete_520() {
    let Ok(chemin) = std::env::var("OBRAIN520_INCIDENT_CHEMIN") else {
        return; // lancé comme test ordinaire : rien à faire
    };
    enfant_un_seul_delete(Path::new(&chemin));
}

#[test]
fn un_delete_data_refuse_ne_disparait_pas_apres_une_ecriture_suivante_et_la_reouverture() {
    let dir = tempfile::tempdir().expect("tempdir");
    let chemin = dir.path().join("t.obrain");
    let depart = semer(&chemin);
    let sortie = Command::new(std::env::current_exe().expect("exe"))
        .args([
            "enfant_un_seul_delete_520",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("OBRAIN520_INCIDENT_CHEMIN", &chemin)
        .env("LLVM_PROFILE_FILE", "/dev/null")
        .output()
        .expect("lancement de l'enfant");
    let code = sortie.status.code();
    assert!(
        matches!(
            code,
            Some(ECRITURE_SUIVANTE_ACQUITTEE | ECRITURE_SUIVANTE_REFUSEE)
        ),
        "l'enfant a échoué hors du scénario ({code:?}) : {}\n{}",
        String::from_utf8_lossy(&sortie.stdout),
        String::from_utf8_lossy(&sortie.stderr)
    );
    let rouvert = contenu(&ouvrir(&chemin));
    // Le sujet que le DELETE DATA refusé visait est toujours là.
    assert!(
        rouvert.iter().any(|l| l.contains(&format!("{P}s1\""))),
        "`s1` a disparu alors que son DELETE DATA a été refusé : {rouvert:?}"
    );
    if code == Some(ECRITURE_SUIVANTE_ACQUITTEE) {
        // Toute écriture ultérieure confirmée est présente, et rien d'autre n'a bougé.
        let mut attendu = depart;
        attendu.push(format!("defaut:[String(\"{P}z\"), String(\"77\")]"));
        attendu.sort();
        assert_eq!(rouvert, attendu, "jeu initial plus l'écriture confirmée");
    } else {
        // Le journal a refusé la suite : on exige le jeu initial exact.
        assert_eq!(rouvert, depart, "jeu initial exact");
    }
}
