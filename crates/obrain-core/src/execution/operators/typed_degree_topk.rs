//! Combien de requêtes « les K nœuds les plus reliés » le planificateur a raccourcies.
//!
//! `EXPLAIN` rend le plan logique, que ce raccourci ne change pas : les tests lisent ce compteur.

use std::sync::atomic::{AtomicU64, Ordering};

/// Incrémenté par le planificateur à chaque raccourci.
pub static TYPED_DEGREE_REWRITE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Remet le compteur à zéro. Pour les tests.
pub fn reset_typed_degree_rewrite_counter() {
    TYPED_DEGREE_REWRITE_COUNTER.store(0, Ordering::Relaxed);
}

/// La valeur du compteur.
pub fn typed_degree_rewrite_counter() -> u64 {
    TYPED_DEGREE_REWRITE_COUNTER.load(Ordering::Relaxed)
}
