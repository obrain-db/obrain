//! L'identité d'écrivain se DÉCLARE à l'ouverture d'une `ObrainDB` (#334).
//!
//! `ObrainDB::open` ne déclare rien : l'identité est tirée une fois par processus, donc
//! différente après un redémarrage. Une application qui relit ce qu'elle a écrit avant de
//! s'arrêter doit pouvoir rester le même écrivain ; ces tests tiennent cette promesse au
//! niveau du moteur, sans passer par le substrat.

use obrain_core::graph::traits::GraphStoreMut;
use obrain_engine::ObrainDB;
use obrain_substrate::writer_id::EcrivainOuverture;

fn ecrivain_de(db: &ObrainDB) -> u64 {
    db.substrate_handle()
        .expect("une base ouverte par le moteur a un substrat")
        .writer_id()
}

#[test]
fn un_ecrivain_d_etat_reste_le_meme_d_une_ouverture_a_l_autre() {
    let base = tempfile::tempdir().unwrap();
    let etat = tempfile::tempdir().unwrap();
    let declare = || EcrivainOuverture::Etat(etat.path().to_path_buf());

    // Première ouverture : la base n'existe pas, elle est créée sous l'identité déclarée.
    let premier = {
        let db = ObrainDB::open_substrate_pour_ecrivain(base.path(), declare()).unwrap();
        ecrivain_de(&db)
    };
    // Réouverture d'une base EXISTANTE : même répertoire d'état, même écrivain.
    let second = {
        let db = ObrainDB::open_substrate_pour_ecrivain(base.path(), declare()).unwrap();
        ecrivain_de(&db)
    };
    assert_eq!(premier, second, "même répertoire d'état = même écrivain");
    assert!(
        etat.path().join("writer.id").is_file(),
        "l'identité est persistée dans le répertoire d'état de l'écrivain"
    );
}

#[test]
fn une_identite_fournie_est_celle_des_estampilles() {
    let base = tempfile::tempdir().unwrap();
    let db =
        ObrainDB::open_substrate_pour_ecrivain(base.path(), EcrivainOuverture::Id(4242)).unwrap();
    assert_eq!(ecrivain_de(&db), 4242);
}

#[test]
fn deux_ecrivains_d_etat_distincts_sur_une_meme_base_se_distinguent() {
    let base = tempfile::tempdir().unwrap();
    let (etat_a, etat_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = {
        let db = ObrainDB::open_substrate_pour_ecrivain(
            base.path(),
            EcrivainOuverture::Etat(etat_a.path().to_path_buf()),
        )
        .unwrap();
        ecrivain_de(&db)
    };
    let b = {
        let db = ObrainDB::open_substrate_pour_ecrivain(
            base.path(),
            EcrivainOuverture::Etat(etat_b.path().to_path_buf()),
        )
        .unwrap();
        ecrivain_de(&db)
    };
    assert_ne!(a, b);
}

#[test]
fn une_identite_reservee_ou_un_etat_absent_font_echouer_l_ouverture() {
    let base = tempfile::tempdir().unwrap();
    for reservee in [0, 1, u64::MAX] {
        assert!(
            ObrainDB::open_substrate_pour_ecrivain(base.path(), EcrivainOuverture::Id(reservee))
                .is_err(),
            "{reservee} est réservée"
        );
    }
    // Pas de repli sur une identité tirée au hasard : un état illisible refuse l'ouverture.
    let absent = base.path().join("n-existe-pas");
    assert!(
        ObrainDB::open_substrate_pour_ecrivain(base.path(), EcrivainOuverture::Etat(absent))
            .is_err()
    );
}

#[test]
fn l_ouverture_sans_declaration_ne_change_pas() {
    let base = tempfile::tempdir().unwrap();
    let db = ObrainDB::open_substrate(base.path()).unwrap();
    assert_ne!(
        ecrivain_de(&db),
        0,
        "« aucun écrivain » n'est jamais une identité"
    );
}

/// Revue #494, défaut 1 : un refus ne doit laisser AUCUNE base derrière lui.
/// Sinon `substrate.meta` existe déjà quand l'appelant corrige son identifiant,
/// la base est rouverte comme ancienne, et son identité de domaine change à
/// chaque réouverture.
#[test]
fn un_refus_ne_laisse_aucune_base_derriere_lui() {
    // Chemin enfant ABSENT au départ : un `substrate.dirlock`, un `substrate.meta` ou
    // le dossier lui-même oubliés par le refus seraient vus (un tempdir existant les
    // masquerait).
    let racine = tempfile::tempdir().unwrap();
    let base = racine.path().join("neuve");
    assert!(ObrainDB::open_substrate_pour_ecrivain(&base, EcrivainOuverture::Id(0)).is_err());
    assert!(
        !base.exists(),
        "une identité refusée n'a rien créé : ni dossier, ni substrate.meta, ni verrou"
    );
    let domaine = || {
        let db =
            ObrainDB::open_substrate_pour_ecrivain(&base, EcrivainOuverture::Id(4242)).unwrap();
        db.substrate_handle().unwrap().domaine_id()
    };
    let (premier, second) = (domaine(), domaine());
    assert_eq!(
        premier, second,
        "la base créée après le refus a une identité de domaine DURABLE"
    );
}

/// Revue #494, défaut 2 : un graphe nommé hérite de l'écrivain déclaré à
/// l'ouverture de la racine — à sa création comme à sa réouverture — et non de
/// l'identité implicite du processus.
#[test]
fn un_graphe_nomme_herite_de_l_ecrivain_declare() {
    let base = tempfile::tempdir().unwrap();
    let ouvrir = || {
        ObrainDB::open_substrate_pour_ecrivain(base.path(), EcrivainOuverture::Id(4242)).unwrap()
    };
    {
        let db = ouvrir();
        let racine = db.substrate_handle().unwrap();
        assert!(racine.create_named_graph("g").unwrap());
        let enfant = racine.substrat_du_graphe_nomme("g").unwrap();
        assert_eq!(enfant.writer_id(), 4242, "à la création du graphe nommé");
    }
    {
        let db = ouvrir();
        let enfant = db
            .substrate_handle()
            .unwrap()
            .substrat_du_graphe_nomme("g")
            .expect("le graphe nommé est rechargé à la réouverture");
        assert_eq!(enfant.writer_id(), 4242, "à la réouverture du graphe nommé");
    }
}
