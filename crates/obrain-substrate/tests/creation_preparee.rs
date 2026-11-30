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

use obrain_common::types::{NodeId, PropertyKey, Value};
use obrain_core::graph::{GraphStore, GraphStoreMut};
use obrain_substrate::file::Zone;
use obrain_substrate::record::node_flags::ALLOCATED;
use obrain_substrate::store::{
    EchecCreation, EtatPropriete, IntegriteTentative, ModePublication, ReferenceTentative,
    ResolutionEffet, VerdictEffet,
};
use obrain_substrate::wal_io::{DeclarationEnVol, WalReader, plus_ancienne_declaration_en_vol};
use obrain_substrate::{
    NodeRecord, SubstrateError, SubstrateFile, SubstrateStore, WalPayload, zone,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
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
    // Observation : vivant ou non n'est pas exigé. L'invariant, vérifié dans
    // `observer`, est « vivant ⇒ Integrale (valeurs et estampilles) ; non vivant ⇒
    // Indeterminee ». Un nœud nu ou une intégrité partielle échoue.
    parcourir(Prefixe::CommitSeul, None);
}

#[test]
fn t6d_journal_complet_rend_la_naissance_vivante() {
    parcourir(Prefixe::Complet, Some(true));
}
