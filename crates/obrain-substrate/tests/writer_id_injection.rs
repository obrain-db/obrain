//! ── IDENTITÉ D'ÉCRIVAIN INJECTÉE À L'OUVERTURE (#334, pièce 0) ──────────
//!
//! Témoin EXTERNE (API publique seulement) de ce que le store ne déduit plus
//! son `writer_id` de son propre répertoire. Le contrat est celui de
//! `writer_id.rs` : « le répertoire est celui de l'ÉCRIVAIN, jamais celui du
//! store ».
//!
//! Le défaut fermé, mesuré ici : `from_substrate_partage` lisait
//! `writer.id` DANS le répertoire de la base et, à la moindre erreur, retombait
//! sur 0. Conséquences : deux processus écrivant la MÊME base signaient du même
//! auteur (l'auteur d'une écriture était indécidable — donc inutilisable comme
//! tie-break de convergence), et tout store sans répertoire (mémoire,
//! instantané) signait « aucun écrivain » (0).
//!
//! Les quatre observables, dans l'ordre :
//!   (a) deux écrivains DISTINCTS sur la même base → deux `writer_id` distincts ;
//!   (b) le MÊME écrivain rouvert (même répertoire d'état) → le même `writer_id` ;
//!   (c) 0 — et les autres valeurs réservées — JAMAIS utilisées : refusées si
//!       déclarées, jamais produites par défaut, y compris en mémoire ;
//!   (d) la base ne porte AUCUN fichier `writer.id`.
//!
//! Un cinquième test relie l'identité au CHEMIN D'ESTAMPILLE réellement écrit :
//! l'auteur de la référence d'une tentative est bien le `writer_id` injecté.

use obrain_common::types::Value;
use obrain_core::graph::GraphStoreMut as _;
use obrain_substrate::store::EcrivainOuverture;
use obrain_substrate::writer_id::FICHIER_WRITER_ID;
use obrain_substrate::{ReferenceTentative, SubstrateStore};

/// Valeur 0 = « aucun écrivain » (réservée) ; 1 = `SYSTEM` (MP-8) ; `u64::MAX`
/// = `INVALID`. Aucune des trois n'est une identité.
const RESERVEES: [u64; 3] = [0, 1, u64::MAX];

/// (d) L'identité de l'écrivain ne vit PAS dans la base : le répertoire du
/// store ne porte aucun `writer.id`, celui du répertoire d'ÉTAT de l'écrivain
/// en porte un. C'est littéralement le PIÈGE de `writer_id.rs` : tant que le
/// fichier était dans la base, deux processus sur cette base le lisaient tous
/// les deux.
#[test]
fn la_base_ne_porte_aucun_writer_id() {
    let base = tempfile::tempdir().unwrap();
    let etat = tempfile::tempdir().unwrap();

    let store = SubstrateStore::create_pour_ecrivain(
        base.path(),
        EcrivainOuverture::Etat(etat.path().to_path_buf()),
    )
    .expect("création avec écrivain déclaré");
    let _ = store.create_node(&["n"]);
    let id = store.writer_id();
    store.close().unwrap();

    assert!(
        !base.path().join(FICHIER_WRITER_ID).exists(),
        "la base ne doit porter aucun writer.id : l'identité n'est pas celle du store"
    );
    assert!(
        etat.path().join(FICHIER_WRITER_ID).exists(),
        "le répertoire d'ÉTAT de l'écrivain, lui, porte writer.id"
    );
    assert!(!RESERVEES.contains(&id));
}

/// (b) Le MÊME écrivain rouvert rend le MÊME `writer_id` : l'identité survit à
/// la fermeture parce qu'elle est persistée dans le répertoire d'état de
/// l'écrivain, pas dans celui de la base.
#[test]
fn meme_ecrivain_meme_writer_id_a_travers_une_reouverture() {
    let base = tempfile::tempdir().unwrap();
    let etat = tempfile::tempdir().unwrap();
    let chemin_etat = etat.path().to_path_buf();

    let premier = {
        let s = SubstrateStore::create_pour_ecrivain(
            base.path(),
            EcrivainOuverture::Etat(chemin_etat.clone()),
        )
        .expect("création");
        let id = s.writer_id();
        s.close().unwrap();
        id
    };
    let second = {
        let s = SubstrateStore::open_pour_ecrivain(
            base.path(),
            EcrivainOuverture::Etat(chemin_etat.clone()),
        )
        .expect("réouverture");
        let id = s.writer_id();
        s.close().unwrap();
        id
    };

    assert_eq!(
        premier, second,
        "même répertoire d'état ⇒ même écrivain ⇒ même writer_id"
    );
    assert!(!RESERVEES.contains(&premier));
}

/// (a) Deux écrivains DISTINCTS sur la MÊME base reçoivent deux `writer_id`
/// distincts. C'est ce que le répertoire de la base ne pouvait pas dire : les
/// deux y lisaient le même fichier, donc signaient du même auteur.
#[test]
fn deux_ecrivains_sur_la_meme_base_ont_des_writer_id_distincts() {
    let base = tempfile::tempdir().unwrap();
    let etat_a = tempfile::tempdir().unwrap();
    let etat_b = tempfile::tempdir().unwrap();

    // L'écrivain A crée la base et y écrit.
    let id_a = {
        let s = SubstrateStore::create_pour_ecrivain(
            base.path(),
            EcrivainOuverture::Etat(etat_a.path().to_path_buf()),
        )
        .expect("création par A");
        let n = s.create_node(&["n"]);
        s.set_node_property(n, "a", Value::Int64(1));
        let id = s.writer_id();
        s.close().unwrap();
        id
    };

    // L'écrivain B ouvre LA MÊME base et y écrit.
    let id_b = {
        let s = SubstrateStore::open_pour_ecrivain(
            base.path(),
            EcrivainOuverture::Etat(etat_b.path().to_path_buf()),
        )
        .expect("ouverture par B");
        let n = s.create_node(&["n"]);
        s.set_node_property(n, "a", Value::Int64(2));
        let id = s.writer_id();
        s.close().unwrap();
        id
    };

    assert_ne!(
        id_a, id_b,
        "deux écrivains de la même base doivent rester distinguables — \
         c'est l'auteur d'une écriture qui est en jeu"
    );
    assert!(!RESERVEES.contains(&id_a) && !RESERVEES.contains(&id_b));
}

/// (c) La valeur 0 n'est jamais utilisée.
///
/// * déclarée (`EcrivainOuverture::Id`), elle est REFUSÉE à l'ouverture — pas
///   avalée, pas remplacée en silence : une ouverture qui signe « aucun
///   écrivain » est une ouverture en panne qui se croit saine ;
/// * implicite (aucun écrivain déclaré), le store en reçoit une non réservée ;
/// * en MÉMOIRE — le cas où l'ancien code rendait 0 sans même pouvoir lire un
///   chemin — le store en reçoit une aussi.
#[test]
fn la_valeur_zero_n_est_jamais_utilisee() {
    let base = tempfile::tempdir().unwrap();
    let etat = tempfile::tempdir().unwrap();
    {
        let s = SubstrateStore::create_pour_ecrivain(
            base.path(),
            EcrivainOuverture::Etat(etat.path().to_path_buf()),
        )
        .expect("création");
        s.close().unwrap();
    }

    for interdit in RESERVEES {
        // `match` et non `expect_err` : `SubstrateStore` n'est pas `Debug`.
        let e = match SubstrateStore::open_pour_ecrivain(
            base.path(),
            EcrivainOuverture::Id(interdit),
        ) {
            Ok(_) => panic!("une identité réservée ({interdit}) doit être refusée"),
            Err(e) => e,
        };
        let message = format!("{e}");
        assert!(
            message.contains("réservée"),
            "message attendu pour {interdit} : « valeur réservée », lu : {message}"
        );
    }

    // Défaut : une identité non réservée, jamais 0.
    let implicite = SubstrateStore::open(base.path()).expect("ouverture implicite");
    assert!(
        !RESERVEES.contains(&implicite.writer_id()),
        "l'identité implicite ne doit jamais être réservée : {}",
        implicite.writer_id()
    );
    implicite.close().unwrap();

    // Mémoire : plus de writer_id 0 (l'ancien `unwrap_or(0)`).
    let memoire = SubstrateStore::open_memory().expect("store mémoire");
    assert_ne!(
        memoire.writer_id(),
        0,
        "un store mémoire sans répertoire ne signe plus « aucun écrivain »"
    );
    assert!(!RESERVEES.contains(&memoire.writer_id()));
}

/// Le CHEMIN D'ESTAMPILLE : l'auteur porté par la référence d'une tentative
/// publiée est exactement le `writer_id` injecté. Sans ce lien, tout ce qui
/// précède ne parlerait que d'un champ, pas des écritures.
#[test]
fn l_auteur_d_une_ecriture_estampillee_est_le_writer_id_injecte() {
    let base = tempfile::tempdir().unwrap();
    let ecrivain: u64 = 0x5EED_0000_0000_0042;

    let store = SubstrateStore::create_pour_ecrivain(base.path(), EcrivainOuverture::Id(ecrivain))
        .expect("création avec identité déclarée");
    let n = store.create_node(&["n"]);
    store.set_node_property(n, "a", Value::Int64(1));
    let pre = store
        .capturer_precondition(n, &["a"])
        .expect("précondition");
    let prep = store
        .preparer_transformation(
            n,
            &[("a", Value::Int64(2))],
            &pre,
            obrain_substrate::store::ModePublication::Strict,
        )
        .expect("préparation");
    let reference = prep.reference_tentative();
    store
        .publier_si_precondition_intacte(prep)
        .expect("publication");

    assert_eq!(
        reference.auteur(),
        ecrivain,
        "l'estampille porte l'identité INJECTÉE, pas celle du répertoire de la base"
    );
    let octets = reference.to_bytes();
    store.close().unwrap();

    // La référence survit à la fermeture, et l'auteur relu est le même : c'est
    // la propriété dont dépend le tie-break `(horloge, auteur)` de #334.
    let store2 = SubstrateStore::open_pour_ecrivain(base.path(), EcrivainOuverture::Id(ecrivain))
        .expect("réouverture");
    let relue = ReferenceTentative::from_bytes(&octets).expect("décodage");
    assert_eq!(relue.auteur(), store2.writer_id());
    store2.close().unwrap();
}
