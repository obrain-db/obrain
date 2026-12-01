//! Chemins limites de la création exclusive d'une base neuve
//! (`ObrainDB::create_new_current_format`) : un chemin sans nom, un parent qui n'est
//! pas un répertoire, un nom relatif sans composante de parent.
//!
//! Chaque test vérifie que le refus est rendu AVANT toute publication et qu'aucun
//! staging n'est laissé dans le parent. Aucun garde défensif n'est retiré : ces
//! tests exercent les gardes existants.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs;
use std::path::Path;

use obrain_engine::ObrainDB;

/// Restaure le répertoire courant à la sortie du test, même sur panique.
struct RestaureCwd(std::path::PathBuf);

impl Drop for RestaureCwd {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.0);
    }
}

fn staging_restant(parent: &Path) -> Vec<String> {
    fs::read_dir(parent)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".obrain-creation-"))
        .collect()
}

#[test]
fn un_chemin_sans_nom_est_refuse_sans_rien_creer() {
    // `/` n'a pas de composante finale : `file_name()` rend `None`.
    let erreur = ObrainDB::create_new_current_format("/")
        .expect_err("un chemin sans nom de base doit être refusé");
    let message = erreur.to_string();
    assert!(
        message.contains("nom de base Obrain requis"),
        "refus inattendu : {message}"
    );
}

#[test]
fn un_parent_qui_est_un_fichier_est_refuse_sans_staging() {
    let td = tempfile::tempdir().unwrap();
    let fichier = td.path().join("fichier");
    fs::write(&fichier, b"x").unwrap();
    let cible = fichier.join("enfant");

    let erreur = ObrainDB::create_new_current_format(&cible)
        .expect_err("un parent qui n'est pas un répertoire doit être refusé");
    let message = erreur.to_string();
    // Ce n'est ni « la cible existe déjà » ni une publication : l'erreur du système
    // de fichiers est rendue telle quelle.
    assert!(
        !message.contains("existe déjà"),
        "le refus ne doit pas se faire passer pour une cible existante : {message}"
    );
    assert!(fichier.is_file(), "le fichier parent doit rester intact");
    assert!(
        staging_restant(td.path()).is_empty(),
        "aucun staging ne doit rester dans le répertoire"
    );
}

#[test]
fn un_nom_relatif_sans_parent_est_cree_dans_le_repertoire_courant() {
    let td = tempfile::tempdir().unwrap();
    let _garde = RestaureCwd(std::env::current_dir().unwrap());
    std::env::set_current_dir(td.path()).unwrap();

    // `file_name()` = `base_relative`, `parent()` = `""` : le repli est `.`.
    ObrainDB::create_new_current_format("base_relative")
        .expect("un nom relatif doit être créé dans le répertoire courant");

    let cree = td.path().join("base_relative");
    assert!(cree.is_dir(), "la base doit être publiée sous son nom");
    assert!(
        staging_restant(td.path()).is_empty(),
        "aucun staging ne doit rester après la publication"
    );
}
