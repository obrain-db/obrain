//! #594. Comparer les étiquettes d'un import à une base existante.
//! Usage : cargo run -p obrain-substrate --example verifier_etiquettes -- BASE [NOM ...]
//! Sans NOM, donne l'inventaire. Aucun nom n'est réservé.

use std::collections::BTreeSet;
use std::path::PathBuf;

use obrain_core::graph::{GraphStore as _, GraphStoreMut as _};
use obrain_substrate::SubstrateStore;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let chemin = PathBuf::from(
        args.next()
            .ok_or("usage : verifier_etiquettes BASE [NOM ...]")?,
    );
    let demandes = args
        .map(|s| s.into_string().map_err(|_| "nom d'étiquette non UTF-8"))
        .collect::<Result<BTreeSet<_>, _>>()?;
    let base = SubstrateStore::open_read_only(chemin)?;
    let connues: BTreeSet<_> = base.all_labels().into_iter().collect();
    let nouvelles: Vec<_> = demandes.difference(&connues).map(String::as_str).collect();

    println!("Noms inscrits ({}) : {connues:?}", connues.len());
    println!("Places disponibles : {}", base.etiquettes_restantes());
    println!("Nouveaux noms ({}) : {nouvelles:?}", nouvelles.len());
    base.valider_etiquettes(&nouvelles)?;
    Ok(())
}
