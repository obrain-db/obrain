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
    /// Voir [`ApplyOperator::with_memoire`].
    memoire: bool,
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
        /// La dernière ligne jouée, et ce que le sous-plan a rendu pour elle.
        jouee: Option<(usize, Vec<DataChunk>)>,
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

/// Au-delà de ce nombre de lignes, ce que le sous-plan a rendu n'est pas gardé.
const LIGNES_GARDEES: usize = 65_536;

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
            memoire: false,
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
            memoire: false,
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

    /// Une ligne qui importe les mêmes valeurs que celle d'avant relit ce que le sous-plan a
    /// rendu, au lieu de le rejouer. À ne demander que pour un sous-plan qui n'écrit rien et ne
    /// tire rien au sort.
    ///
    /// Les lignes qui se suivent viennent souvent du même nœud : `MATCH (m)-->(t) OPTIONAL
    /// MATCH (p)-->(m)` jouait le second motif depuis `m` une fois par `t` (obrain#189).
    pub fn with_memoire(mut self, memoire: bool) -> Self {
        self.memoire = memoire;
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
                            jouee: None,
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
                    jouee,
                } => {
                    let selected: Vec<usize> = outer_chunk.selected_indices().collect();
                    while *outer_row < selected.len() {
                        let row = selected[*outer_row];
                        let externe = (&*outer_chunk, row);
                        let memes_valeurs = |avant: usize| {
                            (self.param_col_indices.iter())
                                .filter_map(|&indice| outer_chunk.column(indice))
                                .all(|colonne| colonne.lignes_egales(avant, row))
                        };
                        let deja = jouee.take().filter(|(avant, _)| memes_valeurs(*avant));

                        if deja.is_none() {
                            // Inject the outer row into the inner plan's parameter state
                            if let Some(ref param_state) = self.param_state {
                                param_state.set_row(outer_chunk, row, &self.param_col_indices);
                            }

                            // Reset and run inner plan for this outer row
                            self.inner.reset();
                        }

                        // EXISTS mode: check for row existence without appending inner columns
                        if let Some(keep_matches) = self.exists_mode {
                            let lots = match deja {
                                Some((_, lots)) => lots,
                                None => self.inner.next()?.into_iter().collect(),
                            };
                            let has_results = !lots.is_empty();
                            if has_results == keep_matches {
                                output.ajouter(externe, None, 0, schema);
                            }
                            *jouee = self.memoire.then_some((row, lots));
                        } else {
                            let pre_len = output.lignes;
                            let rejouee = deja.is_none();
                            let mut recopier = |lot: &DataChunk| {
                                for inner_row in lot.selected_indices() {
                                    output.ajouter(externe, Some((lot, inner_row)), 0, schema);
                                }
                                output.lignes - pre_len
                            };
                            if let Some((_, lots)) = deja {
                                for lot in &lots {
                                    recopier(lot);
                                }
                                *jouee = Some((row, lots));
                            } else {
                                let mut lots = self.memoire.then(Vec::new);
                                while let Some(lot) = self.inner.next()? {
                                    if recopier(&lot) > LIGNES_GARDEES {
                                        lots = None;
                                    }
                                    if let Some(lots) = &mut lots {
                                        lots.push(lot);
                                    }
                                }
                                *jouee = lots.map(|lots| (row, lots));
                            }

                            if rejouee && self.optional && self.param_state.is_some() {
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

#[cfg(test)]
mod tests {
    use super::super::ParameterScanOperator;
    use super::*;
    use obrain_common::types::{EdgeId, NodeId};
    use std::sync::atomic::AtomicUsize;

    /// Des lots déjà faits.
    struct Lots(std::vec::IntoIter<DataChunk>);

    impl Operator for Lots {
        fn next(&mut self) -> OperatorResult {
            Ok(self.0.next())
        }
        fn reset(&mut self) {}
        fn name(&self) -> &'static str {
            "Lots"
        }
    }

    /// Rend la valeur importée `fois` fois, et compte combien de fois il est joué.
    struct Repete {
        importee: ParameterScanOperator,
        fois: usize,
        joues: Arc<AtomicUsize>,
    }

    impl Operator for Repete {
        fn next(&mut self) -> OperatorResult {
            let Some(lot) = self.importee.next()? else {
                return Ok(None);
            };
            let importee = lot.column(0).and_then(|c| c.get_value(0));
            if self.fois == 0 || importee.is_none_or(|v| v.is_null()) {
                return Ok(None);
            }
            let mut colonne = ValueVector::with_capacity(LogicalType::Any, self.fois);
            for _ in 0..self.fois {
                lot.column(0).unwrap().copy_row_to(0, &mut colonne);
            }
            Ok(Some(DataChunk::new(vec![colonne])))
        }
        fn reset(&mut self) {
            self.joues.fetch_add(1, Ordering::Relaxed);
            self.importee.reset();
        }
        fn name(&self) -> &'static str {
            "Repete"
        }
    }

    fn apply(lots: Vec<DataChunk>, fois: usize) -> (ApplyOperator, Arc<AtomicUsize>) {
        let etat = Arc::new(ParameterState::new(vec!["x".into()]));
        let joues = Arc::new(AtomicUsize::new(0));
        let interne = Repete {
            importee: ParameterScanOperator::new(Arc::clone(&etat)),
            fois,
            joues: Arc::clone(&joues),
        };
        let externe = Box::new(Lots(lots.into_iter()));
        let apply = ApplyOperator::new_correlated(externe, Box::new(interne), etat, vec![0]);
        (apply, joues)
    }

    fn lignes(mut op: ApplyOperator) -> Vec<Vec<Option<Value>>> {
        let mut rendues = Vec::new();
        while let Some(lot) = op.next().unwrap() {
            for ligne in lot.selected_indices() {
                let valeur = |c: usize| lot.column(c).and_then(|c| c.get_value(ligne));
                rendues.push((0..lot.num_columns()).map(valeur).collect());
            }
        }
        rendues
    }

    fn colonne(valeurs: &[Value]) -> DataChunk {
        let mut colonne = ValueVector::with_capacity(LogicalType::Any, valeurs.len());
        for valeur in valeurs {
            colonne.push_value(valeur.clone());
        }
        DataChunk::new(vec![colonne])
    }

    /// Des lignes qui se suivent et importent la même valeur jouent le sous-plan une fois, et
    /// rendent ce qu'elles rendraient chacune.
    #[test]
    fn des_lignes_de_meme_valeur_jouent_le_sous_plan_une_fois() {
        let externes = || {
            let un = [1, 1, 1, 2, 1, 1].map(Value::Int64);
            let nul = [Value::Null, Value::Null, Value::Int64(3)];
            vec![colonne(&un), colonne(&nul)]
        };
        for reglage in ["", "optionnel", "exists"] {
            let construire = |memoire: bool| {
                let (op, joues) = apply(externes(), 2);
                let op = match reglage {
                    "optionnel" => op.with_optional(1),
                    "exists" => op.with_exists_mode(true),
                    _ => op,
                };
                (op.with_memoire(memoire), joues)
            };
            let (sans, joues_sans) = construire(false);
            let (avec, joues_avec) = construire(true);
            let attendues = lignes(sans);
            assert!(attendues.len() > 6, "{reglage}");
            assert_eq!(lignes(avec), attendues, "{reglage}");
            assert_eq!(joues_sans.load(Ordering::Relaxed), 9, "{reglage}");
            // 1, 2 et 1, puis NULL et 3 au lot suivant.
            assert_eq!(joues_avec.load(Ordering::Relaxed), 5, "{reglage}");
        }
    }

    /// Le nœud 5 et la relation 5 ne sont pas la même valeur, ni 0,0 et -0,0.
    #[test]
    fn deux_lignes_sont_egales_si_leur_valeur_l_est() {
        let egales = |colonne: ValueVector| colonne.lignes_egales(0, 1);
        let de = |ty: LogicalType, valeurs: [Value; 2]| {
            let mut colonne = ValueVector::with_capacity(ty, 2);
            for valeur in valeurs {
                colonne.push_value(valeur);
            }
            colonne
        };
        for (ty, a, b) in [
            (LogicalType::Bool, Value::Bool(true), Value::Bool(false)),
            (LogicalType::Int64, Value::Int64(1), Value::Int64(2)),
            (
                LogicalType::Float64,
                Value::Float64(0.0),
                Value::Float64(-0.0),
            ),
            (LogicalType::String, Value::from("a"), Value::from("b")),
            (LogicalType::Any, Value::Int64(1), Value::Float64(1.0)),
            (LogicalType::Any, Value::Int64(1), Value::Null),
        ] {
            assert!(!egales(de(ty.clone(), [a.clone(), b])), "{ty:?}");
            assert!(egales(de(ty.clone(), [a.clone(), a])), "{ty:?}");
        }
        assert!(egales(de(LogicalType::Any, [Value::Null, Value::Null])));
        let mut noeuds = ValueVector::with_capacity(LogicalType::Node, 2);
        let mut relations = ValueVector::with_capacity(LogicalType::Edge, 2);
        for id in [5, 5] {
            noeuds.push_node_id(NodeId::new(id));
            relations.push_edge_id(EdgeId::new(id));
        }
        assert!(egales(noeuds) && egales(relations));
    }

    /// Un résultat trop grand n'est pas gardé : le sous-plan se rejoue.
    #[test]
    fn un_grand_resultat_ne_se_garde_pas() {
        let externes = vec![colonne(&[Value::Int64(1), Value::Int64(1)])];
        let (op, joues) = apply(externes, LIGNES_GARDEES + 1);
        assert_eq!(
            lignes(op.with_memoire(true)).len(),
            2 * (LIGNES_GARDEES + 1)
        );
        assert_eq!(joues.load(Ordering::Relaxed), 2);
    }
}
