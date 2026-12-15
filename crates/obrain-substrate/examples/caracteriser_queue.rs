//! # `caracteriser_queue` — caractériser la queue de rappel p05 (#347)
//!
//! Sort par requête : norme, rappel, cosinus exacts des voisins de rang 1 et 10,
//! et écart entre ces cosinus. Un écart faible peut signaler des voisins
//! difficiles à départager ; il ne suffit pas à attribuer un rappel bas au bruit.
//!
//! Usage : `caracteriser_queue <base> [requetes] [k0] [k1]` (rappel à 10).
//!
//! Ouvre la base en lecture seule. Pour N nœuds porteurs d'un vecteur de
//! dimension 384 et m requêtes (au plus N), retient les positions
//! `floor(i*N/m)`, i de 0 à m-1, dans l'ordre des nœuds éligibles.
//! C'est une sélection systématique, pas un tirage aléatoire. La cohorte peut
//! différer des anciens relevés au pas entier. Le nœud interrogé est exclu.
//!
//! Rappel au sens strict de rappel@10 : une requête dont la référence compte
//! moins de dix voisins après exclusion (index plus petit que k+1) n'écrit
//! aucune ligne ; elle est comptée et signalée sur stderr. Une référence
//! incomplète n'est pas un mauvais rappel. La référence est exhaustive sur les
//! scores de l'index (vecteurs projetés), ce n'est pas un oracle sur les
//! vecteurs natifs.

use std::path::PathBuf;

#[path = "caracteriser_queue/echantillon.rs"]
mod echantillon;
#[path = "caracteriser_queue/exclusion.rs"]
mod exclusion;

use obrain_common::{PropertyKey, Value};
use obrain_core::graph::traits::GraphStore;
use obrain_substrate::SubstrateStore;
use obrain_substrate::retrieval::{LargeursCascade, NodeOffset};

use echantillon::{choisir, valider_demande};
use exclusion::{Mesure, evaluer, offset_de};

type BoxErr = Box<dyn std::error::Error + Send + Sync>;

fn main() -> Result<(), BoxErr> {
    let args: Vec<String> = std::env::args().collect();
    let base = args.get(1).ok_or_else(|| -> BoxErr {
        "usage: caracteriser_queue <base> [requetes] [k0] [k1]".into()
    })?;
    let n_req: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(500);
    let k0: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(4000);
    let k1: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(400);
    let k: usize = 10;
    // Demande nulle refusée AVANT toute ouverture de la base.
    valider_demande(n_req)?;

    // Lecture seule : l'outil mesure, il n'écrit jamais dans la base examinée.
    let store = SubstrateStore::open_read_only(PathBuf::from(base))?;
    let index = store
        .load_tier_index(384)?
        .ok_or("no tier index on this base")?;

    let cle = PropertyKey::new("_st_embedding");
    // Sélection SYSTÉMATIQUE : on collecte d'abord tous les ids qui portent
    // un embedding, puis on retient min(n_req,N) positions réparties sur toute la séquence. Prendre les
    // n_req PREMIERS biaise la mesure (les bas ids ne sont pas représentatifs).
    let mut tous: Vec<obrain_common::types::NodeId> = Vec::new();
    for id in store.node_ids() {
        if let Some(Value::Vector(v)) = store.get_node_property(id, &cle)
            && v.len() == 384
        {
            tous.push(id);
        }
    }
    // Positions systématiques floor(i*N/min(n_req,N)) sur tout le cadre : couverture
    // déterministe, PAS un tirage aléatoire ni un échantillon représentatif.
    let choisis = choisir(&tous, n_req)?;
    // (offset d'identité du nœud échantillonné, vecteur) : l'identité est CONSERVÉE.
    let mut requetes: Vec<(NodeOffset, Vec<f32>)> = Vec::new();
    for id in choisis {
        if let Some(Value::Vector(v)) = store.get_node_property(id, &cle) {
            let soi: NodeOffset = offset_de(id.as_u64())?;
            requetes.push((soi, v.to_vec()));
        }
    }
    eprintln!(
        "{} requêtes sur {} nœuds porteurs (positions systématiques floor(i*N/min(k,N)), couverture du cadre, non aléatoire) (k0={k0}, k1={k1})",
        requetes.len(),
        tous.len()
    );

    let n = store.node_count();
    let exact = LargeursCascade { k0: n, k1: n };
    let mesure = LargeursCascade { k0, k1 };

    println!("offset,norme,rappel,cos1,cos10,ecart");
    // Lignes écartées : référence de moins de k voisins (rien n'a pu être raté).
    let mut references_incompletes = 0usize;
    for (soi, q) in &requetes {
        let soi = *soi;
        let norme = q.iter().map(|x| x * x).sum::<f32>().sqrt();
        // k+1 demandés, puis le nœud échantillonné est retiré PAR IDENTITÉ des deux
        // listes avant de garder k (le self n'est pas forcément 1er : ex aequo, ou absent).
        let mut reference = index.chercher(q, k + 1, exact);
        let mut obtenu = index.chercher(q, k + 1, mesure);
        match evaluer(&mut reference, &mut obtenu, soi, k) {
            Mesure::Complete {
                rappel,
                cos1,
                cos_k: cos10,
            } => {
                let ecart = cos1 - cos10;
                println!("{soi},{norme:.6},{rappel:.4},{cos1:.6},{cos10:.6},{ecart:.6}");
            }
            Mesure::ReferenceIncomplete { disponibles } => {
                references_incompletes += 1;
                eprintln!(
                    "offset {soi} écarté : {disponibles} voisin(s) disponible(s) sur {k}, référence incomplète"
                );
            }
        }
    }
    eprintln!(
        "{} lignes écrites, {references_incompletes} requête(s) écartée(s) pour référence incomplète (< {k} voisins)",
        requetes.len() - references_incompletes
    );
    Ok(())
}
