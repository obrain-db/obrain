//! # `mesure_roles` — le rôle retrouve-t-il les nœuds de même sorte ? (#296)
//!
//! Le rôle d'un nœud ne connaît ni son étiquette ni ses propriétés : l'étiquette peut donc juger.
//! Pour des nœuds tirés au hasard dans chaque étiquette, cet exemple compte combien des dix nœuds
//! de rôle le plus proche portent la même. Lecture seule.
//!
//! ```text
//! cargo run --release -p obrain-substrate --example mesure_roles -- BASE [noyau]
//! ```
//!
//! `noyau` mesure aussi le noyau de chaleur à trois échelles, bien plus long à calculer.

use std::time::Instant;

use obrain_core::graph::traits::GraphStore;
use obrain_substrate::geometric::{compute_hks_descriptors, hks_distance};
use obrain_substrate::roles::{Role, distance, roles};
use obrain_substrate::{SubstrateResult, SubstrateStore};

/// Candidats tirés par étiquette, et combien d'entre eux cherchent les leurs.
const CANDIDATS: usize = 20_000;
const ANCRES: usize = 40;
const PROCHES: usize = 10;

/// Un candidat : sa place, et le rang de son étiquette.
type Candidat = (usize, usize);

/// Tire au plus `nombre` éléments, toujours les mêmes, et mélange ceux qu'il garde.
fn tirer<T>(elements: &mut Vec<T>, nombre: usize) {
    let mut etat = 0x9E37_79B9_7F4A_7C15_u64;
    for i in 0..elements.len().min(nombre) {
        etat ^= etat << 13;
        etat ^= etat >> 7;
        etat ^= etat << 17;
        let autre = i + (etat % (elements.len() - i) as u64) as usize;
        elements.swap(i, autre);
    }
    elements.truncate(nombre);
}

/// La part de la même étiquette parmi les plus proches, en moyenne sur les étiquettes.
fn juger(candidats: &[Candidat], etiquettes: usize, ecart: impl Fn(usize, usize) -> f32) -> f64 {
    let mut bons = vec![0; etiquettes];
    let mut ancres = vec![0; etiquettes];
    for &(place, etiquette) in candidats {
        if ancres[etiquette] == ANCRES {
            continue;
        }
        ancres[etiquette] += 1;
        let mut ecarts: Vec<(f32, usize)> = (candidats.iter())
            .filter(|c| c.0 != place)
            .map(|c| (ecart(place, c.0), c.1))
            .collect();
        ecarts.select_nth_unstable_by(PROCHES, |a, b| a.0.total_cmp(&b.0));
        bons[etiquette] += ecarts[..PROCHES]
            .iter()
            .filter(|e| e.1 == etiquette)
            .count();
    }
    let part = |(&bons, &ancres): (&usize, &usize)| bons as f64 / (ancres * PROCHES) as f64;
    bons.iter().zip(&ancres).map(part).sum::<f64>() / etiquettes as f64
}

fn main() -> SubstrateResult<()> {
    let mut arguments = std::env::args().skip(1);
    let base = arguments.next().expect("usage : mesure_roles BASE [noyau]");
    let noyau = arguments.next().is_some();
    let store = SubstrateStore::open_read_only(base)?;

    let debut = Instant::now();
    let graphe = store.csr_cached();
    println!("graphe lu en {:.1?}", debut.elapsed());
    let debut = Instant::now();
    let des_roles = roles(&graphe);
    println!("rôles calculés en {:.1?}", debut.elapsed());

    let mut candidats: Vec<Candidat> = Vec::new();
    let mut etiquettes = 0;
    for etiquette in store.all_labels() {
        let mut places: Vec<usize> = (store.nodes_by_label(&etiquette).iter())
            .map(|n| n.0 as usize)
            .filter(|&place| place < des_roles.len() && des_roles[place] != Role::default())
            .collect();
        if places.len() < ANCRES {
            continue;
        }
        tirer(&mut places, CANDIDATS);
        candidats.extend(places.into_iter().map(|place| (place, etiquettes)));
        etiquettes += 1;
    }
    if candidats.len() <= PROCHES {
        println!("aucune étiquette n'a {ANCRES} nœuds reliés");
        return Ok(());
    }
    // À écart égal, l'ordre des candidats ne doit pas favoriser une étiquette.
    let tous = candidats.len();
    tirer(&mut candidats, tous);
    println!("{etiquettes} étiquettes, {tous} candidats");

    let part = juger(&candidats, etiquettes, |a, b| {
        distance(&des_roles[a], &des_roles[b])
    });
    println!("rôles : {part:.3}");
    if noyau {
        let debut = Instant::now();
        let noyaux = compute_hks_descriptors(&store)?;
        println!("noyau de chaleur calculé en {:.1?}", debut.elapsed());
        let part = juger(&candidats, etiquettes, |a, b| {
            hks_distance(&noyaux[a], &noyaux[b])
        });
        println!("noyau de chaleur : {part:.3}");
    }
    println!("au hasard : {:.3}", 1.0 / etiquettes as f64);
    Ok(())
}
