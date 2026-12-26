//! # search_by_role — « qui joue le même rôle structurel, ailleurs »
//!
//! Forme de recherche n°3 (objectif « formes de recherche pour l'IA ») : étant
//! donné un nœud, classe les autres nœuds par similarité de RÔLE STRUCTUREL —
//! indépendamment de leur contenu (labels, propriétés, valeurs).
//!
//! ## Sémantique (v1, proposition `docs/PROPOSAL-SEARCH-BY-ROLE-2026-09-05.md`)
//!
//! Descripteur de rôle du nœud `u` = **HKS 3 échelles** `[h(t_local),
//! h(t_meso), h(t_global)]` (diagonale du noyau de chaleur — `geometric.rs`),
//! invariant au contenu par construction (adjacence seule). Distance entre
//! rôles : `hks_distance` (plus petite = même rôle). `label` optionnel :
//! restreindre les candidats à un label (« trouve le twin dans l'autre
//! composant »).
//!
//! Lecture pure : CSR + diffusions HKS en mémoire, aucune mutation, aucun
//! refresh. Coût dominant = `compute_hks_descriptors` (CSR + 3 diffusions) :
//! MESURÉ sur dgx, degré moyen ≈ 8, 661 ms à 10⁵ nœuds et 8,35 s à 10⁶ nœuds
//! (voir `# Bench budget` dans `geometric.rs`) ; l'ancien « ~112 ms » décrivait
//! l'opérateur d'avant #305.
//!
//! ## Opérateur et conséquence sur le rôle (#346, décision : VOULU)
//!
//! La diffusion utilise le laplacien normalisé `L_sym = I − D^{-1/2} A D^{-1/2}`
//! (et non `L = D − A`) : son spectre est dans [0, 2] quel que soit le degré, ce
//! qui rend le développement de Tchebychev stable sans connaître `d_max`.
//! Contrepartie : le descripteur est invariant d'échelle en degré. Sur une
//! étoile, `HKS(hub, t) = (1 + e^{-2t}) / 2` pour tout degré (0,5 à `t = 10`
//! avec 8 comme avec 200 feuilles) : `search_by_role` ne sépare PAS un hub de 8
//! feuilles d'un hub de 200. Le degré brut n'est pas encodé ; les valeurs ne
//! sont pas comparables à celles d'avant #305 (sidecar `HKS1`).
//!
//! # Surfaces
//!
//! - [`ObrainDB::search_by_role`](crate::ObrainDB::search_by_role) — méthode moteur.
//! - `CALL obrain.search_by_role(node_id, limit, label)`
//!   YIELD node_id, distance — procédure GQL classée LECTURE.

use std::sync::{Arc, Weak};

use obrain_common::types::Value;
use obrain_common::utils::error::{Error, Result};
use obrain_core::graph::GraphStore;
use obrain_substrate::SubstrateStore;
use obrain_substrate::geometric::CsrAdjacency;

use crate::query::plan::LogicalExpression;

/// Cap de `limit`.
pub const SEARCH_BY_ROLE_MAX_LIMIT: usize = 10_000;
/// Défaut de `limit`.
pub const SEARCH_BY_ROLE_DEFAULT_LIMIT: usize = 20;

/// Une ligne de résultat `search_by_role`.
#[derive(Debug, Clone, PartialEq)]
pub struct RoleMatch {
    /// Nœud candidat (slot substrate).
    pub node_id: u64,
    /// Distance de rôle HKS (0 = rôle identique).
    pub distance: f32,
}

/// Les derniers descripteurs calculés, avec le graphe dont ils viennent. Le premier
/// `search_by_role` d'un processus paie le calcul global (~776 ms sur runtime-dev) ; les
/// suivants, sur le même graphe, n'ont plus que le classement.
struct RolesGardes {
    /// Le graphe tel que lu. Faible, pour ne pas le garder en vie ; et tant que cette poignée
    /// existe, aucun autre graphe ne peut prendre son adresse.
    graphe: Weak<CsrAdjacency>,
    /// [`CsrAdjacency::empreinte_du_graphe`], pour un graphe relu à l'identique.
    empreinte: u64,
    descripteurs: Arc<Vec<[f32; 3]>>,
}

/// Le cache était à la clé (adresse du store, nombre de places de relations) : une autre base
/// ouverte à la même adresse recevait les rôles de la précédente, et une suppression de
/// relations ne se voyait pas (obrain#684).
static HKS_CACHE: std::sync::Mutex<Option<RolesGardes>> = std::sync::Mutex::new(None);

/// Nom du sidecar de cache des descripteurs HKS (persistance froide).
const HKS_CACHE_FILENAME: &str = "substrate.hks_cache";
/// "HKS2" : l'intégrateur HKS est passé d'Euler explicite à Tchebychev
/// sur le laplacien normalisé symétrisé (#288). "HKS3" : l'empreinte est celle du graphe, non
/// plus le nombre de places de relations (#684). Un sidecar d'une version antérieure est
/// ignoré, donc recalculé.
const HKS_CACHE_MAGIC: &[u8; 4] = b"HKS3";

/// Chemin du store (répertoire substrate).
fn store_dir(substrate: &SubstrateStore) -> std::path::PathBuf {
    let sub = substrate.writer().substrate();
    sub.lock().path().to_path_buf()
}

/// Les descripteurs de rôle du graphe présent : gardés en mémoire, sinon lus dans
/// `substrate.hks_cache` (1,7 Mo en ~ms au lieu de ~845 ms sur runtime-dev), sinon calculés
/// puis écrits (fichier temporaire et `rename`, le dernier écrivain gagne).
fn hks_descriptors_cached(substrate: &SubstrateStore) -> Arc<Vec<[f32; 3]>> {
    let graphe = substrate.csr_cached();
    let mut cache = (HKS_CACHE.lock()).unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(garde) = &*cache
        && std::ptr::eq(garde.graphe.as_ptr(), Arc::as_ptr(&graphe))
    {
        return Arc::clone(&garde.descripteurs);
    }
    let empreinte = graphe.empreinte_du_graphe();
    let connus = (cache.as_ref())
        .filter(|garde| garde.empreinte == empreinte)
        .map(|garde| Arc::clone(&garde.descripteurs));
    drop(cache);
    let descripteurs = connus.unwrap_or_else(|| {
        let chemin = store_dir(substrate).join(HKS_CACHE_FILENAME);
        Arc::new(lire_descripteurs(&chemin, empreinte).unwrap_or_else(|| {
            let calcules = obrain_substrate::geometric::hks_descriptors_csr(&graphe);
            if !substrate.est_lecture_seule() {
                ecrire_descripteurs(&chemin, empreinte, &calcules);
            }
            calcules
        }))
    });
    cache = (HKS_CACHE.lock()).unwrap_or_else(std::sync::PoisonError::into_inner);
    *cache = Some(RolesGardes {
        graphe: Arc::downgrade(&graphe),
        empreinte,
        descripteurs: Arc::clone(&descripteurs),
    });
    descripteurs
}

/// Le sidecar, s'il décrit ce graphe. `None` : absent, d'une autre version, d'un autre graphe
/// ou incomplet.
fn lire_descripteurs(chemin: &std::path::Path, empreinte: u64) -> Option<Vec<[f32; 3]>> {
    let octets = std::fs::read(chemin).ok()?;
    let corps = (octets.strip_prefix(HKS_CACHE_MAGIC)?).strip_prefix(&empreinte.to_le_bytes())?;
    let (nombre, corps) = corps.split_first_chunk::<4>()?;
    if corps.len() != (u32::from_le_bytes(*nombre) as usize).checked_mul(12)? {
        return None;
    }
    let (descripteurs, _) = corps.as_chunks::<12>();
    Some(
        (descripteurs.iter())
            .map(|d| {
                std::array::from_fn(|k| f32::from_le_bytes(std::array::from_fn(|o| d[4 * k + o])))
            })
            .collect(),
    )
}

fn ecrire_descripteurs(chemin: &std::path::Path, empreinte: u64, descripteurs: &[[f32; 3]]) {
    let mut octets = Vec::with_capacity(16 + descripteurs.len() * 12);
    octets.extend_from_slice(HKS_CACHE_MAGIC);
    octets.extend_from_slice(&empreinte.to_le_bytes());
    octets.extend_from_slice(&(descripteurs.len() as u32).to_le_bytes());
    for valeur in descripteurs.iter().flatten() {
        octets.extend_from_slice(&valeur.to_le_bytes());
    }
    let temporaire = chemin.with_extension(format!("tmp{}", std::process::id()));
    let _ =
        std::fs::write(&temporaire, &octets).and_then(|()| std::fs::rename(&temporaire, chemin));
}

/// Calcule le classement des nœuds de rôle structurel le plus proche de
/// `anchor` (HKS 3 échelles). `label = Some(l)` restreint les candidats aux
/// nœuds portant le label `l`. L'ancre elle-même est exclue. O(CSR+HKS) +
/// O(k log k).
pub fn compute_search_by_role(
    substrate: &SubstrateStore,
    anchor: obrain_common::types::NodeId,
    limit: usize,
    label: Option<&str>,
) -> Result<Vec<RoleMatch>> {
    let descriptors = hks_descriptors_cached(substrate);
    // Calculés sur le même graphe, avant que des nœuds sans relation s'y ajoutent.
    let descripteur = |n: u64| {
        let connu = descriptors.get(n as usize).copied();
        connu.unwrap_or(obrain_substrate::geometric::HKS_ISOLE)
    };
    let hw = substrate.slot_high_water() as usize;
    if anchor.0 == 0 || (anchor.0 as usize) >= hw {
        return Err(Error::Internal(format!(
            "search_by_role: nœud {} hors registre (0 < slot < {hw})",
            anchor.0
        )));
    }
    let anchor_desc = descripteur(anchor.0);
    // Descripteur dégénéré (NaN/±inf — diffusion instable ou nœud hors
    // graphe) : l'ancre n'est pas comparable → erreur explicite.
    if !anchor_desc.iter().all(|v| v.is_finite()) {
        return Err(Error::Internal(format!(
            "search_by_role: l'ancre {} n'a pas de descripteur HKS fini (nœud isolé ou diffusion instable)",
            anchor.0
        )));
    }

    // Candidats : les nœuds de la base, ou ceux du label. Pas les places 1..hw : celles d'un
    // nœud supprimé ou jamais écrit ont un descripteur de nœud isolé, et sortaient au classement.
    let candidates = (label.map_or_else(|| substrate.node_ids(), |l| substrate.nodes_by_label(l)))
        .into_iter()
        .map(|n| n.0)
        .filter(|&n| n != anchor.0 && (n as usize) < hw)
        .filter(|&n| descripteur(n).iter().all(|v| v.is_finite()));

    // Distance brute HKS (le bruit de l'estimateur Hutchinson ~0,1-0,2 ne
    // sépare pas seul deux formes voisines : cf. proposition §5 R1).
    let mut raw: Vec<(u64, f32)> = candidates
        .map(|n| {
            (
                n,
                obrain_substrate::geometric::hks_distance(&anchor_desc, &descripteur(n)),
            )
        })
        .collect();
    // Comparateur TOTAL (total_cmp) : les descripteurs HKS peuvent contenir
    // des NaN (nœuds isolés) — partial_cmp rendrait un ordre non total et le
    // tri paniquerait (« user-provided comparison function »).
    raw.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

    // PRÉ-RANK BORNÉ puis RE-RANK augmenté : la distance de rôle finale =
    // hks + λ·|clustering(ancre) − clustering(candidat)| — la clustering
    // sépare nettement hub de clique (≈1) de hub d'étoile (0) là où la seule
    // HKS reste dans le bruit. Clustering calculée sur le pré-rank (2×limit)
    // seulement → coût borné (voisinages locaux, degré plafonné).
    const CLUSTER_LAMBDA: f32 = 0.25;
    const CLUSTER_MAX_DEGREE: usize = 2048;
    let cluster_of = |sub: &SubstrateStore, n: u64| -> f32 {
        let nbrs: Vec<u64> = {
            let mut vu = std::collections::HashSet::new();
            for (t, _) in sub.edges_from(
                obrain_common::types::NodeId(n),
                obrain_core::graph::Direction::Both,
            ) {
                if t.0 != n && vu.insert(t.0) && vu.len() > CLUSTER_MAX_DEGREE {
                    break;
                }
            }
            vu.into_iter().collect()
        };
        let d = nbrs.len();
        if d < 2 {
            return 0.0;
        }
        // Degré trop grand → cluster inconnu (neutre) plutôt qu'un O(Σd) fou.
        if d > CLUSTER_MAX_DEGREE {
            return 0.5;
        }
        let set: std::collections::HashSet<u64> = nbrs.iter().copied().collect();
        let mut triangles: u64 = 0;
        for a in &nbrs {
            for (t, _) in sub.edges_from(
                obrain_common::types::NodeId(*a),
                obrain_core::graph::Direction::Both,
            ) {
                if t.0 != n && set.contains(&t.0) {
                    triangles += 1;
                }
            }
        }
        let pairs = d as f64 * (d as f64 - 1.0);
        (triangles as f64 / pairs) as f32 // triangles comptés 2× (a→b et b→a)
    };
    let anchor_cluster = cluster_of(substrate, anchor.0);

    let keep = raw
        .len()
        .min((limit.max(1) * 2).min(SEARCH_BY_ROLE_MAX_LIMIT));
    let mut out: Vec<RoleMatch> = raw
        .into_iter()
        .take(keep)
        .map(|(n, hks)| RoleMatch {
            node_id: n,
            distance: hks + CLUSTER_LAMBDA * (anchor_cluster - cluster_of(substrate, n)).abs(),
        })
        .collect();
    out.sort_by(|a, b| {
        a.distance
            .total_cmp(&b.distance)
            .then_with(|| a.node_id.cmp(&b.node_id))
    });
    out.truncate(limit.min(SEARCH_BY_ROLE_MAX_LIMIT));
    Ok(out)
}

impl super::ObrainDB {
    /// (2026-09-05) Nœuds au rôle structurel le plus proche de `node_id`
    /// (HKS 3 échelles, invariant au contenu). `label` restreint les
    /// candidats. Nécessite un store substrate.
    pub fn search_by_role(
        &self,
        node_id: u64,
        limit: usize,
        label: Option<&str>,
    ) -> Result<Vec<RoleMatch>> {
        let substrate = self.substrate_store.as_ref().ok_or_else(|| {
            Error::Internal("search_by_role requires a substrate-backed database".to_string())
        })?;
        compute_search_by_role(
            substrate,
            obrain_common::types::NodeId(node_id),
            limit,
            label,
        )
    }
}

/// Exécute `CALL obrain.search_by_role(...)` si le nom matche.
///
/// `Ok(None)` si le nom n'est pas une procédure search_by_role. Erreur
/// explicite si la base n'est pas substrate ou le nœud hors registre.
pub fn try_execute_search_by_role_procedure(
    resolved_name: &str,
    arguments: &[LogicalExpression],
    substrate: Option<&Arc<SubstrateStore>>,
) -> Result<Option<obrain_adapters::plugins::AlgorithmResult>> {
    if resolved_name != "obrain.search_by_role" && resolved_name != "search_by_role" {
        return Ok(None);
    }
    let result = execute_search_by_role(arguments, substrate)?;
    Ok(Some(result))
}

fn arg_u64(arguments: &[LogicalExpression], i: usize, name: &str) -> Result<u64> {
    match arguments.get(i) {
        Some(LogicalExpression::Literal(Value::Int64(v))) if *v >= 0 => Ok(*v as u64),
        _ => Err(Error::Internal(format!(
            "obrain.search_by_role(): argument {i} ({name}) must be a non-negative integer"
        ))),
    }
}

fn arg_usize(
    arguments: &[LogicalExpression],
    i: usize,
    name: &str,
    default: usize,
) -> Result<usize> {
    match arguments.get(i) {
        None => Ok(default),
        Some(LogicalExpression::Literal(Value::Int64(v))) if *v >= 0 => Ok(*v as usize),
        _ => Err(Error::Internal(format!(
            "obrain.search_by_role(): argument {i} ({name}) must be a non-negative integer"
        ))),
    }
}

fn arg_string(arguments: &[LogicalExpression], i: usize, name: &str) -> Result<Option<String>> {
    match arguments.get(i) {
        None => Ok(None),
        Some(LogicalExpression::Literal(Value::String(s))) => Ok(Some(s.to_string())),
        Some(LogicalExpression::Literal(Value::Null))
        | Some(LogicalExpression::Literal(Value::Bool(false))) => Ok(None),
        _ => Err(Error::Internal(format!(
            "obrain.search_by_role(): argument {i} ({name}) must be a string"
        ))),
    }
}

fn execute_search_by_role(
    arguments: &[LogicalExpression],
    substrate: Option<&Arc<SubstrateStore>>,
) -> Result<obrain_adapters::plugins::AlgorithmResult> {
    let node_id = arg_u64(arguments, 0, "node_id")?;
    let limit = arg_usize(arguments, 1, "limit", SEARCH_BY_ROLE_DEFAULT_LIMIT)?;
    let label = arg_string(arguments, 2, "label")?;

    let Some(sub) = substrate else {
        return Err(Error::Internal(
            "obrain.search_by_role requires a substrate-backed database".to_string(),
        ));
    };

    let matches = compute_search_by_role(
        sub,
        obrain_common::types::NodeId(node_id),
        limit,
        label.as_deref(),
    )?;

    let mut result = obrain_adapters::plugins::AlgorithmResult::new(vec![
        "node_id".to_string(),
        "distance".to_string(),
    ]);
    for m in matches {
        result.add_row(vec![
            Value::Int64(m.node_id as i64),
            Value::Float64(f64::from(m.distance)),
        ]);
    }
    Ok(result)
}
