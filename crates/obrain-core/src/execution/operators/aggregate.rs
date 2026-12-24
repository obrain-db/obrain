//! Aggregation operators for GROUP BY and aggregation functions.
//!
//! This module provides:
//! - [`HashAggregateOperator`]: Hash-based grouping with aggregation functions
//! - [`SimpleAggregateOperator`]: Global aggregation without GROUP BY
//!
//! Shared types ([`AggregateFunction`], [`AggregateExpr`], [`HashableValue`]) live in
//! the [`super::accumulator`] module.

use indexmap::IndexMap;
use indexmap::map::raw_entry_v1::{RawEntryApiV1, RawEntryMut};
use std::collections::HashSet;
use std::hash::BuildHasher;

use arcstr::ArcStr;
use obrain_common::types::{LogicalType, Value};

use super::accumulator::{AggregateExpr, AggregateFunction, HashableValue};
use super::semantique_agregat::{AggregateSemantics, valeur_sur_ensemble_vide};
use super::{Operator, OperatorError, OperatorResult};
use crate::execution::DataChunk;
use crate::execution::chunk::DataChunkBuilder;
use crate::execution::vector::{NatureDeCle, ValueVector};

/// State for a single aggregation computation.
#[derive(Debug, Clone)]
pub(crate) enum AggregateState {
    /// Count state.
    Count(i64),
    /// Count distinct state (count, seen values).
    CountDistinct(i64, HashSet<HashableValue>),
    /// Sum state (integer sum, count of values added).
    SumInt(i64, i64),
    /// Sum distinct state (integer sum, count, seen values).
    SumIntDistinct(i64, i64, HashSet<HashableValue>),
    /// Sum state (float sum, count of values added).
    SumFloat(f64, i64),
    /// Sum distinct state (float sum, count, seen values).
    SumFloatDistinct(f64, i64, HashSet<HashableValue>),
    /// Average state (sum, count).
    Avg(f64, i64),
    /// Average distinct state (sum, count, seen values).
    AvgDistinct(f64, i64, HashSet<HashableValue>),
    /// Min state.
    Min(Option<Value>),
    /// Max state.
    Max(Option<Value>),
    /// First state.
    First(Option<Value>),
    /// Last state.
    Last(Option<Value>),
    /// Collect state.
    Collect(Vec<Value>),
    /// Collect distinct state (values, seen).
    CollectDistinct(Vec<Value>, HashSet<HashableValue>),
    /// Sample standard deviation state using Welford's algorithm (count, mean, M2).
    StdDev { count: i64, mean: f64, m2: f64 },
    /// Population standard deviation state using Welford's algorithm (count, mean, M2).
    StdDevPop { count: i64, mean: f64, m2: f64 },
    /// Discrete percentile state (values, percentile).
    PercentileDisc { values: Vec<f64>, percentile: f64 },
    /// Continuous percentile state (values, percentile).
    PercentileCont { values: Vec<f64>, percentile: f64 },
    /// GROUP_CONCAT / LISTAGG state (collected string values, separator).
    GroupConcat(Vec<String>, String),
    /// GROUP_CONCAT / LISTAGG distinct state (collected string values, separator, seen).
    GroupConcatDistinct(Vec<String>, String, HashSet<HashableValue>),
    /// SAMPLE state (first non-null value encountered).
    Sample(Option<Value>),
    /// The value of the only row seen, NULL included.
    Single(Option<Value>),
    /// Sample variance state using Welford's algorithm (count, mean, M2).
    Variance { count: i64, mean: f64, m2: f64 },
    /// Population variance state using Welford's algorithm (count, mean, M2).
    VariancePop { count: i64, mean: f64, m2: f64 },
    /// Two-variable online statistics (Welford generalization for covariance/regression).
    Bivariate {
        /// Which binary set function this state will finalize to.
        kind: AggregateFunction,
        count: i64,
        mean_x: f64,
        mean_y: f64,
        m2_x: f64,
        m2_y: f64,
        c_xy: f64,
    },
}

impl AggregateState {
    /// Creates initial state for an aggregation function.
    pub(crate) fn new(
        function: AggregateFunction,
        distinct: bool,
        percentile: Option<f64>,
        separator: Option<&str>,
    ) -> Self {
        match (function, distinct) {
            (AggregateFunction::Count | AggregateFunction::CountNonNull, false) => {
                AggregateState::Count(0)
            }
            (AggregateFunction::Count | AggregateFunction::CountNonNull, true) => {
                AggregateState::CountDistinct(0, HashSet::new())
            }
            (AggregateFunction::Sum, false) => AggregateState::SumInt(0, 0),
            (AggregateFunction::Sum, true) => AggregateState::SumIntDistinct(0, 0, HashSet::new()),
            (AggregateFunction::Avg, false) => AggregateState::Avg(0.0, 0),
            (AggregateFunction::Avg, true) => AggregateState::AvgDistinct(0.0, 0, HashSet::new()),
            (AggregateFunction::Min, _) => AggregateState::Min(None), // MIN/MAX don't need distinct
            (AggregateFunction::Max, _) => AggregateState::Max(None),
            (AggregateFunction::First, _) => AggregateState::First(None),
            (AggregateFunction::Last, _) => AggregateState::Last(None),
            (AggregateFunction::Collect, false) => AggregateState::Collect(Vec::new()),
            (AggregateFunction::Collect, true) => {
                AggregateState::CollectDistinct(Vec::new(), HashSet::new())
            }
            // Statistical functions (Welford's algorithm for online computation)
            (AggregateFunction::StdDev, _) => AggregateState::StdDev {
                count: 0,
                mean: 0.0,
                m2: 0.0,
            },
            (AggregateFunction::StdDevPop, _) => AggregateState::StdDevPop {
                count: 0,
                mean: 0.0,
                m2: 0.0,
            },
            (AggregateFunction::PercentileDisc, _) => AggregateState::PercentileDisc {
                values: Vec::new(),
                percentile: percentile.unwrap_or(0.5),
            },
            (AggregateFunction::PercentileCont, _) => AggregateState::PercentileCont {
                values: Vec::new(),
                percentile: percentile.unwrap_or(0.5),
            },
            (AggregateFunction::GroupConcat, false) => {
                AggregateState::GroupConcat(Vec::new(), separator.unwrap_or(" ").to_string())
            }
            (AggregateFunction::GroupConcat, true) => AggregateState::GroupConcatDistinct(
                Vec::new(),
                separator.unwrap_or(" ").to_string(),
                HashSet::new(),
            ),
            (AggregateFunction::Sample, _) => AggregateState::Sample(None),
            (AggregateFunction::Single, _) => AggregateState::Single(None),
            // Binary set functions (all share the same Bivariate state)
            (
                AggregateFunction::CovarSamp
                | AggregateFunction::CovarPop
                | AggregateFunction::Corr
                | AggregateFunction::RegrSlope
                | AggregateFunction::RegrIntercept
                | AggregateFunction::RegrR2
                | AggregateFunction::RegrCount
                | AggregateFunction::RegrSxx
                | AggregateFunction::RegrSyy
                | AggregateFunction::RegrSxy
                | AggregateFunction::RegrAvgx
                | AggregateFunction::RegrAvgy,
                _,
            ) => AggregateState::Bivariate {
                kind: function,
                count: 0,
                mean_x: 0.0,
                mean_y: 0.0,
                m2_x: 0.0,
                m2_y: 0.0,
                c_xy: 0.0,
            },
            (AggregateFunction::Variance, _) => AggregateState::Variance {
                count: 0,
                mean: 0.0,
                m2: 0.0,
            },
            (AggregateFunction::VariancePop, _) => AggregateState::VariancePop {
                count: 0,
                mean: 0.0,
                m2: 0.0,
            },
        }
    }

    /// Updates the state with a new value.
    ///
    /// Rend `Err` quand l'accumulation est mathématiquement fausse et doit
    /// REFUSER la requête : une somme entière qui déborde `i64` (arithmétique
    /// gardée — même sémantique que `check_eval.rs` et que l'évaluateur de
    /// `filter.rs` : jamais de panique, jamais d'enroulement, comportement
    /// identique en debug et en release).
    pub(crate) fn update(&mut self, value: Option<Value>) -> Result<(), OperatorError> {
        match self {
            AggregateState::Count(count) => {
                *count += 1;
            }
            AggregateState::CountDistinct(count, seen) => {
                if let Some(ref v) = value {
                    let hashable = HashableValue::from(v);
                    if seen.insert(hashable) {
                        *count += 1;
                    }
                }
            }
            AggregateState::SumInt(sum, count) => {
                if let Some(Value::Int64(v)) = value {
                    // Gardé : la somme enroulée passerait pour un résultat
                    // légitime — personne ne vérifie un `sum` à la main.
                    *sum = sum.checked_add(v).ok_or_else(|| {
                        OperatorError::Execution(format!("integer overflow in sum(): {sum} + {v}"))
                    })?;
                    *count += 1;
                } else if let Some(Value::Float64(v)) = value {
                    // Convert to float sum, carrying count forward
                    *self = AggregateState::SumFloat(*sum as f64 + v, *count + 1);
                } else if let Some(ref v) = value {
                    // RDF stores numeric literals as strings - try to parse
                    if let Some(num) = value_to_f64(v) {
                        *self = AggregateState::SumFloat(*sum as f64 + num, *count + 1);
                    }
                }
            }
            AggregateState::SumIntDistinct(sum, count, seen) => {
                if let Some(ref v) = value {
                    let hashable = HashableValue::from(v);
                    if seen.insert(hashable) {
                        if let Value::Int64(i) = v {
                            // Même garde que SumInt ci-dessus.
                            *sum = sum.checked_add(*i).ok_or_else(|| {
                                OperatorError::Execution(format!(
                                    "integer overflow in sum(DISTINCT): {sum} + {i}"
                                ))
                            })?;
                            *count += 1;
                        } else if let Value::Float64(f) = v {
                            // Convert to float distinct: move the seen set instead of cloning
                            let moved_seen = std::mem::take(seen);
                            *self = AggregateState::SumFloatDistinct(
                                *sum as f64 + f,
                                *count + 1,
                                moved_seen,
                            );
                        } else if let Some(num) = value_to_f64(v) {
                            // RDF string-encoded numerics
                            let moved_seen = std::mem::take(seen);
                            *self = AggregateState::SumFloatDistinct(
                                *sum as f64 + num,
                                *count + 1,
                                moved_seen,
                            );
                        }
                    }
                }
            }
            AggregateState::SumFloat(sum, count) => {
                if let Some(ref v) = value {
                    // Use value_to_f64 which now handles strings
                    if let Some(num) = value_to_f64(v) {
                        *sum += num;
                        *count += 1;
                    }
                }
            }
            AggregateState::SumFloatDistinct(sum, count, seen) => {
                if let Some(ref v) = value {
                    let hashable = HashableValue::from(v);
                    if seen.insert(hashable)
                        && let Some(num) = value_to_f64(v)
                    {
                        *sum += num;
                        *count += 1;
                    }
                }
            }
            AggregateState::Avg(sum, count) => {
                if let Some(ref v) = value
                    && let Some(num) = value_to_f64(v)
                {
                    *sum += num;
                    *count += 1;
                }
            }
            AggregateState::AvgDistinct(sum, count, seen) => {
                if let Some(ref v) = value {
                    let hashable = HashableValue::from(v);
                    if seen.insert(hashable)
                        && let Some(num) = value_to_f64(v)
                    {
                        *sum += num;
                        *count += 1;
                    }
                }
            }
            // MIN/MAX délogent leur incumbent par l'ORDRE TOTAL canonique.
            // L'ancien `compare_values` partiel rendait `None` entre types :
            // le premier venu restait champion à vie et min() d'une colonne
            // chaîne pouvait rendre n'importe quoi selon l'ordre d'arrivée.
            // NULL est ignoré (il n'est ni un minimum ni un maximum).
            AggregateState::Min(min) => {
                if let Some(v) = value
                    && !v.is_null()
                {
                    match min {
                        None => *min = Some(v),
                        Some(current) => {
                            if value_cmp::comparer_total(&v, current) == std::cmp::Ordering::Less {
                                *min = Some(v);
                            }
                        }
                    }
                }
            }
            AggregateState::Max(max) => {
                if let Some(v) = value
                    && !v.is_null()
                {
                    match max {
                        None => *max = Some(v),
                        Some(current) => {
                            if value_cmp::comparer_total(&v, current) == std::cmp::Ordering::Greater
                            {
                                *max = Some(v);
                            }
                        }
                    }
                }
            }
            AggregateState::First(first) => {
                if first.is_none() {
                    *first = value;
                }
            }
            AggregateState::Last(last) => {
                if value.is_some() {
                    *last = value;
                }
            }
            AggregateState::Collect(list) => {
                if let Some(v) = value {
                    list.push(v);
                }
            }
            AggregateState::CollectDistinct(list, seen) => {
                if let Some(v) = value {
                    let hashable = HashableValue::from(&v);
                    if seen.insert(hashable) {
                        list.push(v);
                    }
                }
            }
            // Statistical functions using Welford's online algorithm
            AggregateState::StdDev { count, mean, m2 }
            | AggregateState::StdDevPop { count, mean, m2 }
            | AggregateState::Variance { count, mean, m2 }
            | AggregateState::VariancePop { count, mean, m2 } => {
                if let Some(ref v) = value
                    && let Some(x) = value_to_f64(v)
                {
                    *count += 1;
                    let delta = x - *mean;
                    *mean += delta / *count as f64;
                    let delta2 = x - *mean;
                    *m2 += delta * delta2;
                }
            }
            AggregateState::PercentileDisc { values, .. }
            | AggregateState::PercentileCont { values, .. } => {
                if let Some(ref v) = value
                    && let Some(x) = value_to_f64(v)
                {
                    values.push(x);
                }
            }
            AggregateState::GroupConcat(list, _sep) => {
                if let Some(v) = value {
                    list.push(agg_value_to_string(&v));
                }
            }
            AggregateState::GroupConcatDistinct(list, _sep, seen) => {
                if let Some(v) = value {
                    let hashable = HashableValue::from(&v);
                    if seen.insert(hashable) {
                        list.push(agg_value_to_string(&v));
                    }
                }
            }
            AggregateState::Sample(sample) => {
                if sample.is_none() {
                    *sample = value;
                }
            }
            AggregateState::Single(seule) => {
                if seule.is_some() {
                    return Err(OperatorError::Execution(
                        "VALUE { … } a rendu plusieurs lignes, il en faut une : la choisir par \
                         LIMIT 1, ou les agréger"
                            .to_string(),
                    ));
                }
                *seule = Some(value.unwrap_or(Value::Null));
            }
            AggregateState::Bivariate { .. } => {
                // Bivariate functions require two values; use update_bivariate() instead.
                // Single-value update is a no-op for bivariate state.
            }
        }
        Ok(())
    }

    /// Updates a bivariate (two-variable) aggregate state with a pair of values.
    ///
    /// Uses the two-variable Welford online algorithm for numerically stable computation
    /// of covariance and related statistics. Skips the update if either value is null.
    fn update_bivariate(&mut self, y_val: Option<Value>, x_val: Option<Value>) {
        if let AggregateState::Bivariate {
            count,
            mean_x,
            mean_y,
            m2_x,
            m2_y,
            c_xy,
            ..
        } = self
        {
            // Skip if either value is null (SQL semantics: exclude non-pairs)
            if let (Some(y), Some(x)) = (&y_val, &x_val)
                && let (Some(y_f), Some(x_f)) = (value_to_f64(y), value_to_f64(x))
            {
                *count += 1;
                let n = *count as f64;
                let dx = x_f - *mean_x;
                let dy = y_f - *mean_y;
                *mean_x += dx / n;
                *mean_y += dy / n;
                let dx2 = x_f - *mean_x; // post-update delta
                let dy2 = y_f - *mean_y; // post-update delta
                *m2_x += dx * dx2;
                *m2_y += dy * dy2;
                *c_xy += dx * dy2;
            }
        }
    }

    /// Finalizes the state and returns the result value.
    ///
    /// `sem` décide la valeur de `sum` / `avg` sur ensemble vide : c'est le
    /// profil de la requête (obrain#196, D4), consulté via
    /// [`valeur_sur_ensemble_vide`] — le moteur ne décide plus en dur ici.
    pub(crate) fn finalize(&self, sem: AggregateSemantics) -> Value {
        match self {
            AggregateState::Count(count) | AggregateState::CountDistinct(count, _) => {
                Value::Int64(*count)
            }
            AggregateState::SumInt(sum, count) | AggregateState::SumIntDistinct(sum, count, _) => {
                if *count == 0 {
                    valeur_sur_ensemble_vide(AggregateFunction::Sum, sem)
                } else {
                    Value::Int64(*sum)
                }
            }
            AggregateState::SumFloat(sum, count)
            | AggregateState::SumFloatDistinct(sum, count, _) => {
                if *count == 0 {
                    valeur_sur_ensemble_vide(AggregateFunction::Sum, sem)
                } else {
                    Value::Float64(*sum)
                }
            }
            AggregateState::Avg(sum, count) | AggregateState::AvgDistinct(sum, count, _) => {
                if *count == 0 {
                    valeur_sur_ensemble_vide(AggregateFunction::Avg, sem)
                } else {
                    Value::Float64(*sum / *count as f64)
                }
            }
            AggregateState::Min(min) => min.clone().unwrap_or(Value::Null),
            AggregateState::Max(max) => max.clone().unwrap_or(Value::Null),
            AggregateState::First(first) => first.clone().unwrap_or(Value::Null),
            AggregateState::Last(last) => last.clone().unwrap_or(Value::Null),
            AggregateState::Collect(list) | AggregateState::CollectDistinct(list, _) => {
                Value::List(list.clone().into())
            }
            // Sample standard deviation: sqrt(M2 / (n - 1))
            AggregateState::StdDev { count, m2, .. } => {
                if *count < 2 {
                    Value::Null
                } else {
                    Value::Float64((*m2 / (*count - 1) as f64).sqrt())
                }
            }
            // Population standard deviation: sqrt(M2 / n)
            AggregateState::StdDevPop { count, m2, .. } => {
                if *count == 0 {
                    Value::Null
                } else {
                    Value::Float64((*m2 / *count as f64).sqrt())
                }
            }
            // Sample variance: M2 / (n - 1)
            AggregateState::Variance { count, m2, .. } => {
                if *count < 2 {
                    Value::Null
                } else {
                    Value::Float64(*m2 / (*count - 1) as f64)
                }
            }
            // Population variance: M2 / n
            AggregateState::VariancePop { count, m2, .. } => {
                if *count == 0 {
                    Value::Null
                } else {
                    Value::Float64(*m2 / *count as f64)
                }
            }
            // Discrete percentile: return actual value at percentile position
            AggregateState::PercentileDisc { values, percentile } => {
                if values.is_empty() {
                    Value::Null
                } else {
                    let mut sorted = values.clone();
                    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                    // Index calculation per SQL standard: floor(p * (n - 1))
                    let index = (percentile * (sorted.len() - 1) as f64).floor() as usize;
                    Value::Float64(sorted[index])
                }
            }
            // Continuous percentile: interpolate between values
            AggregateState::PercentileCont { values, percentile } => {
                if values.is_empty() {
                    Value::Null
                } else {
                    let mut sorted = values.clone();
                    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                    // Linear interpolation per SQL standard
                    let rank = percentile * (sorted.len() - 1) as f64;
                    let lower_idx = rank.floor() as usize;
                    let upper_idx = rank.ceil() as usize;
                    if lower_idx == upper_idx {
                        Value::Float64(sorted[lower_idx])
                    } else {
                        let fraction = rank - lower_idx as f64;
                        let result =
                            sorted[lower_idx] + fraction * (sorted[upper_idx] - sorted[lower_idx]);
                        Value::Float64(result)
                    }
                }
            }
            // GROUP_CONCAT: join strings with space separator (SPARQL default)
            AggregateState::GroupConcat(list, sep)
            | AggregateState::GroupConcatDistinct(list, sep, _) => {
                Value::String(list.join(sep).into())
            }
            // SAMPLE: return the first non-null value seen
            AggregateState::Sample(sample) => sample.clone().unwrap_or(Value::Null),
            AggregateState::Single(seule) => seule.clone().unwrap_or(Value::Null),
            // Binary set functions: dispatch on kind
            AggregateState::Bivariate {
                kind,
                count,
                mean_x,
                mean_y,
                m2_x,
                m2_y,
                c_xy,
            } => {
                let n = *count;
                match kind {
                    AggregateFunction::CovarSamp => {
                        if n < 2 {
                            Value::Null
                        } else {
                            Value::Float64(*c_xy / (n - 1) as f64)
                        }
                    }
                    AggregateFunction::CovarPop => {
                        if n == 0 {
                            Value::Null
                        } else {
                            Value::Float64(*c_xy / n as f64)
                        }
                    }
                    AggregateFunction::Corr => {
                        if n == 0 || *m2_x == 0.0 || *m2_y == 0.0 {
                            Value::Null
                        } else {
                            Value::Float64(*c_xy / (*m2_x * *m2_y).sqrt())
                        }
                    }
                    AggregateFunction::RegrSlope => {
                        if n == 0 || *m2_x == 0.0 {
                            Value::Null
                        } else {
                            Value::Float64(*c_xy / *m2_x)
                        }
                    }
                    AggregateFunction::RegrIntercept => {
                        if n == 0 || *m2_x == 0.0 {
                            Value::Null
                        } else {
                            let slope = *c_xy / *m2_x;
                            Value::Float64(*mean_y - slope * *mean_x)
                        }
                    }
                    AggregateFunction::RegrR2 => {
                        if n == 0 || *m2_x == 0.0 || *m2_y == 0.0 {
                            Value::Null
                        } else {
                            Value::Float64((*c_xy * *c_xy) / (*m2_x * *m2_y))
                        }
                    }
                    AggregateFunction::RegrCount => Value::Int64(n),
                    AggregateFunction::RegrSxx => {
                        if n == 0 {
                            Value::Null
                        } else {
                            Value::Float64(*m2_x)
                        }
                    }
                    AggregateFunction::RegrSyy => {
                        if n == 0 {
                            Value::Null
                        } else {
                            Value::Float64(*m2_y)
                        }
                    }
                    AggregateFunction::RegrSxy => {
                        if n == 0 {
                            Value::Null
                        } else {
                            Value::Float64(*c_xy)
                        }
                    }
                    AggregateFunction::RegrAvgx => {
                        if n == 0 {
                            Value::Null
                        } else {
                            Value::Float64(*mean_x)
                        }
                    }
                    AggregateFunction::RegrAvgy => {
                        if n == 0 {
                            Value::Null
                        } else {
                            Value::Float64(*mean_y)
                        }
                    }
                    _ => Value::Null, // non-bivariate functions never reach here
                }
            }
        }
    }
}

use super::value_utils::value_to_f64;
use obrain_common::types::value_cmp;

/// Converts a Value to its string representation for GROUP_CONCAT.
fn agg_value_to_string(val: &Value) -> String {
    match val {
        Value::String(s) => s.to_string(),
        Value::Int64(i) => i.to_string(),
        Value::Float64(f) => f.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        other => format!("{other:?}"),
    }
}

/// A group key for hash-based aggregation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GroupKey(Vec<GroupKeyPart>);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum GroupKeyPart {
    Null,
    Bool(bool),
    /// Un entier, ou un identifiant de nœud ou d'arête avec sa nature : il ressort
    /// dans une colonne de la même nature que celle où il a été lu
    /// (`WITH r, count(*) AS n RETURN r.p`, obrain#507).
    Int64(i64, NatureDeCle),
    /// Flottant encodé par son motif binaire (`f64::to_bits`), qui est
    /// injectif : le regroupement par bits est donc exact, et la variante
    /// dédiée permet à `ecrire` de RESTITUER la vraie valeur (avant, le
    /// motif était rangé dans `Int64` et ressortait en entier brut).
    ///
    /// Conséquences documentées de l'égalité PAR BITS :
    /// * NaN : deux NaN de même motif binaire forment UN groupe (restitué
    ///   NaN) ; des NaN de motifs différents forment des groupes distincts.
    ///   IEEE 754 dit NaN ≠ NaN, mais un GROUP BY qui ne fusionne jamais
    ///   les NaN identiques dupliquerait les lignes à l'infini — le choix
    ///   par bits est celui de DuckDB/Postgres (NaN groupés ensemble).
    /// * ±0.0 : +0.0 et -0.0 ont des motifs distincts et forment DEUX
    ///   groupes, chacun restitué fidèlement. 0.0 == -0.0 en IEEE, mais la
    ///   clé restituée reste exactement la valeur d'entrée du groupe.
    Float64Bits(u64),
    String(ArcStr),
    /// Toute autre valeur (liste, carte, chemin, vecteur, date…), comparée par son
    /// contenu. Elle l'était par son texte de débogage, qui abrège les chemins, les
    /// vecteurs et les octets : des valeurs différentes formaient un groupe (obrain#542).
    ///
    /// Un instant zoné vaut par son instant UTC ; il ressort tel que le groupe l'a vu la
    /// première fois.
    Valeur(HashableValue),
}

impl GroupKey {
    /// Creates a group key from column values.
    fn from_row(chunk: &DataChunk, row: usize, group_columns: &[usize]) -> Self {
        let parts: Vec<GroupKeyPart> = group_columns
            .iter()
            .map(|&col_idx| {
                let colonne = chunk.column(col_idx);
                let nature = NatureDeCle(colonne.and_then(ValueVector::nature));
                colonne
                    .and_then(|col| col.get_value(row))
                    .map_or(GroupKeyPart::Null, |v| match v {
                        Value::Null => GroupKeyPart::Null,
                        Value::Bool(b) => GroupKeyPart::Bool(b),
                        Value::Int64(i) => GroupKeyPart::Int64(i, nature),
                        Value::Float64(f) => GroupKeyPart::Float64Bits(f.to_bits()),
                        Value::String(s) => GroupKeyPart::String(s.clone()),
                        autre => GroupKeyPart::Valeur(HashableValue::new(autre)),
                    })
            })
            .collect();
        GroupKey(parts)
    }

    /// `autre` est-elle la MÊME clé, sans lire le contenu d'une liste ou d'une carte ?
    ///
    /// Plus stricte que [`Self::rejoint`] : mêmes valeurs et mêmes natures ; une liste ou
    /// une carte n'est la même que si c'est le même objet en mémoire. Un « non » ne dit rien
    /// (deux listes égales mais distinctes répondent non) ; un « oui » garantit que les deux
    /// lignes tombent dans le même groupe.
    fn est_la_meme(&self, autre: &Self) -> bool {
        self.0.len() == autre.0.len()
            && (self.0.iter().zip(&autre.0)).all(|(a, b)| match (a, b) {
                (GroupKeyPart::Valeur(a), GroupKeyPart::Valeur(b)) => {
                    match (a.inner(), b.inner()) {
                        (Value::List(a), Value::List(b)) => std::sync::Arc::ptr_eq(a, b),
                        (Value::Map(a), Value::Map(b)) => std::sync::Arc::ptr_eq(a, b),
                        _ => false,
                    }
                }
                (a, b) => a == b,
            })
    }

    /// `autre` est-elle une ligne de ce groupe ? Oui si leurs parties sont égales, à la
    /// nature près des identifiants dont une colonne ne l'a pas dite.
    fn rejoint(&self, autre: &Self) -> bool {
        self.0.len() == autre.0.len()
            && self.0.iter().zip(&autre.0).all(|(a, b)| match (a, b) {
                (GroupKeyPart::Int64(x, nature), GroupKeyPart::Int64(y, autre)) => {
                    x == y && nature.compatible(*autre)
                }
                (a, b) => a == b,
            })
    }

    /// Prend les natures que `autre`, une ligne du même groupe, est la première à dire.
    fn retenir_les_natures(&mut self, autre: &Self) {
        for (a, b) in self.0.iter_mut().zip(&autre.0) {
            if let (GroupKeyPart::Int64(_, nature), GroupKeyPart::Int64(_, autre)) = (a, b) {
                nature.retenir(*autre);
            }
        }
    }

    /// Cette clé peut-elle rejoindre les lignes de `builder` sans qu'une nature se perde ?
    /// Une colonne porte des nœuds ou des arêtes, pas les deux.
    fn tient_dans(&self, builder: &DataChunkBuilder) -> bool {
        self.0.iter().enumerate().all(|(i, partie)| match partie {
            GroupKeyPart::Int64(_, NatureDeCle(nature)) => builder
                .column(i)
                .is_none_or(|colonne| colonne.garde_la_nature(*nature)),
            _ => true,
        })
    }

    /// Écrit la clé dans les premières colonnes de `builder`, une par partie,
    /// chaque identifiant dans sa nature d'origine.
    fn ecrire(&self, builder: &mut DataChunkBuilder) {
        for (i, partie) in self.0.iter().enumerate() {
            let (valeur, nature) = match partie {
                GroupKeyPart::Null => (Value::Null, None),
                GroupKeyPart::Bool(b) => (Value::Bool(*b), None),
                GroupKeyPart::Int64(v, NatureDeCle(nature)) => (Value::Int64(*v), *nature),
                GroupKeyPart::Float64Bits(bits) => (Value::Float64(f64::from_bits(*bits)), None),
                GroupKeyPart::String(s) => (Value::String(s.clone()), None),
                GroupKeyPart::Valeur(v) => (v.inner().clone(), None),
            };
            if let Some(colonne) = builder.column_mut(i) {
                colonne.push_avec_nature(valeur, nature);
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Lignes de CE fil dont le groupe a été cherché dans la table (haché puis comparé).
    static PASSAGES_PAR_LA_TABLE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Hash-based aggregate operator.
///
/// Groups input by key columns and computes aggregations for each group.
pub struct HashAggregateOperator {
    /// Child operator to read from.
    child: Box<dyn Operator>,
    /// Columns to group by.
    group_columns: Vec<usize>,
    /// Aggregation expressions.
    aggregates: Vec<AggregateExpr>,
    /// Output schema.
    output_schema: Vec<LogicalType>,
    /// Ordered map: group key -> aggregate states (IndexMap for deterministic iteration order).
    groups: IndexMap<GroupKey, Vec<AggregateState>>,
    /// Whether aggregation is complete.
    aggregation_complete: bool,
    /// Results iterator.
    results: Option<std::iter::Peekable<std::vec::IntoIter<(GroupKey, Vec<AggregateState>)>>>,
    /// Profil de spécification de la requête (obrain#196, D4).
    semantics: AggregateSemantics,
}

impl HashAggregateOperator {
    /// Creates a new hash aggregate operator.
    ///
    /// # Arguments
    /// * `child` - Child operator to read from.
    /// * `group_columns` - Column indices to group by.
    /// * `aggregates` - Aggregation expressions.
    /// * `output_schema` - Schema of the output (group columns + aggregate results).
    pub fn new(
        child: Box<dyn Operator>,
        group_columns: Vec<usize>,
        aggregates: Vec<AggregateExpr>,
        output_schema: Vec<LogicalType>,
    ) -> Self {
        Self {
            child,
            group_columns,
            aggregates,
            output_schema,
            groups: IndexMap::new(),
            aggregation_complete: false,
            results: None,
            semantics: AggregateSemantics::default(),
        }
    }

    /// Fixe le profil de spécification (le dialecte de la requête).
    #[must_use]
    pub fn with_semantics(mut self, semantics: AggregateSemantics) -> Self {
        self.semantics = semantics;
        self
    }

    /// Performs the aggregation.
    fn aggregate(&mut self) -> Result<(), OperatorError> {
        // La clé de la dernière ligne passée par la table, et le rang de son groupe.
        let mut precedente: Option<(GroupKey, usize)> = None;
        while let Some(chunk) = self.child.next()? {
            super::verifier_annulation()?;

            for row in chunk.selected_indices() {
                let key = GroupKey::from_row(&chunk, row, &self.group_columns);

                // Get or create aggregate states for this group.
                //
                // Les lignes d'un même groupe arrivent le plus souvent à la suite (une
                // expansion rend les voisins d'un nœud d'affilée ; une valeur portée par un
                // `WITH` est la même sur toutes les lignes). La clé de la ligne précédente
                // et le rang de son groupe suffisent alors : ni hachage ni comparaison de
                // contenu, qui lisent une liste entière quand la clé en est une.
                let meme_groupe = (precedente.as_ref())
                    .filter(|(cle, _)| cle.est_la_meme(&key))
                    .map(|(_, rang)| *rang);
                let rang = if let Some(rang) = meme_groupe {
                    rang
                } else {
                    #[cfg(test)]
                    PASSAGES_PAR_LA_TABLE.with(|c| c.set(c.get() + 1));
                    let hash = self.groups.hasher().hash_one(&key);
                    match self
                        .groups
                        .raw_entry_mut_v1()
                        .from_hash(hash, |groupe| groupe.rejoint(&key))
                    {
                        RawEntryMut::Occupied(mut groupe) => {
                            groupe.key_mut().retenir_les_natures(&key);
                            let rang = groupe.index();
                            precedente = Some((key, rang));
                            rang
                        }
                        RawEntryMut::Vacant(libre) => {
                            let states = self
                                .aggregates
                                .iter()
                                .map(|agg| {
                                    AggregateState::new(
                                        agg.function,
                                        agg.distinct,
                                        agg.percentile,
                                        agg.separator.as_deref(),
                                    )
                                })
                                .collect();
                            let rang = libre.index();
                            libre.insert_hashed_nocheck(hash, key, states);
                            // La clé est partie dans la table : la ligne suivante du même
                            // groupe passera une fois par la table, puis par ici.
                            precedente = None;
                            rang
                        }
                    }
                };
                let Some((_, states)) = self.groups.get_index_mut(rang) else {
                    continue;
                };

                // Update each aggregate
                for (i, agg) in self.aggregates.iter().enumerate() {
                    // Binary set functions: read two column values
                    if agg.column2.is_some() {
                        let y_val = agg
                            .column
                            .and_then(|col| chunk.column(col).and_then(|c| c.get_value(row)));
                        let x_val = agg
                            .column2
                            .and_then(|col| chunk.column(col).and_then(|c| c.get_value(row)));
                        states[i].update_bivariate(y_val, x_val);
                        continue;
                    }

                    let value = match (agg.function, agg.distinct) {
                        // COUNT(*) without DISTINCT doesn't need a value
                        (AggregateFunction::Count, false) => None,
                        // COUNT DISTINCT needs the actual value to track unique values
                        (AggregateFunction::Count, true) => agg
                            .column
                            .and_then(|col| chunk.column(col).and_then(|c| c.get_value(row))),
                        _ => agg
                            .column
                            .and_then(|col| chunk.column(col).and_then(|c| c.get_value(row))),
                    };

                    // For COUNT without DISTINCT, always update. For others, skip nulls.
                    match (agg.function, agg.distinct) {
                        (AggregateFunction::Count, false) => states[i].update(None)?,
                        (AggregateFunction::Single, _) => states[i].update(value)?,
                        (AggregateFunction::Count, true) => {
                            // COUNT DISTINCT needs the value to track unique values
                            if value.is_some() && !matches!(value, Some(Value::Null)) {
                                states[i].update(value)?;
                            }
                        }
                        (AggregateFunction::CountNonNull, _) => {
                            if value.is_some() && !matches!(value, Some(Value::Null)) {
                                states[i].update(value)?;
                            }
                        }
                        _ => {
                            if value.is_some() && !matches!(value, Some(Value::Null)) {
                                states[i].update(value)?;
                            }
                        }
                    }
                }
            }
        }

        self.aggregation_complete = true;

        // Convert to results iterator (IndexMap::drain takes a range)
        let results: Vec<_> = self.groups.drain(..).collect();
        self.results = Some(results.into_iter().peekable());

        Ok(())
    }
}

impl Operator for HashAggregateOperator {
    fn next(&mut self) -> OperatorResult {
        // Perform aggregation if not done
        if !self.aggregation_complete {
            self.aggregate()?;
        }

        // Special case: no groups (global aggregation with no data)
        if self.groups.is_empty() && self.results.is_none() && self.group_columns.is_empty() {
            // For global aggregation (no GROUP BY), return one row with initial values
            let mut builder = DataChunkBuilder::with_capacity(&self.output_schema, 1);

            for agg in &self.aggregates {
                let state = AggregateState::new(
                    agg.function,
                    agg.distinct,
                    agg.percentile,
                    agg.separator.as_deref(),
                );
                let value = state.finalize(self.semantics);
                if let Some(col) = builder.column_mut(self.group_columns.len()) {
                    col.push_value(value);
                }
            }
            builder.advance_row();

            self.results = Some(Vec::new().into_iter().peekable()); // Mark as done
            return Ok(Some(builder.finish()));
        }

        let Some(results) = &mut self.results else {
            return Ok(None);
        };

        let mut builder = DataChunkBuilder::with_capacity(&self.output_schema, 2048);

        while let Some((key, states)) =
            results.next_if(|(key, _)| builder.row_count() == 0 || key.tient_dans(&builder))
        {
            // Output group key columns
            key.ecrire(&mut builder);

            // Output aggregate results
            for (i, state) in states.iter().enumerate() {
                let col_idx = self.group_columns.len() + i;
                if let Some(col) = builder.column_mut(col_idx) {
                    col.push_value(state.finalize(self.semantics));
                }
            }

            builder.advance_row();

            if builder.is_full() {
                return Ok(Some(builder.finish()));
            }
        }

        if builder.row_count() > 0 {
            Ok(Some(builder.finish()))
        } else {
            Ok(None)
        }
    }

    fn reset(&mut self) {
        self.child.reset();
        self.groups.clear();
        self.aggregation_complete = false;
        self.results = None;
    }

    fn name(&self) -> &'static str {
        "HashAggregate"
    }
}

/// Simple (non-grouping) aggregate operator for global aggregations.
///
/// Used when there's no GROUP BY clause - aggregates all input into a single row.
pub struct SimpleAggregateOperator {
    /// Child operator.
    child: Box<dyn Operator>,
    /// Aggregation expressions.
    aggregates: Vec<AggregateExpr>,
    /// Output schema.
    output_schema: Vec<LogicalType>,
    /// Aggregate states.
    states: Vec<AggregateState>,
    /// Whether aggregation is complete.
    done: bool,
    /// Profil de spécification de la requête (obrain#196, D4).
    semantics: AggregateSemantics,
}

impl SimpleAggregateOperator {
    /// Creates a new simple aggregate operator.
    pub fn new(
        child: Box<dyn Operator>,
        aggregates: Vec<AggregateExpr>,
        output_schema: Vec<LogicalType>,
    ) -> Self {
        let states = aggregates
            .iter()
            .map(|agg| {
                AggregateState::new(
                    agg.function,
                    agg.distinct,
                    agg.percentile,
                    agg.separator.as_deref(),
                )
            })
            .collect();

        Self {
            child,
            aggregates,
            output_schema,
            states,
            done: false,
            semantics: AggregateSemantics::default(),
        }
    }

    /// Fixe le profil de spécification (le dialecte de la requête).
    #[must_use]
    pub fn with_semantics(mut self, semantics: AggregateSemantics) -> Self {
        self.semantics = semantics;
        self
    }
}

impl Operator for SimpleAggregateOperator {
    fn next(&mut self) -> OperatorResult {
        if self.done {
            return Ok(None);
        }

        // Process all input
        while let Some(chunk) = self.child.next()? {
            super::verifier_annulation()?;

            for row in chunk.selected_indices() {
                for (i, agg) in self.aggregates.iter().enumerate() {
                    // Binary set functions: read two column values
                    if agg.column2.is_some() {
                        let y_val = agg
                            .column
                            .and_then(|col| chunk.column(col).and_then(|c| c.get_value(row)));
                        let x_val = agg
                            .column2
                            .and_then(|col| chunk.column(col).and_then(|c| c.get_value(row)));
                        self.states[i].update_bivariate(y_val, x_val);
                        continue;
                    }

                    let value = match (agg.function, agg.distinct) {
                        // COUNT(*) without DISTINCT doesn't need a value
                        (AggregateFunction::Count, false) => None,
                        // COUNT DISTINCT needs the actual value to track unique values
                        (AggregateFunction::Count, true) => agg
                            .column
                            .and_then(|col| chunk.column(col).and_then(|c| c.get_value(row))),
                        _ => agg
                            .column
                            .and_then(|col| chunk.column(col).and_then(|c| c.get_value(row))),
                    };

                    match (agg.function, agg.distinct) {
                        (AggregateFunction::Count, false) => self.states[i].update(None)?,
                        (AggregateFunction::Single, _) => self.states[i].update(value)?,
                        (AggregateFunction::Count, true) => {
                            // COUNT DISTINCT needs the value to track unique values
                            if value.is_some() && !matches!(value, Some(Value::Null)) {
                                self.states[i].update(value)?;
                            }
                        }
                        (AggregateFunction::CountNonNull, _) => {
                            if value.is_some() && !matches!(value, Some(Value::Null)) {
                                self.states[i].update(value)?;
                            }
                        }
                        _ => {
                            if value.is_some() && !matches!(value, Some(Value::Null)) {
                                self.states[i].update(value)?;
                            }
                        }
                    }
                }
            }
        }

        // Output single result row
        let mut builder = DataChunkBuilder::with_capacity(&self.output_schema, 1);

        for (i, state) in self.states.iter().enumerate() {
            if let Some(col) = builder.column_mut(i) {
                col.push_value(state.finalize(self.semantics));
            }
        }
        builder.advance_row();

        self.done = true;
        Ok(Some(builder.finish()))
    }

    fn reset(&mut self) {
        self.child.reset();
        self.states = self
            .aggregates
            .iter()
            .map(|agg| {
                AggregateState::new(
                    agg.function,
                    agg.distinct,
                    agg.percentile,
                    agg.separator.as_deref(),
                )
            })
            .collect();
        self.done = false;
    }

    fn name(&self) -> &'static str {
        "SimpleAggregate"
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

    fn create_test_chunk() -> DataChunk {
        // Create: [(group, value)] = [(1, 10), (1, 20), (2, 30), (2, 40), (2, 50)]
        let mut builder = DataChunkBuilder::new(&[LogicalType::Int64, LogicalType::Int64]);

        let data = [(1i64, 10i64), (1, 20), (2, 30), (2, 40), (2, 50)];
        for (group, value) in data {
            builder.column_mut(0).unwrap().push_int64(group);
            builder.column_mut(1).unwrap().push_int64(value);
            builder.advance_row();
        }

        builder.finish()
    }

    #[test]
    fn test_simple_count() {
        let mock = MockOperator::new(vec![create_test_chunk()]);

        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![AggregateExpr::count_star()],
            vec![LogicalType::Int64],
        );

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.row_count(), 1);
        assert_eq!(result.column(0).unwrap().get_int64(0), Some(5));

        // Should be done
        assert!(agg.next().unwrap().is_none());
    }

    #[test]
    fn test_simple_sum() {
        let mock = MockOperator::new(vec![create_test_chunk()]);

        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![AggregateExpr::sum(1)], // Sum of column 1
            vec![LogicalType::Int64],
        );

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.row_count(), 1);
        // Sum: 10 + 20 + 30 + 40 + 50 = 150
        assert_eq!(result.column(0).unwrap().get_int64(0), Some(150));
    }

    #[test]
    fn test_simple_avg() {
        let mock = MockOperator::new(vec![create_test_chunk()]);

        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![AggregateExpr::avg(1)],
            vec![LogicalType::Float64],
        );

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.row_count(), 1);
        // Avg: 150 / 5 = 30.0
        let avg = result.column(0).unwrap().get_float64(0).unwrap();
        assert!((avg - 30.0).abs() < 0.001);
    }

    #[test]
    fn test_simple_min_max() {
        let mock = MockOperator::new(vec![create_test_chunk()]);

        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![AggregateExpr::min(1), AggregateExpr::max(1)],
            vec![LogicalType::Int64, LogicalType::Int64],
        );

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.row_count(), 1);
        assert_eq!(result.column(0).unwrap().get_int64(0), Some(10)); // Min
        assert_eq!(result.column(1).unwrap().get_int64(0), Some(50)); // Max
    }

    #[test]
    fn test_sum_with_string_values() {
        // Test SUM with string values (like RDF stores numeric literals)
        let mut builder = DataChunkBuilder::new(&[LogicalType::String]);
        builder.column_mut(0).unwrap().push_string("30");
        builder.advance_row();
        builder.column_mut(0).unwrap().push_string("25");
        builder.advance_row();
        builder.column_mut(0).unwrap().push_string("35");
        builder.advance_row();
        let chunk = builder.finish();

        let mock = MockOperator::new(vec![chunk]);
        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![AggregateExpr::sum(0)],
            vec![LogicalType::Float64],
        );

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.row_count(), 1);
        // Should parse strings and sum: 30 + 25 + 35 = 90
        let sum_val = result.column(0).unwrap().get_float64(0).unwrap();
        assert!(
            (sum_val - 90.0).abs() < 0.001,
            "Expected 90.0, got {}",
            sum_val
        );
    }

    #[test]
    fn test_grouped_aggregation() {
        let mock = MockOperator::new(vec![create_test_chunk()]);

        // GROUP BY column 0, SUM(column 1)
        let mut agg = HashAggregateOperator::new(
            Box::new(mock),
            vec![0],                     // Group by column 0
            vec![AggregateExpr::sum(1)], // Sum of column 1
            vec![LogicalType::Int64, LogicalType::Int64],
        );

        let mut results: Vec<(i64, i64)> = Vec::new();
        while let Some(chunk) = agg.next().unwrap() {
            for row in chunk.selected_indices() {
                let group = chunk.column(0).unwrap().get_int64(row).unwrap();
                let sum = chunk.column(1).unwrap().get_int64(row).unwrap();
                results.push((group, sum));
            }
        }

        results.sort_by_key(|(g, _)| *g);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0], (1, 30)); // Group 1: 10 + 20 = 30
        assert_eq!(results[1], (2, 120)); // Group 2: 30 + 40 + 50 = 120
    }

    #[test]
    fn test_grouped_count() {
        let mock = MockOperator::new(vec![create_test_chunk()]);

        // GROUP BY column 0, COUNT(*)
        let mut agg = HashAggregateOperator::new(
            Box::new(mock),
            vec![0],
            vec![AggregateExpr::count_star()],
            vec![LogicalType::Int64, LogicalType::Int64],
        );

        let mut results: Vec<(i64, i64)> = Vec::new();
        while let Some(chunk) = agg.next().unwrap() {
            for row in chunk.selected_indices() {
                let group = chunk.column(0).unwrap().get_int64(row).unwrap();
                let count = chunk.column(1).unwrap().get_int64(row).unwrap();
                results.push((group, count));
            }
        }

        results.sort_by_key(|(g, _)| *g);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0], (1, 2)); // Group 1: 2 rows
        assert_eq!(results[1], (2, 3)); // Group 2: 3 rows
    }

    #[test]
    fn test_multiple_aggregates() {
        let mock = MockOperator::new(vec![create_test_chunk()]);

        // GROUP BY column 0, COUNT(*), SUM(column 1), AVG(column 1)
        let mut agg = HashAggregateOperator::new(
            Box::new(mock),
            vec![0],
            vec![
                AggregateExpr::count_star(),
                AggregateExpr::sum(1),
                AggregateExpr::avg(1),
            ],
            vec![
                LogicalType::Int64,   // Group key
                LogicalType::Int64,   // COUNT
                LogicalType::Int64,   // SUM
                LogicalType::Float64, // AVG
            ],
        );

        let mut results: Vec<(i64, i64, i64, f64)> = Vec::new();
        while let Some(chunk) = agg.next().unwrap() {
            for row in chunk.selected_indices() {
                let group = chunk.column(0).unwrap().get_int64(row).unwrap();
                let count = chunk.column(1).unwrap().get_int64(row).unwrap();
                let sum = chunk.column(2).unwrap().get_int64(row).unwrap();
                let avg = chunk.column(3).unwrap().get_float64(row).unwrap();
                results.push((group, count, sum, avg));
            }
        }

        results.sort_by_key(|(g, _, _, _)| *g);
        assert_eq!(results.len(), 2);

        // Group 1: COUNT=2, SUM=30, AVG=15.0
        assert_eq!(results[0].0, 1);
        assert_eq!(results[0].1, 2);
        assert_eq!(results[0].2, 30);
        assert!((results[0].3 - 15.0).abs() < 0.001);

        // Group 2: COUNT=3, SUM=120, AVG=40.0
        assert_eq!(results[1].0, 2);
        assert_eq!(results[1].1, 3);
        assert_eq!(results[1].2, 120);
        assert!((results[1].3 - 40.0).abs() < 0.001);
    }

    fn create_test_chunk_with_duplicates() -> DataChunk {
        // Create data with duplicate values in column 1
        // [(group, value)] = [(1, 10), (1, 10), (1, 20), (2, 30), (2, 30), (2, 30)]
        // GROUP 1: values [10, 10, 20] -> distinct count = 2
        // GROUP 2: values [30, 30, 30] -> distinct count = 1
        let mut builder = DataChunkBuilder::new(&[LogicalType::Int64, LogicalType::Int64]);

        let data = [(1i64, 10i64), (1, 10), (1, 20), (2, 30), (2, 30), (2, 30)];
        for (group, value) in data {
            builder.column_mut(0).unwrap().push_int64(group);
            builder.column_mut(1).unwrap().push_int64(value);
            builder.advance_row();
        }

        builder.finish()
    }

    #[test]
    fn test_count_distinct() {
        let mock = MockOperator::new(vec![create_test_chunk_with_duplicates()]);

        // COUNT(DISTINCT column 1)
        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![AggregateExpr::count(1).with_distinct()],
            vec![LogicalType::Int64],
        );

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.row_count(), 1);
        // Total distinct values: 10, 20, 30 = 3 distinct values
        assert_eq!(result.column(0).unwrap().get_int64(0), Some(3));
    }

    #[test]
    fn test_grouped_count_distinct() {
        let mock = MockOperator::new(vec![create_test_chunk_with_duplicates()]);

        // GROUP BY column 0, COUNT(DISTINCT column 1)
        let mut agg = HashAggregateOperator::new(
            Box::new(mock),
            vec![0],
            vec![AggregateExpr::count(1).with_distinct()],
            vec![LogicalType::Int64, LogicalType::Int64],
        );

        let mut results: Vec<(i64, i64)> = Vec::new();
        while let Some(chunk) = agg.next().unwrap() {
            for row in chunk.selected_indices() {
                let group = chunk.column(0).unwrap().get_int64(row).unwrap();
                let count = chunk.column(1).unwrap().get_int64(row).unwrap();
                results.push((group, count));
            }
        }

        results.sort_by_key(|(g, _)| *g);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0], (1, 2)); // Group 1: [10, 10, 20] -> 2 distinct values
        assert_eq!(results[1], (2, 1)); // Group 2: [30, 30, 30] -> 1 distinct value
    }

    #[test]
    fn test_sum_distinct() {
        let mock = MockOperator::new(vec![create_test_chunk_with_duplicates()]);

        // SUM(DISTINCT column 1)
        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![AggregateExpr::sum(1).with_distinct()],
            vec![LogicalType::Int64],
        );

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.row_count(), 1);
        // Sum of distinct values: 10 + 20 + 30 = 60
        assert_eq!(result.column(0).unwrap().get_int64(0), Some(60));
    }

    #[test]
    fn test_avg_distinct() {
        let mock = MockOperator::new(vec![create_test_chunk_with_duplicates()]);

        // AVG(DISTINCT column 1)
        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![AggregateExpr::avg(1).with_distinct()],
            vec![LogicalType::Float64],
        );

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.row_count(), 1);
        // Avg of distinct values: (10 + 20 + 30) / 3 = 20.0
        let avg = result.column(0).unwrap().get_float64(0).unwrap();
        assert!((avg - 20.0).abs() < 0.001);
    }

    fn create_statistical_test_chunk() -> DataChunk {
        // Create data: [2, 4, 4, 4, 5, 5, 7, 9]
        // Mean = 5.0, Sample StdDev = 2.138, Population StdDev = 2.0
        let mut builder = DataChunkBuilder::new(&[LogicalType::Int64]);

        for value in [2i64, 4, 4, 4, 5, 5, 7, 9] {
            builder.column_mut(0).unwrap().push_int64(value);
            builder.advance_row();
        }

        builder.finish()
    }

    #[test]
    fn test_stdev_sample() {
        let mock = MockOperator::new(vec![create_statistical_test_chunk()]);

        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![AggregateExpr::stdev(0)],
            vec![LogicalType::Float64],
        );

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.row_count(), 1);
        // Sample standard deviation of [2, 4, 4, 4, 5, 5, 7, 9]
        // Mean = 5.0, Variance = 32/7 = 4.571, StdDev = 2.138
        let stdev = result.column(0).unwrap().get_float64(0).unwrap();
        assert!((stdev - 2.138).abs() < 0.01);
    }

    #[test]
    fn test_stdev_population() {
        let mock = MockOperator::new(vec![create_statistical_test_chunk()]);

        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![AggregateExpr::stdev_pop(0)],
            vec![LogicalType::Float64],
        );

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.row_count(), 1);
        // Population standard deviation of [2, 4, 4, 4, 5, 5, 7, 9]
        // Mean = 5.0, Variance = 32/8 = 4.0, StdDev = 2.0
        let stdev = result.column(0).unwrap().get_float64(0).unwrap();
        assert!((stdev - 2.0).abs() < 0.01);
    }

    #[test]
    fn test_percentile_disc() {
        let mock = MockOperator::new(vec![create_statistical_test_chunk()]);

        // Median (50th percentile discrete)
        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![AggregateExpr::percentile_disc(0, 0.5)],
            vec![LogicalType::Float64],
        );

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.row_count(), 1);
        // Sorted: [2, 4, 4, 4, 5, 5, 7, 9], index = floor(0.5 * 7) = 3, value = 4
        let percentile = result.column(0).unwrap().get_float64(0).unwrap();
        assert!((percentile - 4.0).abs() < 0.01);
    }

    #[test]
    fn test_percentile_cont() {
        let mock = MockOperator::new(vec![create_statistical_test_chunk()]);

        // Median (50th percentile continuous)
        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![AggregateExpr::percentile_cont(0, 0.5)],
            vec![LogicalType::Float64],
        );

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.row_count(), 1);
        // Sorted: [2, 4, 4, 4, 5, 5, 7, 9], rank = 0.5 * 7 = 3.5
        // Interpolate between index 3 (4) and index 4 (5): 4 + 0.5 * (5 - 4) = 4.5
        let percentile = result.column(0).unwrap().get_float64(0).unwrap();
        assert!((percentile - 4.5).abs() < 0.01);
    }

    #[test]
    fn test_percentile_extremes() {
        // Test 0th and 100th percentiles
        let mock = MockOperator::new(vec![create_statistical_test_chunk()]);

        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![
                AggregateExpr::percentile_disc(0, 0.0),
                AggregateExpr::percentile_disc(0, 1.0),
            ],
            vec![LogicalType::Float64, LogicalType::Float64],
        );

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.row_count(), 1);
        // 0th percentile = minimum = 2
        let p0 = result.column(0).unwrap().get_float64(0).unwrap();
        assert!((p0 - 2.0).abs() < 0.01);
        // 100th percentile = maximum = 9
        let p100 = result.column(1).unwrap().get_float64(0).unwrap();
        assert!((p100 - 9.0).abs() < 0.01);
    }

    #[test]
    fn test_stdev_single_value() {
        // Single value should return null for sample stdev
        let mut builder = DataChunkBuilder::new(&[LogicalType::Int64]);
        builder.column_mut(0).unwrap().push_int64(42);
        builder.advance_row();
        let chunk = builder.finish();

        let mock = MockOperator::new(vec![chunk]);

        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![AggregateExpr::stdev(0)],
            vec![LogicalType::Float64],
        );

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.row_count(), 1);
        // Sample stdev of single value is undefined (null)
        assert!(matches!(
            result.column(0).unwrap().get_value(0),
            Some(Value::Null)
        ));
    }

    #[test]
    fn test_first_and_last() {
        let mock = MockOperator::new(vec![create_test_chunk()]);

        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![AggregateExpr::first(1), AggregateExpr::last(1)],
            vec![LogicalType::Int64, LogicalType::Int64],
        );

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.row_count(), 1);
        // First: 10, Last: 50
        assert_eq!(result.column(0).unwrap().get_int64(0), Some(10));
        assert_eq!(result.column(1).unwrap().get_int64(0), Some(50));
    }

    #[test]
    fn test_collect() {
        let mock = MockOperator::new(vec![create_test_chunk()]);

        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![AggregateExpr::collect(1)],
            vec![LogicalType::Any],
        );

        let result = agg.next().unwrap().unwrap();
        let val = result.column(0).unwrap().get_value(0).unwrap();
        if let Value::List(items) = val {
            assert_eq!(items.len(), 5);
        } else {
            panic!("Expected List value");
        }
    }

    #[test]
    fn test_collect_distinct() {
        let mock = MockOperator::new(vec![create_test_chunk_with_duplicates()]);

        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![AggregateExpr::collect(1).with_distinct()],
            vec![LogicalType::Any],
        );

        let result = agg.next().unwrap().unwrap();
        let val = result.column(0).unwrap().get_value(0).unwrap();
        if let Value::List(items) = val {
            // [10, 10, 20, 30, 30, 30] -> distinct: [10, 20, 30]
            assert_eq!(items.len(), 3);
        } else {
            panic!("Expected List value");
        }
    }

    #[test]
    fn test_group_concat() {
        let mut builder = DataChunkBuilder::new(&[LogicalType::String]);
        for s in ["hello", "world", "foo"] {
            builder.column_mut(0).unwrap().push_string(s);
            builder.advance_row();
        }
        let chunk = builder.finish();
        let mock = MockOperator::new(vec![chunk]);

        let agg_expr = AggregateExpr {
            function: AggregateFunction::GroupConcat,
            column: Some(0),
            column2: None,
            distinct: false,
            alias: None,
            percentile: None,
            separator: None,
        };

        let mut agg =
            SimpleAggregateOperator::new(Box::new(mock), vec![agg_expr], vec![LogicalType::String]);

        let result = agg.next().unwrap().unwrap();
        let val = result.column(0).unwrap().get_value(0).unwrap();
        assert_eq!(val, Value::String("hello world foo".into()));
    }

    #[test]
    fn test_sample() {
        let mock = MockOperator::new(vec![create_test_chunk()]);

        let agg_expr = AggregateExpr {
            function: AggregateFunction::Sample,
            column: Some(1),
            column2: None,
            distinct: false,
            alias: None,
            percentile: None,
            separator: None,
        };

        let mut agg =
            SimpleAggregateOperator::new(Box::new(mock), vec![agg_expr], vec![LogicalType::Int64]);

        let result = agg.next().unwrap().unwrap();
        // Sample should return the first non-null value (10)
        assert_eq!(result.column(0).unwrap().get_int64(0), Some(10));
    }

    /// The only row's value, NULL included. A second row is an error, with or without groups.
    #[test]
    fn test_single() {
        let play = |keys: &[i64], values: &[Value], group: bool| {
            let mut chunk = DataChunk::with_schema(&[LogicalType::Int64, LogicalType::Any]);
            for (key, value) in keys.iter().zip(values) {
                chunk.column_mut(0).unwrap().push_int64(*key);
                chunk.column_mut(1).unwrap().push_value(value.clone());
            }
            chunk.set_count(keys.len());
            let input = Box::new(MockOperator::new(vec![chunk]));
            let single = vec![AggregateExpr {
                function: AggregateFunction::Single,
                column: Some(1),
                column2: None,
                distinct: false,
                alias: None,
                percentile: None,
                separator: None,
            }];
            if group {
                let schema = vec![LogicalType::Int64, LogicalType::Any];
                HashAggregateOperator::new(input, vec![0], single, schema).next()
            } else {
                SimpleAggregateOperator::new(input, single, vec![LogicalType::Any]).next()
            }
        };
        let value = |result: OperatorResult, column| {
            let chunk = result.unwrap().unwrap();
            chunk.column(column).unwrap().get_value(0).unwrap()
        };
        let (seven, null) = (Value::Int64(7), Value::Null);
        assert_eq!(
            value(play(&[1], std::slice::from_ref(&seven), false), 0),
            seven
        );
        assert_eq!(
            value(play(&[1], std::slice::from_ref(&null), false), 0),
            null
        );
        assert_eq!(value(play(&[], &[], false), 0), null);
        assert!(play(&[1, 1], &[seven.clone(), seven.clone()], false).is_err());
        // NULL is a row too.
        assert!(play(&[1, 1], &[null.clone(), seven.clone()], false).is_err());
        assert_eq!(
            value(play(&[1], std::slice::from_ref(&seven), true), 1),
            seven
        );
        assert!(play(&[1, 1], &[null, seven], true).is_err());
    }

    #[test]
    fn test_variance_sample() {
        let mock = MockOperator::new(vec![create_statistical_test_chunk()]);

        let agg_expr = AggregateExpr {
            function: AggregateFunction::Variance,
            column: Some(0),
            column2: None,
            distinct: false,
            alias: None,
            percentile: None,
            separator: None,
        };

        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![agg_expr],
            vec![LogicalType::Float64],
        );

        let result = agg.next().unwrap().unwrap();
        // Sample variance of [2, 4, 4, 4, 5, 5, 7, 9]: M2/(n-1) = 32/7 = 4.571
        let variance = result.column(0).unwrap().get_float64(0).unwrap();
        assert!((variance - 32.0 / 7.0).abs() < 0.01);
    }

    #[test]
    fn test_variance_population() {
        let mock = MockOperator::new(vec![create_statistical_test_chunk()]);

        let agg_expr = AggregateExpr {
            function: AggregateFunction::VariancePop,
            column: Some(0),
            column2: None,
            distinct: false,
            alias: None,
            percentile: None,
            separator: None,
        };

        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![agg_expr],
            vec![LogicalType::Float64],
        );

        let result = agg.next().unwrap().unwrap();
        // Population variance: M2/n = 32/8 = 4.0
        let variance = result.column(0).unwrap().get_float64(0).unwrap();
        assert!((variance - 4.0).abs() < 0.01);
    }

    #[test]
    fn test_variance_single_value() {
        let mut builder = DataChunkBuilder::new(&[LogicalType::Int64]);
        builder.column_mut(0).unwrap().push_int64(42);
        builder.advance_row();
        let chunk = builder.finish();
        let mock = MockOperator::new(vec![chunk]);

        let agg_expr = AggregateExpr {
            function: AggregateFunction::Variance,
            column: Some(0),
            column2: None,
            distinct: false,
            alias: None,
            percentile: None,
            separator: None,
        };

        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![agg_expr],
            vec![LogicalType::Float64],
        );

        let result = agg.next().unwrap().unwrap();
        // Sample variance of single value is undefined (null)
        assert!(matches!(
            result.column(0).unwrap().get_value(0),
            Some(Value::Null)
        ));
    }

    #[test]
    fn test_empty_aggregation_profil_gql() {
        // Profil GQL — aucune ligne : COUNT vaut 0, SUM/AVG/MIN/MAX valent NULL
        // (ISO/IEC 39075 Section 20.9).
        let mock = MockOperator::new(vec![]);

        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![
                AggregateExpr::count_star(),
                AggregateExpr::sum(0),
                AggregateExpr::avg(0),
                AggregateExpr::min(0),
                AggregateExpr::max(0),
            ],
            vec![
                LogicalType::Int64,
                LogicalType::Int64,
                LogicalType::Float64,
                LogicalType::Int64,
                LogicalType::Int64,
            ],
        )
        .with_semantics(AggregateSemantics::Gql);

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.column(0).unwrap().get_int64(0), Some(0)); // COUNT
        assert!(matches!(
            result.column(1).unwrap().get_value(0),
            Some(Value::Null)
        )); // SUM
        assert!(matches!(
            result.column(2).unwrap().get_value(0),
            Some(Value::Null)
        )); // AVG
        assert!(matches!(
            result.column(3).unwrap().get_value(0),
            Some(Value::Null)
        )); // MIN
        assert!(matches!(
            result.column(4).unwrap().get_value(0),
            Some(Value::Null)
        )); // MAX
    }

    #[test]
    fn test_empty_aggregation_profil_open_cypher() {
        // Profil openCypher (le défaut) — aucune ligne : SUM vaut 0 (Neo4j),
        // COUNT 0 ; AVG/MIN/MAX restent NULL. obrain#196, D4.
        let mock = MockOperator::new(vec![]);

        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![
                AggregateExpr::count_star(),
                AggregateExpr::sum(0),
                AggregateExpr::avg(0),
                AggregateExpr::min(0),
                AggregateExpr::max(0),
            ],
            vec![
                LogicalType::Int64,
                LogicalType::Int64,
                LogicalType::Float64,
                LogicalType::Int64,
                LogicalType::Int64,
            ],
        );

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.column(0).unwrap().get_int64(0), Some(0)); // COUNT
        assert_eq!(
            result.column(1).unwrap().get_value(0),
            Some(Value::Int64(0))
        ); // SUM
        for col in 2..=4 {
            assert!(matches!(
                result.column(col).unwrap().get_value(0),
                Some(Value::Null)
            )); // AVG, MIN, MAX
        }
    }

    #[test]
    fn test_stdev_pop_single_value() {
        // Single value should return 0 for population stdev
        let mut builder = DataChunkBuilder::new(&[LogicalType::Int64]);
        builder.column_mut(0).unwrap().push_int64(42);
        builder.advance_row();
        let chunk = builder.finish();

        let mock = MockOperator::new(vec![chunk]);

        let mut agg = SimpleAggregateOperator::new(
            Box::new(mock),
            vec![AggregateExpr::stdev_pop(0)],
            vec![LogicalType::Float64],
        );

        let result = agg.next().unwrap().unwrap();
        assert_eq!(result.row_count(), 1);
        // Population stdev of single value is 0
        let stdev = result.column(0).unwrap().get_float64(0).unwrap();
        assert!((stdev - 0.0).abs() < 0.01);
    }

    // ── Les lignes d'un même groupe qui se suivent (obrain#189) ──────────────

    /// Des lots d'une colonne de clés (colonne 0) et d'un 1 par ligne (colonne 1).
    fn lots_de_cles(lots: &[Vec<Value>]) -> Vec<DataChunk> {
        (lots.iter())
            .map(|cles| {
                let mut builder = DataChunkBuilder::new(&[LogicalType::Any, LogicalType::Int64]);
                for cle in cles {
                    builder.column_mut(0).unwrap().push_value(cle.clone());
                    builder.column_mut(1).unwrap().push_int64(1);
                    builder.advance_row();
                }
                builder.finish()
            })
            .collect()
    }

    /// Les groupes dans l'ordre où l'opérateur les rend, avec leur nombre de lignes, et le
    /// nombre de lignes passées par la table.
    fn grouper(lots: Vec<DataChunk>, colonnes: Vec<usize>) -> (Vec<(Vec<Value>, i64)>, u64) {
        let largeur = colonnes.len();
        let mut schema = vec![LogicalType::Any; largeur];
        schema.push(LogicalType::Int64);
        let mut agg = HashAggregateOperator::new(
            Box::new(MockOperator::new(lots)),
            colonnes,
            vec![AggregateExpr::count_star()],
            schema,
        );
        let avant = PASSAGES_PAR_LA_TABLE.with(std::cell::Cell::get);
        let mut groupes = Vec::new();
        while let Some(chunk) = agg.next().unwrap() {
            for row in chunk.selected_indices() {
                let cle = (0..largeur)
                    .map(|c| {
                        chunk
                            .column(c)
                            .unwrap()
                            .get_value(row)
                            .unwrap_or(Value::Null)
                    })
                    .collect();
                groupes.push((cle, chunk.column(largeur).unwrap().get_int64(row).unwrap()));
            }
        }
        (
            groupes,
            PASSAGES_PAR_LA_TABLE.with(std::cell::Cell::get) - avant,
        )
    }

    /// Le regroupement de référence : par contenu, dans l'ordre de première apparition.
    fn reference(cles: &[Value]) -> Vec<(Vec<Value>, i64)> {
        let mut groupes: Vec<(HashableValue, i64)> = Vec::new();
        for cle in cles {
            let cle = HashableValue::new(cle.clone());
            match groupes.iter_mut().find(|(connue, _)| *connue == cle) {
                Some((_, n)) => *n += 1,
                None => groupes.push((cle, 1)),
            }
        }
        (groupes.into_iter())
            .map(|(cle, n)| (vec![cle.into_inner()], n))
            .collect()
    }

    fn affichees(groupes: &[(Vec<Value>, i64)]) -> Vec<String> {
        groupes.iter().map(|g| format!("{g:?}")).collect()
    }

    #[test]
    fn des_lignes_qui_se_suivent_tombent_dans_le_groupe_que_donnerait_la_table() {
        let liste = Value::List(vec![Value::Int64(1), Value::String("a".into())].into());
        // Même contenu, autre objet : la table seule peut dire que c'est le même groupe.
        let jumelle = Value::List(vec![Value::Int64(1), Value::String("a".into())].into());
        let autre = Value::List(vec![Value::Int64(2)].into());
        let avec_nan = Value::List(vec![Value::Float64(f64::NAN)].into());
        let carte = |v: i64| {
            Value::Map(std::sync::Arc::new(std::collections::BTreeMap::from([(
                obrain_common::types::PropertyKey::new("k"),
                Value::Int64(v),
            )])))
        };
        let (carte_1, carte_2) = (carte(1), carte(2));
        let texte = |t: &str| Value::String(t.into());
        let suites: Vec<Vec<Value>> = vec![
            [1, 1, 1, 2, 2, 1, 1, 3].map(Value::Int64).to_vec(),
            vec![texte("a"), texte("a"), texte("b"), texte("a"), texte("")],
            vec![
                liste.clone(),
                liste.clone(),
                jumelle.clone(),
                liste.clone(),
                autre.clone(),
                liste.clone(),
                jumelle,
            ],
            vec![avec_nan.clone(), avec_nan.clone(), avec_nan],
            vec![
                carte_1.clone(),
                carte_1.clone(),
                carte_2.clone(),
                carte(1),
                carte_2,
            ],
            vec![Value::Null, Value::Null, Value::Int64(1), Value::Null],
            [0.0, 0.0, -0.0, f64::NAN, f64::NAN, 0.0]
                .map(Value::Float64)
                .to_vec(),
            vec![
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(false),
                Value::Int64(1),
            ],
            vec![Value::Int64(1), texte("1"), Value::Int64(1), liste, autre],
        ];
        for suite in suites {
            let attendus = affichees(&reference(&suite));
            // En un lot, puis coupée à chaque endroit : la clé précédente passe d'un lot à l'autre.
            for coupe in 0..=suite.len() {
                let lots = if coupe == 0 || coupe == suite.len() {
                    vec![suite.clone()]
                } else {
                    vec![suite[..coupe].to_vec(), suite[coupe..].to_vec()]
                };
                let (groupes, _) = grouper(lots_de_cles(&lots), vec![0]);
                assert_eq!(affichees(&groupes), attendus, "{suite:?} coupée à {coupe}");
            }
        }
    }

    #[test]
    fn une_cle_repetee_ne_passe_que_deux_fois_par_la_table() {
        // Une liste portée par 1 000 lignes : c'est `WITH liste, collect(…)`.
        let liste = Value::List((0..500).map(Value::Int64).collect::<Vec<_>>().into());
        let (groupes, passages) = grouper(lots_de_cles(&[vec![liste; 1_000]]), vec![0]);
        assert_eq!(groupes.len(), 1);
        assert_eq!(groupes[0].1, 1_000);
        // La première ligne crée le groupe, la deuxième le retrouve ; les suivantes le tiennent.
        assert_eq!(passages, 2);

        // Des groupes rendus à la suite, comme les voisins d'un nœud après l'autre.
        let groupees: Vec<Value> = (0..1_000).map(|i| Value::Int64(i / 10)).collect();
        let (groupes, passages) = grouper(lots_de_cles(&[groupees]), vec![0]);
        assert_eq!(groupes.len(), 100);
        assert!(groupes.iter().all(|(_, n)| *n == 10));
        assert_eq!(passages, 200);

        // Des clés toutes différentes : chacune passe par la table, une fois.
        let distinctes: Vec<Value> = (0..300).map(Value::Int64).collect();
        let (groupes, passages) = grouper(lots_de_cles(&[distinctes]), vec![0]);
        assert_eq!(groupes.len(), 300);
        assert_eq!(passages, 300);
    }

    #[test]
    fn deux_colonnes_de_cle_qui_se_suivent() {
        let paire = |a: i64, b: &str| (Value::Int64(a), Value::String(b.into()));
        let lignes = [
            paire(1, "a"),
            paire(1, "a"),
            paire(1, "b"),
            paire(1, "a"),
            paire(2, "a"),
            paire(2, "a"),
        ];
        let mut builder =
            DataChunkBuilder::new(&[LogicalType::Any, LogicalType::Any, LogicalType::Int64]);
        for (a, b) in &lignes {
            builder.column_mut(0).unwrap().push_value(a.clone());
            builder.column_mut(1).unwrap().push_value(b.clone());
            builder.column_mut(2).unwrap().push_int64(1);
            builder.advance_row();
        }
        let (groupes, passages) = grouper(vec![builder.finish()], vec![0, 1]);
        assert_eq!(
            affichees(&groupes),
            affichees(&[
                (vec![Value::Int64(1), Value::String("a".into())], 3),
                (vec![Value::Int64(1), Value::String("b".into())], 1),
                (vec![Value::Int64(2), Value::String("a".into())], 2),
            ])
        );
        // (1,a) créé, (1,a) retrouvé, (1,b) créé, (1,a) retrouvé, (2,a) créé, (2,a) retrouvé.
        assert_eq!(passages, 6);
    }

    #[test]
    fn un_noeud_et_une_arete_de_meme_numero_qui_se_suivent_restent_deux_groupes() {
        use obrain_common::types::{EdgeId, NodeId};
        let lot = |pousser: &dyn Fn(&mut ValueVector), lignes: usize| {
            let schema = [LogicalType::Any, LogicalType::Int64];
            let mut builder = DataChunkBuilder::new(&schema);
            for _ in 0..lignes {
                pousser(builder.column_mut(0).unwrap());
                builder.column_mut(1).unwrap().push_int64(1);
                builder.advance_row();
            }
            builder.finish()
        };
        let noeuds = |n| lot(&|c: &mut ValueVector| c.push_node_id(NodeId(7)), n);
        let aretes = |n| lot(&|c: &mut ValueVector| c.push_edge_id(EdgeId(7)), n);
        let entiers = |n| lot(&|c: &mut ValueVector| c.push_value(Value::Int64(7)), n);
        let comptes = |lots| {
            let (groupes, _) = grouper(lots, vec![0]);
            groupes.into_iter().map(|(_, n)| n).collect::<Vec<_>>()
        };
        // Un nœud et une arête : deux clés, où qu'elles se suivent.
        assert_eq!(
            comptes(vec![noeuds(2), aretes(3), noeuds(1), aretes(1)]),
            [3, 4]
        );
        // Un entier sans nature rejoint le groupe de même numéro déjà ouvert.
        assert_eq!(comptes(vec![noeuds(2), entiers(3), noeuds(1)]), [6]);
        assert_eq!(comptes(vec![entiers(2), entiers(1), aretes(2)]), [5]);
    }

    #[test]
    fn la_meme_cle_se_reconnait_sans_lire_une_liste() {
        let liste = Value::List(vec![Value::Int64(1)].into());
        let cle = |valeurs: &[Value]| {
            let lot = lots_de_cles(&[valeurs.to_vec()]).remove(0);
            (0..valeurs.len())
                .map(|row| GroupKey::from_row(&lot, row, &[0]))
                .collect::<Vec<_>>()
        };
        let egale = Value::List(vec![Value::Int64(1)].into());
        let cles = cle(&[
            liste.clone(),
            liste,
            egale,
            Value::Int64(3),
            Value::Int64(3),
        ]);
        assert!(cles[0].est_la_meme(&cles[1]), "le même objet");
        assert!(!cles[0].est_la_meme(&cles[2]), "égale, mais un autre objet");
        assert!(cles[0].rejoint(&cles[2]), "la table, elle, les réunit");
        assert!(cles[3].est_la_meme(&cles[4]));
        assert!(!cles[2].est_la_meme(&cles[3]));
        // Deux colonnes contre une : jamais la même.
        let lot = lots_de_cles(&[vec![Value::Int64(3)]]).remove(0);
        assert!(!GroupKey::from_row(&lot, 0, &[0, 1]).est_la_meme(&cles[3]));
    }

    /// Un lot dont certaines lignes sont écartées par sa sélection : la clé « précédente »
    /// est celle de la dernière ligne RETENUE, pas de la dernière ligne du lot.
    #[test]
    fn une_selection_ne_melange_pas_les_groupes_qui_se_suivent() {
        use crate::execution::SelectionVector;
        let liste = Value::List(vec![Value::Int64(1)].into());
        let autre = Value::List(vec![Value::Int64(2)].into());
        // Lignes :      0      1      2      3      4      5      6      7
        let cles = vec![
            liste.clone(),
            autre.clone(),
            liste.clone(),
            liste.clone(),
            autre.clone(),
            autre.clone(),
            liste.clone(),
            autre.clone(),
        ];
        for (retenues, attendus) in [
            // Tout le lot : la référence.
            (vec![0usize, 1, 2, 3, 4, 5, 6, 7], reference(&cles)),
            // Les lignes de `autre` écartées : un seul groupe, quatre lignes qui se suivent.
            (vec![0, 2, 3, 6], vec![(vec![liste.clone()], 4)]),
            // Une ligne écartée ENTRE deux lignes de la même clé.
            (
                vec![0, 2, 4, 5],
                vec![(vec![liste.clone()], 2), (vec![autre.clone()], 2)],
            ),
            // La première ligne écartée ; aucune ligne retenue.
            (
                vec![1, 2, 3],
                vec![(vec![autre.clone()], 1), (vec![liste.clone()], 2)],
            ),
            (vec![], vec![]),
        ] {
            let mut lot = lots_de_cles(std::slice::from_ref(&cles)).remove(0);
            lot.set_selection(SelectionVector::from_predicate(cles.len(), |i| {
                retenues.contains(&i)
            }));
            let (groupes, _) = grouper(vec![lot], vec![0]);
            assert_eq!(affichees(&groupes), affichees(&attendus), "{retenues:?}");
        }
        // Deux lots, la sélection du second écartant sa première ligne : la clé précédente
        // vient du premier lot.
        let mut second =
            lots_de_cles(&[vec![autre.clone(), liste.clone(), liste.clone()]]).remove(0);
        second.set_selection(SelectionVector::from_predicate(3, |i| i != 0));
        let premier = lots_de_cles(&[vec![liste.clone(), liste.clone()]]).remove(0);
        let (groupes, passages) = grouper(vec![premier, second], vec![0]);
        assert_eq!(affichees(&groupes), affichees(&[(vec![liste], 4)]));
        assert_eq!(passages, 2);
    }

    #[test]
    fn les_agregats_ordonnes_retrouvent_les_groupes_non_contigus() {
        let liste = |nombres: &[i64]| {
            Value::List(
                nombres
                    .iter()
                    .copied()
                    .map(Value::Int64)
                    .collect::<Vec<_>>()
                    .into(),
            )
        };
        let cles = [liste(&[1]), liste(&[2]), liste(&[3])];
        let lignes = [
            (2, None),
            (2, Some(12)),
            (2, Some(5)),
            (2, Some(9)),
            (1, Some(31)),
            (1, None),
            (1, Some(11)),
            (2, Some(8)),
            (2, Some(3)),
            (2, None),
            (3, None),
            (3, None),
            (3, None),
        ];
        let jouer = |lots: &[&[(usize, Option<i64>)]], partagees: bool| {
            let lots: Vec<DataChunk> = lots
                .iter()
                .map(|lot| {
                    let mut builder = DataChunkBuilder::new(&[LogicalType::Any, LogicalType::Any]);
                    for &(g, v) in *lot {
                        // Same contents, shared Arc only on the fast path.
                        let cle = if partagees {
                            cles[g - 1].clone()
                        } else {
                            liste(&[g as i64])
                        };
                        builder.column_mut(0).unwrap().push_value(cle);
                        builder
                            .column_mut(1)
                            .unwrap()
                            .push_value(v.map_or(Value::Null, Value::Int64));
                        builder.advance_row();
                    }
                    builder.finish()
                })
                .collect();
            let mut agg = HashAggregateOperator::new(
                Box::new(MockOperator::new(lots)),
                vec![0],
                vec![
                    AggregateExpr::first(1),
                    AggregateExpr::last(1),
                    AggregateExpr::collect(1),
                ],
                vec![LogicalType::Any; 4],
            );
            let avant = PASSAGES_PAR_LA_TABLE.with(std::cell::Cell::get);
            let mut groupes: Vec<Vec<Value>> = Vec::new();
            while let Some(chunk) = agg.next().unwrap() {
                for row in chunk.selected_indices() {
                    groupes.push(
                        (0..4)
                            .map(|c| {
                                chunk
                                    .column(c)
                                    .unwrap()
                                    .get_value(row)
                                    .unwrap_or(Value::Null)
                            })
                            .collect(),
                    );
                }
            }
            (
                groupes,
                PASSAGES_PAR_LA_TABLE.with(std::cell::Cell::get) - avant,
            )
        };

        // Literal independent oracle: order of first appearance, first and last
        // non-null values, and complete ordered collect (not a Debug rendering).
        let val = Value::Int64;
        let attendus = vec![
            vec![cles[1].clone(), val(12), val(3), liste(&[12, 5, 9, 8, 3])],
            vec![cles[0].clone(), val(31), val(11), liste(&[31, 11])],
            vec![cles[2].clone(), Value::Null, Value::Null, liste(&[])],
        ];
        for coupe in 0..=lignes.len() {
            let lots = [&lignes[..coupe], &[], &lignes[coupe..]];
            let (vite, passages_vite) = jouer(&lots, true);
            let (table, passages_table) = jouer(&lots, false);
            assert_eq!(table, attendus, "table, coupe {coupe}");
            assert_eq!(vite, attendus, "voie rapide, coupe {coupe}");
            assert_eq!(passages_table, lignes.len() as u64);
            assert_eq!(passages_vite, 7, "voie rapide réellement exercée");
        }

        // GROUP BY with no input rows produces no groups or table accesses.
        assert_eq!(jouer(&[&[], &[]], true), (Vec::<Vec<Value>>::new(), 0));
        assert_eq!(jouer(&[&[], &[]], false), (Vec::<Vec<Value>>::new(), 0));
    }
}
