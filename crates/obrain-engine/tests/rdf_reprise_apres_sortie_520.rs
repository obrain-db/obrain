//! obrain#520 — reprise du journal RDF après la SORTIE du processus qui a écrit.
//!
//! Chaque cas lance un processus ENFANT (le même binaire de test, relancé sur le seul
//! test `enfant_520`) qui ouvre une base RDF persistante TEMPORAIRE, joue un scénario
//! SPARQL, puis appelle `std::process::exit(CODE_TEMOIN)` : ni `close()`, ni `Drop` de
//! la base ou de la session, aucun signal, aucune panne simulée. Le PARENT vérifie que
//! l'enfant est sorti avec le code attendu (pas 0 : le scénario n'est pas allé au bout
//! de la fonction ; pas 101 : pas de panique), puis rouvre le fichier et relit le
//! CONTENU réel (sujets et valeurs), deux fois de suite (le rejeu doit être idempotent).
//!
//! L'état de départ d'un scénario est soit écrit par l'ENFANT lui-même (sans `close`,
//! pour prouver que ce qu'il a acquitté survit), soit déjà DURABLE : écrit et fermé
//! proprement par le PARENT avant le lancement de l'enfant.
//!
//! Ce que la preuve couvre : ce que le noyau a écrit avant la sortie du processus.
//! Ce qu'elle ne couvre pas : une coupure de courant, un disque défaillant ou une
//! interruption au milieu d'une écriture.
#![cfg(all(feature = "sparql", feature = "rdf"))]

use obrain_engine::{Config, GraphModel, ObrainDB};
use std::path::Path;
use std::process::Command;

const P: &str = "http://ex.org/";
const CODE_TEMOIN: i32 = 87;
const VAR_SCENARIO: &str = "OBRAIN520_SCENARIO";
const VAR_CHEMIN: &str = "OBRAIN520_CHEMIN";
const VAR_GRAINE: &str = "OBRAIN520_GRAINE";

/// L'état de départ, avant le scénario de l'enfant.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Graine {
    /// Écrit par l'enfant, en auto-commit, sans fermeture.
    Enfant,
    /// Déjà durable : `<s1..s5> <age> 1..5` dans le graphe par défaut, écrit et fermé
    /// par le parent.
    ParentDefaut,
    /// Déjà durable : comme ci-dessus, plus la copie `<g>` du graphe par défaut.
    ParentGraphe,
}

impl Graine {
    fn nom(self) -> &'static str {
        match self {
            Graine::Enfant => "enfant",
            Graine::ParentDefaut => "parent_defaut",
            Graine::ParentGraphe => "parent_graphe",
        }
    }
}

fn ouvrir(chemin: &Path) -> ObrainDB {
    ObrainDB::with_config(Config::persistent(chemin).with_graph_model(GraphModel::Rdf))
        .expect("ouverture")
}

fn paires(db: &ObrainDB, predicat: &str, graphe: Option<&str>) -> Vec<String> {
    let motif = format!("?s <{P}{predicat}> ?o");
    let q = match graphe {
        None => format!("SELECT ?s ?o WHERE {{ {motif} }}"),
        Some(g) => format!("SELECT ?s ?o WHERE {{ GRAPH <{P}{g}> {{ {motif} }} }}"),
    };
    let r = db.session().execute_sparql(&q).expect("lecture");
    let mut v: Vec<String> = r
        .rows
        .iter()
        .map(|ligne| {
            ligne
                .iter()
                .map(|x| format!("{x:?}"))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    v.sort();
    v
}

#[derive(Debug, PartialEq, Eq, Clone)]
struct Etat {
    age: Vec<String>,
    vieux: Vec<String>,
    age_g: Vec<String>,
}

fn etat(db: &ObrainDB) -> Etat {
    Etat {
        age: paires(db, "age", None),
        vieux: paires(db, "vieux", None),
        age_g: paires(db, "age", Some("g")),
    }
}

fn w() -> String {
    format!("WHERE {{ ?s <{P}age> ?o }}")
}

fn exec(db: &ObrainDB, q: &str) {
    db.session()
        .execute_sparql(q)
        .unwrap_or_else(|e| panic!("{q} -> {e}"));
}

/// Les cinq sujets de départ, en auto-commit, UN `INSERT DATA` chacun.
fn semer(db: &ObrainDB) {
    for i in 1..=5 {
        exec(db, &format!("INSERT DATA {{ <{P}s{i}> <{P}age> {i} . }}"));
    }
}

/// Un état de départ déjà durable : écrit par le parent, puis fermé proprement.
fn graine_durable(chemin: &Path, graine: Graine) {
    if graine == Graine::Enfant {
        return;
    }
    let db = ouvrir(chemin);
    semer(&db);
    if graine == Graine::ParentGraphe {
        exec(&db, &format!("COPY DEFAULT TO <{P}g>"));
    }
    db.close().expect("fermeture de la graine");
}

/// Le scénario joué par l'enfant. Il se termine par `exit` : aucun `Drop` ne s'exécute.
fn jouer(scenario: &str, graine: Graine, db: &ObrainDB) {
    if graine == Graine::Enfant {
        semer(db);
    }
    let insert = format!("INSERT {{ ?s <{P}vieux> ?o }} {}", w());
    let delete_insert = format!(
        "DELETE {{ ?s <{P}age> ?o }} INSERT {{ ?s <{P}vieux> ?o }} {}",
        w()
    );
    let copy = format!("COPY DEFAULT TO <{P}g>");
    let move_ = format!("MOVE DEFAULT TO <{P}g>");
    let insert_data = format!("INSERT DATA {{ <{P}s6> <{P}vieux> 6 . <{P}s7> <{P}vieux> 7 . }}");
    let delete_data = format!("DELETE DATA {{ <{P}s1> <{P}age> 1 . <{P}s2> <{P}age> 2 . }}");
    // Une transaction : on joue les requêtes, puis on la termine, ou pas.
    let en_tx = |requetes: &[&str], fin: &str| {
        let mut s = db.session();
        s.begin_transaction().unwrap();
        for q in requetes {
            s.execute_sparql(q).unwrap_or_else(|e| panic!("{q} -> {e}"));
        }
        match fin {
            "commit" => s.commit().unwrap(),
            "rollback" => s.rollback().unwrap(),
            // Ni commit ni rollback : la session, vivante, est abandonnée par `exit`.
            "rien" => std::process::exit(CODE_TEMOIN),
            autre => panic!("fin inconnue : {autre}"),
        }
    };
    match scenario {
        "insert_where_auto" => exec(db, &insert),
        "delete_insert_where_auto" => exec(db, &delete_insert),
        "copy_auto" => exec(db, &copy),
        "move_auto" => exec(db, &move_),
        "insert_where_tx_valide" => en_tx(&[&insert], "commit"),
        "delete_insert_where_tx_valide" => en_tx(&[&delete_insert], "commit"),
        "copy_tx_valide" => en_tx(&[&copy], "commit"),
        "move_tx_valide" => en_tx(&[&move_], "commit"),
        // COPY ne suit pas une écriture en attente (refusé par #520) : un cas chacun.
        "tx_non_validee" => en_tx(&[&insert], "rien"),
        "copy_tx_non_validee" => en_tx(&[&copy], "rien"),
        "rollback" => en_tx(&[&insert], "rollback"),
        "copy_rollback" => en_tx(&[&copy], "rollback"),

        // INSERT DATA / DELETE DATA seuls.
        "insert_data_seul" => {} // la graine de l'enfant EST le scénario
        "insert_data_deux" => exec(db, &insert_data),
        "insert_data_graphe" => exec(
            db,
            &format!("INSERT DATA {{ GRAPH <{P}g> {{ <{P}s6> <{P}age> 6 . }} }}"),
        ),
        "delete_data_seul" => exec(db, &delete_data),
        "delete_data_graphe" => exec(
            db,
            &format!("DELETE DATA {{ GRAPH <{P}g> {{ <{P}s1> <{P}age> 1 . }} }}"),
        ),
        "insert_data_tx_valide" => en_tx(&[&insert_data], "commit"),
        "insert_data_tx_non_validee" => en_tx(&[&insert_data], "rien"),
        "insert_data_rollback" => en_tx(&[&insert_data], "rollback"),
        "delete_data_tx_valide" => en_tx(&[&delete_data], "commit"),
        "delete_data_tx_non_validee" => en_tx(&[&delete_data], "rien"),
        "delete_data_rollback" => en_tx(&[&delete_data], "rollback"),

        // CLEAR / CREATE / DROP ciblés sur un graphe, hors transaction.
        "clear_defaut_auto" => exec(db, "CLEAR DEFAULT"),
        "clear_graphe_auto" => exec(db, &format!("CLEAR GRAPH <{P}g>")),
        "create_graphe_auto" => exec(db, &format!("CREATE GRAPH <{P}g>")),
        "drop_graphe_auto" => exec(db, &format!("DROP GRAPH <{P}g>")),
        autre => panic!("scénario inconnu : {autre}"),
    }
    std::process::exit(CODE_TEMOIN);
}

/// Point d'entrée de l'enfant. Lancé seul (sans variable d'environnement), il ne fait
/// rien : le test passe, sans toucher à aucune base.
#[test]
fn enfant_520() {
    let (Ok(scenario), Ok(chemin), Ok(graine)) = (
        std::env::var(VAR_SCENARIO),
        std::env::var(VAR_CHEMIN),
        std::env::var(VAR_GRAINE),
    ) else {
        return;
    };
    let graine = match graine.as_str() {
        "enfant" => Graine::Enfant,
        "parent_defaut" => Graine::ParentDefaut,
        "parent_graphe" => Graine::ParentGraphe,
        autre => panic!("graine inconnue : {autre}"),
    };
    let db = ouvrir(Path::new(&chemin));
    jouer(&scenario, graine, &db);
    unreachable!("jouer() se termine par exit");
}

/// Joue `scenario` dans un enfant, vérifie son code de sortie, puis rouvre deux fois.
/// Renvoie l'état relu, et le répertoire et le chemin de la base.
fn apres_sortie(scenario: &str, graine: Graine) -> (Etat, tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let chemin = dir.path().join("t.obrain");
    graine_durable(&chemin, graine);
    let sortie = Command::new(std::env::current_exe().expect("binaire de test"))
        .args(["--exact", "enfant_520", "--test-threads=1", "--nocapture"])
        .env(VAR_SCENARIO, scenario)
        .env(VAR_CHEMIN, &chemin)
        .env(VAR_GRAINE, graine.nom())
        .output()
        .expect("lancement de l'enfant");
    assert_eq!(
        sortie.status.code(),
        Some(CODE_TEMOIN),
        "{scenario} : l'enfant devait sortir par exit({CODE_TEMOIN}) ; stdout={} stderr={}",
        String::from_utf8_lossy(&sortie.stdout),
        String::from_utf8_lossy(&sortie.stderr)
    );
    let db = ouvrir(&chemin);
    let premier = etat(&db);
    db.close().expect("fermeture");
    drop(db);
    let second = etat(&ouvrir(&chemin));
    assert_eq!(
        second, premier,
        "{scenario} : le rejeu n'est pas idempotent"
    );
    (premier, dir, chemin)
}

/// La paire (sujet, valeur) `<s{i}> <age> i`, telle que la relit `paires`.
fn paire(i: u32) -> String {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = ouvrir(&dir.path().join("ref.obrain"));
    exec(&db, &format!("INSERT DATA {{ <{P}s{i}> <{P}age> {i} . }}"));
    let v = paires(&db, "age", None);
    assert_eq!(v.len(), 1, "référence : {v:?}");
    v.into_iter().next().unwrap()
}

/// Les paires attendues pour les sujets `numeros`, triées.
fn attendu(numeros: &[u32]) -> Vec<String> {
    let mut v: Vec<String> = numeros.iter().map(|&i| paire(i)).collect();
    v.sort();
    v
}

/// Vrai si le graphe nommé `<g>` existe : `CREATE GRAPH` sans `SILENT` échoue alors.
fn graphe_g_existe(chemin: &Path) -> bool {
    let db = ouvrir(chemin);
    db.session()
        .execute_sparql(&format!("CREATE GRAPH <{P}g>"))
        .is_err()
}

const TOUS: [u32; 5] = [1, 2, 3, 4, 5];

#[test]
fn insert_where_survit_a_la_sortie_du_processus_en_auto_commit() {
    let (e, ..) = apres_sortie("insert_where_auto", Graine::Enfant);
    assert_eq!(e.age, attendu(&TOUS));
    assert_eq!(e.vieux, e.age);
    assert!(e.age_g.is_empty(), "{e:?}");
    let (e, ..) = apres_sortie("delete_insert_where_auto", Graine::Enfant);
    assert!(e.age.is_empty(), "age devait être remplacé : {e:?}");
    assert_eq!(e.vieux, attendu(&TOUS));
}

#[test]
fn insert_where_survit_a_la_sortie_du_processus_en_transaction_validee() {
    let (e, ..) = apres_sortie("insert_where_tx_valide", Graine::Enfant);
    assert_eq!(e.age, attendu(&TOUS));
    assert_eq!(e.vieux, e.age);
    let (e, ..) = apres_sortie("delete_insert_where_tx_valide", Graine::Enfant);
    assert!(e.age.is_empty(), "{e:?}");
    assert_eq!(e.vieux, attendu(&TOUS));
}

#[test]
fn copy_et_move_survivent_a_la_sortie_du_processus() {
    for sc in ["copy_auto", "copy_tx_valide"] {
        let (e, ..) = apres_sortie(sc, Graine::Enfant);
        assert_eq!(e.age, attendu(&TOUS), "{sc}");
        assert_eq!(e.age_g, e.age, "{sc} : la cible doit égaler la source");
        assert!(e.vieux.is_empty(), "{sc}");
    }
    for sc in ["move_auto", "move_tx_valide"] {
        let (e, ..) = apres_sortie(sc, Graine::Enfant);
        assert_eq!(e.age_g, attendu(&TOUS), "{sc}");
        assert!(e.age.is_empty(), "{sc} : la source doit être vidée : {e:?}");
        assert!(e.vieux.is_empty(), "{sc}");
    }
}

#[test]
fn une_transaction_non_validee_ne_laisse_rien_de_visible_apres_la_sortie() {
    for sc in ["tx_non_validee", "copy_tx_non_validee"] {
        let (e, ..) = apres_sortie(sc, Graine::ParentDefaut);
        assert_eq!(e.age, attendu(&TOUS), "{sc}");
        assert!(e.vieux.is_empty(), "{sc} : écriture non validée : {e:?}");
        assert!(e.age_g.is_empty(), "{sc} : COPY non validé : {e:?}");
    }
}

#[test]
fn un_rollback_ne_laisse_rien_de_visible_apres_la_sortie() {
    for sc in ["rollback", "copy_rollback"] {
        let (e, ..) = apres_sortie(sc, Graine::ParentDefaut);
        assert_eq!(e.age, attendu(&TOUS), "{sc}");
        assert!(e.vieux.is_empty(), "{sc} : écriture annulée : {e:?}");
        assert!(e.age_g.is_empty(), "{sc} : COPY annulé : {e:?}");
    }
}

// ------------------------------------------------- INSERT DATA / DELETE DATA seuls

#[test]
fn insert_data_acquitte_survit_a_la_sortie_du_processus() {
    // Cinq `INSERT DATA` en auto-commit, rien d'autre, puis `exit` : les cinq sujets
    // et leurs valeurs doivent être là.
    let (e, ..) = apres_sortie("insert_data_seul", Graine::Enfant);
    assert_eq!(e.age, attendu(&TOUS), "INSERT DATA acquitté perdu : {e:?}");
    // Sur un état déjà durable, deux triplets de plus dans un seul INSERT DATA.
    let (e, ..) = apres_sortie("insert_data_deux", Graine::ParentDefaut);
    assert_eq!(e.age, attendu(&TOUS), "{e:?}");
    assert_eq!(e.vieux.len(), 2, "INSERT DATA acquitté perdu : {e:?}");
    for i in [6, 7] {
        assert!(
            e.vieux.iter().any(|p| p.contains(&format!("s{i}\""))),
            "s{i} absent : {e:?}"
        );
    }
}

#[test]
fn insert_data_dans_un_graphe_nomme_survit_a_la_sortie_du_processus() {
    let (e, ..) = apres_sortie("insert_data_graphe", Graine::ParentDefaut);
    assert_eq!(e.age, attendu(&TOUS), "{e:?}");
    assert_eq!(e.age_g, attendu(&[6]), "INSERT DATA GRAPH perdu : {e:?}");
}

#[test]
fn delete_data_acquitte_survit_a_la_sortie_du_processus() {
    // État de départ DÉJÀ durable (fermé par le parent), puis un DELETE DATA seul.
    let (e, ..) = apres_sortie("delete_data_seul", Graine::ParentDefaut);
    assert_eq!(
        e.age,
        attendu(&[3, 4, 5]),
        "DELETE DATA acquitté perdu (les triplets reviennent) : {e:?}"
    );
    let (e, ..) = apres_sortie("delete_data_graphe", Graine::ParentGraphe);
    assert_eq!(e.age, attendu(&TOUS), "{e:?}");
    assert_eq!(
        e.age_g,
        attendu(&[2, 3, 4, 5]),
        "DELETE DATA GRAPH perdu : {e:?}"
    );
}

#[test]
fn insert_data_et_delete_data_valides_en_transaction_survivent_a_la_sortie() {
    let (e, ..) = apres_sortie("insert_data_tx_valide", Graine::ParentDefaut);
    assert_eq!(e.age, attendu(&TOUS), "{e:?}");
    assert_eq!(e.vieux.len(), 2, "INSERT DATA validé perdu : {e:?}");
    let (e, ..) = apres_sortie("delete_data_tx_valide", Graine::ParentDefaut);
    assert_eq!(
        e.age,
        attendu(&[3, 4, 5]),
        "DELETE DATA validé perdu : {e:?}"
    );
}

#[test]
fn insert_data_et_delete_data_non_valides_ne_laissent_rien_apres_la_sortie() {
    for sc in ["insert_data_tx_non_validee", "insert_data_rollback"] {
        let (e, ..) = apres_sortie(sc, Graine::ParentDefaut);
        assert_eq!(e.age, attendu(&TOUS), "{sc}");
        assert!(
            e.vieux.is_empty(),
            "{sc} : INSERT DATA non validé visible : {e:?}"
        );
    }
    for sc in ["delete_data_tx_non_validee", "delete_data_rollback"] {
        let (e, ..) = apres_sortie(sc, Graine::ParentDefaut);
        assert_eq!(
            e.age,
            attendu(&TOUS),
            "{sc} : DELETE DATA non validé appliqué : {e:?}"
        );
    }
}

// ------------------------------------------------- CLEAR / CREATE / DROP sur un graphe

#[test]
fn clear_survit_a_la_sortie_du_processus() {
    let (e, ..) = apres_sortie("clear_defaut_auto", Graine::ParentGraphe);
    assert!(e.age.is_empty(), "CLEAR DEFAULT perdu : {e:?}");
    assert_eq!(e.age_g, attendu(&TOUS), "{e:?}");
    let (e, ..) = apres_sortie("clear_graphe_auto", Graine::ParentGraphe);
    assert_eq!(e.age, attendu(&TOUS), "{e:?}");
    assert!(e.age_g.is_empty(), "CLEAR GRAPH perdu : {e:?}");
}

#[test]
fn create_graph_survit_a_la_sortie_du_processus() {
    let (_, _dir, chemin) = apres_sortie("create_graphe_auto", Graine::ParentDefaut);
    assert!(graphe_g_existe(&chemin), "CREATE GRAPH perdu");
}

#[test]
fn drop_graph_survit_a_la_sortie_du_processus() {
    let (e, _dir, chemin) = apres_sortie("drop_graphe_auto", Graine::ParentGraphe);
    assert_eq!(e.age, attendu(&TOUS), "{e:?}");
    assert!(e.age_g.is_empty(), "DROP GRAPH perdu : {e:?}");
    assert!(
        !graphe_g_existe(&chemin),
        "le graphe <g> devait avoir disparu"
    );
}
