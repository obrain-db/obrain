//! # `caracteriser_queue` — caractériser la queue de rappel p05 (#347)
//!
//! Sort, par requête, les grandeurs qui séparent le BRUIT du DÉFAUT :
//! `norme,rappel,cos1,cos10,ecart`. `cos1`/`cos10` sont les cosinus exacts
//! (L2 f16) du 1er et du 10e voisin ; `ecart = cos1 - cos10`. Un `ecart`
//! faible (voisinage « plat ») signifie que la requête n'a pas de vrais
//! voisins : son rappel bas ne prouve rien (bruit). Un `ecart` fort avec un
//! rappel bas est un vrai défaut de la cascade.
//!
//! Usage : `caracteriser_queue <base> [requetes] [k0] [k1]`  (k = 10 fixe)
//!
//! La base est ouverte en LECTURE SEULE. L'échantillonnage est UNIFORME sur tous
//! les nœuds porteurs d'un embedding de 384 dimensions, `self` exclu : prendre les
//! `n` premiers biaise la mesure (premiers 500 : 0,886 de rappel moyen ; uniforme :
//! 0,981, sur la copie PO, 24/11/2026 — voir l'issue #347).

use std::path::PathBuf;

use obrain_common::{PropertyKey, Value};
use obrain_core::graph::traits::GraphStore;
use obrain_substrate::SubstrateStore;
use obrain_substrate::retrieval::{LargeursCascade, NodeOffset};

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

    // Lecture seule : l'outil mesure, il n'écrit jamais dans la base examinée.
    let store = SubstrateStore::open_read_only(PathBuf::from(base))?;
    let index = store
        .load_tier_index(384)?
        .ok_or("no tier index on this base")?;

    let cle = PropertyKey::new("_st_embedding");
    // Échantillonnage UNIFORME : on collecte d'abord tous les ids qui portent
    // un embedding, puis on en prend n_req régulièrement espacés. Prendre les
    // n_req PREMIERS biaise la mesure (les bas ids ne sont pas représentatifs).
    let mut tous: Vec<obrain_common::types::NodeId> = Vec::new();
    for id in store.node_ids() {
        if let Some(Value::Vector(v)) = store.get_node_property(id, &cle)
            && v.len() == 384
        {
            tous.push(id);
        }
    }
    let pas = (tous.len() / n_req).max(1);
    let mut requetes: Vec<Vec<f32>> = Vec::new();
    for i in (0..tous.len()).step_by(pas) {
        if requetes.len() >= n_req {
            break;
        }
        let id = tous[i];
        if let Some(Value::Vector(v)) = store.get_node_property(id, &cle) {
            requetes.push(v.to_vec());
        }
    }
    eprintln!(
        "{} requêtes sur {} nœuds porteurs (pas={pas}) (k0={k0}, k1={k1})",
        requetes.len(),
        tous.len()
    );

    let n = store.node_count();
    let exact = LargeursCascade { k0: n, k1: n };
    let mesure = LargeursCascade { k0, k1 };

    println!("offset,norme,rappel,cos1,cos10,ecart");
    for q in &requetes {
        let norme = q.iter().map(|x| x * x).sum::<f32>().sqrt();
        // k+1 puis on retire le nœud lui-même (cosinus ~1,0) : sans ça, le self
        // gonfle le rappel de 1/k et cos1 vaut toujours 1,0.
        let ref_plein: Vec<(NodeOffset, f32)> = index.chercher(q, k + 1, exact);
        let soi: NodeOffset = ref_plein.first().map(|(o, _)| *o).unwrap_or(0);
        let reference: Vec<(NodeOffset, f32)> = ref_plein.into_iter().skip(1).collect();
        let ref_offsets: Vec<NodeOffset> = reference.iter().map(|(o, _)| *o).collect();
        let obtenu: Vec<NodeOffset> = index
            .chercher(q, k + 1, mesure)
            .into_iter()
            .map(|(o, _)| o)
            .filter(|o| *o != soi)
            .take(k)
            .collect();
        let inter = obtenu.iter().filter(|o| ref_offsets.contains(o)).count();
        let rappel = inter as f64 / k as f64;
        let cos1 = reference.first().map(|(_, c)| *c).unwrap_or(0.0);
        let cos10 = reference.last().map(|(_, c)| *c).unwrap_or(0.0);
        let ecart = cos1 - cos10;
        println!("{soi},{norme:.6},{rappel:.4},{cos1:.6},{cos10:.6},{ecart:.6}");
    }
    Ok(())
}
