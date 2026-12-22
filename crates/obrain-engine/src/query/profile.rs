//! PROFILE statement: per-operator execution metrics.
//!
//! After a profiled query executes, the results are collected into a
//! [`ProfileNode`] tree that mirrors the physical operator tree, annotated
//! with actual row counts, timing, and call counts.
//!
//! L'arbre est rebâti à partir de ce que le planificateur a RÉELLEMENT
//! planifié — une entrée par appel de `plan_operator`, avec sa profondeur —
//! et non en rejouant l'arbre logique. Voir [`build_profile_tree`].

use std::fmt::Write;
use std::sync::Arc;

use obrain_common::types::{LogicalType, Value};
use obrain_core::execution::profile::{ProfileStats, SharedProfileStats};
use parking_lot::Mutex;

use crate::database::QueryResult;

/// A node in the profile output tree, corresponding to one physical operator.
#[derive(Debug)]
pub struct ProfileNode {
    /// Operator name (e.g., "NodeScan", "Filter", "Expand").
    pub name: String,
    /// Display label (e.g., "(n:Person)", "(n.age > 25) [label-first]").
    pub label: String,
    /// Shared stats handle, populated during execution.
    pub stats: SharedProfileStats,
    /// Child nodes.
    pub children: Vec<ProfileNode>,
}

/// An entry collected during physical planning, used to build the profile tree.
pub struct ProfileEntry {
    /// Operator name from `Operator::name()`.
    pub name: String,
    /// Human-readable label from the logical operator.
    pub label: String,
    /// Shared stats handle passed to the `ProfiledOperator` wrapper.
    pub stats: SharedProfileStats,
    /// Profondeur de l'appel de `plan_operator` qui a produit cette entrée :
    /// 0 pour la racine du plan, 1 pour ce qu'elle a planifié, etc.
    pub profondeur: usize,
}

impl ProfileEntry {
    /// Creates a new profile entry with fresh (empty) stats.
    pub fn new(name: &str, label: String, profondeur: usize) -> (Self, SharedProfileStats) {
        let stats = Arc::new(Mutex::new(ProfileStats::default()));
        let entry = Self {
            name: name.to_string(),
            label,
            stats: Arc::clone(&stats),
            profondeur,
        };
        (entry, stats)
    }
}

/// Rebâtit l'arbre de profil à partir des entrées collectées pendant la
/// planification physique.
///
/// Les entrées arrivent en **post-ordre** (les enfants avant leur parent),
/// chacune avec la profondeur de l'appel de `plan_operator` qui l'a produite.
/// Une entrée adopte donc toutes celles, plus profondes qu'elle, qui la
/// précèdent et n'ont pas encore de parent.
///
/// POURQUOI PAS L'ARBRE LOGIQUE (#189). La version précédente parcourait le
/// plan LOGIQUE et consommait une entrée par nœud, en supposant qu'à chaque
/// opérateur logique répondait un appel de `plan_operator`. Ce n'est pas le
/// cas : un agrégat sur un balayage se planifie d'un seul tenant, un filtre
/// planifie lui-même le balayage qu'il recouvre, une chaîne d'expansions tient
/// en un opérateur. Il manquait alors une entrée, et un `expect` faisait
/// PANIQUER la requête — après son exécution, écritures comprises. Mesuré sur
/// `fc29796c` : `PROFILE MATCH (n:File) RETURN count(n)` panique, comme
/// `PROFILE MERGE`, `PROFILE UNWIND` et cinq autres formes sur dix-huit.
///
/// L'arbre rendu est celui des opérateurs PHYSIQUES réellement posés : un
/// opérateur logique absorbé par son parent n'y figure pas, et ses lignes sont
/// comptées par ce parent.
///
/// Ne panique jamais. Une liste vide, ou plusieurs racines — ce que le
/// planificateur ne produit pas pour un plan abouti — rendent un nœud `Plan`
/// qui les tient toutes, plutôt qu'une erreur après exécution.
pub fn build_profile_tree(entries: impl IntoIterator<Item = ProfileEntry>) -> ProfileNode {
    let mut pile: Vec<(usize, ProfileNode)> = Vec::new();
    for entry in entries {
        let mut enfants = Vec::new();
        while pile
            .last()
            .is_some_and(|(profondeur, _)| *profondeur > entry.profondeur)
        {
            if let Some((_, enfant)) = pile.pop() {
                enfants.push(enfant);
            }
        }
        enfants.reverse();
        pile.push((
            entry.profondeur,
            ProfileNode {
                name: entry.name,
                label: entry.label,
                stats: entry.stats,
                children: enfants,
            },
        ));
    }
    if pile.len() == 1
        && let Some((_, racine)) = pile.pop()
    {
        return racine;
    }
    ProfileNode {
        name: "Plan".to_string(),
        label: String::new(),
        stats: Arc::new(Mutex::new(ProfileStats::default())),
        children: pile.into_iter().map(|(_, noeud)| noeud).collect(),
    }
}

/// Formats a `ProfileNode` tree into a human-readable text representation
/// and wraps it in a `QueryResult` with a single "profile" column.
pub fn profile_result(root: &ProfileNode, total_time_ms: f64) -> QueryResult {
    let mut output = String::new();
    format_node(&mut output, root, 0);
    let _ = writeln!(output);
    let _ = write!(output, "Total time: {total_time_ms:.2}ms");

    QueryResult {
        columns: vec!["profile".to_string()],
        column_types: vec![LogicalType::String],
        rows: vec![vec![Value::String(output.into())]],
        execution_time_ms: Some(total_time_ms),
        rows_scanned: None,
        status_message: None,
        gql_status: obrain_common::utils::GqlStatus::SUCCESS,
    }
}

/// Recursively formats a profile node with indentation.
fn format_node(out: &mut String, node: &ProfileNode, depth: usize) {
    let indent = "  ".repeat(depth);

    // Compute self-time before locking stats (self_time_ns also locks).
    let self_time_ns = self_time_ns(node);
    let self_time_ms = self_time_ns as f64 / 1_000_000.0;

    let rows_out = node.stats.lock().rows_out;

    let _ = writeln!(
        out,
        "{indent}{name} ({label})  rows={rows}  time={time:.2}ms",
        name = node.name,
        label = node.label,
        rows = rows_out,
        time = self_time_ms,
    );

    for child in &node.children {
        format_node(out, child, depth + 1);
    }
}

/// Computes self-time: wall time minus children's wall time.
fn self_time_ns(node: &ProfileNode) -> u64 {
    let own_time = node.stats.lock().time_ns;
    let child_time: u64 = node.children.iter().map(|c| c.stats.lock().time_ns).sum();
    own_time.saturating_sub(child_time)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entree(nom: &str, profondeur: usize) -> ProfileEntry {
        ProfileEntry::new(nom, String::new(), profondeur).0
    }

    /// L'arbre comme une chaîne : `Nom(enfant, enfant)`.
    fn forme(n: &ProfileNode) -> String {
        if n.children.is_empty() {
            n.name.clone()
        } else {
            let enfants: Vec<String> = n.children.iter().map(forme).collect();
            format!("{}({})", n.name, enfants.join(", "))
        }
    }

    #[test]
    fn une_chaine_d_operateurs_se_rebatit_en_profondeur() {
        let arbre =
            build_profile_tree([entree("Scan", 2), entree("Filter", 1), entree("Return", 0)]);
        assert_eq!(forme(&arbre), "Return(Filter(Scan))");
    }

    #[test]
    fn deux_enfants_gardent_leur_ordre_et_leurs_sous_arbres() {
        // Join(Filter(ScanA), ScanB) sous Return, en post-ordre.
        let arbre = build_profile_tree([
            entree("ScanA", 3),
            entree("Filter", 2),
            entree("ScanB", 2),
            entree("Join", 1),
            entree("Return", 0),
        ]);
        assert_eq!(forme(&arbre), "Return(Join(Filter(ScanA), ScanB))");
    }

    /// Un opérateur logique absorbé par son parent ne laisse pas d'entrée :
    /// l'enfant restant se rattache au premier ancêtre qui en a une, même si
    /// un niveau manque entre les deux.
    #[test]
    fn un_niveau_absent_ne_casse_pas_le_rattachement() {
        let arbre = build_profile_tree([entree("Scan", 3), entree("Return", 0)]);
        assert_eq!(forme(&arbre), "Return(Scan)");
    }

    /// Le cas qui faisait paniquer : une seule entrée pour tout le plan.
    #[test]
    fn une_seule_entree_est_la_racine() {
        let arbre = build_profile_tree([entree("Aggregate", 0)]);
        assert_eq!(forme(&arbre), "Aggregate");
    }

    #[test]
    fn rien_ou_plusieurs_racines_ne_paniquent_pas() {
        assert_eq!(forme(&build_profile_tree([])), "Plan");
        let arbre = build_profile_tree([entree("A", 0), entree("B", 0)]);
        assert_eq!(forme(&arbre), "Plan(A, B)");
    }
}
