//! Unwind operator for expanding lists into individual rows.

use std::sync::Arc;

use super::{Operator, OperatorError, OperatorResult};
use crate::execution::chunk::{DataChunk, DataChunkBuilder};
use obrain_common::types::{LogicalType, Value};

/// Nombre de lignes au-delà duquel un lot de sortie est rendu.
const LIGNES_PAR_LOT: usize = 2048;

/// Unwind operator that expands a list column into individual rows.
///
/// For each input row, if the list column contains N elements, this operator
/// produces N output rows, each with one element from the list.
///
/// - **Les lignes retenues, elles seules** (obrain#515). Un filtre ne recopie pas
///   son lot : il y attache une sélection. L'opérateur indexait les lignes par leur
///   position brute, et `… WHERE n.x > 2 UNWIND l AS i` déroulait les PREMIÈRES
///   lignes du lot, gardées ou non.
/// - **La liste reste visible.** `UNWIND ks AS k RETURN size(ks)` lit la liste, et
///   `UNWIND ns AS a UNWIND ns AS b` énumère les paires : sa colonne est recopiée
///   comme les autres (la liste est partagée, pas dupliquée). Une liste calculée
///   pour ce seul opérateur ne sort pas : voir [`Self::sans_la_liste`].
/// - **Par lots.** Une ligne par lot coûtait une allocation de lot par élément.
pub struct UnwindOperator {
    /// Child operator to read from.
    child: Box<dyn Operator>,
    /// Index of the column containing the list to unwind.
    list_col_idx: usize,
    /// Name of the new variable for the unwound elements.
    variable_name: String,
    /// Schema of output columns (inherited from input plus the new column).
    output_schema: Vec<LogicalType>,
    /// Whether to emit a 1-based ORDINALITY column.
    emit_ordinality: bool,
    /// Whether to emit a 0-based OFFSET column.
    emit_offset: bool,
    /// Whether the list column is part of the output.
    garder_la_liste: bool,
    /// Current input chunk being processed, flattened: every row counts.
    current_chunk: Option<DataChunk>,
    /// Current row index within the chunk.
    current_row: usize,
    /// Current index within the list being unwound.
    current_list_idx: usize,
    /// Current list being unwound. Never empty.
    current_list: Option<Elements>,
}

/// Les éléments d'une liste, partagés avec la valeur qui les porte.
enum Elements {
    Valeurs(Arc<[Value]>),
    Vecteur(Arc<[f32]>),
}

impl Elements {
    /// Les éléments de `valeur` ; `None` si elle n'en a pas (NULL, liste vide,
    /// valeur qui n'est pas une liste) : la ligne ne produit alors rien.
    fn de(valeur: Value) -> Option<Self> {
        match valeur {
            Value::List(liste) if !liste.is_empty() => Some(Self::Valeurs(liste)),
            Value::Vector(vecteur) if !vecteur.is_empty() => Some(Self::Vecteur(vecteur)),
            _ => None,
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Valeurs(liste) => liste.len(),
            Self::Vecteur(vecteur) => vecteur.len(),
        }
    }

    fn element(&self, rang: usize) -> Value {
        match self {
            Self::Valeurs(liste) => liste[rang].clone(),
            Self::Vecteur(vecteur) => Value::Float64(f64::from(vecteur[rang])),
        }
    }
}

impl UnwindOperator {
    /// Creates a new unwind operator.
    ///
    /// # Arguments
    /// * `child` - The input operator
    /// * `list_col_idx` - The column index containing the list to unwind
    /// * `variable_name` - The name of the new variable
    /// * `output_schema` - The schema for output (should include the new column type)
    /// * `emit_ordinality` - Whether to emit a 1-based index column
    /// * `emit_offset` - Whether to emit a 0-based index column
    pub fn new(
        child: Box<dyn Operator>,
        list_col_idx: usize,
        variable_name: String,
        output_schema: Vec<LogicalType>,
        emit_ordinality: bool,
        emit_offset: bool,
    ) -> Self {
        Self {
            child,
            list_col_idx,
            variable_name,
            output_schema,
            emit_ordinality,
            emit_offset,
            garder_la_liste: true,
            current_chunk: None,
            current_row: 0,
            current_list_idx: 0,
            current_list: None,
        }
    }

    /// La colonne de la liste ne sort pas : elle a été calculée pour cet opérateur
    /// (`UNWIND labels(n) AS l`) et rien d'autre ne la lit. Le schéma de sortie est
    /// alors celui des autres colonnes, puis l'élément.
    #[must_use]
    pub fn sans_la_liste(mut self) -> Self {
        self.garder_la_liste = false;
        self
    }

    /// Returns the variable name for the unwound elements.
    #[must_use]
    pub fn variable_name(&self) -> &str {
        &self.variable_name
    }

    /// Avance jusqu'à la prochaine liste non vide. `false` : l'entrée est épuisée.
    fn avancer_jusqu_a_une_liste(&mut self) -> Result<bool, OperatorError> {
        if self.current_list.is_some() {
            return Ok(true);
        }
        loop {
            super::verifier_annulation()?;
            let Some(chunk) = &self.current_chunk else {
                let Some(mut chunk) = self.child.next()? else {
                    return Ok(false);
                };
                chunk.flatten();
                self.current_chunk = Some(chunk);
                self.current_row = 0;
                continue;
            };
            let listes = chunk.column(self.list_col_idx);
            while self.current_row < chunk.row_count() {
                self.current_list = listes
                    .and_then(|colonne| colonne.get_value(self.current_row))
                    .and_then(Elements::de);
                if self.current_list.is_some() {
                    self.current_list_idx = 0;
                    return Ok(true);
                }
                self.current_row += 1;
            }
            self.current_chunk = None;
        }
    }

    /// Ajoute à `builder` les éléments suivants de la liste en cours, sans
    /// dépasser `lot` lignes.
    fn derouler(&mut self, builder: &mut DataChunkBuilder, lot: usize) {
        let (Some(chunk), Some(liste)) = (&self.current_chunk, &self.current_list) else {
            return;
        };
        let debut = self.current_list_idx;
        let fin = liste.len().min(debut + (lot - builder.row_count()));

        // The unwound element is at the end of the output schema, minus any
        // ordinality/offset columns. Before it, every input column.
        let extra_cols = usize::from(self.emit_ordinality) + usize::from(self.emit_offset);
        let element_col_idx = self.output_schema.len() - 1 - extra_cols;
        let entrees = chunk
            .columns()
            .iter()
            .enumerate()
            .filter(|(col_idx, _)| self.garder_la_liste || *col_idx != self.list_col_idx);
        for (col_idx, (_, entree)) in (0..element_col_idx).zip(entrees) {
            if let Some(sortie) = builder.column_mut(col_idx) {
                for _ in debut..fin {
                    entree.copy_row_to(self.current_row, sortie);
                }
            }
        }
        if let Some(sortie) = builder.column_mut(element_col_idx) {
            for rang in debut..fin {
                sortie.push_value(liste.element(rang));
            }
        }

        // ORDINALITY (1-based), then OFFSET (0-based), if requested
        let mut next_col = element_col_idx + 1;
        for (demande, depart) in [(self.emit_ordinality, 1), (self.emit_offset, 0)] {
            if !demande {
                continue;
            }
            if let Some(sortie) = builder.column_mut(next_col) {
                for rang in debut..fin {
                    sortie.push_value(Value::Int64((rang + depart) as i64));
                }
            }
            next_col += 1;
        }

        for _ in debut..fin {
            builder.advance_row();
        }
        self.current_list_idx = fin;
        if fin == liste.len() {
            self.current_list = None;
            self.current_row += 1;
        }
    }

    /// Taille du prochain lot. Une seule ligne d'entrée (un sous-plan corrélé,
    /// rejoué pour chaque ligne externe) ne demande que la place de sa liste.
    fn taille_du_lot(&self) -> usize {
        match (&self.current_chunk, &self.current_list) {
            (Some(chunk), Some(liste)) if chunk.row_count() == 1 => {
                (liste.len() - self.current_list_idx).min(LIGNES_PAR_LOT)
            }
            _ => LIGNES_PAR_LOT,
        }
    }
}

impl Operator for UnwindOperator {
    fn next(&mut self) -> OperatorResult {
        if !self.avancer_jusqu_a_une_liste()? {
            return Ok(None);
        }
        let lot = self.taille_du_lot();
        let mut builder = DataChunkBuilder::with_capacity(&self.output_schema, lot);
        loop {
            self.derouler(&mut builder, lot);
            if builder.row_count() >= lot || !self.avancer_jusqu_a_une_liste()? {
                return Ok(Some(builder.finish()));
            }
        }
    }

    fn reset(&mut self) {
        self.child.reset();
        self.current_chunk = None;
        self.current_row = 0;
        self.current_list_idx = 0;
        self.current_list = None;
    }

    fn name(&self) -> &'static str {
        "Unwind"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::SelectionVector;

    struct MockOperator {
        chunks: Vec<DataChunk>,
        position: usize,
    }

    impl Operator for MockOperator {
        fn next(&mut self) -> OperatorResult {
            let chunk = self.chunks.get(self.position).cloned();
            self.position += 1;
            Ok(chunk)
        }

        fn reset(&mut self) {
            self.position = 0;
        }

        fn name(&self) -> &'static str {
            "MockOperator"
        }
    }

    fn liste(valeurs: &[i64]) -> Value {
        Value::List(valeurs.iter().map(|&v| Value::Int64(v)).collect())
    }

    fn entiers(valeurs: &[i64]) -> Vec<Value> {
        valeurs.iter().map(|&v| Value::Int64(v)).collect()
    }

    /// Un lot dont chaque argument est une ligne.
    fn lot(lignes: &[Vec<Value>]) -> DataChunk {
        let schema = vec![LogicalType::Any; lignes[0].len()];
        let mut builder = DataChunkBuilder::new(&schema);
        for ligne in lignes {
            for (i, valeur) in ligne.iter().enumerate() {
                builder.column_mut(i).unwrap().push_value(valeur.clone());
            }
            builder.advance_row();
        }
        builder.finish()
    }

    /// L'opérateur sur `chunks`, qui déroule la colonne `list_col_idx` dans une
    /// colonne ajoutée à la fin (avant le rang et le décalage demandés).
    fn operateur(
        chunks: Vec<DataChunk>,
        list_col_idx: usize,
        ordinality: bool,
        offset: bool,
    ) -> UnwindOperator {
        let largeur = chunks.first().map_or(1, DataChunk::column_count);
        let schema =
            vec![LogicalType::Any; largeur + 1 + usize::from(ordinality) + usize::from(offset)];
        UnwindOperator::new(
            Box::new(MockOperator {
                chunks,
                position: 0,
            }),
            list_col_idx,
            "x".to_string(),
            schema,
            ordinality,
            offset,
        )
    }

    /// Toutes les lignes rendues, et la taille de chaque lot.
    fn tirer(unwind: &mut UnwindOperator) -> (Vec<Vec<Value>>, Vec<usize>) {
        let (mut lignes, mut lots) = (Vec::new(), Vec::new());
        while let Some(chunk) = unwind.next().unwrap() {
            lots.push(chunk.row_count());
            for ligne in chunk.selected_indices() {
                lignes.push(
                    (0..chunk.column_count())
                        .map(|c| chunk.column(c).unwrap().get_value(ligne).unwrap())
                        .collect(),
                );
            }
        }
        (lignes, lots)
    }

    /// La dernière colonne seule : l'élément déroulé.
    fn elements(lignes: &[Vec<Value>]) -> Vec<Value> {
        lignes.iter().map(|l| l.last().unwrap().clone()).collect()
    }

    #[test]
    fn test_unwind_basic() {
        let mut unwind = operateur(vec![lot(&[vec![liste(&[1, 2, 3])]])], 0, false, false);
        let (lignes, lots) = tirer(&mut unwind);
        assert_eq!(elements(&lignes), entiers(&[1, 2, 3]));
        assert_eq!(lots, vec![3], "un lot, pas un par élément");
    }

    #[test]
    fn la_liste_et_les_autres_colonnes_restent_visibles() {
        let chunk = lot(&[
            vec![Value::String("a".into()), liste(&[1, 2]), Value::Int64(7)],
            vec![Value::String("b".into()), liste(&[3]), Value::Int64(8)],
        ]);
        let (lignes, _) = tirer(&mut operateur(vec![chunk], 1, false, false));
        assert_eq!(
            lignes,
            vec![
                vec![
                    Value::String("a".into()),
                    liste(&[1, 2]),
                    Value::Int64(7),
                    Value::Int64(1)
                ],
                vec![
                    Value::String("a".into()),
                    liste(&[1, 2]),
                    Value::Int64(7),
                    Value::Int64(2)
                ],
                vec![
                    Value::String("b".into()),
                    liste(&[3]),
                    Value::Int64(8),
                    Value::Int64(3)
                ],
            ]
        );
    }

    /// Une liste calculée pour l'opérateur ne sort pas, où qu'elle soit.
    #[test]
    fn sans_la_liste_les_autres_colonnes_se_suivent() {
        let chunk = lot(&[vec![
            Value::String("a".into()),
            liste(&[1, 2]),
            Value::Int64(7),
        ]]);
        let mut unwind = UnwindOperator::new(
            Box::new(MockOperator {
                chunks: vec![chunk],
                position: 0,
            }),
            1,
            "x".to_string(),
            vec![LogicalType::Any; 3],
            false,
            false,
        )
        .sans_la_liste();
        let ligne = |x| vec![Value::String("a".into()), Value::Int64(7), Value::Int64(x)];
        assert_eq!(tirer(&mut unwind).0, vec![ligne(1), ligne(2)]);
    }

    /// Un filtre attache une sélection à son lot : seules les lignes 1 et 3 comptent.
    #[test]
    fn seules_les_lignes_retenues_sont_deroulees() {
        let mut filtre = lot(&[
            vec![Value::Int64(0), liste(&[1])],
            vec![Value::Int64(1), liste(&[10, 11])],
            vec![Value::Int64(2), liste(&[20])],
            vec![Value::Int64(3), liste(&[30])],
        ]);
        let mut selection = SelectionVector::new_empty();
        selection.push(1);
        selection.push(3);
        filtre.set_selection(selection);
        let suivant = lot(&[vec![Value::Int64(4), liste(&[40])]]);

        let (lignes, _) = tirer(&mut operateur(vec![filtre, suivant], 1, false, false));
        let vues: Vec<(Value, Value)> = lignes
            .iter()
            .map(|l| (l[0].clone(), l[2].clone()))
            .collect();
        assert_eq!(
            vues,
            vec![
                (Value::Int64(1), Value::Int64(10)),
                (Value::Int64(1), Value::Int64(11)),
                (Value::Int64(3), Value::Int64(30)),
                (Value::Int64(4), Value::Int64(40)),
            ]
        );
    }

    #[test]
    fn test_unwind_multiple_rows() {
        let chunk = lot(&[vec![liste(&[10, 20])], vec![liste(&[30])]]);
        let (lignes, _) = tirer(&mut operateur(vec![chunk], 0, false, false));
        assert_eq!(elements(&lignes), entiers(&[10, 20, 30]));
    }

    /// Liste vide, NULL, valeur qui n'est pas une liste : la ligne ne donne rien, et
    /// les suivantes sortent.
    #[test]
    fn test_unwind_empty_list() {
        let chunk = lot(&[
            vec![liste(&[])],
            vec![Value::Null],
            vec![Value::Int64(5)],
            vec![Value::Vector(Vec::new().into())],
            vec![liste(&[6])],
            vec![liste(&[])],
        ]);
        let (lignes, _) = tirer(&mut operateur(vec![chunk], 0, false, false));
        assert_eq!(elements(&lignes), entiers(&[6]));

        let (lignes, lots) = tirer(&mut operateur(
            vec![lot(&[vec![liste(&[])]])],
            0,
            false,
            false,
        ));
        assert_eq!((lignes.len(), lots.len()), (0, 0));
    }

    #[test]
    fn test_unwind_empty_input() {
        let mut unwind = operateur(vec![], 0, false, false);
        assert!(unwind.next().unwrap().is_none());
    }

    #[test]
    fn un_vecteur_se_deroule_en_flottants() {
        let chunk = lot(&[vec![Value::Vector(vec![0.5_f32, 2.0].into())]]);
        let (lignes, _) = tirer(&mut operateur(vec![chunk], 0, false, false));
        assert_eq!(
            elements(&lignes),
            vec![Value::Float64(0.5), Value::Float64(2.0)]
        );
    }

    /// Au-delà d'un lot, l'opérateur reprend où il s'est arrêté, au milieu d'une liste
    /// comme entre deux ; le rang et le décalage suivent.
    #[test]
    fn une_longue_liste_sort_en_plusieurs_lots() {
        let n = LIGNES_PAR_LOT as i64;
        let longue: Vec<i64> = (0..2 * n + 5).collect();
        // Une seule ligne d'entrée.
        let mut seule = operateur(vec![lot(&[vec![liste(&longue)]])], 0, true, true);
        let (lignes, lots) = tirer(&mut seule);
        assert_eq!(lots, vec![LIGNES_PAR_LOT, LIGNES_PAR_LOT, 5]);
        for (rang, ligne) in lignes.iter().enumerate() {
            let rang = rang as i64;
            assert_eq!(
                ligne[1..],
                entiers(&[rang, rang + 1, rang]),
                "élément, rang (depuis 1), décalage (depuis 0)"
            );
        }
        // Deux lignes : la seconde commence dans le lot où finit la première.
        let deux = lot(&[vec![liste(&longue)], vec![liste(&[-1, -2])]]);
        let (lignes, lots) = tirer(&mut operateur(vec![deux], 0, false, false));
        assert_eq!(lots, vec![LIGNES_PAR_LOT, LIGNES_PAR_LOT, 7]);
        assert_eq!(
            elements(&lignes[lignes.len() - 3..]),
            entiers(&[2 * n + 4, -1, -2])
        );
    }

    #[test]
    fn test_unwind_with_ordinality() {
        let chunk = lot(&[vec![liste(&[10, 20, 30])], vec![liste(&[40])]]);
        let (lignes, _) = tirer(&mut operateur(vec![chunk], 0, true, false));
        // ORDINALITY is 1-based, and starts again with each list.
        assert_eq!(elements(&lignes), entiers(&[1, 2, 3, 1]));
    }

    #[test]
    fn test_unwind_with_offset() {
        let chunk = lot(&[vec![liste(&[10, 20, 30])], vec![liste(&[40])]]);
        let (lignes, _) = tirer(&mut operateur(vec![chunk], 0, false, true));
        // OFFSET is 0-based.
        assert_eq!(elements(&lignes), entiers(&[0, 1, 2, 0]));
    }

    /// Un sous-plan corrélé est rejoué : `reset` repart du début, même au milieu
    /// d'une liste.
    #[test]
    fn reset_repart_du_debut() {
        let longue: Vec<i64> = (0..3000).collect();
        let mut unwind = operateur(vec![lot(&[vec![liste(&longue)]])], 0, false, false);
        assert!(unwind.next().unwrap().is_some());
        unwind.reset();
        let (lignes, _) = tirer(&mut unwind);
        assert_eq!(elements(&lignes), entiers(&longue));
    }

    #[test]
    fn test_unwind_names() {
        let unwind = operateur(vec![], 0, false, false);
        assert_eq!(unwind.variable_name(), "x");
        assert_eq!(unwind.name(), "Unwind");
    }
}
