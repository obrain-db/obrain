//! Join, union, and distinct planning.

use obrain_core::execution::operators::ParameterState;

use super::genres::Noms;
use super::{
    ApplyOp, ApplyOperator, Arc, DistinctOp, Error, ExceptOp, HashJoinOperator, IntersectOp,
    JoinOp, JoinType, LeapfrogJoinOperator, LogicalExpression, LogicalOperator, MultiWayJoinOp,
    Operator, OtherwiseOp, PhysicalJoinType, Result, UnionOp, common,
};
use crate::query::Optimizer;
use crate::query::translators::sous_requetes::variables_importees;

/// Un sous-plan corrélé : lui, ses colonnes, l'état où l'`Apply` dépose les valeurs qu'il
/// importe, et le rang de celles-ci dans la ligne externe.
pub(super) type SousPlanCorrele = (
    Box<dyn Operator>,
    Vec<String>,
    Arc<ParameterState>,
    Vec<usize>,
);

impl super::Planner {
    /// ── CONTRÔLE DE L'EXPLOSION DES LIENS ────────────────────────────────
    ///
    /// Deux formes produisent un PRODUIT dont la taille est celle des deux côtés
    /// multipliés, et l'engin les exécute en boucle imbriquée :
    ///
    /// ```text
    /// NodeScan (c:*)          ← un scan complet POUR CHAQUE ligne d'en dessous
    ///   Expand (a)->(b)          (`plan_node_scan` en fait un
    ///     NodeScan (a:*)          NestedLoopJoin … PhysicalJoinType::Cross)
    ///
    /// Join (sans condition)   ← appariement sans clé
    /// ```
    ///
    /// Mesuré le 2026-09-12 sur `runtime-dev` : `MATCH (a)-[r]->(b), (c) WHERE
    /// id(b) IN [3] RETURN count(c)` = 1 251 348 arêtes × 406 335 nœuds ≈ 5·10¹¹
    /// paires — et le serveur **mourait**, sans message et sans panique (OOM).
    /// L'engin possède un budget mémoire (`config.memory_limit`, `spill_path`)
    /// mais AUCUN opérateur d'exécution ne le consulte : il ne pouvait donc rien
    /// refuser.
    ///
    /// Le contrôle est posé au passage unique de la planification (`plan_operator`),
    /// pour que l'erreur soit EXPLICABLE — elle dit quoi écrire à la place — au
    /// lieu d'être fatale. La taille est une BORNE INFÉRIEURE tirée des compteurs
    /// du store : on ne refuse que ce qui est prouvé énorme, jamais ce qui est
    /// modeste.
    pub(super) fn garde_explosion(&self, op: &LogicalOperator) -> Result<()> {
        let (gauche, droite, forme) = match op {
            LogicalOperator::NodeScan(scan) => {
                let Some(inner) = scan.input.as_ref() else {
                    return Ok(());
                };
                (
                    self.borne_inferieure(inner),
                    self.lignes_du_scan(scan.label.as_deref()),
                    "scan imbriqué (produit cartésien)",
                )
            }
            LogicalOperator::Join(join) if join.conditions.is_empty() => (
                self.borne_inferieure(&join.left),
                self.borne_inferieure(&join.right),
                "jointure sans condition",
            ),
            // `OPTIONAL MATCH p = shortestPath((a)-[*]-(x:X))` : un chemin est cherché vers
            // CHAQUE `x`, à chaque ligne de gauche.
            LogicalOperator::LeftJoin(joint) => {
                let Some(bouts) = variables_importees(&joint.right)
                    .and_then(|importees| self.bouts_a_chercher(&joint.right, importees))
                else {
                    return Ok(());
                };
                (
                    self.borne_inferieure(&joint.left),
                    bouts,
                    "plus court chemin vers un bout que la ligne ne lie pas",
                )
            }
            _ => return Ok(()),
        };
        Self::refuser_si_explosion(gauche, droite, forme)
    }

    /// Le nombre de nœuds vers lesquels `op` cherche un plus court chemin à chaque ligne,
    /// quand un de ses bouts n'est pas dans la ligne, qui apporte `importees`.
    fn bouts_a_chercher(&self, op: &LogicalOperator, importees: &[String]) -> Option<u128> {
        let LogicalOperator::ShortestPath(chemin) = op else {
            return (op.children().into_iter())
                .find_map(|entree| self.bouts_a_chercher(entree, importees));
        };
        let mut entree = chemin.input.as_ref();
        loop {
            match entree {
                LogicalOperator::NodeScan(scan) if !importees.contains(&scan.variable) => {
                    return Some(self.lignes_du_scan(scan.label.as_deref()));
                }
                LogicalOperator::NodeScan(scan) => entree = scan.input.as_deref()?,
                LogicalOperator::Filter(filtre) => entree = &filtre.input,
                _ => return None,
            }
        }
    }

    /// Le nombre de nœuds que lit un scan, d'après les compteurs du store.
    ///
    /// Un magasin restreint à un principal les compte à chaque demande : chaque compte n'est
    /// demandé qu'une fois par plan.
    pub(super) fn lignes_du_scan(&self, label: Option<&str>) -> u128 {
        let cle = label.map(str::to_string);
        *(self.noeuds_par_label.borrow_mut().entry(cle)).or_insert_with(|| {
            let n = self.store.node_count_hint(label);
            (n as u128).max(1)
        })
    }

    /// Refuse un produit de `gauche` × `droite` paires au-delà du plafond.
    ///
    /// Partagé par `garde_explosion` (passage par `plan_operator`) et par le
    /// chemin de `try_plan_filter_with_property_index`, qui planifie lui-même
    /// son scan imbriqué sans repasser par `plan_operator` (#482, cas M4 : un
    /// vrai produit caché derrière un `Filter` échappait au garde).
    pub(super) fn refuser_si_explosion(gauche: u128, droite: u128, forme: &str) -> Result<()> {
        let plafond = Self::plafond_produit();
        if gauche.saturating_mul(droite) <= plafond {
            return Ok(());
        }
        Err(common::refus_du_produit(forme, gauche, droite, plafond))
    }

    /// Plafond du nombre de paires qu'une jointure SANS condition peut produire.
    ///
    /// Un milliard de paires ne tient dans aucune mémoire de cette machine : le
    /// garde vise l'explosion, pas les jointures modestes. `OBRAIN_MAX_PRODUIT`
    /// permet de le régler (`0` = garde levé), sans recompilation.
    pub(super) fn plafond_produit() -> u128 {
        match std::env::var("OBRAIN_MAX_PRODUIT")
            .ok()
            .and_then(|v| v.trim().parse::<u128>().ok())
        {
            Some(0) => u128::MAX,
            Some(v) => v,
            None => 1_000_000_000,
        }
    }

    /// Borne INFÉRIEURE du nombre de lignes que produira un opérateur, d'après
    /// les seuls compteurs du store — O(1), aucun parcours.
    ///
    /// On ne devine jamais : chaque chiffre vient du store. Ce qui n'est pas
    /// prouvable vaut **1**, et une borne basse ne fait que rendre le garde plus
    /// permissif — elle ne peut pas faire refuser une requête modeste.
    pub(super) fn borne_inferieure(&self, op: &LogicalOperator) -> u128 {
        match op {
            LogicalOperator::NodeScan(scan) => {
                if let Some(inner) = &scan.input {
                    return self.borne_inferieure(inner);
                }
                self.lignes_du_scan(scan.label.as_deref())
            }
            // Un parcours depuis un scan NON borné traverse toutes les arêtes du
            // store : le compteur d'arêtes est donc une borne inférieure EXACTE
            // des paires produites. À deux sauts et plus, le second saut peut
            // être vide et la borne ne tient plus : on n'affirme rien.
            LogicalOperator::Expand(expand) => match expand.input.as_ref() {
                LogicalOperator::NodeScan(scan) if scan.label.is_none() && scan.input.is_none() => {
                    (self.store.edge_count_hint(None).unwrap_or(0) as u128).max(1)
                }
                _ => 1,
            },
            // Un `Filter` dont `try_plan_filter_with_property_index` vient de
            // matérialiser la liste EXACTE (aucun prédicat résiduel) : son
            // nombre de lignes est connu, pas estimé (#482, cas M4).
            LogicalOperator::Filter(filter) => self.cardinalite_exacte_de(filter).unwrap_or(1),
            _ => 1,
        }
    }

    /// Combien de fois se joue ce qui se joue pour chaque ligne d'`entree`, à peu près. Une fois,
    /// si le plan n'en montre rien.
    pub(super) fn lignes_a_jouer(&self, entree: &LogicalOperator) -> u128 {
        (super::optionnel_correle::lignes_d_ancrage(entree))
            // Une liste dont la longueur ne se lit pas.
            .filter(|lignes| *lignes < u128::MAX)
            .or_else(|| self.lignes_attendues(entree))
            .unwrap_or(1)
            .max(1)
    }

    /// Combien de lignes attendre de `op`, d'après les mêmes compteurs : ce qu'il lit au plus,
    /// puis le degré moyen de chaque saut. `None` : on ne sait pas.
    pub(super) fn lignes_attendues(&self, op: &LogicalOperator) -> Option<u128> {
        match op {
            LogicalOperator::NodeScan(scan) => match scan.input.as_deref() {
                None => Some(match self.restriction_scan.borrow().as_ref() {
                    Some((variable, noeuds)) if *variable == scan.variable => {
                        (noeuds.len() as u128).max(1)
                    }
                    _ => self.lignes_du_scan(scan.label.as_deref()),
                }),
                Some(entree) if super::optionnel_correle::donne(entree, &scan.variable) => {
                    self.lignes_attendues(entree)
                }
                Some(_) => None,
            },
            LogicalOperator::Expand(saut) if saut.une_seule_relation() => {
                let depuis = super::ancrage::etiquette_sure(&saut.input, &saut.from_variable);
                let degre = self.degre_moyen(depuis.as_deref(), saut.direction, &saut.edge_types);
                Some((self.lignes_attendues(&saut.input)?).saturating_mul(degre))
            }
            LogicalOperator::Filter(filtre) => self.lignes_attendues(&filtre.input),
            LogicalOperator::Project(projet) => self.lignes_attendues(&projet.input),
            LogicalOperator::Sort(tri) => self.lignes_attendues(&tri.input),
            LogicalOperator::Distinct(distinct) => self.lignes_attendues(&distinct.input),
            LogicalOperator::Limit(limite) => self.lignes_attendues(&limite.input),
            LogicalOperator::Skip(saut) => self.lignes_attendues(&saut.input),
            LogicalOperator::Aggregate(agregat) if agregat.group_by.is_empty() => Some(1),
            LogicalOperator::Aggregate(agregat) => self.lignes_attendues(&agregat.input),
            // Une ligne de gauche sans correspondance sort une fois.
            LogicalOperator::LeftJoin(jointure) => {
                let parmi = self.optionnelles_attendues(&jointure.left, &jointure.right)?;
                Some((self.lignes_attendues(&jointure.left)?).saturating_mul(parmi.max(1)))
            }
            _ => None,
        }
    }

    /// Combien de correspondances attendre de `droite`, une relation qui part d'un nœud de
    /// `gauche` ou qui y arrive, pour une ligne.
    fn optionnelles_attendues(
        &self,
        gauche: &LogicalOperator,
        droite: &LogicalOperator,
    ) -> Option<u128> {
        match droite {
            LogicalOperator::Filter(filtre) => self.optionnelles_attendues(gauche, &filtre.input),
            LogicalOperator::Expand(saut)
                if saut.une_seule_relation()
                    && matches!(&*saut.input, LogicalOperator::NodeScan(s) if s.input.is_none()) =>
            {
                let (bout, sens) = if super::optionnel_correle::donne(gauche, &saut.from_variable) {
                    (&saut.from_variable, saut.direction)
                } else if super::optionnel_correle::donne(gauche, &saut.to_variable) {
                    let inverse = super::optionnel_correle::sens_inverse(saut.direction);
                    (&saut.to_variable, inverse)
                } else {
                    return None;
                };
                let etiquette = super::ancrage::etiquette_sure(gauche, bout);
                Some(self.degre_moyen(etiquette.as_deref(), sens, &saut.edge_types))
            }
            _ => None,
        }
    }

    /// Nombre de lignes EXACT d'un `Filter` déjà planifié par
    /// `try_plan_filter_with_property_index`, si c'est bien CE `Filter` (même
    /// adresse) qui l'a posé. Toute autre forme rend `None` : on n'affirme rien.
    pub(super) fn cardinalite_exacte_de(&self, filter: &super::FilterOp) -> Option<u128> {
        match self.cardinalite_exacte.get() {
            Some((adresse, lignes)) if adresse == std::ptr::from_ref(filter) as usize => {
                Some(lignes)
            }
            _ => None,
        }
    }

    /// Plans a JOIN operator.
    ///
    /// When join conditions reference shared variables, deduplicates the output
    /// columns by projecting out the right-side copies (whose values are equal
    /// to the left-side copies due to the join condition).
    pub(super) fn plan_join(&self, join: &JoinOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (left_op, left_columns) = self.plan_operator(&join.left)?;
        let (right_op, right_columns) = self.planifier_branche_conditionnelle(&join.right)?;
        // Le côté droit est construit avant que le gauche ne soit tiré : s'il lit ce que le
        // gauche écrit, le gauche va d'abord au bout, et le droit l'attend (#522).
        let (left_op, right_op) =
            self.gauche_avant_droite(&join.left, &join.right, left_op, right_op);

        // Full column list before deduplication (HashJoin produces all columns)
        let mut all_columns = left_columns.clone();
        all_columns.extend(right_columns.clone());

        // Convert join type
        let physical_join_type = match join.join_type {
            JoinType::Inner => PhysicalJoinType::Inner,
            JoinType::Left => PhysicalJoinType::Left,
            JoinType::Right => PhysicalJoinType::Right,
            JoinType::Full => PhysicalJoinType::Full,
            JoinType::Cross => PhysicalJoinType::Cross,
            JoinType::Semi => PhysicalJoinType::Semi,
            JoinType::Anti => PhysicalJoinType::Anti,
        };

        // Build key columns from join conditions
        let (probe_keys, build_keys): (Vec<usize>, Vec<usize>) = if join.conditions.is_empty() {
            // Cross join - no keys
            (vec![], vec![])
        } else {
            join.conditions
                .iter()
                .filter_map(|cond| {
                    // Try to extract column indices from expressions
                    let left_idx = self.expression_to_column(&cond.left, &left_columns).ok()?;
                    let right_idx = self
                        .expression_to_column(&cond.right, &right_columns)
                        .ok()?;
                    Some((left_idx, right_idx))
                })
                .unzip()
        };

        let output_schema = self.derive_schema_from_columns(&all_columns);

        let operator: Box<dyn Operator> = Box::new(HashJoinOperator::new(
            left_op,
            right_op,
            probe_keys,
            build_keys,
            physical_join_type,
            output_schema,
        ));

        Ok((operator, all_columns))
    }

    /// Plans a multi-way leapfrog join (WCOJ) operator.
    ///
    /// Materializes each input into a sorted trie and uses `LeapfrogJoinOperator`
    /// for worst-case optimal intersection.
    pub(super) fn plan_multi_way_join(
        &self,
        mwj: &MultiWayJoinOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // Plan each input, collecting operators and their column lists
        let mut input_ops: Vec<Box<dyn Operator>> = Vec::with_capacity(mwj.inputs.len());
        let mut input_columns: Vec<Vec<String>> = Vec::with_capacity(mwj.inputs.len());

        for input in &mwj.inputs {
            let (op, cols) = self.planifier_branche_conditionnelle(input)?;
            input_ops.push(op);
            input_columns.push(cols);
        }

        // For each input, find the column indices of the shared variables (join keys)
        let mut join_key_indices: Vec<Vec<usize>> = Vec::with_capacity(mwj.inputs.len());
        for cols in &input_columns {
            let mut key_indices = Vec::new();
            for shared_var in &mwj.shared_variables {
                if let Some(idx) = cols.iter().position(|c| c == shared_var) {
                    key_indices.push(idx);
                }
            }
            join_key_indices.push(key_indices);
        }

        // Build combined output columns: shared variables first (deduplicated),
        // then remaining columns from each input
        let mut output_columns: Vec<String> = mwj.shared_variables.clone();
        let mut output_column_mapping: Vec<(usize, usize)> = Vec::new();

        // Map shared variables from the first input that has them
        for shared_var in &mwj.shared_variables {
            let mut found = false;
            for (input_idx, cols) in input_columns.iter().enumerate() {
                if let Some(col_idx) = cols.iter().position(|c| c == shared_var) {
                    output_column_mapping.push((input_idx, col_idx));
                    found = true;
                    break;
                }
            }
            if !found {
                return Err(Error::Internal(format!(
                    "Shared variable '{}' not found in any input",
                    shared_var
                )));
            }
        }

        // Add non-shared columns from each input
        for (input_idx, cols) in input_columns.iter().enumerate() {
            for (col_idx, col_name) in cols.iter().enumerate() {
                if !mwj.shared_variables.contains(col_name) {
                    output_columns.push(col_name.clone());
                    output_column_mapping.push((input_idx, col_idx));
                }
            }
        }

        let output_schema = self.derive_schema_from_columns(&output_columns);

        let operator: Box<dyn Operator> = Box::new(LeapfrogJoinOperator::new(
            input_ops,
            join_key_indices,
            output_schema,
            output_column_mapping,
        ));

        Ok((operator, output_columns))
    }

    /// Extracts a column index from an expression.
    pub(super) fn expression_to_column(
        &self,
        expr: &LogicalExpression,
        columns: &[String],
    ) -> Result<usize> {
        match expr {
            LogicalExpression::Variable(name) => columns
                .iter()
                .position(|c| c == name)
                .ok_or_else(|| Error::Internal(format!("Variable '{}' not found", name))),
            _ => Err(Error::Internal(
                "Only variables supported in join conditions".to_string(),
            )),
        }
    }

    /// Plans a UNION operator.
    ///
    /// Validates that all branches produce the same number of columns with
    /// compatible names. The output schema is derived from the first branch.
    pub(super) fn plan_union(&self, union: &UnionOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let mut inputs = Vec::with_capacity(union.inputs.len());
        let mut columns = Vec::new();

        for (i, input) in union.inputs.iter().enumerate() {
            let (op, cols) = self.planifier_branche_conditionnelle(input)?;
            if i == 0 {
                columns = cols;
            } else if cols.len() != columns.len() {
                return Err(Error::Query(obrain_common::utils::error::QueryError::new(
                    obrain_common::utils::error::QueryErrorKind::Semantic,
                    format!(
                        "UNION branches must return the same number of columns (left: {}, right: {})",
                        columns.len(),
                        cols.len()
                    ),
                )));
            }
            inputs.push(op);
        }

        let schema = self.derive_schema_from_columns(&columns);
        common::build_union(inputs, columns, schema)
    }

    /// Plans a DISTINCT operator.
    pub(super) fn plan_distinct(
        &self,
        distinct: &DistinctOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (input_op, columns) = self.plan_operator(&distinct.input)?;
        let schema = self.derive_schema_from_columns(&columns);
        Ok(common::build_distinct(
            input_op,
            columns,
            distinct.columns.as_deref(),
            schema,
        ))
    }

    /// Plans an EXCEPT operator.
    pub(super) fn plan_except(
        &self,
        except: &ExceptOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (left_op, columns) = self.plan_operator(&except.left)?;
        let (right_op, _) = self.planifier_branche_conditionnelle(&except.right)?;
        let schema = self.derive_schema_from_columns(&columns);
        Ok(common::build_except(
            left_op, right_op, columns, except.all, schema,
        ))
    }

    /// Plans an INTERSECT operator.
    pub(super) fn plan_intersect(
        &self,
        intersect: &IntersectOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (left_op, columns) = self.plan_operator(&intersect.left)?;
        let (right_op, _) = self.planifier_branche_conditionnelle(&intersect.right)?;
        let schema = self.derive_schema_from_columns(&columns);
        Ok(common::build_intersect(
            left_op,
            right_op,
            columns,
            intersect.all,
            schema,
        ))
    }

    /// Plans an OTHERWISE operator.
    pub(super) fn plan_otherwise(
        &self,
        otherwise: &OtherwiseOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (left_op, columns) = self.plan_operator(&otherwise.left)?;
        let (right_op, _) = self.planifier_branche_conditionnelle(&otherwise.right)?;
        Ok(common::build_otherwise(left_op, right_op, columns))
    }

    /// Planifie un sous-plan joué pour chaque ligne externe, dont il importe `importees`.
    ///
    /// `colonnes` et `dehors` : les colonnes de cette ligne, et ce que ses noms désignent.
    /// Rend le sous-plan, ses colonnes, l'état où l'`Apply` déposera les valeurs, et leur
    /// rang dans la ligne externe.
    pub(super) fn plan_sous_plan_correle(
        &self,
        sous_plan: &LogicalOperator,
        importees: &[String],
        entree: &LogicalOperator,
        colonnes: &[String],
        dehors: &Noms,
    ) -> Result<SousPlanCorrele> {
        let (importees, rangs) = Self::colonnes_importees(importees, colonnes)?;
        let etat = Arc::new(ParameterState::new(importees));
        // Ce qui l'entoure est rendu ensuite : un sous-plan peut en contenir un autre.
        let etat_dessus = self.correlated_param_state.replace(Some(Arc::clone(&etat)));
        let genres_dessus = self.genres_importes.replace(dehors.clone());
        let rejeux_dessus = self.rejeux.get();
        (self.rejeux).set(rejeux_dessus.saturating_mul(self.lignes_a_jouer(entree)));
        let planifie = self.planifier_sous_plan_correle(sous_plan);
        self.rejeux.set(rejeux_dessus);
        *self.genres_importes.borrow_mut() = genres_dessus;
        *self.correlated_param_state.borrow_mut() = etat_dessus;
        let (op, colonnes) = planifie?;
        Ok((op, colonnes, etat, rangs))
    }

    /// Les colonnes de la ligne externe, `dehors`, qu'un sous-plan importe avec les variables
    /// `importees`, et leur rang. Un chemin nommé n'a pas de colonne à son nom : il vient
    /// avec celles qui le portent (`_path_length_p`, `_path_nodes_p`, `_path_edges_p`).
    ///
    /// # Errors
    ///
    /// Une variable n'a aucune colonne. La première la remplaçait : le sous-plan lisait
    /// autre chose, sans erreur (obrain#525).
    pub(super) fn colonnes_importees(
        importees: &[String],
        dehors: &[String],
    ) -> Result<(Vec<String>, Vec<usize>)> {
        let mut colonnes = Vec::with_capacity(importees.len());
        let mut rangs = Vec::with_capacity(importees.len());
        for variable in importees {
            let avant = rangs.len();
            for (rang, colonne) in dehors.iter().enumerate() {
                let la_porte = colonne == variable
                    || (colonne.strip_prefix("_path_"))
                        .and_then(|reste| reste.split_once('_'))
                        .is_some_and(|(_, chemin)| chemin == variable);
                if la_porte && !colonnes.contains(colonne) {
                    colonnes.push(colonne.clone());
                    rangs.push(rang);
                }
            }
            if rangs.len() == avant && !colonnes.contains(variable) {
                return Err(Error::Internal(format!(
                    "la ligne externe n'a pas la variable '{variable}', qu'une sous-requête \
                     importe"
                )));
            }
        }
        Ok((colonnes, rangs))
    }

    /// Rejoué pour les mêmes valeurs, `plan` rend-il les mêmes lignes ? Oui s'il ne fait que lire,
    /// et si rien n'y est tiré au sort : ce qu'il calcule est alors sur la liste des expressions
    /// qu'un filtre peut déplacer.
    pub(super) fn se_rejoue(plan: &LogicalOperator) -> bool {
        let sur = match plan {
            LogicalOperator::ParameterScan(_)
            | LogicalOperator::NodeScan(_)
            | LogicalOperator::Expand(_)
            | LogicalOperator::Join(_)
            | LogicalOperator::Limit(_)
            | LogicalOperator::Distinct(_) => true,
            LogicalOperator::Filter(filtre) => Optimizer::conjoint_deplacable(&filtre.predicate),
            LogicalOperator::Return(retour) => {
                (retour.items.iter()).all(|item| Optimizer::conjoint_deplacable(&item.expression))
            }
            LogicalOperator::Project(projet) => (projet.projections.iter())
                .all(|colonne| Optimizer::conjoint_deplacable(&colonne.expression)),
            _ => false,
        };
        sur && plan.children().into_iter().all(Self::se_rejoue)
    }

    /// Les colonnes que rend le sous-plan d'un `Apply` sont des valeurs, quand son `RETURN` est
    /// le résultat de la requête : il a rendu chaque nœud comme la carte de ses propriétés. Sous
    /// une clause, il a gardé ses nœuds et noté lui-même ce que désigne chaque colonne (#582).
    fn noter_les_colonnes_d_un_sous_plan(&self, colonnes: &[String]) {
        if self.sous_une_clause.get() {
            return;
        }
        for colonne in colonnes {
            self.scalar_columns.borrow_mut().insert(colonne.clone());
        }
    }

    /// Plans an APPLY (lateral join) operator.
    ///
    /// When `shared_variables` is non-empty, creates a correlated Apply that
    /// injects outer row values into the inner plan via [`ParameterState`].
    pub(super) fn plan_apply(&self, apply: &ApplyOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (outer_op, outer_columns) = self.plan_operator(&apply.input)?;

        // Dans le sous-plan, un nom importé désigne ce qu'il désigne dehors.
        let dehors = self.genres_visibles(&apply.input);

        if apply.shared_variables.is_empty() {
            // Uncorrelated Apply
            let avant = self.genres_importes.replace(dehors);
            let planifie = self.planifier_sous_plan_correle(&apply.subplan);
            *self.genres_importes.borrow_mut() = avant;
            let (inner_op, inner_columns) = planifie?;
            // Inner subquery RETURN materializes values (PropertyAccess, NodeResolve,
            // aggregates, etc.), so all its output columns are scalar.
            self.noter_les_colonnes_d_un_sous_plan(&inner_columns);
            let inner_col_count = inner_columns.len();
            let mut columns = outer_columns;
            columns.extend(inner_columns);
            let mut op = ApplyOperator::new(outer_op, inner_op);
            if apply.optional {
                op = op.with_optional(inner_col_count);
            }
            return Ok((Box::new(op), columns));
        }

        // Expand wildcard: WITH * imports all outer-scope variables
        let shared_vars = if apply.shared_variables.len() == 1 && apply.shared_variables[0] == "*" {
            outer_columns.clone()
        } else {
            apply.shared_variables.clone()
        };

        let (inner_op, inner_columns, param_state, param_col_indices) = self
            .plan_sous_plan_correle(
                &apply.subplan,
                &shared_vars,
                &apply.input,
                &outer_columns,
                &dehors,
            )?;

        // Inner subquery RETURN materializes values, so register as scalar
        // to prevent the outer RETURN from misinterpreting them as node IDs.
        self.noter_les_colonnes_d_un_sous_plan(&inner_columns);

        // Build correlated Apply
        let mut columns = outer_columns;
        let inner_col_count = inner_columns.len();
        columns.extend(inner_columns);
        let mut op =
            ApplyOperator::new_correlated(outer_op, inner_op, param_state, param_col_indices)
                .with_memoire(Self::se_rejoue(&apply.subplan));
        if apply.optional {
            op = op.with_optional(inner_col_count);
        }
        Ok((Box::new(op), columns))
    }
}

#[cfg(test)]
mod tests {
    use crate::query::planner::lpg::Planner;

    /// Une variable importée a une colonne, ou plusieurs si c'est un chemin nommé ; sinon,
    /// c'est une erreur, et non la première colonne.
    #[test]
    fn une_variable_importee_a_ses_colonnes_ou_est_refusee() {
        let noms = |noms: &[&str]| noms.iter().map(ToString::to_string).collect::<Vec<_>>();
        let dehors = noms(&[
            "a",
            "_path_length_p",
            "b",
            "_path_nodes_p",
            "_path_length_autre_p",
        ]);
        assert_eq!(
            Planner::colonnes_importees(&noms(&["b", "p"]), &dehors).unwrap(),
            (
                noms(&["b", "_path_length_p", "_path_nodes_p"]),
                vec![2, 1, 3]
            )
        );
        let refus = Planner::colonnes_importees(&noms(&["b", "absente"]), &dehors).unwrap_err();
        assert!(refus.to_string().contains("'absente'"), "{refus}");
    }
}
