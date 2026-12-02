//! Création d'une base dont le répertoire n'est pas écrivable : l'échec du fichier de
//! métadonnées est une erreur d'E/S, jamais « base déjà initialisée ».
//!
//! Précondition vérifiée, pas supposée : le répertoire doit refuser une création de
//! fichier. Sous root cette précondition tombe ; le test échoue alors en le disant plutôt
//! que de passer sans rien prouver.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use obrain_substrate::{SubstrateError, SubstrateStore, file::zone};

/// Remet le répertoire en écriture à la sortie, même sur panique, pour que le nettoyage
/// du répertoire temporaire réussisse.
struct Restaure<'a>(&'a Path);

impl Drop for Restaure<'_> {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
    }
}

#[test]
fn creation_refusee_par_un_repertoire_non_ecrivable_est_une_erreur_d_e_s() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("base");
    std::fs::create_dir(&chemin).unwrap();
    // Le verrou de répertoire existe déjà : sa prise ouvre un fichier existant, sans
    // avoir besoin du droit d'écriture sur le répertoire.
    std::fs::File::create(chemin.join(zone::DIR_LOCK)).unwrap();
    std::fs::set_permissions(&chemin, std::fs::Permissions::from_mode(0o555)).unwrap();
    let _restaure = Restaure(&chemin);

    assert!(
        std::fs::File::create(chemin.join("sonde")).is_err(),
        "précondition fausse : le répertoire reste écrivable (exécution en root ?) — témoin non discriminant"
    );

    let erreur = SubstrateStore::create(&chemin)
        .err()
        .expect("créer une base dans un répertoire non écrivable doit échouer");
    match erreur {
        SubstrateError::Io(e) => assert_eq!(
            e.kind(),
            std::io::ErrorKind::PermissionDenied,
            "une erreur d'E/S attendue, obtenu : {e}"
        ),
        autre => panic!("une erreur d'E/S était attendue, obtenu : {autre:?}"),
    }
    assert!(
        !chemin.join(zone::META).exists(),
        "aucun fichier de métadonnées ne doit exister après l'échec"
    );
}
