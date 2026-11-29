//! Publication d'une connaissance compositionnelle : `complete` ≠ publié.
//!
//! Contre-exemples mesurés sur la tête native `e9566e83` (rouge) puis qualifiés
//! avec le point d'admission natif (vert) :
//!
//! * **A** — `construct` réutilise un nœud `pending` structurellement cohérent
//!   (il ne lit jamais `KEY_STATE`).
//! * **B** — `resolve` traverse un enfant `pending`.
//! * **C** — un append WAL de propriété refusé (`RLIMIT_FSIZE` réel, processus
//!   isolé) laisse `complete` visible en mémoire sans trame au WAL ; l'hôte ne
//!   doit pas confirmer avant réparation, et la confirmation après réparation
//!   doit survivre à une fin de processus SANS `Drop` (lecteur indépendant).
//! * **D** — positif : publication durable en `OBRAIN_PROPS_V2` 0 et 1, relue
//!   par un lecteur indépendant AVANT tout nouvel appel à `publier`.
//! * **E** — une définition divergente refuse sans réécrire une clé ni un octet.
//! * **F** — l'entrée de lecture pure `lire_publie` : ni `complete`, ni `pending`.
//!
//! L'identité reste le `NodeId` natif : aucun registre parallèle.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

use obrain_common::types::{NodeId, Value};
use obrain_engine::ObrainDB;
use obrain_engine::composition::{
    ChildRef, Composition, EDGE_MEMBER, KEY_CANONICAL, KEY_STATE, KnowledgeSpec, LABEL_KNOWLEDGE,
    ResolveError,
};

fn spec_membres(membres: &[NodeId]) -> KnowledgeSpec {
    KnowledgeSpec {
        members: membres.iter().copied().collect(),
        children: Default::default(),
        relations: Default::default(),
    }
}

fn spec_parent(membres: &[NodeId], enfant: NodeId) -> KnowledgeSpec {
    let mut s = spec_membres(membres);
    s.children.insert(
        ChildRef {
            target: enfant,
            role: None,
        },
        1,
    );
    s
}

/// Écrit EXACTEMENT ce que `construct` écrit avant son dernier geste : le nœud,
/// sa clé canonique, l'état `pending` et les arêtes `member`. C'est l'état
/// qu'une interruption juste avant `KEY_STATE = "complete"` laisse sur disque.
fn construction_interrompue(db: &ObrainDB, spec: &KnowledgeSpec) -> NodeId {
    let id = db.create_node(&[LABEL_KNOWLEDGE]);
    db.set_node_property(id, KEY_CANONICAL, Value::from(spec.structural_key()));
    db.set_node_property(id, KEY_STATE, Value::from("pending"));
    for m in &spec.members {
        db.create_edge(id, *m, EDGE_MEMBER);
    }
    id
}

fn base() -> (tempfile::TempDir, ObrainDB) {
    let td = tempfile::tempdir().unwrap();
    let db = ObrainDB::open_substrate(td.path().join("kb")).unwrap();
    (td, db)
}

/// La confirmation que l'HÔTE exige avant d'admettre une connaissance.
fn confirmer(db: &ObrainDB, id: NodeId) -> Result<(), String> {
    Composition::new(db).publier(id).map_err(|e| e.to_string())
}

fn etat(db: &ObrainDB, id: NodeId) -> Option<String> {
    Composition::new(db).construction_state_of(id)
}

// ── A — relance d'un pending cohérent ────────────────────────────────────

#[test]
fn a_construct_ne_rend_pas_un_pending_coherent_comme_publie() {
    let (_td, db) = base();
    let a = db.create_node(&["fn"]);
    let b = db.create_node(&["fn"]);
    let spec = spec_membres(&[a, b]);

    let interrompu = construction_interrompue(&db, &spec);
    let comp = Composition::new(&db);
    assert_eq!(etat(&db, interrompu).as_deref(), Some("pending"));

    let rendu = comp.construct(&spec);
    assert_eq!(
        rendu,
        Err(ResolveError::IncompleteConstruction(interrompu)),
        "un nœud pending cohérent est une construction INTERROMPUE : construct \
         doit le signaler, pas le rendre comme connaissance publiée"
    );
    // Le diagnostic reste possible : l'état et la structure se lisent encore.
    assert_eq!(etat(&db, interrompu).as_deref(), Some("pending"));
    assert_eq!(comp.read_spec(interrompu).unwrap().members.len(), 2);
}

// ── B — parent complete, enfant pending ──────────────────────────────────

#[test]
fn b_resolve_refuse_un_descendant_non_publie() {
    let (_td, db) = base();
    let a = db.create_node(&["fn"]);
    let b = db.create_node(&["fn"]);
    let c = db.create_node(&["fn"]);
    let comp = Composition::new(&db);

    let enfant = construction_interrompue(&db, &spec_membres(&[a, b]));
    let parent = comp.construct(&spec_parent(&[c], enfant)).unwrap();
    assert_eq!(etat(&db, parent).as_deref(), Some("complete"));

    assert_eq!(
        comp.resolve(parent),
        Err(ResolveError::NotPublished(enfant)),
        "un descendant non publié ne se résout pas comme membre du parent"
    );
    assert_eq!(
        comp.publier(parent),
        Err(ResolveError::NotPublished(enfant)),
        "la publication du parent refuse aussi, nommément"
    );
    // Le diagnostic de l'enfant, lui, est préservé.
    assert_eq!(comp.resolve(enfant).map(|m| m.len()), Ok(2));
    let attendu: BTreeSet<NodeId> = [a, b].into_iter().collect();
    assert_eq!(comp.read_spec(enfant).unwrap().members, attendu);
}

// ── E — une définition divergente refuse sans rien écrire ────────────────

#[test]
fn e_publier_refuse_une_definition_divergente_sans_ecrire() {
    let (td, db) = base();
    let a = db.create_node(&["fn"]);
    let b = db.create_node(&["fn"]);
    let c = db.create_node(&["fn"]);
    let comp = Composition::new(&db);
    let enfant = comp.construct(&spec_membres(&[a, b])).unwrap();
    let parent = comp.construct(&spec_parent(&[c], enfant)).unwrap();

    // Corruption : la clé persistée de l'enfant ne correspond plus à sa structure.
    db.set_node_property(enfant, KEY_CANONICAL, Value::from("corrompu"));
    db.flush_wal().unwrap();
    let kb = td.path().join("kb");
    let wal_avant = taille_du_wal(&kb);

    assert_eq!(comp.publier(parent), Err(ResolveError::KeyDivergence));

    db.flush_wal().unwrap();
    assert_eq!(
        taille_du_wal(&kb),
        wal_avant,
        "un refus n'écrit AUCUN octet au WAL"
    );
    assert_eq!(
        comp.structural_key_of(enfant).as_deref(),
        Some("corrompu"),
        "la clé divergente n'est pas blanchie par une réécriture"
    );
    assert_eq!(etat(&db, enfant).as_deref(), Some("complete"));
    assert_eq!(etat(&db, parent).as_deref(), Some("complete"));
}

// ── F — l'entrée de lecture du rappel ────────────────────────────────────

#[test]
fn f_lire_publie_ne_rend_que_ce_qui_a_ete_publie() {
    let (_td, db) = base();
    let a = db.create_node(&["fn"]);
    let b = db.create_node(&["fn"]);
    let comp = Composition::new(&db);
    let id = comp.construct(&spec_membres(&[a, b])).unwrap();

    assert_eq!(
        comp.lire_publie(id),
        Err(ResolveError::NotPublished(id)),
        "complete ne suffit pas : un NodeId cité librement n'est pas admis"
    );
    let interrompu = construction_interrompue(&db, &spec_membres(&[a]));
    assert_eq!(
        comp.lire_publie(interrompu),
        Err(ResolveError::NotPublished(interrompu))
    );
    // Un nœud legacy (sans marqueur) reste du diagnostic, pas une admission.
    let legacy = db.create_node(&[LABEL_KNOWLEDGE]);
    db.set_node_property(
        legacy,
        KEY_CANONICAL,
        Value::from(spec_membres(&[]).structural_key()),
    );
    assert_eq!(comp.resolve(legacy), Ok(BTreeSet::new()));
    assert_eq!(
        comp.lire_publie(legacy),
        Err(ResolveError::NotPublished(legacy))
    );

    // La LECTURE n'écrit rien : ni octet au WAL, ni fsync.
    let sub = db.substrate_handle().unwrap();
    db.flush_wal().unwrap();
    let (octets, fsyncs) = (sub.wal_octets_durables(), sub.wal_fsyncs());
    let _ = comp.lire_publie(id);
    let _ = comp.lire_publie(interrompu);
    assert_eq!(
        (sub.wal_octets_durables(), sub.wal_fsyncs()),
        (octets, fsyncs)
    );

    comp.publier(id).unwrap();
    assert_eq!(etat(&db, id).as_deref(), Some("published"));
    let attendu: BTreeSet<NodeId> = [a, b].into_iter().collect();
    assert_eq!(comp.lire_publie(id).map(|(_, m)| m), Ok(attendu));
    // Idempotent, sans rétrogradation.
    comp.publier(id).unwrap();
    assert_eq!(etat(&db, id).as_deref(), Some("published"));
}

// ── J — une racine absente ou qui n'est pas une connaissance est refusée ─

#[test]
fn j_publier_refuse_une_racine_absente_ou_non_connaissance_sans_rien_ecrire() {
    let (_td, db) = base();
    let a = db.create_node(&["fn"]);
    let b = db.create_node(&["fn"]);
    let comp = Composition::new(&db);
    let id = comp.construct(&spec_membres(&[a, b])).unwrap();
    let absent = NodeId(id.0 + 1_000_000);

    let sub = db.substrate_handle().unwrap();
    db.flush_wal().unwrap();
    let avant = (sub.wal_octets_durables(), sub.wal_fsyncs());

    assert_eq!(comp.publier(absent), Err(ResolveError::RootMissing(absent)));
    assert_eq!(
        comp.lire_publie(absent),
        Err(ResolveError::RootMissing(absent))
    );
    assert_eq!(comp.publier(a), Err(ResolveError::RootNotKnowledge(a)));
    assert_eq!(comp.lire_publie(a), Err(ResolveError::RootNotKnowledge(a)));

    assert_eq!(
        (sub.wal_octets_durables(), sub.wal_fsyncs()),
        avant,
        "un refus ne pose ni octet au WAL ni fsync"
    );
    assert_eq!(
        etat(&db, a),
        None,
        "aucun marqueur d'état sur un nœud qui n'est pas une connaissance"
    );
    assert_eq!(etat(&db, id).as_deref(), Some("complete"));

    // Contrôle positif, même base, même harnais : la connaissance, elle, se publie.
    comp.publier(id).unwrap();
    assert_eq!(etat(&db, id).as_deref(), Some("published"));
    assert_eq!(comp.lire_publie(id).map(|(_, m)| m.len()), Ok(2));
}

// ── K — une base ouverte en lecture seule refuse de publier ──────────────

#[test]
fn k_publier_refuse_une_base_en_lecture_seule_sans_rien_ecrire() {
    let (td, db) = base();
    let a = db.create_node(&["fn"]);
    let b = db.create_node(&["fn"]);
    let id = Composition::new(&db)
        .construct(&spec_membres(&[a, b]))
        .unwrap();
    db.flush_wal().unwrap();
    drop(db);
    let kb = td.path().join("kb");
    let wal_avant = taille_du_wal(&kb);

    let lecture = ObrainDB::open_read_only(&kb).unwrap();
    assert!(lecture.is_read_only());
    assert_eq!(
        Composition::new(&lecture).publier(id),
        Err(ResolveError::ReadOnly)
    );
    assert_eq!(etat(&lecture, id).as_deref(), Some("complete"));
    drop(lecture);
    assert_eq!(
        taille_du_wal(&kb),
        wal_avant,
        "le refus en lecture seule n'écrit aucun octet au WAL"
    );

    // Contrôle positif : rouverte en écriture, la même connaissance se publie.
    let db = ObrainDB::open_substrate(&kb).unwrap();
    assert_eq!(
        etat(&db, id).as_deref(),
        Some("complete"),
        "le refus n'a rien écrit : l'état est resté `complete`"
    );
    Composition::new(&db).publier(id).unwrap();
    assert_eq!(etat(&db, id).as_deref(), Some("published"));
}

// ── Processus isolés (C, D) ──────────────────────────────────────────────

const ENV_SCENARIO: &str = "OBRAIN_TEST_COMPOSITION_SCENARIO";
const ENV_DIR: &str = "OBRAIN_TEST_COMPOSITION_DIR";

/// Taille du fichier `*.wal` de la base : c'est LUI qu'on plafonne.
fn taille_du_wal(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "wal"))
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .max()
        .unwrap_or(0)
}

/// Pose la limite SOUPLE `RLIMIT_FSIZE` à `octets`, SIGXFSZ ignoré (l'écriture
/// rend alors un échec au lieu de tuer le processus). Rend l'ancienne limite.
// SAFETY: `getrlimit`/`setrlimit`/`signal` n'ont pour effet que l'état du
// processus appelant (l'enfant de test) ; les pointeurs visent des locaux.
#[allow(unsafe_code)]
fn poser_quota(octets: u64) -> libc::rlimit {
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        let mut ancien = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &raw mut ancien), 0);
        let nouveau = libc::rlimit {
            rlim_cur: octets,
            rlim_max: ancien.rlim_max,
        };
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &raw const nouveau), 0);
        ancien
    }
}

// SAFETY: voir `poser_quota`.
#[allow(unsafe_code)]
fn lever_quota(ancien: &libc::rlimit) {
    unsafe {
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, ancien), 0);
        libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
    }
}

/// Termine l'enfant SANS `Drop` : `ObrainDB::close` (qui flushe) ne tourne
/// pas, comme après un arrêt brutal ; seul ce que la publication a rendu
/// durable est relisible.
fn sortir_sans_drop(dir: &Path, sortie: &str) -> ! {
    std::fs::write(dir.join("sortie.txt"), sortie).unwrap();
    std::process::exit(0)
}

/// Scénario C : `KEY_STATE = "complete"` est refusé par le quota.
fn enfant_c(dir: &Path) -> ! {
    let kb = dir.join("kb");
    let db = ObrainDB::open_substrate(&kb).unwrap();
    let a = db.create_node(&["fn"]);
    let b = db.create_node(&["fn"]);
    let id = construction_interrompue(&db, &spec_membres(&[a, b]));
    db.flush_wal().expect("préparation saine avant le quota");
    let avant = taille_du_wal(&kb);
    assert!(
        avant > 0,
        "WAL introuvable : le quota ne porterait sur rien"
    );

    let ancien = poser_quota(avant);
    db.set_node_property(id, KEY_STATE, Value::from("complete"));
    lever_quota(&ancien);
    let apres = taille_du_wal(&kb);

    let comp = Composition::new(&db);
    let sub = db.substrate_handle().expect("base substrat");
    let mut o = String::new();
    let mut note = |k: &str, v: String| writeln!(o, "{k}={v}").unwrap();
    note("id", id.0.to_string());
    note("wal_grandi", (apres != avant).to_string());
    note("etat", format!("{:?}", etat(&db, id)));
    note("structure_lisible", comp.read_spec(id).is_ok().to_string());
    note("fsync_avant_reparation", format!("{:?}", sub.fsync_wal()));
    note("resolve_ok", comp.resolve(id).is_ok().to_string());
    note("confirmer_avant", format!("{:?}", confirmer(&db, id)));
    note("etat_apres_refus", format!("{:?}", etat(&db, id)));
    note("admise_avant", format!("{:?}", comp.lire_publie(id)));

    // Réparation explicite par l'hôte, PUIS publication : une trame fraîche.
    note("reparation", format!("{:?}", sub.flush()));
    note("confirmer_apres", format!("{:?}", confirmer(&db, id)));
    note("admise_apres", format!("{:?}", comp.lire_publie(id)));
    sortir_sans_drop(dir, &o)
}

/// Scénario G : la panne tombe EXACTEMENT au sceau `published` (phase
/// `complete` déjà persistée). Aucune réparation ni republication ensuite :
/// la lecture doit refuser avant et après la levée du sticky, et un lecteur
/// indépendant ne doit jamais voir `published`.
fn enfant_g(dir: &Path) -> ! {
    let kb = dir.join("kb");
    let db = ObrainDB::open_substrate(&kb).unwrap();
    let a = db.create_node(&["fn"]);
    let b = db.create_node(&["fn"]);
    let comp = Composition::new(&db);
    let id = comp.construct(&spec_membres(&[a, b])).unwrap();
    let sub = db.substrate_handle().expect("base substrat");

    let mut ancien = None;
    let publication = comp.publier_avec_point(id, || {
        // Le WAL est à jour (phase complete persistée) : tout octet de plus
        // — le sceau — est refusé.
        ancien = Some(poser_quota(taille_du_wal(&kb)));
    });
    lever_quota(&ancien.expect("le point de reprise a été atteint"));

    let mut o = String::new();
    let mut note = |k: &str, v: String| writeln!(o, "{k}={v}").unwrap();
    note("id", id.0.to_string());
    note("publication", format!("{publication:?}"));
    note("etat", format!("{:?}", etat(&db, id)));
    note("fsync_sticky", format!("{:?}", sub.fsync_wal()));
    let (octets, fsyncs) = (sub.wal_octets_durables(), sub.wal_fsyncs());
    note("lire_avant", format!("{:?}", comp.lire_publie(id)));
    note(
        "lecture_sans_io",
        ((sub.wal_octets_durables(), sub.wal_fsyncs()) == (octets, fsyncs)).to_string(),
    );
    // Levée du sticky par un flush : PAS de republication.
    note("levee", format!("{:?}", sub.flush()));
    note("fsync_apres_levee", format!("{:?}", sub.fsync_wal()));
    note("etat_apres_levee", format!("{:?}", etat(&db, id)));
    note("lire_apres", format!("{:?}", comp.lire_publie(id)));
    sortir_sans_drop(dir, &o)
}

/// Scénario D : construction puis publication ordinaires.
fn enfant_d(dir: &Path) -> ! {
    let db = ObrainDB::open_substrate(dir.join("kb")).unwrap();
    let a = db.create_node(&["fn"]);
    let b = db.create_node(&["fn"]);
    let c = db.create_node(&["fn"]);
    let comp = Composition::new(&db);
    let enfant = comp.construct(&spec_membres(&[a, b])).unwrap();
    let parent = comp.construct(&spec_parent(&[c], enfant)).unwrap();
    let publication = comp.publier(parent);
    let o = format!(
        "parent={}\nenfant={}\npublication={publication:?}\n",
        parent.0, enfant.0
    );
    sortir_sans_drop(dir, &o)
}

fn fait(sortie: &str, cle: &str) -> String {
    sortie
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{cle}=")))
        .unwrap_or("<absent>")
        .to_owned()
}

/// Lance l'enfant du scénario `scenario` ; rend son répertoire et ses notes.
fn lancer(nom_test: &str, scenario: &str, props_v2: &str) -> (tempfile::TempDir, String) {
    let td = tempfile::tempdir().unwrap();
    let sortie = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", nom_test, "--nocapture"])
        .env(ENV_SCENARIO, scenario)
        .env(ENV_DIR, td.path())
        .env("OBRAIN_PROPS_V2", props_v2)
        .output()
        .expect("lancement de l'enfant");
    assert!(
        sortie.status.success(),
        "l'enfant a échoué : {:?}\n{}",
        sortie.status,
        String::from_utf8_lossy(&sortie.stderr)
    );
    let o = std::fs::read_to_string(td.path().join("sortie.txt")).expect("sortie de l'enfant");
    eprintln!("--- observations de l'enfant ({scenario}, PROPS_V2={props_v2}) ---\n{o}");
    (td, o)
}

fn id_de(o: &str, cle: &str) -> NodeId {
    NodeId(fait(o, cle).parse().expect("identifiant numérique"))
}

const NOM_C: &str = "c_un_append_wal_refuse_ne_laisse_pas_confirmer_une_connaissance_non_durable";

#[test]
fn c_un_append_wal_refuse_ne_laisse_pas_confirmer_une_connaissance_non_durable() {
    if let Ok(dir) = std::env::var(ENV_DIR) {
        assert_eq!(std::env::var(ENV_SCENARIO).unwrap(), "c");
        enfant_c(Path::new(&dir));
    }
    let (td, o) = lancer(NOM_C, "c", "0");
    let id = id_de(&o, "id");

    // Préconditions : l'injection a bien exercé le défaut (sinon : rien prouvé).
    assert_eq!(
        fait(&o, "wal_grandi"),
        "false",
        "le WAL n'a rien reçu : {o}"
    );
    assert_eq!(
        fait(&o, "etat"),
        "Some(\"complete\")",
        "visible en mémoire : {o}"
    );
    assert_eq!(fait(&o, "structure_lisible"), "true", "{o}");
    assert!(
        fait(&o, "fsync_avant_reparation").contains("EchecAppendWal"),
        "le WAL signale la trame perdue : {o}"
    );

    // CONTRAT avant réparation : NotDurable, précisément, sans mutation.
    assert!(
        fait(&o, "confirmer_avant").starts_with("Err(\"NotDurable ("),
        "la confirmation doit refuser par NotDurable tant que la trame est \
         perdue ; observé confirmer_avant={} (etat={}, resolve_ok={})",
        fait(&o, "confirmer_avant"),
        fait(&o, "etat"),
        fait(&o, "resolve_ok")
    );
    assert_eq!(fait(&o, "etat_apres_refus"), "Some(\"complete\")", "{o}");
    assert!(
        fait(&o, "admise_avant").starts_with("Err(NotPublished"),
        "le rappel n'admet pas un complete : {o}"
    );

    // Après réparation par l'hôte, la publication aboutit…
    assert_eq!(fait(&o, "reparation"), "Ok(())", "{o}");
    assert_eq!(fait(&o, "confirmer_apres"), "Ok(())", "{o}");
    assert!(fait(&o, "admise_apres").starts_with("Ok("), "{o}");

    // …et SURVIT à une fin de processus sans Drop : un lecteur indépendant EN
    // LECTURE SEULE relit définition et état AVANT tout nouvel appel à `publier`.
    let db = ObrainDB::open_read_only(td.path().join("kb")).unwrap();
    let comp = Composition::new(&db);
    assert_eq!(etat(&db, id).as_deref(), Some("published"));
    assert_eq!(comp.read_spec(id).unwrap().members.len(), 2);
    assert_eq!(comp.lire_publie(id).map(|(_, m)| m.len()), Ok(2));
}

const NOM_G: &str =
    "g_une_panne_au_sceau_published_ne_sert_aucune_donnee_avant_ni_apres_levee_du_sticky";

#[test]
fn g_une_panne_au_sceau_published_ne_sert_aucune_donnee_avant_ni_apres_levee_du_sticky() {
    if let Ok(dir) = std::env::var(ENV_DIR) {
        assert_eq!(std::env::var(ENV_SCENARIO).unwrap(), "g");
        enfant_g(Path::new(&dir));
    }
    let (td, o) = lancer(NOM_G, "g", "0");
    let id = id_de(&o, "id");

    // La panne a bien frappé le sceau : refus NotDurable, mémoire revenue à complete.
    assert!(
        fait(&o, "publication").starts_with("Err(NotDurable("),
        "{o}"
    );
    assert!(fait(&o, "fsync_sticky").contains("EchecAppendWal"), "{o}");
    assert_eq!(fait(&o, "etat"), "Some(\"complete\")", "{o}");
    // Citation brute du NodeId : rien n'est servi, et la lecture ne fait aucune E/S.
    assert!(
        fait(&o, "lire_avant").starts_with("Err(NotPublished"),
        "{o}"
    );
    assert_eq!(fait(&o, "lecture_sans_io"), "true", "{o}");
    // Après levée du sticky (sans republication) : toujours rien de servi.
    assert_eq!(fait(&o, "levee"), "Ok(())", "{o}");
    assert_eq!(fait(&o, "fsync_apres_levee"), "Ok(())", "{o}");
    assert_eq!(fait(&o, "etat_apres_levee"), "Some(\"complete\")", "{o}");
    assert!(
        fait(&o, "lire_apres").starts_with("Err(NotPublished"),
        "{o}"
    );

    // Lecteur indépendant, lecture seule, AVANT toute nouvelle publication :
    // le sceau raté n'existe nulle part.
    let db = ObrainDB::open_read_only(td.path().join("kb")).unwrap();
    let comp = Composition::new(&db);
    assert_ne!(etat(&db, id).as_deref(), Some("published"));
    assert_eq!(comp.lire_publie(id), Err(ResolveError::NotPublished(id)));
    // Le diagnostic, lui, reste disponible.
    assert_eq!(comp.read_spec(id).unwrap().members.len(), 2);
}

const NOM_D: &str = "d_une_publication_ordinaire_survit_a_une_fin_sans_drop_en_props_v1_et_v2";

#[test]
fn d_une_publication_ordinaire_survit_a_une_fin_sans_drop_en_props_v1_et_v2() {
    if let Ok(dir) = std::env::var(ENV_DIR) {
        assert_eq!(std::env::var(ENV_SCENARIO).unwrap(), "d");
        enfant_d(Path::new(&dir));
    }
    for props_v2 in ["0", "1"] {
        let (td, o) = lancer(NOM_D, "d", props_v2);
        assert_eq!(
            fait(&o, "publication"),
            "Ok(())",
            "PROPS_V2={props_v2} : {o}"
        );
        let (parent, enfant) = (id_de(&o, "parent"), id_de(&o, "enfant"));

        // Lecteur indépendant EN LECTURE SEULE, AVANT tout nouvel appel à `publier`.
        let db = ObrainDB::open_read_only(td.path().join("kb")).unwrap();
        let comp = Composition::new(&db);
        assert_eq!(
            etat(&db, parent).as_deref(),
            Some("published"),
            "PROPS_V2={props_v2}"
        );
        assert_eq!(
            etat(&db, enfant).as_deref(),
            Some("published"),
            "PROPS_V2={props_v2}"
        );
        assert_eq!(comp.read_spec(enfant).unwrap().members.len(), 2);
        assert_eq!(
            comp.lire_publie(parent).map(|(_, m)| m.len()),
            Ok(3),
            "PROPS_V2={props_v2}"
        );
    }
}

// ── I — base non persistante : refus AVANT toute mutation ────────────────

#[test]
fn i_publier_refuse_une_base_non_persistante_sans_rien_ecrire() {
    // `new_in_memory` est adossée à un substrat TEMPORAIRE : la garde ne peut
    // pas se contenter de `substrate_handle()`.
    let db = ObrainDB::new_in_memory();
    assert!(db.substrate_handle().is_some() && !db.is_persistent());
    let a = db.create_node(&["fn"]);
    let comp = Composition::new(&db);
    let id = comp.construct(&spec_membres(&[a])).unwrap();
    let sub = db.substrate_handle().unwrap();
    let (octets, fsyncs) = (sub.wal_octets_durables(), sub.wal_fsyncs());
    let e = comp.publier(id).unwrap_err();
    assert_eq!(e.nom(), "NotDurable", "{e}");
    assert!(e.to_string().contains("non persistante"), "{e}");
    assert_eq!(
        etat(&db, id).as_deref(),
        Some("complete"),
        "aucune mutation"
    );
    assert_eq!(
        (sub.wal_octets_durables(), sub.wal_fsyncs()),
        (octets, fsyncs),
        "aucun octet ni fsync"
    );
    assert_eq!(comp.lire_publie(id), Err(ResolveError::NotPublished(id)));
}

// ── H — échec APRÈS le fsync du sceau : la vérité du point de commit ─────

/// Scénario H : le sceau est fsyncé (durable), puis la persistance des zones
/// échoue (quota 0 : toute écriture refusée). L'appel DOIT dire « incertain »,
/// ne pas prétendre retirer un sceau déjà synchronisé, et un lecteur
/// indépendant le verra.
fn enfant_h(dir: &Path) -> ! {
    let kb = dir.join("kb");
    let db = ObrainDB::open_substrate(&kb).unwrap();
    let a = db.create_node(&["fn"]);
    let b = db.create_node(&["fn"]);
    let comp = Composition::new(&db);
    let id = comp.construct(&spec_membres(&[a, b])).unwrap();
    let sub = db.substrate_handle().expect("base substrat");

    let mut ancien = None;
    let publication = comp.publier_avec_points(
        id,
        || {},
        || {
            ancien = Some(poser_quota(0));
        },
    );
    lever_quota(&ancien.expect("le point après fsync a été atteint"));

    let mut o = String::new();
    let mut note = |k: &str, v: String| writeln!(o, "{k}={v}").unwrap();
    note("id", id.0.to_string());
    note("publication", format!("{publication:?}"));
    note("etat", format!("{:?}", etat(&db, id)));
    note("fsync", format!("{:?}", sub.fsync_wal()));
    note(
        "lire",
        format!("{:?}", comp.lire_publie(id).map(|(_, m)| m.len())),
    );
    sortir_sans_drop(dir, &o)
}

const NOM_H: &str =
    "h_un_echec_apres_le_fsync_du_sceau_est_incertain_et_la_publication_peut_etre_durable";

#[test]
fn h_un_echec_apres_le_fsync_du_sceau_est_incertain_et_la_publication_peut_etre_durable() {
    if let Ok(dir) = std::env::var(ENV_DIR) {
        assert_eq!(std::env::var(ENV_SCENARIO).unwrap(), "h");
        enfant_h(Path::new(&dir));
    }
    let (td, o) = lancer(NOM_H, "h", "0");
    let id = id_de(&o, "id");

    // L'appel a échoué, mais il dit la vérité : incertain, pas « non durable ».
    assert!(
        fait(&o, "publication").starts_with("Err(CommitUncertain("),
        "{o}"
    );
    // Le sceau n'est PAS retiré du cache : son `fsync` a été acquitté.
    // (`fsync` est seulement NOTÉ : sous quota 0 l'append de commit du flush
    // peut échouer et laisser un sticky ; ce n'est pas l'oracle.)
    assert_eq!(fait(&o, "etat"), "Some(\"published\")", "{o}");

    // Lecteur indépendant, lecture seule, sans Drop ni republication : la
    // publication EST durable malgré l'Err. C'est pour cela qu'un hôte ne
    // promeut pas sa vue sur un Ok, ni ne la condamne sur un Err : il
    // réconcilie par relecture indépendante.
    let db = ObrainDB::open_read_only(td.path().join("kb")).unwrap();
    let comp = Composition::new(&db);
    assert_eq!(etat(&db, id).as_deref(), Some("published"));
    assert_eq!(comp.lire_publie(id).map(|(_, m)| m.len()), Ok(2));
}
