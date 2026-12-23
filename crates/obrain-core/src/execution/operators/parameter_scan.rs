//! Parameter scan operator for correlated subqueries.
//!
//! Provides a single-row DataChunk of values injected from an outer scope
//! (e.g., the Apply operator). Used as the leaf of inner plans in CALL
//! {subquery} and pattern comprehensions.

use std::sync::Arc;

use obrain_common::types::LogicalType;
use parking_lot::Mutex;

use super::{DataChunk, Operator, OperatorResult};
use crate::execution::vector::ValueVector;
use obrain_common::types::Value;

/// Shared state between [`ApplyOperator`](super::ApplyOperator) and [`ParameterScanOperator`].
///
/// The Apply operator writes the current outer row values here before
/// executing the inner plan. The ParameterScan reads them as its output.
#[derive(Debug)]
pub struct ParameterState {
    /// Column names for the injected parameters.
    pub columns: Vec<String>,
    /// Current row (set by Apply before each inner execution): one single-row
    /// vector per parameter.
    ///
    /// Des vecteurs, pas des [`Value`] : une variable importée peut être une
    /// arête, et une `Value` ne dit pas si l'entier qu'elle porte en désigne une
    /// ou un nœud. `CALL { WITH r … RETURN r.p }` lisait la propriété du nœud de
    /// même identifiant (obrain#507).
    ligne: Mutex<Option<Vec<ValueVector>>>,
}

impl ParameterState {
    /// Creates a new parameter state for the given column names.
    #[must_use]
    pub fn new(columns: Vec<String>) -> Self {
        Self {
            columns,
            ligne: Mutex::new(None),
        }
    }

    /// Sets the current parameters from a row of the outer chunk: parameter `i`
    /// reads column `indices[i]`, and keeps its kind (node, edge or value).
    /// A missing column gives NULL. Called by the Apply operator.
    pub fn set_row(&self, chunk: &DataChunk, row: usize, indices: &[usize]) {
        let ligne = indices
            .iter()
            .map(|&indice| {
                let mut parametre = ValueVector::with_capacity(LogicalType::Any, 1);
                match chunk.column(indice) {
                    Some(colonne) => colonne.copy_row_to(row, &mut parametre),
                    None => parametre.push_value(Value::Null),
                }
                parametre
            })
            .collect();
        *self.ligne.lock() = Some(ligne);
    }

    /// Sets the current parameter values from untyped values.
    ///
    /// Un identifiant y perd sa nature : depuis une ligne de colonnes, passer
    /// par [`Self::set_row`].
    pub fn set_values(&self, values: Vec<Value>) {
        let ligne = values
            .into_iter()
            .map(|valeur| {
                let mut parametre = ValueVector::with_capacity(LogicalType::Any, 1);
                parametre.push_value(valeur);
                parametre
            })
            .collect();
        *self.ligne.lock() = Some(ligne);
    }

    /// Clears the current parameter values.
    pub fn clear(&self) {
        *self.ligne.lock() = None;
    }

    /// Reads the current parameter values without consuming them.
    ///
    /// Plusieurs `ParameterScan` peuvent lire la même ligne externe (les
    /// branches d'un `UNION` dans un `CALL { }`) : une lecture destructive
    /// vidait l'état pour la branche suivante, qui ne rendait rien. Chaque
    /// opérateur n'émet qu'une fois par `reset()`, et `Apply` pose les valeurs
    /// avant chaque `reset()`.
    fn ligne_courante(&self) -> Option<Vec<ValueVector>> {
        self.ligne.lock().clone()
    }
}

/// Operator that emits a single row from externally injected parameter values.
///
/// This is the leaf operator for inner plans in correlated subqueries.
/// The [`ApplyOperator`](super::ApplyOperator) sets parameter values via the shared [`ParameterState`]
/// before each inner plan execution.
pub struct ParameterScanOperator {
    state: Arc<ParameterState>,
    emitted: bool,
}

impl ParameterScanOperator {
    /// Creates a new parameter scan operator.
    #[must_use]
    pub fn new(state: Arc<ParameterState>) -> Self {
        Self {
            state,
            emitted: false,
        }
    }

    /// Returns the shared parameter state (for wiring with Apply).
    #[must_use]
    pub fn state(&self) -> &Arc<ParameterState> {
        &self.state
    }
}

impl Operator for ParameterScanOperator {
    fn next(&mut self) -> OperatorResult {
        if self.emitted {
            return Ok(None);
        }
        self.emitted = true;

        // A single-row DataChunk with one column per parameter. Sans paramètre,
        // c'est encore UNE ligne, sans colonne : la requête a une ligne en cours
        // même quand elle n'a encore nommé aucune variable (`FOREACH … FOREACH …`).
        let Some(columns) = self.state.ligne_courante() else {
            return Ok(None);
        };
        let mut ligne = DataChunk::new(columns);
        ligne.set_count(1);
        Ok(Some(ligne))
    }

    fn reset(&mut self) {
        self.emitted = false;
    }

    fn name(&self) -> &'static str {
        "ParameterScan"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parameter_scan_emits_single_row() {
        let state = Arc::new(ParameterState::new(vec!["x".to_string(), "y".to_string()]));
        let mut op = ParameterScanOperator::new(Arc::clone(&state));

        // Set values
        state.set_values(vec![Value::Int64(42), Value::String("hello".into())]);

        // First call: should emit the row
        let chunk = op.next().unwrap().expect("should emit a chunk");
        assert_eq!(chunk.row_count(), 1);
        assert_eq!(chunk.num_columns(), 2);
        assert_eq!(
            chunk.column(0).unwrap().get_value(0),
            Some(Value::Int64(42))
        );

        // Second call: should be exhausted
        assert!(op.next().unwrap().is_none());
    }

    #[test]
    fn test_parameter_scan_reset() {
        let state = Arc::new(ParameterState::new(vec!["x".to_string()]));
        let mut op = ParameterScanOperator::new(Arc::clone(&state));

        state.set_values(vec![Value::Int64(1)]);
        let _ = op.next().unwrap();
        assert!(op.next().unwrap().is_none());

        // Reset and set new values
        op.reset();
        state.set_values(vec![Value::Int64(2)]);
        let chunk = op.next().unwrap().expect("should emit after reset");
        assert_eq!(chunk.column(0).unwrap().get_value(0), Some(Value::Int64(2)));
    }

    /// Une ligne sans variable est encore une ligne.
    #[test]
    fn sans_parametre_une_ligne_sans_colonne() {
        let state = Arc::new(ParameterState::new(Vec::new()));
        let mut op = ParameterScanOperator::new(Arc::clone(&state));
        assert!(op.next().unwrap().is_none(), "aucune ligne posée");

        op.reset();
        state.set_values(Vec::new());
        let lot = op.next().unwrap().expect("une ligne");
        assert_eq!((lot.row_count(), lot.num_columns()), (1, 0));
        assert!(op.next().unwrap().is_none());
    }

    #[test]
    fn test_parameter_scan_no_values() {
        let state = Arc::new(ParameterState::new(vec!["x".to_string()]));
        let mut op = ParameterScanOperator::new(Arc::clone(&state));

        // No values set: should return None
        assert!(op.next().unwrap().is_none());
    }
}
