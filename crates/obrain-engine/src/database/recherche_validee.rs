//! Une recherche par index, vue d'une session (obrain-db/obrain#712).
//!
//! Un index en mémoire suit l'état courant du store, écritures en cours comprises. Une session
//! ne lit que le validé et ses propres écritures. Les nœuds qu'une autre transaction tient sont
//! peu nombreux : ils se retirent de ce que l'index rend, et se jugent un à un d'après ce que la
//! session a le droit d'en lire.

use std::cmp::Ordering;

use obrain_common::types::{NodeId, PropertyKey, Value};
use obrain_common::utils::error::Result;
use obrain_core::graph::GraphStore;

/// La valeur de `propriete` pour `vue`, si `id` y porte `label`.
pub(crate) fn valeur(
    vue: &dyn GraphStore,
    id: NodeId,
    label: &str,
    propriete: &str,
) -> Option<Value> {
    (vue.node_has_label(id, label) == Some(true))
        .then(|| vue.get_node_property(id, &PropertyKey::new(propriete)))
        .flatten()
}

/// Les `k` premiers pour `vue`, dans l'ordre d'`ordre`.
///
/// `chercher(n)` rend les `n` premiers de l'index. `juger` rend la valeur d'un nœud d'après
/// `vue`, ou `None` s'il ne répond pas.
pub(crate) fn les_premiers<S>(
    vue: &dyn GraphStore,
    k: usize,
    chercher: impl Fn(usize) -> Result<Vec<(NodeId, S)>>,
    juger: impl Fn(NodeId) -> Option<S>,
    ordre: impl Fn(&S, &S) -> Ordering,
) -> Result<Vec<(NodeId, S)>> {
    let mut marge = 0usize;
    loop {
        let mut lu = Ok(Vec::new());
        let demande = k.saturating_add(marge);
        let a_part = vue.read_current(&mut || lu = chercher(demande));
        let mut trouves = lu?;
        if a_part.is_empty() {
            trouves.truncate(k);
            return Ok(trouves);
        }
        // Ceux qu'on retire prenaient la place des suivants.
        if a_part.len() > marge && trouves.len() == demande {
            marge = a_part.len();
            continue;
        }
        let a_part: std::collections::HashSet<NodeId> = a_part.into_iter().collect();
        trouves.retain(|(id, _)| !a_part.contains(id));
        trouves.extend(a_part.into_iter().filter_map(|id| Some((id, juger(id)?))));
        trouves.sort_by(|(i, a), (j, b)| ordre(a, b).then_with(|| i.cmp(j)));
        trouves.truncate(k);
        return Ok(trouves);
    }
}
