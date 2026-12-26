//! La documentation ne cite que ce qui existe.
//!
//! `readme_examples.rs` joue les exemples du README. Ici, c'est ce que toute la documentation
//! nomme : fichiers, procédures, crates. Une phrase peut encore se périmer sans que ces tests
//! le voient ; un nom, non.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use obrain::ObrainDB;

fn depot() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn markdown(dossier: &Path, trouves: &mut Vec<PathBuf>) {
    for entree in std::fs::read_dir(dossier).expect("dossier de documentation") {
        let chemin = entree.expect("entrée").path();
        if chemin.is_dir() {
            if !chemin.ends_with("rfc") {
                markdown(&chemin, trouves);
            }
        } else if chemin.extension().is_some_and(|e| e == "md") {
            trouves.push(chemin);
        }
    }
}

/// Les README et `docs/`, avec leur texte. `docs/rfc` raconte ce qui a été projeté : elle n'y est
/// pas.
fn documentation() -> Vec<(String, String)> {
    let depot = depot();
    let mut chemins = vec![depot.join("README.md"), depot.join("README.fr.md")];
    markdown(&depot.join("docs"), &mut chemins);
    for bindings in std::fs::read_dir(depot.join("crates/bindings")).expect("bindings") {
        let lisez_moi = bindings.expect("entrée").path().join("README.md");
        if lisez_moi.exists() {
            chemins.push(lisez_moi);
        }
    }
    (chemins.into_iter())
        .map(|chemin| {
            let nom = chemin.strip_prefix(&depot).unwrap().display().to_string();
            (nom, std::fs::read_to_string(&chemin).expect("lecture"))
        })
        .collect()
}

/// Les mots entre accents graves d'une ligne.
fn entre_accents(ligne: &str) -> impl Iterator<Item = &str> {
    ligne.split('`').skip(1).step_by(2)
}

fn est_du_rust(mot: &str) -> bool {
    Path::new(mot).extension().is_some_and(|e| e == "rs")
}

/// `obrain-engine/tests/x.rs`, avec ou sans `crates/` devant, est un fichier du dépôt.
#[test]
fn les_fichiers_cites_existent() {
    let crates = depot().join("crates");
    let mut absents = BTreeSet::new();
    let mut cites = 0;
    for (document, texte) in documentation() {
        for mot in texte.lines().flat_map(entre_accents) {
            let mot = mot.strip_prefix("crates/").unwrap_or(mot);
            let est_un_fichier = mot.starts_with("obrain")
                && est_du_rust(mot)
                && ["/src/", "/tests/", "/benches/", "/examples/"]
                    .iter()
                    .any(|d| mot.contains(d))
                && !mot.contains([' ', '*', '{', '…']);
            if est_un_fichier {
                cites += 1;
                if !crates.join(mot).exists() {
                    absents.insert(format!("{document} : {mot}"));
                }
            }
        }
    }
    assert!(
        cites > 100,
        "seulement {cites} fichiers cités : l'extraction ne lit plus rien"
    );
    assert!(
        absents.is_empty(),
        "fichiers cités et absents : {absents:#?}"
    );
}

/// `CALL obrain.x` est une procédure que le moteur connaît, sauf si le texte dit aussitôt
/// qu'elle « n'existe pas » : alors, il ne doit pas la connaître.
#[test]
fn les_procedures_citees_existent() {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    let mut citees = BTreeSet::new();
    for (document, texte) in documentation() {
        for suite in texte.split("CALL ").skip(1) {
            let nom: String = (suite.chars())
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'))
                .collect();
            let nom = nom.trim_end_matches('.');
            if nom.starts_with("obrain.") || nom.starts_with("db.") {
                let dit = suite[nom.len()..].trim_start_matches(['`', '(', ')', ' ']);
                let niee = dit.starts_with("n'existe pas") || dit.starts_with("does not exist");
                citees.insert((nom.to_string(), niee, document.clone()));
            }
        }
    }
    assert!(citees.len() > 20, "{citees:?}");
    let fausses: Vec<_> = (citees.iter())
        .filter(|(nom, ..)| cfg!(feature = "cognitive") || !nom.starts_with("obrain.cognitive."))
        .filter(|(nom, niee, _)| {
            let inconnue = (session.execute(&format!("CALL {nom}()")))
                .is_err_and(|e| e.to_string().contains("Unknown procedure"));
            inconnue != *niee
        })
        .collect();
    assert!(
        fausses.is_empty(),
        "(procédure, dite absente, document) : {fausses:#?}"
    );
}

/// Les deux README font les mêmes promesses, appuyées sur les mêmes tests.
#[test]
fn les_deux_readme_citent_les_memes_verrous() {
    let verrous = |nom: &str| -> BTreeSet<String> {
        let texte = std::fs::read_to_string(depot().join(nom)).expect("README");
        (texte.lines().flat_map(entre_accents))
            .filter(|mot| est_du_rust(mot) || mot.starts_with("https://github.com/obrain-db"))
            .map(str::to_string)
            .collect()
    };
    assert_eq!(verrous("README.md"), verrous("README.fr.md"));
}

/// Chaque crate du dépôt est décrit, publié ou non.
#[test]
fn chaque_crate_est_decrit() {
    let page = std::fs::read_to_string(depot().join("docs/architecture/crates.md")).unwrap();
    for dossier in std::fs::read_dir(depot().join("crates")).unwrap() {
        let nom = dossier.unwrap().file_name().into_string().unwrap();
        assert!(
            page.contains(&nom),
            "docs/architecture/crates.md ne nomme pas `{nom}`"
        );
    }
}
