//! Recopie une base avec sa zone de propriétés au plus serré (obrain-db/obrain#181).
//!
//! ```bash
//! cargo run --release -p obrain-substrate --example retasser -- SOURCE DESTINATION
//! ```
//!
//! La base doit être fermée. Elle n'est pas modifiée ; la copie est relue en entier contre elle.

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [source, destination] = arguments.as_slice() else {
        eprintln!("usage : retasser SOURCE DESTINATION");
        return ExitCode::FAILURE;
    };
    let debut = std::time::Instant::now();
    match obrain_substrate::retassage::retasser(Path::new(source), Path::new(destination)) {
        Ok(bilan) => {
            let mio = |octets: u64| octets >> 20;
            println!(
                "{} nœuds et {} relations réécrits en {:.0?} : {} Mio de propriétés, {} avant",
                bilan.noeuds,
                bilan.relations,
                debut.elapsed(),
                mio(bilan.octets.1),
                mio(bilan.octets.0),
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
