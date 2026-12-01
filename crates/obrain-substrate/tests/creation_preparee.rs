//! Témoins de la création anonyme PRÉPARÉE (`preparer_creation_anonyme`).
//!
//! API publique uniquement. Ce que ces témoins établissent, et ce qu'ils ne
//! peuvent pas établir :
//!
//! * Les préfixes de WAL sont des SIMULATIONS : un store abandonné sans `close()`
//!   (son `Drop` n'écrit rien), son répertoire copié, le journal tronqué à une
//!   frontière de frame exacte, la zone des nœuds effacée ou non. Ce n'est ni un
//!   vrai crash, ni un `fsync` écourté, ni la perte des pages de propriétés.
//! * Le `PropsZone::flush` d'avant la tête n'est PAS observable ici : les pages
//!   sales d'un store abandonné sont déjà visibles dans la copie. Cet ordre est
//!   garanti par construction (lecture du code), pas par ces témoins.
//! * Aucune injection de panne : « append de publication d'issue inconnue » n'est
//!   pas exercé.
//! * Valeurs exercées : entier, flottant, booléen, chaîne, octets. Les listes ne
//!   le sont pas.

use obrain_common::types::{EdgeId, NodeId, PropertyKey, Value};
use obrain_core::graph::{GraphStore, GraphStoreMut};
use obrain_substrate::file::Zone;
use obrain_substrate::record::node_flags::ALLOCATED;
use obrain_substrate::store::{
    EchecCreation, EtatPropriete, IntegriteTentative, ModePublication, ReferenceTentative,
    ResolutionEffet, StoreMutationObserver, VerdictEffet,
};
use obrain_substrate::wal_io::{DeclarationEnVol, WalReader, plus_ancienne_declaration_en_vol};
use obrain_substrate::{
    NodeRecord, SubstrateError, SubstrateFile, SubstrateStore, WalPayload, zone,
};
use std::path::{Path, PathBuf};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

const LABEL: &str = "Prep";

fn ecritures() -> Vec<(&'static str, Value)> {
    vec![
        ("i", Value::Int64(42)),
        ("s", Value::String("bonjour".into())),
        ("b", Value::Bytes(Arc::from(&b"\x00\x01\xff"[..]))),
        ("f", Value::Float64(2.5)),
        ("t", Value::Bool(true)),
    ]
}

fn wal_de(base: &Path) -> PathBuf {
    base.join(zone::WAL)
}

fn taille(p: &Path) -> u64 {
    std::fs::metadata(p).expect("metadata").len()
}

/// Toutes les valeurs ET estampilles : la référence est `Integrale`, chaque effet
/// est `Engage`, courant, à l'estampille de la référence, à la valeur écrite.
fn verifier_integrale(
    store: &SubstrateStore,
    reference: &ReferenceTentative,
    ecr: &[(&str, Value)],
    nom: &str,
) {
    let r = store.resoudre_reference(reference).expect("resoudre");
    assert_eq!(
        r.integrite(),
        IntegriteTentative::Integrale,
        "{nom} : intégrité"
    );
    assert_eq!(r.nb_effets(), ecr.len(), "{nom} : nombre d'effets");
    for (i, (cle, valeur)) in ecr.iter().enumerate() {
        let e = r.effet(i);
        assert_eq!(e.cle(), *cle, "{nom} : ordre des clés");
        assert_eq!(e.etat(), ResolutionEffet::Engage, "{nom} : {cle} engagé");
        assert_eq!(
            e.estampille_courante(),
            Some((reference.auteur(), reference.horloge())),
            "{nom} : {cle} porte l'estampille de la référence"
        );
        assert_eq!(
            e.valeur_courante(),
            Some(valeur.clone()),
            "{nom} : valeur de {cle}"
        );
        assert_eq!(
            r.verdict_effet(i),
            VerdictEffet::EngageEtCourant,
            "{nom} : verdict {cle}"
        );
    }
}

/// Aucun effet engagé : `Indeterminee`, jamais `Partielle`.
fn verifier_indetermine(store: &SubstrateStore, reference: &ReferenceTentative, nom: &str) {
    let r = store.resoudre_reference(reference).expect("resoudre");
    assert_eq!(
        r.integrite(),
        IntegriteTentative::Indeterminee,
        "{nom} : intégrité"
    );
    for i in 0..r.nb_effets() {
        assert_eq!(
            r.effet(i).etat(),
            ResolutionEffet::Indetermine,
            "{nom} : effet {i}"
        );
    }
}

// ---------------------------------------------------------------------------
// T1 — invisible et Indetermine avant inscription
// ---------------------------------------------------------------------------

#[test]
fn t1_invisible_et_indetermine_avant_inscription() {
    let td = tempfile::tempdir().unwrap();
    let store = SubstrateStore::create(td.path().join("base")).unwrap();
    let avant = store.node_ids().len();
    let ecr = ecritures();

    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecr, ModePublication::Strict)
        .expect("preparer");
    let cible = prep.cible();
    let rf = prep.reference_tentative();

    assert_eq!(rf.cible(), cible);
    assert_eq!(rf.domaine(), store.domaine_id());
    assert_eq!((rf.auteur(), rf.horloge()), prep.estampille_effet());
    let cles: Vec<&str> = ecr.iter().map(|(c, _)| *c).collect();
    assert_eq!(
        rf.effets().iter().map(String::as_str).collect::<Vec<_>>(),
        cles
    );
    assert_eq!(ReferenceTentative::from_bytes(&rf.to_bytes()).unwrap(), rf);

    // Invisible : ni get_node, ni énumération, ni compte.
    assert!(
        store.get_node(cible).is_none(),
        "get_node voit la cible avant inscription"
    );
    assert!(!store.node_ids().contains(&cible));
    assert_eq!(store.node_ids().len(), avant);

    // Indeterminé : aucun effet n'est atteignable, et l'état courant dit « nœud absent ».
    let r = store.resoudre_reference(&rf).unwrap();
    assert_eq!(r.integrite(), IntegriteTentative::Indeterminee);
    for i in 0..r.nb_effets() {
        assert_eq!(r.effet(i).etat(), ResolutionEffet::Indetermine);
        assert!(matches!(
            r.effet(i).etat_courant(),
            EtatPropriete::RessourceInexistante
        ));
    }
    prep.abandonner().expect("abandonner");
}

// ---------------------------------------------------------------------------
// T2 — aucun verrou pendant le rendez-vous hôte (progression, pas durée)
// ---------------------------------------------------------------------------

#[test]
fn t2_aucun_verrou_pendant_le_rendez_vous_hote() {
    let td = tempfile::tempdir().unwrap();
    let store = Arc::new(SubstrateStore::create(td.path().join("base")).unwrap());
    let ecr = ecritures();
    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecr, ModePublication::Lww)
        .expect("preparer");
    let rf = prep.reference_tentative();
    let octets = rf.to_bytes();

    // « Journal hôte » : pendant que la préparation existe, un autre fil écrit
    // ailleurs, crée un nœud et résout la référence en vol. Un verrou tenu par la
    // préparation (nœud, zone de propriétés, domaine) bloquerait l'un d'eux. Le
    // délai ne MESURE rien : c'est la borne d'échec d'une progression attendue.
    let (tx, rx) = std::sync::mpsc::channel();
    let s2 = Arc::clone(&store);
    let rf2 = rf.clone();
    std::thread::spawn(move || {
        let autre = s2.create_node(&["Autre"]);
        s2.set_node_property(autre, "k", Value::Int64(1));
        let r = s2.resoudre_reference(&rf2).expect("resoudre en vol");
        tx.send(r.integrite()).ok();
    });
    let integrite = rx
        .recv_timeout(Duration::from_secs(120))
        .expect("l'hôte n'a pas progressé : un verrou est tenu pendant le rendez-vous");
    assert_eq!(integrite, IntegriteTentative::Indeterminee);

    // L'hôte a écrit ses octets : on publie, la même référence se résout.
    let id = prep.publier().expect("publier");
    assert_eq!(id, rf.cible());
    verifier_integrale(
        &store,
        &ReferenceTentative::from_bytes(&octets).unwrap(),
        &ecr,
        "T2",
    );
}

// ---------------------------------------------------------------------------
// T3 — même référence après publication, flush, réouverture
// ---------------------------------------------------------------------------

#[test]
fn t3_meme_reference_apres_publication_flush_reouverture() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let store = SubstrateStore::create(&base).unwrap();
    let ecr = ecritures();
    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecr, ModePublication::Strict)
        .expect("preparer");
    let rf = prep.reference_tentative();
    let octets = rf.to_bytes();
    let cible = prep.cible();

    let id = prep.publier().expect("publier");
    assert_eq!(id, cible);
    assert_eq!(
        rf.to_bytes(),
        octets,
        "les octets de la référence ne changent pas"
    );
    let decodee = ReferenceTentative::from_bytes(&octets).unwrap();

    // Lecture ordinaire : label et valeurs.
    let noeud = store.get_node(cible).expect("vivant");
    assert!(noeud.labels.iter().any(|l| l.as_str() == LABEL));
    for (cle, valeur) in &ecr {
        assert_eq!(
            store.get_node_property(cible, &PropertyKey::new(*cle)),
            Some(valeur.clone()),
            "lecture ordinaire de {cle}"
        );
    }
    verifier_integrale(&store, &rf, &ecr, "après publication");
    verifier_integrale(&store, &decodee, &ecr, "décodée, après publication");

    store.flush().unwrap();
    verifier_integrale(&store, &decodee, &ecr, "après flush");
    store.close().unwrap();
    drop(store);

    let rouvert = SubstrateStore::open(&base).unwrap();
    assert_eq!(rouvert.domaine_id(), decodee.domaine());
    verifier_integrale(&rouvert, &decodee, &ecr, "après réouverture");
    assert!(rouvert.get_node(cible).is_some());
}

// ---------------------------------------------------------------------------
// T4 — abandon, réouverture, retry : aucun fait, aucun ancien OBRT réattribué
// ---------------------------------------------------------------------------

#[test]
fn t4_abandon_reouverture_retry_sans_reattribution() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let store = SubstrateStore::create(&base).unwrap();
    let ecr = ecritures();

    let prep_a = store
        .preparer_creation_anonyme(&[LABEL], &ecr, ModePublication::Strict)
        .expect("preparer A");
    let rf_a = prep_a.reference_tentative();
    let octets_a = rf_a.to_bytes();
    let cible_a = prep_a.cible();
    prep_a.abandonner().expect("abandonner A");

    // NodeDelete retire la déclaration : la borne de checkpoint est libre.
    store.flush().unwrap();
    assert_eq!(
        plus_ancienne_declaration_en_vol(&wal_de(&base), 0).unwrap(),
        None,
        "une déclaration abandonnée retient encore la borne de checkpoint"
    );
    // Vrai checkpoint (troncature du WAL) : il ne doit pas être différé.
    store
        .checkpoint()
        .expect("checkpoint après abandon : la borne doit être libre");
    store.close().unwrap();
    drop(store);

    let store = SubstrateStore::open(&base).unwrap();
    assert!(
        store.get_node(cible_a).is_none(),
        "l'abandon a laissé un fait vivant"
    );
    assert!(!store.node_ids().contains(&cible_a));
    let decodee_a = ReferenceTentative::from_bytes(&octets_a).unwrap();
    verifier_indetermine(&store, &decodee_a, "A après réouverture");

    // Retry : même contenu, nouvelle tentative.
    let prep_b = store
        .preparer_creation_anonyme(&[LABEL], &ecr, ModePublication::Strict)
        .expect("preparer B");
    let rf_b = prep_b.reference_tentative();
    assert_ne!(
        (rf_b.cible(), rf_b.horloge()),
        (rf_a.cible(), rf_a.horloge()),
        "la nouvelle tentative réutilise (cible, horloge) de l'ancienne"
    );
    prep_b.publier().expect("publier B");
    verifier_integrale(&store, &rf_b, &ecr, "B");
    // L'ancienne référence ne se résout sur AUCUNE publication ultérieure.
    verifier_indetermine(&store, &decodee_a, "A après publication de B");
}

// ---------------------------------------------------------------------------
// T5 — lecture seule, régime partagé, domaine forké, store étranger
// ---------------------------------------------------------------------------

#[test]
fn t5a_lecture_seule_refuse_sans_rien_ecrire() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let s = SubstrateStore::create(&base).unwrap();
    s.close().unwrap();
    drop(s);

    let ro = SubstrateStore::open_read_only(&base).unwrap();
    let (n, w) = (ro.node_ids().len(), taille(&wal_de(&base)));
    let e = ro
        .preparer_creation_anonyme(&[LABEL], &ecritures(), ModePublication::Strict)
        .expect_err("la lecture seule doit refuser");
    assert!(matches!(e, SubstrateError::LectureSeule { .. }), "{e:?}");
    assert_eq!((ro.node_ids().len(), taille(&wal_de(&base))), (n, w));
}

#[test]
fn t5b_regime_partage_refuse_avant_allocation() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let s = SubstrateStore::create(&base).unwrap();
    s.close().unwrap();
    drop(s);

    let partage = SubstrateStore::open_shared_write(&base).unwrap();
    let (n, w) = (partage.node_ids().len(), taille(&wal_de(&base)));
    let e = partage
        .preparer_creation_anonyme(&[LABEL], &ecritures(), ModePublication::Strict)
        .expect_err("le régime partagé doit être refusé");
    assert!(matches!(e, SubstrateError::Internal(_)), "{e:?}");
    assert_eq!((partage.node_ids().len(), taille(&wal_de(&base))), (n, w));
}

#[test]
fn t5c_domaine_forke_entre_preparation_et_publication() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let store = SubstrateStore::create(&base).unwrap();
    let ecr = ecritures();
    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecr, ModePublication::Strict)
        .expect("preparer");
    let rf = prep.reference_tentative();
    let cible = prep.cible();

    let nouveau = store.forker_domaine().unwrap();
    assert_ne!(nouveau, rf.domaine());
    let e = prep.publier().expect_err("le domaine a changé");
    assert!(
        matches!(
            e,
            EchecCreation::Certain(SubstrateError::DomaineForke { .. })
        ),
        "{e:?}"
    );
    // Refus CERTAIN : la préparation est abandonnée, rien n'est vivant.
    assert!(store.get_node(cible).is_none());
    store.flush().unwrap();
    assert_eq!(
        plus_ancienne_declaration_en_vol(&wal_de(&base), 0).unwrap(),
        None
    );
    // L'ancienne référence porte un autre domaine : indéterminée sans lecture.
    verifier_indetermine(&store, &rf, "ancienne référence sous le nouveau domaine");
}

#[test]
fn t5d_store_etranger_ne_resout_rien() {
    let td = tempfile::tempdir().unwrap();
    let x = SubstrateStore::create(td.path().join("x")).unwrap();
    let y = SubstrateStore::create(td.path().join("y")).unwrap();
    let ecr = ecritures();
    let prep = x
        .preparer_creation_anonyme(&[LABEL], &ecr, ModePublication::Strict)
        .expect("preparer");
    let rf = prep.reference_tentative();
    prep.publier().expect("publier");
    verifier_integrale(&x, &rf, &ecr, "store d'origine");

    assert_ne!(
        x.domaine_id(),
        y.domaine_id(),
        "précondition : deux domaines distincts"
    );
    verifier_indetermine(&y, &rf, "store étranger");
}

// ---------------------------------------------------------------------------
// T7 — refus de validation AVANT allocation
// ---------------------------------------------------------------------------

#[test]
fn t7_refus_de_validation_avant_toute_ecriture() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let store = SubstrateStore::create(&base).unwrap();
    store.flush().unwrap();
    let (n, w) = (store.node_ids().len(), taille(&wal_de(&base)));

    let vecteur = vec![("v", Value::Vector(vec![1.0f32, 2.0].into()))];
    let repete = vec![("a", Value::Int64(1)), ("a", Value::Int64(2))];
    let vide: Vec<(&str, Value)> = Vec::new();
    for (nom, ecr) in [
        ("vecteur", vecteur),
        ("clé répétée", repete),
        ("vide", vide),
    ] {
        let e = store
            .preparer_creation_anonyme(&[LABEL], &ecr, ModePublication::Strict)
            .expect_err(nom);
        assert!(matches!(e, SubstrateError::Internal(_)), "{nom} : {e:?}");
    }
    // Pas de `flush` ici : il peut appender un marqueur de commit et fausser la
    // comparaison. Les appends atteignent le fichier sans lui.
    assert_eq!(
        (store.node_ids().len(), taille(&wal_de(&base))),
        (n, w),
        "un refus de validation a écrit ou alloué"
    );
}

// ---------------------------------------------------------------------------
// T8 — Drop d'une préparation armée : abandon au mieux, sans panique
// ---------------------------------------------------------------------------

#[test]
fn t8_drop_abandonne_au_mieux() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let store = SubstrateStore::create(&base).unwrap();
    let n = store.node_ids().len();
    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecritures(), ModePublication::Strict)
        .expect("preparer");
    let rf = prep.reference_tentative();
    let cible = prep.cible();
    drop(prep);

    store.flush().unwrap();
    assert!(store.get_node(cible).is_none());
    assert_eq!(store.node_ids().len(), n);
    assert_eq!(
        plus_ancienne_declaration_en_vol(&wal_de(&base), 0).unwrap(),
        None
    );
    verifier_indetermine(&store, &rf, "après Drop");
}

// ---------------------------------------------------------------------------
// T6 — préfixes de WAL du NOUVEAU chemin (simulation, voir l'en-tête)
// ---------------------------------------------------------------------------

struct Frame {
    off: u64,
    len: usize,
    payload: WalPayload,
}

/// Une erreur de décodage fait ÉCHOUER la fixture ; le journal doit se décoder
/// jusqu'au dernier octet.
fn frames(wal: &Path) -> Vec<Frame> {
    let taille_wal = taille(wal);
    let r = WalReader::open(wal).expect("WalReader::open");
    let mut v: Vec<Frame> = Vec::new();
    for item in r.iter_from(0) {
        match item {
            Ok((rec, off, len)) => v.push(Frame {
                off,
                len,
                payload: rec.payload,
            }),
            Err(e) => panic!("décodage WAL impossible après {} frame(s) : {e:?}", v.len()),
        }
    }
    let consomme = v.last().map_or(0, |f| f.off + f.len as u64);
    assert_eq!(
        consomme, taille_wal,
        "queue illisible : la fixture ne prouve rien"
    );
    v
}

struct Fixture {
    base: PathBuf,
    slot: u32,
    octets: Vec<u8>,
    off_decl: u64,
    tx: u64,
    off_tete: u64,
    off_commit: u64,
    off_update: u64,
    fin: u64,
}

fn construire(td: &Path) -> Fixture {
    let base = td.join("base");
    let store = SubstrateStore::create(&base).unwrap();
    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecritures(), ModePublication::Strict)
        .expect("preparer");
    let rf = prep.reference_tentative();
    let slot = u32::try_from(prep.cible().0).unwrap();
    prep.publier().expect("publier");
    drop(store); // Drop n'écrit rien : modèle du harnais community_crash_safety.

    let wal = wal_de(&base);
    let fs = frames(&wal);
    let i = fs
        .iter()
        .position(|f| matches!(&f.payload, WalPayload::TxNoeudEnAttente { node_id, .. } if *node_id == slot))
        .expect("déclaration du slot");
    let WalPayload::TxNoeudEnAttente { tx, .. } = fs[i].payload else {
        unreachable!()
    };
    assert!(
        matches!(fs.get(i + 1).map(|f| &f.payload), Some(WalPayload::NodeInsertV3 { node_id, .. }) if *node_id == slot),
        "déclaration non suivie de NodeInsertV3"
    );
    let h = fs
        .iter()
        .enumerate()
        .skip(i + 2)
        .find(|(_, f)| matches!(&f.payload, WalPayload::NodePropHeadUpdate { node_id, first_prop_off } if *node_id == slot && *first_prop_off != 0))
        .map(|(h, _)| h)
        .expect("NodePropHeadUpdate du slot");
    let c = fs
        .iter()
        .enumerate()
        .skip(h + 1)
        .find(|(_, f)| matches!(&f.payload, WalPayload::TxCommit { tx: t } if *t == tx))
        .map(|(c, _)| c)
        .expect("TxCommit du même tx APRÈS la tête");
    assert!(
        matches!(fs.get(c + 1).map(|f| &f.payload), Some(WalPayload::NodeUpdateV3 { node_id, .. }) if *node_id == slot),
        "TxCommit non immédiatement suivi de NodeUpdateV3"
    );
    assert!(i < h && h < c, "ordre WAL : déclaration < tête < commit");
    Fixture {
        base,
        slot,
        octets: rf.to_bytes(),
        off_decl: fs[i].off,
        tx,
        off_tete: fs[h].off,
        off_commit: fs[c].off,
        off_update: fs[c + 1].off,
        fin: taille(&wal),
    }
}

fn copier(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for e in std::fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        if e.path().is_file() {
            std::fs::copy(e.path(), dst.join(e.file_name())).unwrap();
        }
    }
}

fn alloue_sur_disque(base: &Path, slot: u32) -> bool {
    let sub = SubstrateFile::open(base).expect("SubstrateFile::open");
    let nz = sub.open_zone(Zone::Nodes).expect("open_zone Nodes");
    let s = nz.as_slice();
    let debut = slot as usize * NodeRecord::SIZE;
    if s.len() < debut + NodeRecord::SIZE {
        return false;
    }
    let rec: &NodeRecord = bytemuck::from_bytes(&s[debut..debut + NodeRecord::SIZE]);
    rec.flags & ALLOCATED != 0
}

#[derive(Clone, Copy, Debug)]
enum Prefixe {
    AvantTete,
    AvantCommit,
    CommitSeul,
    Complet,
}

/// Prépare le répertoire du cas, vérifie ses préconditions, rend le chemin.
fn preparer_cas(f: &Fixture, td: &Path, p: Prefixe, effacee: bool) -> PathBuf {
    let nom = format!("{p:?}-{}", if effacee { "effacee" } else { "intacte" });
    let d = td.join(&nom);
    copier(&f.base, &d);
    let wal = wal_de(&d);
    let (coupe, decl_en_vol) = match p {
        Prefixe::AvantTete => (Some(f.off_tete), true),
        Prefixe::AvantCommit => (Some(f.off_commit), true),
        Prefixe::CommitSeul => (Some(f.off_update), false),
        Prefixe::Complet => (None, false),
    };
    if let Some(l) = coupe {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&wal)
            .unwrap()
            .set_len(l)
            .unwrap();
    }
    if effacee {
        std::fs::write(d.join(Zone::Nodes.filename()), []).unwrap();
    }
    assert_eq!(
        taille(&wal),
        coupe.unwrap_or(f.fin),
        "{nom} : taille du journal"
    );
    let fs = frames(&wal);
    assert!(
        !fs.iter()
            .any(|x| matches!(x.payload, WalPayload::Checkpoint { .. })),
        "{nom} : un Checkpoint rend la troncature artificielle"
    );
    // Précondition du préfixe (scanner à 0), PAS la borne effective de réouverture.
    let attendue = decl_en_vol.then_some(DeclarationEnVol {
        offset: f.off_decl,
        tx: f.tx,
    });
    assert_eq!(
        plus_ancienne_declaration_en_vol(&wal, 0).unwrap(),
        attendue,
        "{nom} : déclaration en vol"
    );
    assert_eq!(
        alloue_sur_disque(&d, f.slot),
        !effacee,
        "{nom} : état de la zone des nœuds"
    );
    d
}

/// Réouvre et observe ; n'affirme que des invariants. Rend « vivant ».
fn observer(dir: &Path, f: &Fixture, nom: &str) -> bool {
    let store = SubstrateStore::open(dir).expect("open");
    let cible = NodeId(u64::from(f.slot));
    let vivant = store.get_node(cible).is_some();
    let rf = ReferenceTentative::from_bytes(&f.octets).unwrap();
    if vivant {
        // Un nœud vivant est COMPLET : toutes valeurs, toutes estampilles.
        verifier_integrale(&store, &rf, &ecritures(), nom);
        assert!(
            store
                .get_node(cible)
                .unwrap()
                .labels
                .iter()
                .any(|l| l.as_str() == LABEL)
        );
    } else {
        verifier_indetermine(&store, &rf, nom);
    }
    println!("{nom} vivant={vivant}");
    vivant
}

fn parcourir(p: Prefixe, exiger: Option<bool>) {
    let td = tempfile::tempdir().unwrap();
    let f = construire(td.path());
    for effacee in [false, true] {
        let d = preparer_cas(&f, td.path(), p, effacee);
        let nom = format!(
            "{p:?}/{}",
            if effacee {
                "zone effacée"
            } else {
                "zone intacte"
            }
        );
        let vivant = observer(&d, &f, &nom);
        if let Some(attendu) = exiger {
            assert_eq!(vivant, attendu, "{nom}");
        }
    }
}

#[test]
fn t6a_prefixe_avant_la_tete_ecarte_la_naissance() {
    parcourir(Prefixe::AvantTete, Some(false));
}

#[test]
fn t6b_prefixe_avant_commit_ecarte_la_naissance() {
    parcourir(Prefixe::AvantCommit, Some(false));
}

#[test]
fn t6c_commit_seul_ne_rend_jamais_un_noeud_nu() {
    // Lecture du rejeu (replay.rs, `transactions_en_vol` + NodeInsertV3) : `TxCommit`
    // retire la déclaration des transactions en vol, donc rien n'est écarté, et le
    // `NodeInsertV3` rejoué repose `ALLOCATED`. Sur le chemin exclusif, un préfixe qui
    // porte `TxCommit` rend donc la naissance VIVANTE, zone des nœuds intacte comme
    // effacée. L'intégrité (valeurs, estampilles, référence authentique) est vérifiée
    // dans `observer`.
    parcourir(Prefixe::CommitSeul, Some(true));
}

#[test]
fn t6d_journal_complet_rend_la_naissance_vivante() {
    parcourir(Prefixe::Complet, Some(true));
}

// ---------------------------------------------------------------------------
// T5e — domaine ÉPHÉMÈRE : refusé avant toute allocation
// ---------------------------------------------------------------------------

#[test]
fn t5e_domaine_ephemere_refuse_avant_allocation() {
    // Store en mémoire : identité régénérée à chaque ouverture.
    let ram = SubstrateStore::open_memory().unwrap();
    assert!(
        ram.domaine_est_ephemere(),
        "précondition : la RAM est éphémère"
    );
    let n = ram.node_ids().len();
    let e = ram
        .preparer_creation_anonyme(&[LABEL], &ecritures(), ModePublication::Strict)
        .expect_err("la RAM doit être refusée");
    assert!(matches!(e, SubstrateError::Internal(_)), "{e:?}");
    assert_eq!(ram.node_ids().len(), n);

    // Base héritée : `domaine.id` absent, l'ouverture n'invente pas d'identité durable.
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let s = SubstrateStore::create(&base).unwrap();
    s.close().unwrap();
    drop(s);
    // Base HÉRITÉE au sens du protocole TROIS FICHIERS : `domaine.id` ET
    // `domaine.init` absents. Retirer le seul `domaine.id` produit l'état
    // « identité perdue » que `decider` refuse (`(None, Some(_))`), et `open` a
    // raison de le refuser : le marqueur atteste l'initialisation. Une base
    // héritée n'a AUCUN des deux fichiers.
    std::fs::remove_file(base.join(obrain_substrate::FICHIER_DOMAINE_ID))
        .expect("domaine.id présent après create");
    std::fs::remove_file(base.join(obrain_substrate::FICHIER_DOMAINE_INIT))
        .expect("domaine.init présent après create");
    let legacy = SubstrateStore::open(&base).unwrap();
    assert!(
        legacy.domaine_est_ephemere(),
        "précondition : base sans domaine.id"
    );
    let (n, w) = (legacy.node_ids().len(), taille(&wal_de(&base)));
    let e = legacy
        .preparer_creation_anonyme(&[LABEL], &ecritures(), ModePublication::Strict)
        .expect_err("la base héritée doit être refusée");
    assert!(matches!(e, SubstrateError::Internal(_)), "{e:?}");
    assert_eq!(
        (legacy.node_ids().len(), taille(&wal_de(&base))),
        (n, w),
        "un refus de domaine a écrit ou alloué"
    );
}

// ---------------------------------------------------------------------------
// T9 — un observateur résout l'OBRT authentique PENDANT son callback
// ---------------------------------------------------------------------------

struct Obs {
    store: OnceLock<Arc<SubstrateStore>>,
    reference: OnceLock<ReferenceTentative>,
    journal: Mutex<Vec<(String, IntegriteTentative, bool)>>,
}

impl Obs {
    fn noter(&self, nom: String) {
        let s = self.store.get().expect("store");
        let rf = self.reference.get().expect("référence");
        // Reprend le verrou de nœud (non réentrant) : bloque si l'appelant le tient.
        let r = s
            .resoudre_reference(rf)
            .expect("résolution dans le callback");
        let ecr = ecritures();
        let complet = r.nb_effets() == ecr.len()
            && ecr.iter().enumerate().all(|(i, (cle, valeur))| {
                let e = r.effet(i);
                e.cle() == *cle
                    && e.etat() == ResolutionEffet::Engage
                    && e.valeur_courante() == Some(valeur.clone())
                    && e.estampille_courante() == Some((rf.auteur(), rf.horloge()))
            });
        self.journal
            .lock()
            .unwrap()
            .push((nom, r.integrite(), complet));
    }
}

impl StoreMutationObserver for Obs {
    fn node_created(&self, _id: NodeId, _epoch: u64) {
        self.noter("node_created".to_string());
    }

    fn edge_created(&self, _id: EdgeId, _src: NodeId, _dst: NodeId, _epoch: u64) {}

    fn node_property_set(&self, _id: NodeId, key: &str) {
        self.noter(format!("node_property_set:{key}"));
    }
}

#[test]
fn t9_observateur_resout_l_obrt_authentique_dans_son_callback() {
    let td = tempfile::tempdir().unwrap();
    let store = Arc::new(SubstrateStore::create(td.path().join("base")).unwrap());
    let ecr = ecritures();
    let obs = Arc::new(Obs {
        store: OnceLock::new(),
        reference: OnceLock::new(),
        journal: Mutex::new(Vec::new()),
    });
    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecr, ModePublication::Strict)
        .expect("preparer");
    let rf = prep.reference_tentative();
    obs.store.set(Arc::clone(&store)).ok();
    obs.reference.set(rf.clone()).ok();
    store.add_mutation_observer(Arc::clone(&obs) as Arc<dyn StoreMutationObserver>);

    // Garde-fou : un interblocage ferait pendre le test. Seul le DÉLAI d'échec est
    // borné ; la réussite est déterminée par la progression, pas par la durée.
    let (fin, attente) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if let Err(RecvTimeoutError::Timeout) = attente.recv_timeout(Duration::from_secs(120)) {
            eprintln!(
                "INTERBLOCAGE : publier() n'a pas rendu la main (gardes tenues pendant un callback)"
            );
            std::process::abort();
        }
    });
    let id = prep.publier().expect("publier");
    fin.send(()).ok();

    assert_eq!(id, rf.cible());
    let j = obs.journal.lock().unwrap();
    println!("journal des callbacks : {j:?}");
    assert_eq!(
        j.len(),
        1 + ecr.len(),
        "un node_created puis un node_property_set par clé"
    );
    assert_eq!(j[0].0, "node_created", "node_created d'abord");
    for ((nom, _, _), (cle, _)) in j.iter().skip(1).zip(&ecr) {
        assert_eq!(nom, &format!("node_property_set:{cle}"));
    }
    for (nom, integrite, complet) in j.iter() {
        assert_eq!(*integrite, IntegriteTentative::Integrale, "{nom}");
        assert!(
            *complet,
            "{nom} : valeurs et estampilles complètes dans le callback"
        );
    }
}

// ---------------------------------------------------------------------------
// T10 — index CHAUFFÉS : la nouvelle cible est trouvée sans réouverture
//
// Ce témoin vérifie le comportement observable. Que les index ordonné et de
// trigrammes soient réellement CHAUFFÉS, fiables et SERVIS (et non contournés par
// un balayage) est affirmé par le témoin unitaire du module, qui lit leurs champs
// privés : `t10_index_chauffes_fiables_nourris_et_utilises`.
// ---------------------------------------------------------------------------

fn trie(mut v: Vec<NodeId>) -> Vec<u64> {
    v.sort_by_key(|n| n.0);
    v.into_iter().map(|n| n.0).collect()
}

#[test]
fn t10_index_chauffes_retrouvent_la_nouvelle_cible_sans_reouverture() {
    let td = tempfile::tempdir().unwrap();
    let store = SubstrateStore::create(td.path().join("base")).unwrap();
    store.declarer_index_ordonne("i");
    let ancien = store.create_node(&["Old"]);
    store.set_node_property(ancien, "i", Value::Int64(1));
    store.set_node_property(ancien, "s", Value::String("bonjour ancien".into()));

    let plage = |s: &SubstrateStore| {
        s.find_nodes_in_range(
            "i",
            Some(&Value::Int64(0)),
            Some(&Value::Int64(100)),
            true,
            true,
        )
    };
    // Chauffer les trois index avec l'ancien nœud.
    assert_eq!(trie(plage(&store)), vec![ancien.0]);
    assert_eq!(
        trie(store.find_nodes_by_property("i", &Value::Int64(1))),
        vec![ancien.0]
    );
    // Les trigrammes se construisent à la DEUXIÈME demande (`trigrammes_des_la` = 2) :
    // la première balaie et rend `None` PAR CONSTRUCTION. Deux requêtes chauffent, et
    // l'on EXIGE alors la réponse de l'index et son contenu exact.
    let _balayage = store.find_nodes_by_property_contains("s", "bonjour");
    let chaud = store
        .find_nodes_by_property_contains("s", "bonjour")
        .expect("la 2e requête doit être servie par l'index de trigrammes");
    assert_eq!(trie(chaud), vec![ancien.0]);

    let ecr = ecritures();
    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecr, ModePublication::Strict)
        .expect("preparer");
    let cible = prep.cible();
    prep.publier().expect("publier");

    // SANS réouverture : l'écriture privée a contourné le chemin d'append normal.
    assert_eq!(
        trie(plage(&store)),
        trie(vec![ancien, cible]),
        "index ordonné : la nouvelle cible manque"
    );
    assert_eq!(
        trie(store.find_nodes_by_property("i", &Value::Int64(42))),
        vec![cible.0],
        "index d'égalité : la nouvelle cible manque"
    );
    let apres = store
        .find_nodes_by_property_contains("s", "bonjour")
        .expect("l'index de trigrammes doit toujours répondre");
    assert_eq!(
        trie(apres),
        trie(vec![ancien, cible]),
        "index de trigrammes : la nouvelle cible manque"
    );
}

// ---------------------------------------------------------------------------
// T11 — le remap est REFUSÉ tant qu'une préparation est en vol, puis aboutit
// ---------------------------------------------------------------------------

/// 20 nœuds vivants, chacun portant `n = i`.
fn vingt_noeuds(store: &SubstrateStore) {
    for i in 0..20_i64 {
        let n = store.create_node(&["L"]);
        store.set_node_property(n, "n", Value::Int64(i));
    }
}

fn valeurs_vivantes(store: &SubstrateStore) -> Vec<i64> {
    let mut v: Vec<i64> = store
        .nodes_by_label("L")
        .iter()
        .map(
            |n| match store.get_node_property(*n, &PropertyKey::new("n")) {
                Some(Value::Int64(x)) => x,
                autre => panic!("propriété n illisible : {autre:?}"),
            },
        )
        .collect();
    v.sort_unstable();
    v
}

fn a_node_delete(base: &Path) -> bool {
    frames(&wal_de(base))
        .iter()
        .any(|f| matches!(f.payload, WalPayload::NodeDelete { .. }))
}

/// Le remap est refusé POUR LA BONNE RAISON : une transaction en vol.
fn remap_refuse(store: &SubstrateStore) {
    let e = store
        .repermuter_par_hilbert(6, 32)
        .expect_err("le remap doit être refusé : une préparation est en vol");
    let m = e.to_string();
    assert!(m.contains("REFUSÉE") && m.contains("en vol"), "{m}");
}

#[test]
fn t11a_remap_refuse_en_vol_puis_aboutit_apres_abandon() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let store = SubstrateStore::create(&base).unwrap();
    vingt_noeuds(&store);
    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecritures(), ModePublication::Strict)
        .expect("preparer");

    remap_refuse(&store);
    assert_eq!(
        valeurs_vivantes(&store),
        (0..20).collect::<Vec<_>>(),
        "après le refus"
    );
    assert!(!a_node_delete(&base), "le refus a écrit un NodeDelete");

    prep.abandonner().expect("abandonner");
    store.flush().unwrap();
    assert_eq!(
        plus_ancienne_declaration_en_vol(&wal_de(&base), 0).unwrap(),
        None,
        "la déclaration abandonnée retient encore la fenêtre"
    );
    store
        .repermuter_par_hilbert(6, 32)
        .expect("le remap doit aboutir après l'abandon");
    assert_eq!(
        valeurs_vivantes(&store),
        (0..20).collect::<Vec<_>>(),
        "après le remap"
    );
    assert!(store.nodes_by_label(LABEL).is_empty());
    store
        .checkpoint()
        .expect("checkpoint réellement libéré après l'abandon");
}

#[test]
fn t11b_remap_force_un_deplacement_et_l_ancien_obrt_ne_se_resout_pas_ailleurs() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let store = SubstrateStore::create(&base).unwrap();
    // 20 nœuds dont les 10 premiers sont SUPPRIMÉS : le remap repousse les slots
    // tombstonés en queue, donc les survivants et la naissance publiée reculent.
    let ids: Vec<NodeId> = (0..20_i64)
        .map(|i| {
            let n = store.create_node(&["L"]);
            store.set_node_property(n, "n", Value::Int64(i));
            n
        })
        .collect();
    for n in &ids[..10] {
        assert!(store.delete_node(*n), "suppression de la fixture");
    }
    let ecr = ecritures();
    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecr, ModePublication::Strict)
        .expect("preparer");
    let rf = prep.reference_tentative();
    let ancien_slot = prep.cible();

    remap_refuse(&store);
    assert_eq!(
        valeurs_vivantes(&store),
        (10..20).collect::<Vec<_>>(),
        "après le refus"
    );

    prep.publier().expect("publier");
    verifier_integrale(&store, &rf, &ecr, "avant le remap");
    store
        .repermuter_par_hilbert(6, 32)
        .expect("le remap doit aboutir après la publication");

    assert_eq!(
        valeurs_vivantes(&store),
        (10..20).collect::<Vec<_>>(),
        "nœuds existants"
    );
    let publies = store.nodes_by_label(LABEL);
    assert_eq!(
        publies.len(),
        1,
        "la naissance publiée a disparu ou s'est dupliquée"
    );
    let nouveau_slot = publies[0];
    for (cle, valeur) in &ecr {
        assert_eq!(
            store.get_node_property(nouveau_slot, &PropertyKey::new(*cle)),
            Some(valeur.clone()),
            "la valeur de {cle} n'a pas survécu au remap"
        );
    }

    // Le déplacement est FORCÉ puis CONSTATÉ : sans lui, ce témoin ne prouverait rien.
    assert_ne!(
        nouveau_slot, ancien_slot,
        "la fixture n'a pas déplacé la naissance publiée : le témoin est vide"
    );
    println!("DEPLACEMENT slot {} -> {}", ancien_slot.0, nouveau_slot.0);

    // L'ancien OBRT est lu SANS translation : il désigne l'ancien slot, et ne se
    // résout sur AUCUN autre nœud (l'estampille est introuvable ailleurs).
    let r = store.resoudre_reference(&rf).expect("resoudre");
    assert_eq!(
        r.cible(),
        ancien_slot,
        "la référence ne doit pas être translatée"
    );
    assert_eq!(r.integrite(), IntegriteTentative::Indeterminee);
    for i in 0..r.nb_effets() {
        assert_eq!(
            r.effet(i).etat(),
            ResolutionEffet::Indetermine,
            "effet {i} : l'ancien OBRT s'est résolu sur un autre nœud"
        );
    }
    store
        .checkpoint()
        .expect("checkpoint réellement libéré après la publication");
}

// ---------------------------------------------------------------------------
// T14 — une permutation publiée par le writer HORS `repermuter_par_hilbert`
// ---------------------------------------------------------------------------
//
// `repermuter_par_hilbert` refuse tant qu'une préparation est en vol (T11). La garde
// de `publier` couvre le cas que ce refus ne couvre pas : un remap publié par le
// writer lui-même (`bulk_sort_by_hilbert`, API publique du writer) entre la
// préparation et la publication. L'identité du slot n'est alors plus établie :
// la publication est REFUSÉE AVANT toute écriture de tête, et rien n'est publié.

/// 20 nœuds dont les 10 premiers sont supprimés : un remap déplace des slots.
fn vingt_noeuds_dont_dix_supprimes(store: &SubstrateStore) {
    let ids: Vec<NodeId> = (0..20_i64)
        .map(|i| {
            let n = store.create_node(&["L"]);
            store.set_node_property(n, "n", Value::Int64(i));
            n
        })
        .collect();
    for n in &ids[..10] {
        assert!(store.delete_node(*n), "suppression de la fixture");
    }
}

/// Publie une permutation par le WRITER, en contournant les gardes du store.
///
/// Le writer exige une fenêtre de rejeu vide (« flush AVANT »). Un agencement déjà trié
/// n'installe aucun nouveau remap : l'appelant doit donc avoir créé du mouvement
/// (nœuds ajoutés puis supprimés) entre deux permutations.
fn permuter_par_le_writer(store: &SubstrateStore) {
    store.flush().expect("flush avant la permutation du writer");
    // Un agencement marqué trié rend `bulk_sort_by_hilbert` idempotent (retour sans
    // remap) : on force la reprise du tri pour que le témoin soit discriminant.
    store.invalidate_layout_flag();
    store
        .writer()
        .bulk_sort_by_hilbert(store.slot_high_water(), store.edge_slot_high_water(), 6, 32)
        .expect("la permutation du writer doit aboutir pour que le témoin soit discriminant");
    store.flush().expect("flush après la permutation du writer");
}

/// Ajoute des nœuds puis en supprime la moitié : le prochain remap déplace des slots.
fn remuer_les_slots(store: &SubstrateStore) {
    let ids: Vec<NodeId> = (0..20_i64)
        .map(|i| {
            let n = store.create_node(&["L"]);
            store.set_node_property(n, "n", Value::Int64(100 + i));
            n
        })
        .collect();
    for n in ids.iter().step_by(2) {
        assert!(store.delete_node(*n), "suppression de la fixture");
    }
}

/// La publication est refusée (échec CERTAIN), pour la bonne raison, sans publier.
fn publication_refusee_apres_permutation(prep: obrain_substrate::store::CreationPreparee<'_>) {
    let echec = prep
        .publier()
        .expect_err("la publication doit être refusée après une permutation du writer");
    assert!(
        !echec.est_incertain(),
        "aucun TxCommit n'a été tenté : l'échec est certain : {echec:?}"
    );
    let message = echec.erreur().to_string();
    assert!(
        message.contains("permutation de slots"),
        "refus pour une autre raison : {message}"
    );
}

#[test]
fn t14a_permutation_du_writer_sans_remap_anterieur_refuse_la_publication() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let store = SubstrateStore::create(&base).unwrap();
    vingt_noeuds_dont_dix_supprimes(&store);
    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecritures(), ModePublication::Strict)
        .expect("preparer");

    // Aucune permutation n'existait à la préparation : elle capture `None`, et le
    // writer en publie une (`Some`) avant la publication.
    permuter_par_le_writer(&store);
    publication_refusee_apres_permutation(prep);

    assert!(
        store.nodes_by_label(LABEL).is_empty(),
        "une naissance refusée ne doit pas être visible"
    );
}

#[test]
fn t14b_permutation_du_writer_apres_un_remap_anterieur_refuse_la_publication() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let store = SubstrateStore::create(&base).unwrap();
    vingt_noeuds_dont_dix_supprimes(&store);
    // Un remap PAR L'API existe déjà à la préparation : elle capture `Some`.
    store
        .repermuter_par_hilbert(6, 32)
        .expect("remap préalable, sans préparation en vol");
    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecritures(), ModePublication::Strict)
        .expect("preparer");

    // Une AUTRE permutation (autre `Arc`) est publiée par le writer, après du mouvement.
    remuer_les_slots(&store);
    permuter_par_le_writer(&store);
    publication_refusee_apres_permutation(prep);

    assert!(store.nodes_by_label(LABEL).is_empty());
}

#[test]
fn t14c_remap_anterieur_inchange_la_publication_aboutit() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let store = SubstrateStore::create(&base).unwrap();
    vingt_noeuds_dont_dix_supprimes(&store);
    store
        .repermuter_par_hilbert(6, 32)
        .expect("remap préalable, sans préparation en vol");
    let ecr = ecritures();
    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecr, ModePublication::Strict)
        .expect("preparer");
    let rf = prep.reference_tentative();

    // Même permutation à la publication qu'à la préparation (même `Arc`) : rien à refuser.
    prep.publier().expect("publier");
    verifier_integrale(&store, &rf, &ecr, "après un remap antérieur inchangé");
    assert_eq!(store.nodes_by_label(LABEL).len(), 1);
}

// ---------------------------------------------------------------------------
// T15 — accesseurs, abandon refusé, domaine persistant absent, poignée partagée
// ---------------------------------------------------------------------------

#[test]
fn t15a_debug_et_mode_de_la_preparation() {
    let td = tempfile::tempdir().unwrap();
    let store = SubstrateStore::create(td.path().join("base")).unwrap();
    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecritures(), ModePublication::Lww)
        .expect("preparer");
    assert_eq!(
        prep.mode(),
        ModePublication::Lww,
        "le mode est conservé tel quel"
    );
    let texte = format!("{prep:?}");
    assert!(
        texte.contains("CreationPreparee") && texte.contains("slot"),
        "{texte}"
    );
    prep.abandonner().expect("abandonner");
}

#[test]
fn t15b_abandon_apres_une_permutation_du_writer_est_refuse() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let store = SubstrateStore::create(&base).unwrap();
    vingt_noeuds_dont_dix_supprimes(&store);
    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecritures(), ModePublication::Strict)
        .expect("preparer");

    permuter_par_le_writer(&store);
    // L'identité du slot n'est plus établie : l'abandon REFUSE de toucher au slot.
    let erreur = prep
        .abandonner()
        .expect_err("l'abandon doit être refusé après une permutation du writer");
    assert!(
        erreur.to_string().contains("permutation de slots"),
        "refus pour une autre raison : {erreur}"
    );
    assert!(store.nodes_by_label(LABEL).is_empty());
}

#[test]
fn t15c_domaine_persistant_absent_refuse_la_publication() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let store = SubstrateStore::create(&base).unwrap();
    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecritures(), ModePublication::Strict)
        .expect("preparer");

    // Le domaine persistant disparaît APRÈS la préparation : aucun repli sur le cache.
    std::fs::remove_file(base.join("domaine.id")).expect("domaine.id existe après create");
    let echec = prep
        .publier()
        .expect_err("sans domaine persistant la publication doit être refusée");
    assert!(!echec.est_incertain(), "aucun TxCommit tenté : {echec:?}");
    let message = echec.erreur().to_string();
    assert!(
        message.contains("domaine persistant absent"),
        "refus pour une autre raison : {message}"
    );
    assert!(store.nodes_by_label(LABEL).is_empty());
}

#[test]
fn t15d_une_poignee_partagee_ne_rejoint_pas_une_poignee_exclusive_du_processus() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let _exclusive = SubstrateStore::create(&base).unwrap();
    let erreur = SubstrateStore::open_shared_write(&base)
        .err()
        .expect("une poignée partagée ne peut pas rejoindre l'exclusive de ce processus");
    assert!(
        erreur.to_string().contains("already open for writing"),
        "refus pour une autre raison : {erreur}"
    );
}

#[test]
fn t15e_drop_apres_une_permutation_du_writer_ne_panique_pas_et_ne_touche_a_rien() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let store = SubstrateStore::create(&base).unwrap();
    vingt_noeuds_dont_dix_supprimes(&store);
    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecritures(), ModePublication::Strict)
        .expect("preparer");

    permuter_par_le_writer(&store);
    // Le nettoyage au `Drop` est REFUSÉ (le slot n'est plus reconnu) : avertissement, jamais
    // une panique, et rien n'est touché.
    // Un abonné actif : sans lui, les champs de l'avertissement ne sont jamais évalués.
    let abonne = tracing_subscriber::fmt()
        .with_writer(std::io::sink)
        .finish();
    tracing::subscriber::with_default(abonne, || drop(prep));
    assert!(store.nodes_by_label(LABEL).is_empty());
}

// ---------------------------------------------------------------------------
// T12 — poignées multiples du MÊME répertoire dans ce processus
// ---------------------------------------------------------------------------

#[test]
fn t12a_deux_poignees_ecrivaines_refusent_la_preparation_proprement() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let a = SubstrateStore::create(&base).unwrap();
    // Sans préparation, une seconde ouverture écrivaine du même répertoire reste permise
    // (le pool de tmn le fait) : on ne casse pas les réouvertures ordinaires.
    let b = SubstrateStore::open(&base)
        .expect("une 2e ouverture écrivaine doit rester permise sans préparation");

    let (n, w) = (a.node_ids().len(), taille(&wal_de(&base)));
    for (nom, s) in [("a", &a), ("b", &b)] {
        let e = s
            .preparer_creation_anonyme(&[LABEL], &ecritures(), ModePublication::Strict)
            .expect_err("deux poignées écrivaines : la préparation doit être refusée");
        assert!(matches!(e, SubstrateError::Internal(_)), "{nom} : {e:?}");
        assert!(e.to_string().contains("poignée"), "{nom} : {e}");
    }
    assert_eq!(
        (a.node_ids().len(), taille(&wal_de(&base))),
        (n, w),
        "un refus de poignées a écrit ou alloué"
    );

    // Reprise : la seconde poignée disparue, la préparation redevient possible.
    b.close().unwrap();
    drop(b);
    let prep = a
        .preparer_creation_anonyme(&[LABEL], &ecritures(), ModePublication::Strict)
        .expect("une seule poignée : la préparation est admise");
    prep.abandonner().expect("abandonner");
}

#[test]
fn t12b_nouvelle_ouverture_ecrivaine_pendant_la_preparation_est_refusee() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let a = SubstrateStore::create(&base).unwrap();
    let ecr = ecritures();
    let prep = a
        .preparer_creation_anonyme(&[LABEL], &ecr, ModePublication::Strict)
        .expect("preparer");
    let (rf, cible) = (prep.reference_tentative(), prep.cible());
    let w = taille(&wal_de(&base));

    // La réouverture rejouerait la déclaration de la préparation : refusée AVANT.
    let e = SubstrateStore::open(&base)
        .err()
        .expect("une ouverture écrivaine pendant la préparation doit être refusée");
    assert!(
        matches!(&e, SubstrateError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock),
        "{e:?}"
    );
    assert!(e.to_string().contains("création préparée"), "{e}");
    assert_eq!(taille(&wal_de(&base)), w, "le refus a écrit dans le WAL");

    // La préparation n'a pas été perturbée par la tentative.
    prep.publier().expect("publier");
    verifier_integrale(&a, &rf, &ecr, "après le refus d'ouverture");

    // Reprise : la préparation terminée, l'ouverture écrivaine est de nouveau permise.
    let b = SubstrateStore::open(&base)
        .expect("après publier, une ouverture écrivaine doit être de nouveau permise");
    assert!(b.get_node(cible).is_some());
}

// ---------------------------------------------------------------------------
// T13 — observateur de mutations COMMISES (#452, `add_committed_mutation_observer`)
//
// Contrat lu dans `observer_mutation` : hors contexte de transaction (le cas de
// `publier`, qui ne pose aucun `ContexteObservation`), l'acheminement est
// DIRECT : la livraison est immédiate, sur le fil appelant, à l'appel de
// `notify_*`. Elle n'est donc ni différée ni journalisée dans un undo-log. Ce
// témoin ne prouve pas que `publier` ignore un contexte de transaction posé par
// un appelant : `publier` n'est pas appelé depuis un mutateur versionné.
//
// Il établit, par l'API publique et un observateur enregistré AVANT la
// préparation : (1) aucune observation pendant la préparation ni l'abandon ;
// (2) après `publier`, exactement `node_created` puis un `node_property_set` par
// clé, dans l'ordre d'écriture ; (3) l'OBRT authentique se résout DANS chaque
// callback (aucune garde tenue) avec toutes valeurs et estampilles.
// ---------------------------------------------------------------------------

/// (événement, cible, intégrité résolue dans le callback, complète).
type ObservationCommise = (String, u64, Option<IntegriteTentative>, bool);

struct ObsCommise {
    /// `Weak` : le store détient l'observateur ; une `Arc` formerait un cycle
    /// store → observateur → store.
    store: OnceLock<Weak<SubstrateStore>>,
    reference: Mutex<Option<ReferenceTentative>>,
    journal: Mutex<Vec<ObservationCommise>>,
}

impl ObsCommise {
    fn noter(&self, nom: String, id: NodeId) {
        // Toujours enregistrer l'événement ; ne résoudre QUE si une référence est
        // installée (jamais pendant préparation A, abandon A, préparation B).
        let reference = self.reference.lock().unwrap().clone();
        let store = self.store.get().and_then(Weak::upgrade);
        let resolution = match (store, reference) {
            (Some(s), Some(rf)) => {
                // Reprend le verrou de nœud (non réentrant) : bloque si l'appelant le tient.
                let r = s
                    .resoudre_reference(&rf)
                    .expect("résolution dans le callback");
                let ecr = ecritures();
                let complet = r.nb_effets() == ecr.len()
                    && ecr.iter().enumerate().all(|(i, (cle, valeur))| {
                        let e = r.effet(i);
                        e.cle() == *cle
                            && e.etat() == ResolutionEffet::Engage
                            && e.valeur_courante() == Some(valeur.clone())
                            && e.estampille_courante() == Some((rf.auteur(), rf.horloge()))
                    });
                Some((r.integrite(), complet))
            }
            _ => None,
        };
        self.journal.lock().unwrap().push((
            nom,
            id.0,
            resolution.map(|(i, _)| i),
            resolution.is_some_and(|(_, c)| c),
        ));
    }
}

impl StoreMutationObserver for ObsCommise {
    fn node_created(&self, id: NodeId, _epoch: u64) {
        self.noter("node_created".to_string(), id);
    }

    fn edge_created(&self, _id: EdgeId, _src: NodeId, _dst: NodeId, _epoch: u64) {
        self.noter("edge_created".to_string(), NodeId(0));
    }

    fn node_deleted(&self, id: NodeId) {
        self.noter("node_deleted".to_string(), id);
    }

    fn node_property_set(&self, id: NodeId, key: &str) {
        self.noter(format!("node_property_set:{key}"), id);
    }

    fn node_property_removed(&self, id: NodeId, key: &str) {
        self.noter(format!("node_property_removed:{key}"), id);
    }

    fn node_label_added(&self, id: NodeId, label: &str) {
        self.noter(format!("node_label_added:{label}"), id);
    }
}

#[test]
fn t13_observateur_commis_recoit_les_observations_exactes_apres_scellement() {
    let td = tempfile::tempdir().unwrap();
    let store = Arc::new(SubstrateStore::create(td.path().join("base")).unwrap());
    let ecr = ecritures();
    let obs = Arc::new(ObsCommise {
        store: OnceLock::new(),
        reference: Mutex::new(None),
        journal: Mutex::new(Vec::new()),
    });
    obs.store.set(Arc::downgrade(&store)).ok();
    // Enregistré AVANT toute préparation, dans le registre des mutations commises.
    store.add_committed_mutation_observer(Arc::clone(&obs) as Arc<dyn StoreMutationObserver>);

    // (1a) Préparation puis abandon explicite : aucune observation.
    let a = store
        .preparer_creation_anonyme(&[LABEL], &ecr, ModePublication::Strict)
        .expect("préparer A");
    // Référence NON installée : un callback tardif (ex. `node_deleted` à l'abandon)
    // est enregistré, donc refusé par l'assertion « journal vide », mais ne
    // résout rien — sinon il reprendrait le verrou de nœud avant toute borne.
    assert!(
        obs.journal.lock().unwrap().is_empty(),
        "préparation : aucune observation commise"
    );
    a.abandonner().expect("abandonner A");
    assert!(
        obs.journal.lock().unwrap().is_empty(),
        "abandon : aucune observation commise (ni node_deleted)"
    );

    // (1b) Seconde préparation : toujours rien, et la cible n'est pas vivante.
    let b = store
        .preparer_creation_anonyme(&[LABEL], &ecr, ModePublication::Strict)
        .expect("préparer B");
    let rf = b.reference_tentative().clone();
    assert!(
        store.get_node(rf.cible()).is_none(),
        "la cible préparée n'est pas vivante"
    );
    assert!(
        obs.journal.lock().unwrap().is_empty(),
        "préparation B : aucune observation commise"
    );

    // Garde-fou : un interblocage ferait pendre le test. Seul le DÉLAI d'échec est
    // borné ; la réussite est déterminée par la progression, pas par la durée.
    let (fin, attente) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if let Err(RecvTimeoutError::Timeout) = attente.recv_timeout(Duration::from_secs(120)) {
            eprintln!("INTERBLOCAGE : publier() n'a pas rendu la main (callback commis)");
            std::process::abort();
        }
    });
    // La référence B n'est installée qu'ici, sous la borne anti-interblocage.
    *obs.reference.lock().unwrap() = Some(rf.clone());
    let id = b.publier().expect("publier B");
    fin.send(()).ok();
    assert_eq!(id, rf.cible());

    // (2) + (3) Exactement les observations attendues, dans l'ordre, résolues.
    let j = obs.journal.lock().unwrap();
    println!("journal des callbacks commis : {j:?}");
    let mut attendu: Vec<String> = vec!["node_created".to_string()];
    attendu.extend(
        ecr.iter()
            .map(|(cle, _)| format!("node_property_set:{cle}")),
    );
    let observe: Vec<&str> = j.iter().map(|(nom, ..)| nom.as_str()).collect();
    assert_eq!(
        observe, attendu,
        "exactement node_created puis un node_property_set par clé, rien d'autre"
    );
    for (nom, cible, integrite, complet) in j.iter() {
        assert_eq!(*cible, id.0, "{nom} : cible");
        assert_eq!(
            *integrite,
            Some(IntegriteTentative::Integrale),
            "{nom} : résolue dans le callback"
        );
        assert!(*complet, "{nom} : valeurs et estampilles complètes");
    }
    drop(j);

    // Et l'état final est celui de la référence (pas seulement vu dans les callbacks).
    verifier_integrale(&store, &rf, &ecr, "après publication");
}

// ---------------------------------------------------------------------------
// Durabilité : `publier` acquitte APRÈS un fsync (décision produit 01/12)
// ---------------------------------------------------------------------------

/// Oracle de fsync : après `publier` Ok, la ligne durable du WAL
/// (`wal_octets_durables`, l'offset couvert par un `fsync` terminé) couvre la
/// fin du journal. Sans `commit_durable`, le TxCommit de `sceller_noeud`
/// (flags:0) restait en cache de pages : ROUGE sans le correctif, VERT avec.
#[test]
fn publier_acquitte_apres_fsync_du_wal() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let store = SubstrateStore::create(&base).unwrap();
    let prep = store
        .preparer_creation_anonyme(&[LABEL], &ecritures(), ModePublication::Strict)
        .expect("preparer");
    let _id = prep.publier().expect("publier");

    let durable = store.wal_octets_durables();
    let fin = taille(&wal_de(&base));
    assert!(
        durable >= fin,
        "publier a acquitté AVANT son fsync : ligne durable={durable} < fin du WAL={fin}"
    );
}
