//! Rend lisibles les vecteurs et les valeurs longues qu'un import coupé a laissés dans leurs
//! fichiers sans que la base les connaisse (obrain-db/obrain#714).
//!
//! ```bash
//! cargo run --release -p obrain-substrate --example completer_colonnes -- BASE [--ecrire]
//! ```
//!
//! Sans `--ecrire`, la base est ouverte en lecture seule et les colonnes sont seulement listées.
//! Avec, aucun autre programme ne doit la tenir ouverte.

use std::process::ExitCode;

use obrain_substrate::{SubstrateResult, SubstrateStore};

fn colonnes(base: &str, ecrire: bool) -> SubstrateResult<Vec<(String, String)>> {
    if ecrire {
        SubstrateStore::open(base)?.completer_les_colonnes()
    } else {
        SubstrateStore::open_read_only(base)?.colonnes_incompletes()
    }
}

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let (base, ecrire) = match arguments.as_slice() {
        [base] => (base, false),
        [base, option] if option == "--ecrire" => (base, true),
        _ => {
            eprintln!("usage : completer_colonnes BASE [--ecrire]");
            return ExitCode::FAILURE;
        }
    };
    match colonnes(base, ecrire) {
        Ok(l) => {
            for (fichier, cle) in &l {
                println!("{cle}\t{fichier}");
            }
            let quoi = if ecrire {
                "complétée(s)"
            } else {
                "à compléter"
            };
            println!("{} colonne(s) {quoi}", l.len());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
