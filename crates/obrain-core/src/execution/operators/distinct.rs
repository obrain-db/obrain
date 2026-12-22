//! Distinct operator for removing duplicate rows.
//!
//! This module provides:
//! - `DistinctOperator`: Removes duplicate rows based on all or specified columns

use std::hash::{BuildHasher, RandomState};

use arcstr::ArcStr;
use hashbrown::HashTable;
use hashbrown::hash_table::Entry;
use obrain_common::types::{LogicalType, Value};

use super::{Operator, OperatorResult};
use crate::execution::DataChunk;
use crate::execution::chunk::DataChunkBuilder;
use crate::execution::vector::{NatureDeCle, ValueVector};

/// A row key for duplicate detection.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RowKey(Vec<KeyPart>);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum KeyPart {
    Null,
    Bool(bool),
    /// Un entier, ou un identifiant avec sa nature : un nœud et une arête de même
    /// numéro sont deux valeurs (obrain#507).
    Int64(i64, NatureDeCle),
    /// Flottant encodé par son motif binaire (`f64::to_bits`, injectif).
    /// La variante dédiée évite la collision de type avec `Int64` : avant,
    /// `Float64(2.0)` et l'entier portant le même motif binaire
    /// (4611686018427387904) formaient la MÊME clé et DISTINCT les
    /// confondait. Mêmes conventions que `GroupKeyPart::Float64Bits` :
    /// NaN de même motif dédupliqués ensemble, +0.0 et -0.0 distincts.
    Float64Bits(u64),
    /// ArcStr : le clone est un incrément de refcompte — l'ancien
    /// `s.to_string()` allouait une copie PAR LIGNE, mesuré par la revue
    /// vague 3 comme le poste dominant du DISTINCT sur colonnes chaîne
    /// (banc_comparateurs, 100k lignes). Mêmes Eq/Hash (par contenu).
    String(ArcStr),
    /// `ZonedDatetime` par son instant UTC (microsecondes) : deux écritures
    /// du même instant (`…02:00+02:00`, `…00:00Z`) sont UNE valeur, comme
    /// le disent `ZonedDatetime::eq` et `value_cmp::egalite_structurelle`
    /// (obrain#183 : `datetime()` rend désormais une valeur zonée).
    ZonedInstant(i64),
}

impl RowKey {
    /// Creates a row key from specified columns.
    fn from_row(chunk: &DataChunk, row: usize, columns: &[usize]) -> Self {
        let parts: Vec<KeyPart> = columns
            .iter()
            .map(|&col_idx| {
                let colonne = chunk.column(col_idx);
                let nature = NatureDeCle(colonne.and_then(ValueVector::nature));
                colonne
                    .and_then(|col| col.get_value(row))
                    .map_or(KeyPart::Null, |v| match v {
                        Value::Null => KeyPart::Null,
                        Value::Bool(b) => KeyPart::Bool(b),
                        Value::Int64(i) => KeyPart::Int64(i, nature),
                        Value::Float64(f) => KeyPart::Float64Bits(f.to_bits()),
                        Value::String(s) => KeyPart::String(s.clone()),
                        Value::ZonedDatetime(z) => {
                            KeyPart::ZonedInstant(z.as_timestamp().as_micros())
                        }
                        _ => KeyPart::String(ArcStr::from(format!("{v:?}"))),
                    })
            })
            .collect();
        RowKey(parts)
    }

    /// Les deux lignes sont-elles la même ? Oui si leurs parties sont égales, à la
    /// nature près des identifiants dont une colonne ne l'a pas dite.
    fn rejoint(&self, autre: &Self) -> bool {
        self.0.len() == autre.0.len()
            && self.0.iter().zip(&autre.0).all(|(a, b)| match (a, b) {
                (KeyPart::Int64(x, nature), KeyPart::Int64(y, autre)) => {
                    x == y && nature.compatible(*autre)
                }
                (a, b) => a == b,
            })
    }

    /// Prend les natures que `autre`, la même ligne, est la première à dire.
    fn retenir_les_natures(&mut self, autre: &Self) {
        for (a, b) in self.0.iter_mut().zip(&autre.0) {
            if let (KeyPart::Int64(_, nature), KeyPart::Int64(_, autre)) = (a, b) {
                nature.retenir(*autre);
            }
        }
    }

    /// Creates a row key from all columns.
    fn from_all_columns(chunk: &DataChunk, row: usize) -> Self {
        let columns: Vec<usize> = (0..chunk.column_count()).collect();
        Self::from_row(chunk, row, &columns)
    }
}

/// Distinct operator.
///
/// Removes duplicate rows from the input. Can operate on all columns or a subset.
pub struct DistinctOperator {
    /// Child operator.
    child: Box<dyn Operator>,
    /// Columns to consider for uniqueness (None = all columns).
    distinct_columns: Option<Vec<usize>>,
    /// Output schema.
    output_schema: Vec<LogicalType>,
    /// Set of seen row keys.
    seen: HashTable<RowKey>,
    hacheur: RandomState,
}

impl DistinctOperator {
    /// Creates a new distinct operator that considers all columns.
    pub fn new(child: Box<dyn Operator>, output_schema: Vec<LogicalType>) -> Self {
        Self {
            child,
            distinct_columns: None,
            output_schema,
            seen: HashTable::new(),
            hacheur: RandomState::new(),
        }
    }

    /// Creates a distinct operator that considers only specified columns.
    pub fn on_columns(
        child: Box<dyn Operator>,
        columns: Vec<usize>,
        output_schema: Vec<LogicalType>,
    ) -> Self {
        Self {
            child,
            distinct_columns: Some(columns),
            output_schema,
            seen: HashTable::new(),
            hacheur: RandomState::new(),
        }
    }
}

impl DistinctOperator {
    /// Note la ligne, et rend `true` si c'est la première fois qu'on la voit.
    fn premiere_fois(&mut self, key: RowKey) -> bool {
        let hacher = |key: &RowKey| self.hacheur.hash_one(key);
        match self
            .seen
            .entry(hacher(&key), |vue| vue.rejoint(&key), hacher)
        {
            Entry::Occupied(mut vue) => {
                vue.get_mut().retenir_les_natures(&key);
                false
            }
            Entry::Vacant(libre) => {
                libre.insert(key);
                true
            }
        }
    }
}

impl Operator for DistinctOperator {
    fn next(&mut self) -> OperatorResult {
        loop {
            super::verifier_annulation()?;
            let Some(chunk) = self.child.next()? else {
                return Ok(None);
            };

            let mut builder = DataChunkBuilder::with_capacity(&self.output_schema, 2048);

            for row in chunk.selected_indices() {
                let key = match &self.distinct_columns {
                    Some(cols) => RowKey::from_row(&chunk, row, cols),
                    None => RowKey::from_all_columns(&chunk, row),
                };

                if self.premiere_fois(key) {
                    // New unique row - copy it
                    for col_idx in 0..chunk.column_count() {
                        if let (Some(src_col), Some(dst_col)) =
                            (chunk.column(col_idx), builder.column_mut(col_idx))
                        {
                            src_col.copy_row_to(row, dst_col);
                        }
                    }
                    builder.advance_row();

                    if builder.is_full() {
                        return Ok(Some(builder.finish()));
                    }
                }
            }

            if builder.row_count() > 0 {
                return Ok(Some(builder.finish()));
            }
            // If no unique rows in this chunk, continue to next
        }
    }

    fn reset(&mut self) {
        self.child.reset();
        self.seen.clear();
    }

    fn name(&self) -> &'static str {
        "Distinct"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::chunk::DataChunkBuilder;

    struct MockOperator {
        chunks: Vec<DataChunk>,
        position: usize,
    }

    impl MockOperator {
        fn new(chunks: Vec<DataChunk>) -> Self {
            Self {
                chunks,
                position: 0,
            }
        }
    }

    impl Operator for MockOperator {
        fn next(&mut self) -> OperatorResult {
            if self.position < self.chunks.len() {
                let chunk = std::mem::replace(&mut self.chunks[self.position], DataChunk::empty());
                self.position += 1;
                Ok(Some(chunk))
            } else {
                Ok(None)
            }
        }

        fn reset(&mut self) {
            self.position = 0;
        }

        fn name(&self) -> &'static str {
            "Mock"
        }
    }

    fn create_chunk_with_duplicates() -> DataChunk {
        let mut builder = DataChunkBuilder::new(&[LogicalType::Int64, LogicalType::String]);

        let data = [
            (1i64, "a"),
            (2, "b"),
            (1, "a"), // Duplicate
            (3, "c"),
            (2, "b"), // Duplicate
            (1, "a"), // Duplicate
        ];

        for (num, text) in data {
            builder.column_mut(0).unwrap().push_int64(num);
            builder.column_mut(1).unwrap().push_string(text);
            builder.advance_row();
        }

        builder.finish()
    }

    #[test]
    fn test_distinct_all_columns() {
        let mock = MockOperator::new(vec![create_chunk_with_duplicates()]);

        let mut distinct = DistinctOperator::new(
            Box::new(mock),
            vec![LogicalType::Int64, LogicalType::String],
        );

        let mut results = Vec::new();
        while let Some(chunk) = distinct.next().unwrap() {
            for row in chunk.selected_indices() {
                let num = chunk.column(0).unwrap().get_int64(row).unwrap();
                let text = chunk
                    .column(1)
                    .unwrap()
                    .get_string(row)
                    .unwrap()
                    .to_string();
                results.push((num, text));
            }
        }

        // Should have 3 unique rows
        assert_eq!(results.len(), 3);

        // Sort for consistent comparison
        results.sort();
        assert_eq!(
            results,
            vec![
                (1, "a".to_string()),
                (2, "b".to_string()),
                (3, "c".to_string()),
            ]
        );
    }

    #[test]
    fn test_distinct_single_column() {
        let mock = MockOperator::new(vec![create_chunk_with_duplicates()]);

        let mut distinct = DistinctOperator::on_columns(
            Box::new(mock),
            vec![0], // Only consider first column
            vec![LogicalType::Int64, LogicalType::String],
        );

        let mut results = Vec::new();
        while let Some(chunk) = distinct.next().unwrap() {
            for row in chunk.selected_indices() {
                let num = chunk.column(0).unwrap().get_int64(row).unwrap();
                results.push(num);
            }
        }

        // Should have 3 unique values in column 0
        results.sort_unstable();
        assert_eq!(results, vec![1, 2, 3]);
    }

    #[test]
    fn test_distinct_across_chunks() {
        // Create two chunks with overlapping values
        let mut builder1 = DataChunkBuilder::new(&[LogicalType::Int64]);
        for i in [1, 2, 3] {
            builder1.column_mut(0).unwrap().push_int64(i);
            builder1.advance_row();
        }

        let mut builder2 = DataChunkBuilder::new(&[LogicalType::Int64]);
        for i in [2, 3, 4] {
            builder2.column_mut(0).unwrap().push_int64(i);
            builder2.advance_row();
        }

        let mock = MockOperator::new(vec![builder1.finish(), builder2.finish()]);

        let mut distinct = DistinctOperator::new(Box::new(mock), vec![LogicalType::Int64]);

        let mut results = Vec::new();
        while let Some(chunk) = distinct.next().unwrap() {
            for row in chunk.selected_indices() {
                let num = chunk.column(0).unwrap().get_int64(row).unwrap();
                results.push(num);
            }
        }

        // Should have 4 unique values: 1, 2, 3, 4
        results.sort_unstable();
        assert_eq!(results, vec![1, 2, 3, 4]);
    }
}
