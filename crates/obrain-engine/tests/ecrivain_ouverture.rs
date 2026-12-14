//! L'identité d'écrivain se DÉCLARE à l'ouverture d'une `ObrainDB` (#334).
//!
//! `ObrainDB::open` ne déclare rien : l'identité est tirée une fois par processus, donc
//! différente après un redémarrage. Une application qui relit ce qu'elle a écrit avant de
//! s'arrêter doit pouvoir rester le même écrivain ; ces tests tiennent cette promesse au
//! niveau du moteur, sans passer par le substrat.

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
