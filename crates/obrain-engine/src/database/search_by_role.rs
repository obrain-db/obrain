//! # search_by_role — « qui joue le même rôle structurel, ailleurs »
//!
//! Forme de recherche n°3 (objectif « formes de recherche pour l'IA ») : étant
//! donné un nœud, classe les autres nœuds par similarité de RÔLE STRUCTUREL —
//! indépendamment de leur contenu (labels, propriétés, valeurs).
//!
//! ## Sémantique
//!
//! Le rôle d'un nœud est fait de ses degrés et de ceux de son voisinage, à deux sauts
//! ([`obrain_substrate::roles`], qui dit ce que ce choix vaut, mesuré). La distance est celle
//! des rôles, plus un quart de l'écart entre leurs coefficients de regroupement : elle vaut 0
//! pour deux nœuds de même rôle. `label` restreint les candidats à une étiquette (« trouve le
//! jumeau dans l'autre composant »).
//!
//! Lecture pure. Le premier appel lit tout le graphe, les suivants ne font que classer, tant que
//! personne n'écrit.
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
use obrain_substrate::roles::{self, Role};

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
    /// Distance de rôle (0 = rôle identique).
    pub distance: f32,
}

/// Les derniers rôles calculés, avec le graphe dont ils viennent.
struct RolesGardes {
    /// Le graphe tel que lu. Faible, pour ne pas le garder en vie ; et tant que cette poignée
    /// existe, aucun autre graphe ne peut prendre son adresse.
    graphe: Weak<CsrAdjacency>,
    /// [`CsrAdjacency::empreinte_du_graphe`], pour un graphe relu à l'identique.
    empreinte: u64,
    roles: Arc<Vec<Role>>,
}

/// Le cache était à la clé (adresse du store, nombre de places de relations) : une autre base
/// ouverte à la même adresse recevait les rôles de la précédente, et une suppression de
/// relations ne se voyait pas (obrain#684).
static ROLES: std::sync::Mutex<Option<RolesGardes>> = std::sync::Mutex::new(None);

/// Les rôles du graphe présent : gardés en mémoire, sinon calculés.
fn roles_gardes(substrate: &SubstrateStore) -> Arc<Vec<Role>> {
    let graphe = substrate.csr_cached();
    let mut gardes = (ROLES.lock()).unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(garde) = &*gardes
        && std::ptr::eq(garde.graphe.as_ptr(), Arc::as_ptr(&graphe))
    {
        return Arc::clone(&garde.roles);
    }
    let empreinte = graphe.empreinte_du_graphe();
    let connus = (gardes.as_ref())
        .filter(|garde| garde.empreinte == empreinte)
        .map(|garde| Arc::clone(&garde.roles));
    drop(gardes);
    let roles = connus.unwrap_or_else(|| {
        oublier_l_ancien_fichier(substrate);
        Arc::new(roles::roles(&graphe))
    });
    gardes = (ROLES.lock()).unwrap_or_else(std::sync::PoisonError::into_inner);
    *gardes = Some(RolesGardes {
        graphe: Arc::downgrade(&graphe),
        empreinte,
        roles: Arc::clone(&roles),
    });
    roles
}

/// Les rôles se gardaient dans un fichier de la base, douze octets par nœud, quand les calculer
/// prenait des dizaines de secondes. Plus rien ne le lit.
fn oublier_l_ancien_fichier(substrate: &SubstrateStore) {
    if !substrate.est_lecture_seule() {
        let base = substrate.writer().substrate().lock().path().to_path_buf();
        let _ = std::fs::remove_file(base.join("substrate.hks_cache"));
    }
}

/// Calcule le classement des nœuds de rôle structurel le plus proche de
/// `anchor`. `label = Some(l)` restreint les candidats aux nœuds portant le
/// label `l`. L'ancre elle-même est exclue.
pub fn compute_search_by_role(
    substrate: &SubstrateStore,
    anchor: obrain_common::types::NodeId,
    limit: usize,
    label: Option<&str>,
) -> Result<Vec<RoleMatch>> {
    let roles = roles_gardes(substrate);
    // Calculés sur le même graphe, avant que des nœuds sans relation s'y ajoutent.
    let role = |n: u64| roles.get(n as usize).copied().unwrap_or_default();
    let hw = substrate.slot_high_water() as usize;
    if anchor.0 == 0 || (anchor.0 as usize) >= hw {
        return Err(Error::Internal(format!(
            "search_by_role: nœud {} hors registre (0 < slot < {hw})",
            anchor.0
        )));
    }
    let ancre = role(anchor.0);

    // Candidats : les nœuds de la base, ou ceux du label. Pas les places 1..hw : celles d'un
    // nœud supprimé ou jamais écrit ont le rôle d'un nœud isolé, et sortaient au classement.
    let mut raw: Vec<(u64, f32)> = (label
        .map_or_else(|| substrate.node_ids(), |l| substrate.nodes_by_label(l)))
    .into_iter()
    .map(|n| n.0)
    .filter(|&n| n != anchor.0 && (n as usize) < hw)
    .map(|n| (n, roles::distance(&ancre, &role(n))))
    .collect();
    let par_distance =
        |a: &(u64, f32), b: &(u64, f32)| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0));

    // PRÉ-RANK BORNÉ puis RE-RANK augmenté : la distance de rôle finale =
    // rôle + λ·|clustering(ancre) − clustering(candidat)|. Le regroupement
    // sépare ce que les degrés confondent : dans un anneau et dans un triangle,
    // tous valent deux. Calculé sur le pré-rank (2×limit) seulement → coût
    // borné (voisinages locaux, degré plafonné).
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
    if keep < raw.len() {
        raw.select_nth_unstable_by(keep, par_distance);
        raw.truncate(keep);
    }
    let mut out: Vec<RoleMatch> = raw
        .into_iter()
        .map(|(n, ecart)| RoleMatch {
            node_id: n,
            distance: ecart + CLUSTER_LAMBDA * (anchor_cluster - cluster_of(substrate, n)).abs(),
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
    /// (invariant au contenu). `label` restreint les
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
