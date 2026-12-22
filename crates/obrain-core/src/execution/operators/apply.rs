//! Apply operator (lateral join / correlated subquery).
//!
//! For each row from the outer input, the inner subplan is reset and executed.
//! Results are the concatenation of outer columns with inner columns.
//!
//! This operator is the backend for:
//! - Cypher: `CALL { subquery }`
//! - GQL: `VALUE { subquery }`
//! - Pattern comprehensions (with a Collect aggregate wrapper)

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use obrain_common::types::{LogicalType, Value};

use super::parameter_scan::ParameterState;
use super::{DataChunk, Operator, OperatorResult};
use crate::execution::vector::ValueVector;

/// Lignes de gauche rejouées par un `Apply` OPTIONNEL corrélé.
static REJEUX_OPTIONNELS: AtomicU64 = AtomicU64::new(0);
/// Lignes internes rendues par ces rejeux.
static LIGNES_OPTIONNELLES: AtomicU64 = AtomicU64::new(0);

/// Travail des `Apply` optionnels corrélés depuis le démarrage du processus :
/// `(lignes de gauche rejouées, lignes internes rendues)`.
///
/// C'est la mesure du côté optionnel d'un `OPTIONAL MATCH` corrélé
/// (obrain#189) : elle suit le voisinage de la variable liée, pas la taille du
/// graphe. Compteur de PROCESSUS, lu par les tests et les sondes.
#[doc(hidden)]
#[must_use]
pub fn travail_des_apply_optionnels() -> (u64, u64) {
    (
        REJEUX_OPTIONNELS.load(Ordering::Relaxed),
        LIGNES_OPTIONNELLES.load(Ordering::Relaxed),
    )
}

/// Apply (lateral join) operator.
///
/// Evaluates `inner` once for each row of `outer`. The result schema is
/// `outer_columns ++ inner_columns`. If the inner plan produces zero rows
/// for a given outer row, that outer row is omitted (inner join semantics).
///
/// When `param_state` is set, outer row values for the specified column indices
/// are injected into the shared [`ParameterState`] before each inner execution,
/// allowing the inner plan's [`ParameterScanOperator`](super::ParameterScanOperator) to read them.
pub struct ApplyOperator {
    outer: Box<dyn Operator>,
    inner: Box<dyn Operator>,
    /// Shared parameter state for correlated subqueries.
    param_state: Option<Arc<ParameterState>>,
    /// Indices of outer columns to inject into the inner plan.
    param_col_indices: Vec<usize>,
    /// When true, outer rows with no inner results emit NULLs (left-join).
    optional: bool,
    /// Number of columns the inner plan produces (needed for NULL-padding).
    inner_column_count: usize,
    /// EXISTS mode: Some(true) = semi-join (keep if inner has rows),
    /// Some(false) = anti-join (keep if inner has NO rows).
    /// Inner columns are NOT appended in EXISTS mode.
    exists_mode: Option<bool>,
    /// Types de sortie, colonne par colonne (externes puis internes). `None` :
    /// tout sort en `Any`, le comportement d'origine. Voir
    /// [`ApplyOperator::with_output_schema`].
    output_schema: Option<Vec<LogicalType>>,
    /// Buffered outer rows waiting to be combined with inner results.
    state: ApplyState,
}

enum ApplyState {
    /// Pull next outer chunk, process row-by-row.
    Init,
    /// Processing a chunk of outer rows. `outer_chunk` is the current batch,
    /// `outer_row` is the next row index to process.
    Processing {
        outer_chunk: DataChunk,
        outer_row: usize,
        /// Accumulated output rows (combined outer + inner).
        output: Sortie,
    },
    /// All outer input exhausted.
    Done,
}

/// Les lignes de sortie accumulées, rangées en COLONNES.
///
/// Elles l'étaient en `Vec<Value>` par ligne : un identifiant d'arête y devenait
/// un entier quelconque, relu ensuite comme un identifiant de nœud (obrain#507).
/// Recopiées de colonne à colonne, les lignes externes et internes gardent la
/// nature de leurs identifiants.
#[derive(Default)]
struct Sortie {
    colonnes: Vec<ValueVector>,
    lignes: usize,
}

impl Sortie {
    /// Ajoute `ligne externe ++ ligne interne`. Sans ligne interne, `largeur`
    /// colonnes NULL prennent sa place (`largeur` = 0 : ligne externe seule).
    fn ajouter(
        &mut self,
        externe: (&DataChunk, usize),
        interne: Option<(&DataChunk, usize)>,
        largeur: usize,
        schema: Option<&[LogicalType]>,
    ) {
        let (lot, ligne) = externe;
        let depart = lot.num_columns();
        let total = depart + interne.map_or(largeur, |(lot, _)| lot.num_columns());
        // La largeur est celle de la première ligne ; une ligne plus large
        // qu'elle (branches internes de largeurs différentes) complète les
        // précédentes par des NULL au lieu de perdre ses colonnes.
        while self.colonnes.len() < total {
            let ty = schema
                .and_then(|s| s.get(self.colonnes.len()))
                .cloned()
                .unwrap_or(LogicalType::Any);
            let mut colonne = ValueVector::with_capacity(ty, LIGNES_PAR_LOT);
            for _ in 0..self.lignes {
                colonne.push_value(Value::Null);
            }
            self.colonnes.push(colonne);
        }
        for (i, colonne) in self.colonnes.iter_mut().enumerate() {
            let source = if i < depart {
                lot.column(i).map(|c| (c, ligne))
            } else {
                interne.and_then(|(lot, ligne)| lot.column(i - depart).map(|c| (c, ligne)))
            };
            match source {
                Some((source, ligne)) => source.copy_row_to(ligne, colonne),
                None => colonne.push_value(Value::Null),
            }
        }
        self.lignes += 1;
    }

    /// Rend les lignes accumulées et repart de zéro.
    fn vider(&mut self) -> DataChunk {
        self.lignes = 0;
        DataChunk::new(std::mem::take(&mut self.colonnes))
    }
}

/// Au-delà de ce nombre de lignes accumulées, l'opérateur rend un lot.
const LIGNES_PAR_LOT: usize = 1024;

impl ApplyOperator {
    /// Creates a new Apply operator (uncorrelated: no parameter injection).
    pub fn new(outer: Box<dyn Operator>, inner: Box<dyn Operator>) -> Self {
        Self {
            outer,
            inner,
            param_state: None,
            param_col_indices: Vec::new(),
            optional: false,
            inner_column_count: 0,
            exists_mode: None,
            output_schema: None,
            state: ApplyState::Init,
        }
    }

    /// Creates a correlated Apply operator that injects outer row values.
    ///
    /// `param_state` is shared with a [`ParameterScanOperator`](super::ParameterScanOperator) in the inner plan.
    /// `param_col_indices` specifies which outer columns to inject (by index).
    pub fn new_correlated(
        outer: Box<dyn Operator>,
        inner: Box<dyn Operator>,
        param_state: Arc<ParameterState>,
        param_col_indices: Vec<usize>,
    ) -> Self {
        Self {
            outer,
            inner,
            param_state: Some(param_state),
            param_col_indices,
            optional: false,
            inner_column_count: 0,
            exists_mode: None,
            output_schema: None,
            state: ApplyState::Init,
        }
    }

    /// Enables optional (left-join) semantics with the given inner column count.
    ///
    /// When enabled, outer rows that produce no inner results will be emitted
    /// with NULL values for the inner columns instead of being dropped.
    pub fn with_optional(mut self, inner_column_count: usize) -> Self {
        self.optional = true;
        self.inner_column_count = inner_column_count;
        self
    }

    /// Enables EXISTS mode: semi-join (`keep_matches=true`) or anti-join
    /// (`keep_matches=false`). Inner columns are NOT appended to the output.
    pub fn with_exists_mode(mut self, keep_matches: bool) -> Self {
        self.exists_mode = Some(keep_matches);
        self
    }

    /// Fixe le type de chaque colonne de sortie (externes puis internes).
    ///
    /// Un identifiant recopié d'une colonne typée garde sa nature sans qu'on la
    /// déclare (obrain#507). Le schéma sert aux colonnes dont la SOURCE l'a déjà
    /// perdue — un identifiant sorti d'une liste, par exemple : déclarée `Edge`,
    /// la colonne range l'entier comme un identifiant d'arête au lieu de le
    /// laisser passer pour un nœud (obrain#184). Une colonne absente du schéma
    /// reste `Any`.
    pub fn with_output_schema(mut self, schema: Vec<LogicalType>) -> Self {
        self.output_schema = Some(schema);
        self
    }
}

impl Operator for ApplyOperator {
    fn next(&mut self) -> OperatorResult {
        let schema = self.output_schema.as_deref();
        loop {
            super::verifier_annulation()?;
            match &mut self.state {
                ApplyState::Init => match self.outer.next()? {
                    Some(chunk) => {
                        self.state = ApplyState::Processing {
                            outer_chunk: chunk,
                            outer_row: 0,
                            output: Sortie::default(),
                        };
                    }
                    None => {
                        self.state = ApplyState::Done;
                        return Ok(None);
                    }
                },
                ApplyState::Processing {
                    outer_chunk,
                    outer_row,
                    output,
                } => {
                    let selected: Vec<usize> = outer_chunk.selected_indices().collect();
                    while *outer_row < selected.len() {
                        let row = selected[*outer_row];
                        let externe = (&*outer_chunk, row);

                        // Inject the outer row into the inner plan's parameter state
                        if let Some(ref param_state) = self.param_state {
                            param_state.set_row(outer_chunk, row, &self.param_col_indices);
                        }

                        // Reset and run inner plan for this outer row
                        self.inner.reset();

                        // EXISTS mode: check for row existence without appending inner columns
                        if let Some(keep_matches) = self.exists_mode {
                            let has_results = self.inner.next()?.is_some();
                            if has_results == keep_matches {
                                output.ajouter(externe, None, 0, schema);
                            }
                        } else {
                            let pre_len = output.lignes;
                            while let Some(inner_chunk) = self.inner.next()? {
                                for inner_row in inner_chunk.selected_indices() {
                                    let interne = Some((&inner_chunk, inner_row));
                                    output.ajouter(externe, interne, 0, schema);
                                }
                            }

                            if self.optional && self.param_state.is_some() {
                                REJEUX_OPTIONNELS.fetch_add(1, Ordering::Relaxed);
                                LIGNES_OPTIONNELLES
                                    .fetch_add((output.lignes - pre_len) as u64, Ordering::Relaxed);
                            }

                            // OPTIONAL: emit outer row with NULLs when inner produced nothing
                            if self.optional && output.lignes == pre_len {
                                output.ajouter(externe, None, self.inner_column_count, schema);
                            }
                        }

                        *outer_row += 1;

                        // Flush when we have enough rows
                        if output.lignes >= LIGNES_PAR_LOT {
                            return Ok(Some(output.vider()));
                        }
                    }

                    // Finished this outer chunk; flush any remaining output
                    if output.lignes > 0 {
                        let chunk = output.vider();
                        self.state = ApplyState::Init;
                        return Ok(Some(chunk));
                    }

                    // Move to next outer chunk
                    self.state = ApplyState::Init;
                }
                ApplyState::Done => return Ok(None),
            }
        }
    }

    fn reset(&mut self) {
        self.outer.reset();
        self.inner.reset();
        self.state = ApplyState::Init;
    }

    fn name(&self) -> &'static str {
        "Apply"
    }
}
