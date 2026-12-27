//! Mutation planning (CREATE, DELETE, SET, MERGE, CALL, labels).

use obrain_common::utils::error::{QueryError, QueryErrorKind};

use super::genres::{Cible, Genre, genre_expression};
use super::join::SousPlanCorrele;
use super::{
    AddLabelOp, AddLabelOperator, AntiJoinOp, Arc, CreateEdgeOp, CreateEdgeOperator, CreateNodeOp,
    CreateNodeOperator, DeleteEdgeOp, DeleteEdgeOperator, DeleteNodeOp, DeleteNodeOperator, Error,
    ExpressionPredicate, GraphStore, HashMap, LeftJoinOp, LogicalExpression, LogicalOperator,
    LogicalType, MergeConfig, MergeOp, MergeOperator, MergeRelationshipConfig, MergeRelationshipOp,
    MergeRelationshipOperator, Operator, ProjectExpr, ProjectOperator, PropertySource,
    RemoveLabelOp, RemoveLabelOperator, Result, SetPropertyOp, SetPropertyOperator, ShortestPathOp,
    ShortestPathOperator, UnaryOp, UnwindOp, UnwindOperator, Value,
};
#[cfg(feature = "algos")]
use super::{CallProcedureOp, GraphStoreMut, StaticResultOperator};
use crate::query::translators::sous_requetes::variables_importees;

/// DELETE doit lire l'identifiant et le genre de la même colonne. Si deux
/// alias coïncident, la première position et le dernier genre peuvent diverger.
fn delete_column(columns: &[String], name: &str) -> Result<usize> {
    let mut targets = columns
        .iter()
        .enumerate()
        .filter(|(_, col)| col.as_str() == name);
    let Some((index, _)) = targets.next() else {
        return Err(Error::Query(QueryError::new(
            QueryErrorKind::Semantic,
            format!("Undefined variable '{name}' in DELETE"),
        )));
    };
    if targets.next().is_some() {
        return Err(Error::Query(QueryError::new(
            QueryErrorKind::Semantic,
            format!("Ambiguous variable '{name}' in DELETE. Use distinct aliases."),
        )));
    }
    Ok(index)
}

impl super::Planner {
    /// Schéma de sortie d'un opérateur de mutation qui laisse passer ses
    /// colonnes d'entrée : chaque colonne garde SON type. Déclarer `Node`
    /// partout rangeait l'identifiant d'une arête comme un nœud — `MATCH
    /// ()-[r]->() SET r.p = 1 RETURN r.p` relisait alors la propriété du nœud
    /// n° id-de-l'arête (NULL) — et perdait toute valeur scalaire de passage.
    pub(super) fn pass_through_schema(&self, columns: &[String]) -> Vec<LogicalType> {
        let edges = self.edge_columns.borrow();
        let scalars = self.scalar_columns.borrow();
        columns
            .iter()
            .map(|column| {
                if edges.contains(column) {
                    LogicalType::Edge
                } else if scalars.contains(column) {
                    LogicalType::Any
                } else {
                    LogicalType::Node
                }
            })
            .collect()
    }

    /// Plans a CREATE NODE operator.
    pub(super) fn plan_create_node(
        &self,
        create: &CreateNodeOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // Plan input if present
        let (input_op, mut columns) = if let Some(ref input) = create.input {
            let (op, cols) = self.plan_operator(input)?;
            (Some(op), cols)
        } else {
            (None, vec![])
        };

        // Output column for the created node
        let output_column = columns.len();
        columns.push(create.variable.clone());

        // Convert properties: resolve variables/property access from input columns
        let properties = self.property_sources(&create.properties, &columns)?;

        let output_schema = self.derive_schema_from_columns(&columns);

        let mut op = CreateNodeOperator::new(
            Arc::clone(&self.store),
            input_op,
            create.labels.clone(),
            properties,
            output_schema,
            output_column,
        )
        .with_transaction_context(self.viewing_epoch, self.transaction_id);

        if let Some(ref tracker) = self.write_tracker {
            op = op.with_write_tracker(Arc::clone(tracker));
        }
        if let Some(ref validator) = self.validator {
            op = op.with_validator(Arc::clone(validator));
        }

        let operator = Box::new(op);
        Ok((operator, columns))
    }

    /// Plans a CREATE EDGE operator.
    pub(super) fn plan_create_edge(
        &self,
        create: &CreateEdgeOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (input_op, mut columns) = self.plan_operator(&create.input)?;
        self.exiger_un_noeud("CREATE", &create.from_variable, &create.input)?;
        self.exiger_un_noeud("CREATE", &create.to_variable, &create.input)?;

        // Find source and target columns
        let from_column = columns
            .iter()
            .position(|c| c == &create.from_variable)
            .ok_or_else(|| {
                Error::Internal(format!(
                    "Source variable '{}' not found",
                    create.from_variable
                ))
            })?;

        let to_column = columns
            .iter()
            .position(|c| c == &create.to_variable)
            .ok_or_else(|| {
                Error::Internal(format!(
                    "Target variable '{}' not found",
                    create.to_variable
                ))
            })?;

        // Output column for the created edge (if named)
        let output_column = create.variable.as_ref().map(|v| {
            let idx = columns.len();
            columns.push(v.clone());
            self.edge_columns.borrow_mut().insert(v.clone());
            idx
        });

        // Convert properties: resolve variables/property access from input columns
        let properties = self.property_sources(&create.properties, &columns)?;

        let output_schema = self.derive_schema_from_columns(&columns);

        let mut operator = CreateEdgeOperator::new(
            Arc::clone(&self.store),
            input_op,
            from_column,
            to_column,
            create.edge_type.clone(),
            output_schema,
        )
        .with_properties(properties)
        .with_transaction_context(self.viewing_epoch, self.transaction_id);

        if let Some(ref tracker) = self.write_tracker {
            operator = operator.with_write_tracker(Arc::clone(tracker));
        }
        if let Some(col) = output_column {
            operator = operator.with_output_column(col);
        }
        if let Some(ref validator) = self.validator {
            operator = operator.with_validator(Arc::clone(validator));
        }

        let operator = Box::new(operator);

        Ok((operator, columns))
    }

    /// Plans the creation of an inter-base (external) edge — V1.
    ///
    /// La ligne d'entree passe inchangee : pas de colonne de sortie (pas de
    /// variable d'arete en V1). La SOURCE est resolue en indice de colonne,
    /// exactement comme plan_create_edge.
    pub(super) fn plan_create_external_edge(
        &self,
        create: &crate::query::plan::CreateExternalEdgeOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // (V3) Refus enseignant : le registre externe est HORS journal
        // d'annulation — dans une transaction explicite, un ROLLBACK ne
        // saurait pas defaire cette ecriture. Refuser AVANT d'executer.
        if self.session_context.in_explicit_transaction {
            return Err(obrain_common::utils::error::Error::Query(
                obrain_common::utils::error::QueryError::new(
                    obrain_common::utils::error::QueryErrorKind::Semantic,
                    "les aretes inter-bases sont hors journal d'annulation (V1) : \
                     CREATE/MERGE ...->(ref(...)) est refuse dans une transaction \
                     explicite — un ROLLBACK ne saurait pas les defaire. Execute \
                     l'ecriture hors transaction (auto-commit), ou attends \
                     l'integration au journal d'annulation",
                ),
            ));
        }
        let (input_op, columns) = self.plan_operator(&create.input)?;
        self.exiger_un_noeud("CREATE", &create.from_variable, &create.input)?;

        let from_column = columns
            .iter()
            .position(|c| c == &create.from_variable)
            .ok_or_else(|| {
                Error::Internal(format!(
                    "Source variable '{}' not found",
                    create.from_variable
                ))
            })?;

        let output_schema = self.derive_schema_from_columns(&columns);

        let operator = obrain_core::execution::operators::CreateExternalEdgeOperator::new(
            Arc::clone(&self.store) as Arc<dyn obrain_core::graph::GraphStoreMut>,
            input_op,
            from_column,
            create.from_variable.clone(),
            create.edge_type.clone(),
            create.to_host.clone(),
            create.to_store.clone(),
            create.to_key.clone(),
            create.merge,
            output_schema,
        );

        Ok((Box::new(operator), columns))
    }

    /// Plans a DELETE NODE operator.
    ///
    /// The translators emit it for every `DELETE x`. If the query says that `x`
    /// is an edge ([`Self::cible_ecrite`]), this delegates to
    /// [`DeleteEdgeOperator`] instead.
    pub(super) fn plan_delete_node(
        &self,
        delete: &DeleteNodeOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (input_op, columns) = self.plan_operator(&delete.input)?;

        let col_idx = delete_column(&columns, &delete.variable)?;

        // Preserve input columns so downstream RETURN/aggregate can reference
        // the deleted variable (e.g., DETACH DELETE n RETURN count(n)).
        let output_schema: Vec<LogicalType> = self.pass_through_schema(&columns);
        let output_columns = columns.clone();

        if self.cible_ecrite("DELETE", &delete.variable, &delete.input)? == Cible::Arete {
            let mut op =
                DeleteEdgeOperator::new(Arc::clone(&self.store), input_op, col_idx, output_schema)
                    .with_transaction_context(self.viewing_epoch, self.transaction_id);
            if let Some(ref tracker) = self.write_tracker {
                op = op.with_write_tracker(Arc::clone(tracker));
            }
            Ok((Box::new(op), output_columns))
        } else {
            let mut op = DeleteNodeOperator::new(
                Arc::clone(&self.store),
                input_op,
                col_idx,
                output_schema,
                delete.detach,
            )
            .with_transaction_context(self.viewing_epoch, self.transaction_id)
            // (V3) En transaction explicite, DETACH DELETE d'un noeud
            // porteur d'aretes inter-bases est refuse (hors undo-log).
            .with_detach_externes_refuses(self.session_context.in_explicit_transaction);
            if let Some(ref tracker) = self.write_tracker {
                op = op.with_write_tracker(Arc::clone(tracker));
            }
            Ok((Box::new(op), output_columns))
        }
    }

    /// Plans a DELETE EDGE operator.
    pub(super) fn plan_delete_edge(
        &self,
        delete: &DeleteEdgeOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (input_op, columns) = self.plan_operator(&delete.input)?;

        let edge_column = delete_column(&columns, &delete.variable)?;

        // Preserve input columns so downstream clauses can reference the
        // deleted variable (same pass-through pattern as delete_node).
        let output_schema: Vec<LogicalType> = self.pass_through_schema(&columns);
        let output_columns = columns.clone();

        let mut op = DeleteEdgeOperator::new(
            Arc::clone(&self.store),
            input_op,
            edge_column,
            output_schema,
        )
        .with_transaction_context(self.viewing_epoch, self.transaction_id);
        if let Some(ref tracker) = self.write_tracker {
            op = op.with_write_tracker(Arc::clone(tracker));
        }

        Ok((Box::new(op), output_columns))
    }

    /// Plans a LEFT JOIN operator (for OPTIONAL MATCH).
    pub(super) fn plan_left_join(
        &self,
        left_join: &LeftJoinOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // Handle Empty left input (OPTIONAL MATCH as first clause):
        // substitute a SingleRowOperator so the left side produces one row.
        let (left_op, left_columns): (Box<dyn Operator>, Vec<String>) =
            if matches!(left_join.left.as_ref(), LogicalOperator::Empty) {
                let single_row: Box<dyn Operator> = Box::new(
                    obrain_core::execution::operators::single_row::SingleRowOperator::new(),
                );
                (single_row, Vec::new())
            } else {
                self.plan_operator(&left_join.left)?
            };
        // Le côté optionnel part de la ligne : il en lit une variable que son motif ne
        // lie pas (obrain#509).
        if let Some(importees) = variables_importees(&left_join.right) {
            let dehors = self.genres_visibles(&left_join.left);
            let sous_plan = self.plan_sous_plan_correle(
                &left_join.right,
                importees,
                &left_join.left,
                &left_columns,
                &dehors,
            )?;
            let memoire = Self::se_rejoue(&left_join.right);
            return Ok(self.jouer_par_ligne(left_op, left_columns, sous_plan, &[], memoire));
        }
        // Une variable de nœud du motif déjà liée à gauche : le motif part
        // d'elle, ligne de gauche par ligne de gauche, au lieu d'être énuméré
        // sur tout le graphe puis joint (obrain#189).
        if let Some((correle, indices)) = self.optionnel_correle_pour(left_join, &left_columns) {
            let left_op =
                self.gauche_entiere_avant_droite(&left_join.left, &left_join.right, left_op);
            return self.plan_optionnel_correle(left_op, left_columns, &correle, indices);
        }
        // Joué seul, il part lui aussi d'où il lit le moins.
        let restreint = Self::restreindre_a_la_ligne(&left_join.right, &left_join.left);
        let droite = restreint.as_ref().unwrap_or(&left_join.right);
        let seul = self.partir_des_noeuds_fixes(droite);
        let droite = seul.as_ref().unwrap_or(droite);
        let (right_op, right_columns) = self.planifier_branche_conditionnelle(droite)?;
        let (left_op, right_op) =
            self.gauche_avant_droite(&left_join.left, droite, left_op, right_op);
        // Schéma de JOINTURE : une colonne d'arête garde son type, sinon une
        // expression sur sa propriété lit le nœud de même identifiant (#184).
        let schema_fn = |cols: &[String]| self.derive_schema_joint(cols);
        Ok(super::common::build_left_join(
            left_op,
            right_op,
            &left_columns,
            &right_columns,
            schema_fn,
        ))
    }

    /// Le sous-plan corrélé du côté optionnel et l'indice, dans les colonnes
    /// de gauche, de chaque variable qu'il importe ; ou `None` pour garder la
    /// jointure externe par hachage. Voir [`super::optionnel_correle`].
    fn optionnel_correle_pour(
        &self,
        left_join: &LeftJoinOp,
        left_columns: &[String],
    ) -> Option<(super::optionnel_correle::OptionnelCorrele, Vec<usize>)> {
        let correle = if left_join.condition.is_some() {
            Err("condition de jointure explicite")
        } else if self.profiling.get() {
            // Le profil de `main` attend un opérateur physique par nœud du plan
            // logique : le sous-plan réécrit n'a pas la même forme. Sous PROFILE,
            // la jointure externe reste donc en place.
            Err("PROFILE en cours")
        } else {
            self.motif_depuis_la_ligne(&left_join.left, &left_join.right, left_columns, false)
        };
        if std::env::var_os("OBRAIN_DEBUG_OPTIONNEL").is_some() {
            match &correle {
                Ok((correle, _)) => eprintln!(
                    "[optionnel] corrélé sur {:?}, chemin retourné : {}",
                    correle.importees, correle.retourne
                ),
                Err(raison) => eprintln!("[optionnel] jointure externe gardée — {raison}"),
            }
        }
        correle.ok()
    }

    /// Le sous-plan de `droite` qui part, pour chaque ligne de `gauche`, d'un nœud qu'elle lie, et
    /// l'indice de chaque variable qu'il importe dans `left_columns`. `Err` dit pourquoi une
    /// jointure, qui énumère `droite` une fois, reste préférable.
    ///
    /// `relie_suffit` : partir de la ligne dès que `droite` relie deux de ses nœuds, quel que soit
    /// le nombre de lignes. Jouée seule, elle énumérerait toutes les paires du graphe.
    pub(super) fn motif_depuis_la_ligne(
        &self,
        gauche: &LogicalOperator,
        droite: &LogicalOperator,
        left_columns: &[String],
        relie_suffit: bool,
    ) -> std::result::Result<(super::optionnel_correle::OptionnelCorrele, Vec<usize>), &'static str>
    {
        // `0` : jamais ; `1` : dès que la forme le permet, sans regarder la
        // taille de la gauche ; absente : le choix ci-dessous.
        let reglage = std::env::var("OBRAIN_OPTIONAL_CORRELE").ok();
        if reglage.as_deref() == Some("0") {
            return Err("OBRAIN_OPTIONAL_CORRELE=0");
        }
        // `(a)-->(b), (a)-->(c)` se traduit en deux morceaux : ils partent ensemble de la ligne.
        let entier = self.en_un_motif(droite);
        let droite = entier.as_ref().unwrap_or(droite);
        let departs = self.departs_sur_la_ligne(gauche, droite, left_columns);
        let correle = self.reancrer_dans_ce_plan(
            droite,
            left_columns,
            &self.scalar_columns.borrow(),
            departs.as_ref().map(|departs| &*departs.ancre),
        )?;
        let relie = relie_suffit && departs.as_ref().is_some_and(|departs| departs.relie);
        // Rejouer le sous-plan coûte par LIGNE de gauche ; la jointure par
        // hachage balaie le scan de départ une fois, puis sonde. Le plan corrélé
        // n'est donc pris que pour une gauche ANCRÉE (partie d'un scan fixé par
        // une égalité) : c'est là qu'il gagne trois ordres de grandeur. Une
        // gauche de taille inconnue garde la jointure — mesuré sur un label
        // entier, 96 000 lignes : 322 ms contre 427 ms corrélé de force
        // (`examples/mesure_optional_lie.rs`, minima de cinq tours), et l'écart
        // grandit avec la gauche. Même ancrée, une gauche que
        // `borne_inferieure` sait plus large que la moitié du scan évité la
        // garde aussi.
        if reglage.as_deref() != Some("1") && !relie {
            let lignes = match super::optionnel_correle::lignes_d_ancrage(gauche) {
                Some(ancrees) => self.borne_inferieure(gauche).max(ancrees),
                None => (self.lignes_attendues(gauche)).ok_or("gauche de taille inconnue")?,
            };
            // Le motif part peut-être déjà d'un nœud que la requête désigne : il
            // n'y a alors pas de scan à éviter, mais un voisinage à comparer.
            match (departs.as_ref()).and_then(|departs| departs.la_ligne_lit_moins(lignes)) {
                Some(true) => {}
                Some(false) => return Err("le motif part d'un nœud fixé, qui lit moins"),
                None => {
                    let label = (correle.label_du_scan.clone())
                        .or_else(|| Self::etiquette_apportee(droite, gauche));
                    let balayees = self.lignes_du_scan(label.as_deref());
                    let ecrit_lit_plus =
                        departs.is_some_and(|departs| departs.le_depart_ecrit_lit_plus(lignes));
                    if lignes.saturating_mul(2) > balayees && !ecrit_lit_plus {
                        return Err("gauche aussi large que le scan évité");
                    }
                }
            }
        }
        // Un chemin retourné se parcourt en ENTRANT pour un saut écrit en
        // sortant : on ne s'y engage que sur une adjacence entrante constatée.
        // Demandé en dernier : la vérification peut construire l'index.
        if correle.retourne && !self.store.has_backward_adjacency() {
            return Err("adjacence entrante non vérifiée sur cette base");
        }
        let indices: Option<Vec<usize>> = correle
            .importees
            .iter()
            .map(|variable| left_columns.iter().position(|c| c == variable))
            .collect();
        let indices = indices.ok_or("variable importée absente des colonnes de gauche")?;
        Ok((correle, indices))
    }

    /// Planifie le côté optionnel corrélé : un `Apply` optionnel qui rejoue le
    /// sous-plan pour chaque ligne de gauche, puis ne garde que les colonnes de
    /// la jointure externe (celles de gauche, puis les nouvelles du motif).
    fn plan_optionnel_correle(
        &self,
        left_op: Box<dyn Operator>,
        left_columns: Vec<String>,
        correle: &super::optionnel_correle::OptionnelCorrele,
        indices: Vec<usize>,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let etat = Arc::new(obrain_core::execution::operators::ParameterState::new(
            correle.importees.clone(),
        ));
        // L'état précédent est RESTAURÉ, pas effacé : ce sous-plan peut lui-même
        // se trouver dans un sous-plan corrélé.
        let precedent = self.correlated_param_state.replace(Some(Arc::clone(&etat)));
        // Tout ce qu'il importe est un nœud du motif.
        let importees = correle.importees.iter().cloned();
        let noeuds = importees.map(|nom| (nom, Genre::Noeud)).collect();
        let genres = self.genres_importes.replace(noeuds);
        let planifie = self.plan_operator(&correle.sous_plan);
        *self.genres_importes.borrow_mut() = genres;
        *self.correlated_param_state.borrow_mut() = precedent;
        let (inner_op, inner_columns) = planifie?;
        let sous_plan = (inner_op, inner_columns, etat, indices);
        let memoire = Self::se_rejoue(&correle.sous_plan);
        Ok(self.jouer_par_ligne(
            left_op,
            left_columns,
            sous_plan,
            &correle.renommees,
            memoire,
        ))
    }

    /// Joue un côté optionnel pour chaque ligne de gauche ; une ligne sans
    /// correspondance sort complétée de NULL. Colonnes de sortie, celles de la
    /// jointure externe : la gauche, puis ce que le motif apporte de NEUF. Les
    /// variables importées (déjà à gauche) et les copies de travail `renommees`
    /// ne sortent pas.
    fn jouer_par_ligne(
        &self,
        left_op: Box<dyn Operator>,
        left_columns: Vec<String>,
        (inner_op, inner_columns, etat, rangs): SousPlanCorrele,
        renommees: &[String],
        memoire: bool,
    ) -> (Box<dyn Operator>, Vec<String>) {
        let mut toutes = left_columns.clone();
        toutes.extend(inner_columns.iter().cloned());
        let apply = obrain_core::execution::operators::ApplyOperator::new_correlated(
            left_op, inner_op, etat, rangs,
        )
        .with_optional(inner_columns.len())
        .with_output_schema(self.derive_schema_joint(&toutes))
        .with_memoire(memoire);

        let mut garder: Vec<usize> = (0..left_columns.len()).collect();
        let mut sortie = left_columns;
        let gauche = sortie.len();
        for (i, colonne) in inner_columns.iter().enumerate() {
            if !sortie[..gauche].contains(colonne) && !renommees.contains(colonne) {
                garder.push(gauche + i);
                sortie.push(colonne.clone());
            }
        }
        let projete = ProjectOperator::new(
            Box::new(apply),
            garder.into_iter().map(ProjectExpr::Column).collect(),
            self.derive_schema_joint(&sortie),
        );
        (Box::new(projete), sortie)
    }

    /// Plans an ANTI JOIN operator (for WHERE NOT EXISTS patterns).
    pub(super) fn plan_anti_join(
        &self,
        anti_join: &AntiJoinOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (left_op, left_columns) = self.plan_operator(&anti_join.left)?;
        let (right_op, right_columns) = self.planifier_branche_conditionnelle(&anti_join.right)?;
        let (left_op, right_op) =
            self.gauche_avant_droite(&anti_join.left, &anti_join.right, left_op, right_op);
        let schema = self.derive_schema_from_columns(&left_columns);
        Ok(super::common::build_anti_join(
            left_op,
            right_op,
            left_columns,
            &right_columns,
            schema,
        ))
    }

    /// Plans an unwind operator.
    ///
    /// La liste déroulée est une colonne de l'entrée quand l'expression est une
    /// variable ; toute autre expression est évaluée dans une colonne de plus. Il
    /// n'y a pas de repli : « la colonne 0 » tenait lieu de liste pour une
    /// tranche, un `CASE`, une compréhension ou une concaténation, et
    /// `UNWIND rs[1..] AS q DELETE q` déroulait `rs` en entier (obrain#511).
    pub(super) fn plan_unwind(
        &self,
        unwind: &UnwindOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (list_op, input_columns, col_idx) = self.plan_unwind_list(unwind)?;
        // Une liste calculée ici suit les colonnes de l'entrée. Elle n'a pas de nom
        // dans la requête : elle ne sort pas de l'opérateur.
        let liste_calculee = col_idx == input_columns.len();

        // Build output columns: all input columns plus the new variable
        let mut columns = input_columns.clone();
        columns.push(unwind.variable.clone());

        // La variable déroulée est une entité si la liste en est faite (`UNWIND
        // collect(r) AS q`) : une liste ne garde que des identifiants, et sa
        // colonne doit dire de quelle sorte. Sinon c'est une valeur, que
        // `plan_return` ne doit pas prendre pour un nœud.
        let noms = self.genres_visibles(&unwind.input);
        let genre = genre_expression(&unwind.expression, &noms).element();
        if !self.noter_une_entite(&unwind.variable, &genre) {
            self.oublier_liste_entites(&unwind.variable);
            self.scalar_columns
                .borrow_mut()
                .insert(unwind.variable.clone());
        }

        // Build output schema
        let mut output_schema = self.derive_schema_from_columns(&input_columns);
        output_schema.push(genre.type_de_colonne());

        // Add ORDINALITY column (1-based index) if requested
        let emit_ordinality = unwind.ordinality_var.is_some();
        if let Some(ref ord_var) = unwind.ordinality_var {
            columns.push(ord_var.clone());
            output_schema.push(LogicalType::Int64);
            self.scalar_columns.borrow_mut().insert(ord_var.clone());
        }

        // Add OFFSET column (0-based index) if requested
        let emit_offset = unwind.offset_var.is_some();
        if let Some(ref off_var) = unwind.offset_var {
            columns.push(off_var.clone());
            output_schema.push(LogicalType::Int64);
            self.scalar_columns.borrow_mut().insert(off_var.clone());
        }

        let mut operator = UnwindOperator::new(
            list_op,
            col_idx,
            unwind.variable.clone(),
            output_schema,
            emit_ordinality,
            emit_offset,
        );
        if liste_calculee {
            operator = operator.sans_la_liste();
        }

        Ok((Box::new(operator), columns))
    }

    /// L'entrée d'un `UNWIND`, ses colonnes nommées et l'indice de celle qui porte la
    /// liste. Une liste calculée est une colonne de plus, après elles.
    fn plan_unwind_list(
        &self,
        unwind: &UnwindOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>, usize)> {
        let evaluer = |input: Box<dyn Operator>, columns: &[String]| -> Result<Box<dyn Operator>> {
            let mut projections: Vec<ProjectExpr> =
                (0..columns.len()).map(ProjectExpr::Column).collect();
            projections.push(ProjectExpr::Expression {
                expr: self.convert_expression(&unwind.expression)?,
                variable_columns: columns
                    .iter()
                    .enumerate()
                    .map(|(i, c)| (c.clone(), i))
                    .collect(),
            });
            let mut types = self.derive_schema_from_columns(columns);
            types.push(LogicalType::Any);
            Ok(Box::new(
                ProjectOperator::with_store(
                    input,
                    projections,
                    types,
                    Arc::clone(&self.store) as Arc<dyn GraphStore>,
                )
                .with_transaction_context(self.viewing_epoch, self.transaction_id)
                .with_session_context(self.session_context.clone()),
            ))
        };

        // Sans clause avant lui (`UNWIND [1, 2] AS x`) : une ligne, sans colonne.
        let (input_op, columns): (Box<dyn Operator>, Vec<String>) =
            if matches!(&*unwind.input, LogicalOperator::Empty) {
                (
                    Box::new(
                        obrain_core::execution::operators::single_row::SingleRowOperator::new(),
                    ),
                    Vec::new(),
                )
            } else {
                self.plan_operator(&unwind.input)?
            };

        if let LogicalExpression::Variable(variable) = &unwind.expression {
            let Some(idx) = columns.iter().position(|c| c == variable) else {
                return Err(Error::Internal(format!(
                    "Variable '{variable}' not found for UNWIND"
                )));
            };
            return Ok((input_op, columns, idx));
        }
        let list_op = evaluer(input_op, &columns)?;
        let idx = columns.len();
        Ok((list_op, columns, idx))
    }

    /// Plans a MERGE operator.
    pub(super) fn plan_merge(&self, merge: &MergeOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // Plan the input operator if present (skip if Empty)
        let (input_op, mut columns) = if matches!(merge.input.as_ref(), LogicalOperator::Empty) {
            (None, Vec::new())
        } else {
            let (op, cols) = self.plan_operator(&merge.input)?;
            (Some(op), cols)
        };

        // Convert match properties to PropertySource (supports both constants and variables)
        let match_properties = self.property_sources(&merge.match_properties, &columns)?;

        // Convert ON CREATE properties
        let on_create_properties =
            self.sources_d_un_set(&merge.on_create, &merge.input, &columns)?;

        // Convert ON MATCH properties
        let on_match_properties = self.sources_d_un_set(&merge.on_match, &merge.input, &columns)?;

        // Detect if the merge variable is already bound from the input.
        // If so, record its column index for NULL-reference checking at runtime.
        let bound_variable_column = columns.iter().position(|c| c == &merge.variable);

        // Column index for the merged node ID in the output
        let output_column = columns.len();
        columns.push(merge.variable.clone());

        // Build output schema
        let mut output_schema: Vec<LogicalType> = self.pass_through_schema(&columns);
        if let Some(temoin) = &merge.created_flag {
            columns.push(temoin.clone());
            output_schema.push(LogicalType::Bool);
        }

        let mut merge_op = MergeOperator::new(
            Arc::clone(&self.store),
            input_op,
            MergeConfig {
                variable: merge.variable.clone(),
                labels: merge.labels.clone(),
                match_properties,
                on_create_properties,
                on_match_properties,
                output_schema,
                output_column,
                bound_variable_column,
            },
        )
        .with_transaction_context(self.viewing_epoch, self.transaction_id);

        if merge.created_flag.is_some() {
            merge_op = merge_op.with_created_column(output_column + 1);
        }
        if let Some(ref tracker) = self.write_tracker {
            merge_op = merge_op.with_write_tracker(Arc::clone(tracker));
        }
        if let Some(ref validator) = self.validator {
            merge_op = merge_op.with_validator(Arc::clone(validator));
        }

        let operator: Box<dyn Operator> = Box::new(merge_op);

        Ok((operator, columns))
    }

    /// Plans a MERGE RELATIONSHIP operator.
    pub(super) fn plan_merge_relationship(
        &self,
        merge_rel: &MergeRelationshipOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (input_op, mut columns) = self.plan_operator(&merge_rel.input)?;
        self.exiger_un_noeud("MERGE", &merge_rel.source_variable, &merge_rel.input)?;
        self.exiger_un_noeud("MERGE", &merge_rel.target_variable, &merge_rel.input)?;

        // Find source and target node columns
        let source_column = columns
            .iter()
            .position(|c| c == &merge_rel.source_variable)
            .ok_or_else(|| {
                Error::Internal(format!(
                    "Source variable '{}' not found for MERGE relationship",
                    merge_rel.source_variable
                ))
            })?;

        let target_column = columns
            .iter()
            .position(|c| c == &merge_rel.target_variable)
            .ok_or_else(|| {
                Error::Internal(format!(
                    "Target variable '{}' not found for MERGE relationship",
                    merge_rel.target_variable
                ))
            })?;

        // Convert match properties to PropertySource (supports variables from input)
        let match_properties = self.property_sources(&merge_rel.match_properties, &columns)?;

        let on_create_properties =
            self.sources_d_un_set(&merge_rel.on_create, &merge_rel.input, &columns)?;

        let on_match_properties =
            self.sources_d_un_set(&merge_rel.on_match, &merge_rel.input, &columns)?;

        // Add the edge variable to output columns and track it as an edge
        let edge_output_column = columns.len();
        columns.push(merge_rel.variable.clone());
        self.edge_columns
            .borrow_mut()
            .insert(merge_rel.variable.clone());

        // Build output schema: input columns + edge column
        let mut output_schema: Vec<LogicalType> = self.pass_through_schema(&columns);
        output_schema[edge_output_column] = LogicalType::Edge;
        if let Some(temoin) = &merge_rel.created_flag {
            columns.push(temoin.clone());
            output_schema.push(LogicalType::Bool);
        }

        let config = MergeRelationshipConfig {
            source_column,
            target_column,
            source_variable: merge_rel.source_variable.clone(),
            target_variable: merge_rel.target_variable.clone(),
            edge_type: merge_rel.edge_type.clone(),
            undirected: merge_rel.undirected,
            match_properties,
            on_create_properties,
            on_match_properties,
            output_schema,
            edge_output_column,
        };

        let mut merge_rel_op =
            MergeRelationshipOperator::new(Arc::clone(&self.store), input_op, config)
                .with_transaction_context(self.viewing_epoch, self.transaction_id);

        if merge_rel.created_flag.is_some() {
            merge_rel_op = merge_rel_op.with_created_column(edge_output_column + 1);
        }
        if let Some(ref tracker) = self.write_tracker {
            merge_rel_op = merge_rel_op.with_write_tracker(Arc::clone(tracker));
        }
        if let Some(ref validator) = self.validator {
            merge_rel_op = merge_rel_op.with_validator(Arc::clone(validator));
        }

        let operator: Box<dyn Operator> = Box::new(merge_rel_op);

        Ok((operator, columns))
    }

    /// Plans a SHORTEST PATH operator.
    pub(super) fn plan_shortest_path(
        &self,
        sp: &ShortestPathOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // Plan the input operator
        let (input_op, mut columns) = self.plan_operator(&sp.input)?;

        // Find source and target node columns
        let source_column = columns
            .iter()
            .position(|c| c == &sp.source_var)
            .ok_or_else(|| {
                Error::Internal(format!(
                    "Source variable '{}' not found for shortestPath",
                    sp.source_var
                ))
            })?;

        let target_column = columns
            .iter()
            .position(|c| c == &sp.target_var)
            .ok_or_else(|| {
                Error::Internal(format!(
                    "Target variable '{}' not found for shortestPath",
                    sp.target_var
                ))
            })?;

        let direction = self.sens(sp.direction);

        // Create the shortest path operator
        let mut operator = ShortestPathOperator::new(
            Arc::clone(&self.store) as Arc<dyn GraphStore>,
            input_op,
            source_column,
            target_column,
            sp.edge_types.clone(),
            direction,
        )
        .with_all_paths(sp.all_paths)
        .with_count(sp.selection.count)
        .with_path_mode(Self::mode_de_parcours(sp.selection.path_mode))
        .with_cycles(sp.selection.cycles)
        .with_hops(sp.min_hops, sp.max_hops)
        .with_path_limit(sp.max_hops.map_or_else(Self::plafond_chemins, |_| None))
        .with_transaction_context(self.viewing_epoch, self.transaction_id)
        .with_read_only(self.read_only);

        // Les quatre colonnes d'un chemin nommé, comme après une expansion : `length(p)`,
        // `nodes(p)` et `edges(p)` se lisent dans les leurs. Ce ne sont pas des nœuds.
        for colonne in [
            format!("_path_length_{}", sp.path_alias),
            format!("_path_nodes_{}", sp.path_alias),
            format!("_path_edges_{}", sp.path_alias),
            sp.path_alias.clone(),
        ] {
            self.scalar_columns.borrow_mut().insert(colonne.clone());
            columns.push(colonne);
        }
        if let Some(relation) = &sp.edge_variable {
            let une_seule = sp.une_seule_relation();
            operator = operator.with_edge_column(une_seule);
            self.noter_une_relation(relation, !une_seule, true);
            columns.push(relation.clone());
        }

        Ok((Box::new(operator), columns))
    }

    /// Plans a CALL procedure operator.
    #[cfg(feature = "algos")]
    pub(super) fn plan_call_procedure(
        &self,
        call: &CallProcedureOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        use crate::procedures;

        // LE registre, celui-la meme que consulte la classification
        // (`LogicalOperator::mutations_avec`). Un `OnceLock` local ici en
        // ferait un second, et deux sources pour une meme decision finissent
        // toujours par diverger.
        let registry = procedures::registre();

        // Special case: obrain.procedures() lists all procedures
        let resolved_name = call.name.join(".");
        if resolved_name == "obrain.procedures" || resolved_name == "procedures" {
            let result = procedures::procedures_result(registry);
            return self.plan_static_result(result, &call.yield_items);
        }

        // Catalog introspection procedures
        if let Some(result) = self.plan_catalog_procedure(&resolved_name) {
            return self.plan_static_result(result, &call.yield_items);
        }

        // Projection procedures (CALL obrain.projection.*)
        if let Some(result) =
            crate::procedures::try_execute_projection_procedure(&resolved_name, &call.arguments)?
        {
            return self.plan_static_result(result, &call.yield_items);
        }

        // Window procedures (CALL obrain.window_2d — RFC zorder C5, fenêtres
        // 2D en GQL). Substrate-native : nécessite le handle typé câblé via
        // `with_substrate_store` (None sur backend non-substrate → erreur
        // explicite de la procédure elle-même).
        if let Some(result) = crate::window_procedures::try_execute_window_procedure(
            &resolved_name,
            &call.arguments,
            self.substrate_store.as_ref(),
        )? {
            return self.plan_static_result(result, &call.yield_items);
        }

        // Change-data procedures (CALL obrain.search_delta — diff CDC graphe,
        // « ce qui a changé depuis ma dernière vue »). Nécessite le CDC
        // câblé via `with_cdc_log` (None → erreur explicite de la procédure).
        #[cfg(feature = "cdc")]
        if let Some(result) = crate::database::search_delta::try_execute_search_delta_procedure(
            &resolved_name,
            &call.arguments,
            self.cdc_log.as_ref(),
        )? {
            return self.plan_static_result(result, &call.yield_items);
        }

        // Surprise d'activité (CALL obrain.search_surprise — « ce qui s'active
        // contre les attentes ») : lecture pure CDC + degrés substrate.
        #[cfg(feature = "cdc")]
        if let Some(result) =
            crate::database::search_surprise::try_execute_search_surprise_procedure(
                &resolved_name,
                &call.arguments,
                self.substrate_store.as_ref(),
                self.cdc_log.as_ref(),
            )?
        {
            return self.plan_static_result(result, &call.yield_items);
        }

        // Relief contextuel (CALL obrain.relief — projection R_q sur les
        // signaux existants : surprise/recency/degré/conflits). Lecture pure.
        #[cfg(feature = "cdc")]
        if let Some(result) = crate::database::search_relief::try_execute_relief_procedure(
            &resolved_name,
            &call.arguments,
            self.substrate_store.as_ref(),
            self.cdc_log.as_ref(),
        )? {
            return self.plan_static_result(result, &call.yield_items);
        }

        // Rôle structurel (CALL obrain.search_by_role — HKS 3 échelles,
        // invariant au contenu). Lecture pure sur substrate.
        if let Some(result) = crate::database::search_by_role::try_execute_search_by_role_procedure(
            &resolved_name,
            &call.arguments,
            self.substrate_store.as_ref(),
        )? {
            return self.plan_static_result(result, &call.yield_items);
        }

        // Spread directionnel causal (CALL obrain.search_causes/search_effects —
        // BFS avant/inverse amorti). Lecture pure sur substrate.
        if let Some(result) =
            crate::database::search_causality::try_execute_search_causality_procedure(
                &resolved_name,
                &call.arguments,
                self.substrate_store.as_ref(),
            )?
        {
            return self.plan_static_result(result, &call.yield_items);
        }

        // Comptage ensembliste de portée (CALL obrain.reachable_count —
        // count(DISTINCT d) à k sauts par frontières distinctes, sans
        // énumération de chemins). Lecture pure sur substrate.
        if let Some(result) =
            crate::database::reachable_count::try_execute_reachable_count_procedure(
                &resolved_name,
                &call.arguments,
                self.substrate_store.as_ref(),
            )?
        {
            return self.plan_static_result(result, &call.yield_items);
        }

        // Dissonance d'état (CALL obrain.search_conflicts — valeurs qui
        // oscillent A→B→A dans la fenêtre CDC). Lecture pure.
        #[cfg(feature = "cdc")]
        if let Some(result) =
            crate::database::search_conflicts::try_execute_search_conflicts_procedure(
                &resolved_name,
                &call.arguments,
                self.cdc_log.as_ref(),
            )?
        {
            return self.plan_static_result(result, &call.yield_items);
        }

        // Recherche hybride (CALL obrain.hybrid_search — BM25 + vecteur,
        // fusion RRF/pondérée). Les index vivent dans ObrainDB, hors du
        // store : la poignée `recherche_hybride` est câblée ObrainDB →
        // Session → QueryProcessor → Planner (même chemin que
        // substrate_store). Lecture pure ; résultat calculé à la
        // planification comme les autres familles de recherche.
        #[cfg(feature = "hybrid-search")]
        if let Some(result) =
            crate::database::hybrid_procedure::try_execute_hybrid_search_procedure(
                &resolved_name,
                &call.arguments,
                self.recherche_hybride.as_ref(),
                &*self.store,
            )?
        {
            return self.plan_static_result(result, &call.yield_items);
        }

        // Recherche vectorielle par NOM d'index, forme Neo4j (CALL
        // db.index.vector.queryNodes — #209). Délégation au chemin natif
        // (`search::chercher_top_k`, celui de `ObrainDB::vector_search`) par la
        // poignée `index_vectoriels_nommes`, câblée comme `recherche_hybride`.
        // La colonne `node` porte un NŒUD, pas un scalaire : `YIELD node AS n
        // WHERE n.status = …` y lit des propriétés.
        #[cfg(feature = "vector-index")]
        if let Some(result) =
            crate::database::vector_query_nodes::try_execute_query_nodes_procedure(
                &resolved_name,
                &call.arguments,
                self.index_vectoriels_nommes.as_ref(),
                &*self.store,
            )?
        {
            return self.plan_static_result_avec_noeuds(
                result,
                &call.yield_items,
                &crate::database::vector_query_nodes::COLONNES_NOEUD,
            );
        }

        // Procédures SPATIALES (`CALL obrain.spatial.nearest|within`). La
        // colonne `node` porte un NŒUD, comme `queryNodes` : `YIELD node AS n
        // WHERE n.status = …` y lit des propriétés.
        if let Some(result) = crate::database::spatial_procedure::try_execute_spatial_procedure(
            &resolved_name,
            &call.arguments,
            self.index_spatiaux.as_ref(),
            &*self.store,
        )? {
            return self.plan_static_result_avec_noeuds(
                result,
                &call.yield_items,
                &crate::database::spatial_procedure::COLONNES_NOEUD,
            );
        }

        // Composition native (`CALL obrain.composition.*`, PR #416). LECTURE
        // SEULE ET SANS POIGNÉE : la résolution lit le graphe par le store de
        // la session, la même logique que `Composition` sur `ObrainDB` (voir
        // `composition::GrapheComposition`). Aucune forme d'ÉCRITURE n'est
        // exposée : `construct` n'est ni atomique ni sérialisé, et l'état
        // `complete` n'est pas une publication transactionnelle.
        if let Some(result) = crate::composition_procedure::try_execute_composition_procedure(
            &resolved_name,
            &call.arguments,
            &(Arc::clone(&self.store) as Arc<dyn GraphStore>),
        )? {
            return self.plan_static_result(result, &call.yield_items);
        }

        // Cognitive procedures (CALL obrain.cognitive.*)
        #[cfg(feature = "cognitive")]
        if let Some(engine) = &self.cognitive_engine {
            // Source des candidats vectoriels de `obrain.cognitive.search` : la
            // MÊME poignée que `db.index.vector.queryNodes`, c'est-à-dire le
            // chemin d'index existant, avec son autorité (le registre d'index
            // de la base). Sans la feature `vector-index` le type n'a que
            // l'état `Absente`, et la procédure refuse en le nommant.
            let source_candidats = {
                #[cfg(feature = "vector-index")]
                {
                    match self.index_vectoriels_nommes.as_ref() {
                        Some(poignee) => {
                            crate::cognitive_procedures::SourceCandidats::IndexVectoriels(
                                Arc::clone(poignee),
                            )
                        }
                        None => crate::cognitive_procedures::SourceCandidats::Absente,
                    }
                }
                #[cfg(not(feature = "vector-index"))]
                {
                    crate::cognitive_procedures::SourceCandidats::Absente
                }
            };
            if let Some(result) =
                crate::cognitive_procedures::try_execute_cognitive_procedure_avec_candidats(
                    &resolved_name,
                    &call.arguments,
                    engine,
                    Arc::clone(&self.store) as Arc<dyn GraphStore>,
                    source_candidats,
                )?
            {
                return self.plan_static_result(result, &call.yield_items);
            }
        }

        // Check user-defined procedures first
        if let Some(catalog) = &self.catalog {
            let proc_name = if call.name.len() == 1 {
                &call.name[0]
            } else {
                // For dotted names, try the last segment as procedure name
                call.name.last().expect("name has at least one segment")
            };
            if let Some(proc_def) = catalog.get_procedure(proc_name) {
                return self.plan_user_procedure(call, &proc_def);
            }
        }

        // Look up the algorithm
        let algorithm = registry.get(&call.name).ok_or_else(|| {
            Error::Internal(format!(
                "Unknown procedure: '{}'. Use CALL obrain.procedures() to list available procedures.",
                call.name.join(".")
            ))
        })?;

        // Evaluate arguments to Parameters
        let params = procedures::evaluate_arguments(&call.arguments, algorithm.parameters());

        // Canonical column names for this algorithm (user-facing names)
        let canonical_columns = procedures::output_columns_for_name(algorithm.as_ref());

        // Determine output columns from YIELD or algorithm defaults
        let yield_columns = call.yield_items.as_ref().map(|items| {
            items
                .iter()
                .map(|item| (item.field_name.clone(), item.alias.clone()))
                .collect::<Vec<_>>()
        });

        let output_columns = if let Some(yield_cols) = &yield_columns {
            yield_cols
                .iter()
                .map(|(name, alias)| alias.clone().unwrap_or_else(|| name.clone()))
                .collect()
        } else {
            canonical_columns.clone()
        };

        let operator = Box::new(
            crate::query::executor::procedure_call::ProcedureCallOperator::new(
                Arc::clone(&self.store) as Arc<dyn GraphStore>,
                algorithm,
                params,
                yield_columns,
                canonical_columns,
            ),
        );

        // Procedure outputs are scalar values, not node/edge IDs
        for col in &output_columns {
            self.scalar_columns.borrow_mut().insert(col.clone());
        }

        Ok((operator, output_columns))
    }

    /// Plans a static result set (e.g., from `obrain.procedures()`).
    #[cfg(feature = "algos")]
    pub(super) fn plan_static_result(
        &self,
        result: obrain_adapters::plugins::AlgorithmResult,
        yield_items: &Option<Vec<crate::query::plan::ProcedureYield>>,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        self.plan_static_result_avec_noeuds(result, yield_items, &[])
    }

    /// Comme [`Self::plan_static_result`], mais les colonnes de résultat
    /// nommées dans `colonnes_noeud` portent des identifiants de NŒUDS : leur
    /// colonne de sortie (alias de `YIELD` compris) n'est pas déclarée
    /// scalaire, et le planificateur la traite comme la variable d'un `MATCH`
    /// (propriétés, résolution du nœud au `RETURN`).
    #[cfg(feature = "algos")]
    pub(super) fn plan_static_result_avec_noeuds(
        &self,
        result: obrain_adapters::plugins::AlgorithmResult,
        yield_items: &Option<Vec<crate::query::plan::ProcedureYield>>,
        colonnes_noeud: &[&str],
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // Determine output columns and column indices
        let (output_columns, column_indices) = if let Some(items) = yield_items {
            let mut cols = Vec::new();
            let mut indices = Vec::new();
            for item in items {
                let idx = result
                    .columns
                    .iter()
                    .position(|c| c == &item.field_name)
                    .ok_or_else(|| {
                        Error::Internal(format!(
                            "YIELD column '{}' not found (available: {})",
                            item.field_name,
                            result.columns.join(", ")
                        ))
                    })?;
                indices.push(idx);
                cols.push(
                    item.alias
                        .clone()
                        .unwrap_or_else(|| item.field_name.clone()),
                );
            }
            (cols, indices)
        } else {
            let indices: Vec<usize> = (0..result.columns.len()).collect();
            (result.columns.clone(), indices)
        };

        // Static result outputs are scalar values, not node/edge IDs — sauf
        // les colonnes que l'appelant déclare porter des nœuds.
        for (col, &src) in output_columns.iter().zip(&column_indices) {
            let est_noeud = result
                .columns
                .get(src)
                .is_some_and(|c| colonnes_noeud.contains(&c.as_str()));
            if est_noeud {
                self.scalar_columns.borrow_mut().remove(col);
            } else {
                self.scalar_columns.borrow_mut().insert(col.clone());
            }
        }

        let operator = Box::new(StaticResultOperator {
            rows: result.rows,
            column_indices,
            row_index: 0,
        });

        Ok((operator, output_columns))
    }

    /// Plans a user-defined procedure call.
    #[cfg(feature = "algos")]
    fn plan_user_procedure(
        &self,
        call: &CallProcedureOp,
        proc_def: &crate::catalog::ProcedureDefinition,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        use crate::query::executor::user_procedure::{ProcedureContext, UserProcedureOperator};

        // Validate argument count
        if call.arguments.len() != proc_def.params.len() {
            return Err(Error::Internal(format!(
                "Procedure '{}' expects {} arguments, got {}",
                proc_def.name,
                proc_def.params.len(),
                call.arguments.len()
            )));
        }

        // Evaluate arguments to values
        let mut arg_values = Vec::new();
        for arg in &call.arguments {
            let val = crate::query::planner::eval_constant_expression(arg)?;
            arg_values.push(val);
        }

        // Build parameter map: param_name -> value
        let mut param_map = std::collections::HashMap::new();
        for (param, value) in proc_def.params.iter().zip(arg_values) {
            param_map.insert(param.0.clone(), value);
        }

        // Determine output columns
        let return_columns: Vec<String> = proc_def.returns.iter().map(|r| r.0.clone()).collect();

        let output_columns = if let Some(yield_items) = &call.yield_items {
            yield_items
                .iter()
                .map(|item| {
                    item.alias
                        .clone()
                        .unwrap_or_else(|| item.field_name.clone())
                })
                .collect()
        } else {
            return_columns.clone()
        };

        let yield_columns = call.yield_items.as_ref().map(|items| {
            items
                .iter()
                .map(|item| item.field_name.clone())
                .collect::<Vec<_>>()
        });

        let operator = Box::new(UserProcedureOperator::new(
            proc_def.body.clone(),
            param_map,
            return_columns,
            yield_columns,
            ProcedureContext {
                store: Arc::clone(&self.store) as Arc<dyn GraphStoreMut>,
                transaction_manager: self.transaction_manager.clone(),
                transaction_id: self.transaction_id,
                viewing_epoch: self.viewing_epoch,
                catalog: self.catalog.clone(),
                session_context: self.session_context.clone(),
            },
        ));

        // Procedure outputs are scalar values, not node/edge IDs
        for col in &output_columns {
            self.scalar_columns.borrow_mut().insert(col.clone());
        }

        Ok((operator, output_columns))
    }

    /// Resolves a catalog introspection procedure by name.
    ///
    /// Supports `db.labels`, `db.relationshipTypes`, `db.propertyKeys`,
    /// `db.schema`, and `db.indexes` (also with `obrain.` prefix).
    #[cfg(feature = "algos")]
    fn plan_catalog_procedure(
        &self,
        name: &str,
    ) -> Option<obrain_adapters::plugins::AlgorithmResult> {
        use obrain_adapters::plugins::AlgorithmResult;
        use obrain_common::types::Value;

        match name {
            "db.labels" | "obrain.labels" => {
                let labels = self.store.all_labels();
                let mut result = AlgorithmResult::new(vec!["label".to_string()]);
                for label in labels {
                    result.rows.push(vec![Value::String(label.into())]);
                }
                Some(result)
            }
            "db.relationshipTypes" | "obrain.relationshipTypes" => {
                let types = self.store.all_edge_types();
                let mut result = AlgorithmResult::new(vec!["relationshipType".to_string()]);
                for t in types {
                    result.rows.push(vec![Value::String(t.into())]);
                }
                Some(result)
            }
            "db.propertyKeys" | "obrain.propertyKeys" => {
                let keys = self.store.all_property_keys();
                let mut result = AlgorithmResult::new(vec!["propertyKey".to_string()]);
                for key in keys {
                    result.rows.push(vec![Value::String(key.into())]);
                }
                Some(result)
            }
            _ => None,
        }
    }

    /// Plans an ADD LABEL operator.
    pub(super) fn plan_add_label(
        &self,
        add_label: &AddLabelOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (input_op, columns) = self.plan_operator(&add_label.input)?;
        self.exiger_un_noeud("SET d'une étiquette", &add_label.variable, &add_label.input)?;

        // Find the node column
        let node_column = columns
            .iter()
            .position(|c| c == &add_label.variable)
            .ok_or_else(|| {
                Error::Internal(format!(
                    "Variable '{}' not found for ADD LABEL",
                    add_label.variable
                ))
            })?;

        // Output schema preserves input schema (passes through)
        let output_schema: Vec<LogicalType> = self.pass_through_schema(&columns);
        let output_columns = columns.clone();

        let mut op = AddLabelOperator::new(
            Arc::clone(&self.store),
            input_op,
            node_column,
            add_label.labels.clone(),
            output_schema,
        )
        .with_transaction_context(self.viewing_epoch, self.transaction_id);
        if let Some(ref validator) = self.validator {
            op = op.with_validator(Arc::clone(validator));
        }
        if let Some(ref tracker) = self.write_tracker {
            op = op.with_write_tracker(Arc::clone(tracker));
        }

        Ok((Box::new(op), output_columns))
    }

    /// Plans a REMOVE LABEL operator.
    pub(super) fn plan_remove_label(
        &self,
        remove_label: &RemoveLabelOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (input_op, columns) = self.plan_operator(&remove_label.input)?;
        self.exiger_un_noeud(
            "REMOVE d'une étiquette",
            &remove_label.variable,
            &remove_label.input,
        )?;

        // Find the node column
        let node_column = columns
            .iter()
            .position(|c| c == &remove_label.variable)
            .ok_or_else(|| {
                Error::Internal(format!(
                    "Variable '{}' not found for REMOVE LABEL",
                    remove_label.variable
                ))
            })?;

        // Output schema preserves input schema (passes through)
        let output_schema: Vec<LogicalType> = self.pass_through_schema(&columns);
        let output_columns = columns.clone();

        let mut op = RemoveLabelOperator::new(
            Arc::clone(&self.store),
            input_op,
            node_column,
            remove_label.labels.clone(),
            output_schema,
        )
        .with_transaction_context(self.viewing_epoch, self.transaction_id);
        if let Some(ref tracker) = self.write_tracker {
            op = op.with_write_tracker(Arc::clone(tracker));
        }

        Ok((Box::new(op), output_columns))
    }

    /// Plans a SET PROPERTY operator.
    pub(super) fn plan_set_property(
        &self,
        set_prop: &SetPropertyOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (input_op, columns) = self.plan_operator(&set_prop.input)?;

        // Find the entity column (node or edge variable)
        let entity_column = columns
            .iter()
            .position(|c| c == &set_prop.variable)
            .ok_or_else(|| {
                Error::Internal(format!(
                    "Variable '{}' not found for SET",
                    set_prop.variable
                ))
            })?;

        // Convert properties to PropertySource
        let properties = self.sources_d_un_set(&set_prop.properties, &set_prop.input, &columns)?;

        // Output schema preserves input schema (passes through)
        let output_schema: Vec<LogicalType> = self.pass_through_schema(&columns);
        let output_columns = columns.clone();

        let clause = if set_prop.remove { "REMOVE" } else { "SET" };
        // Ce que le plan prouve, et rien d'autre : ni `set_prop.is_edge` (ce qu'a cru
        // le traducteur) ni les ensembles du planificateur ne décident (obrain#511).
        let sur_une_arete =
            self.cible_ecrite(clause, &set_prop.variable, &set_prop.input)? == Cible::Arete;
        let operator: Box<dyn Operator> = if sur_une_arete {
            let mut op = SetPropertyOperator::new_for_edge(
                Arc::clone(&self.store),
                input_op,
                entity_column,
                properties,
                output_schema,
            )
            .with_replace(set_prop.replace)
            .with_remove(set_prop.remove)
            .with_transaction_context(self.viewing_epoch, self.transaction_id);
            if let Some(ref tracker) = self.write_tracker {
                op = op.with_write_tracker(Arc::clone(tracker));
            }
            if let Some(ref validator) = self.validator {
                op = op.with_validator(Arc::clone(validator));
            }
            Box::new(op)
        } else {
            let mut op = SetPropertyOperator::new_for_node(
                Arc::clone(&self.store),
                input_op,
                entity_column,
                properties,
                output_schema,
            )
            .with_replace(set_prop.replace)
            .with_remove(set_prop.remove)
            .with_transaction_context(self.viewing_epoch, self.transaction_id);
            if let Some(ref tracker) = self.write_tracker {
                op = op.with_write_tracker(Arc::clone(tracker));
            }
            if let Some(ref validator) = self.validator {
                op = op.with_validator(Arc::clone(validator));
            }
            Box::new(op)
        };

        Ok((operator, output_columns))
    }

    /// À droite de `SET n = …` ou `SET n += …`, une entité vaut la carte de ses propriétés :
    /// `m` devient `properties(m)`.
    ///
    /// # Errors
    ///
    /// L'expression rend une entité, mais n'est pas une variable : `properties` ne sait pas
    /// la lire.
    fn copier_une_entite(
        &self,
        expression: &mut LogicalExpression,
        entree: &LogicalOperator,
    ) -> Result<()> {
        let genre = genre_expression(expression, &self.genres_visibles(entree));
        if !matches!(genre, Genre::Noeud | Genre::Arete) {
            return Ok(());
        }
        if !matches!(expression, LogicalExpression::Variable(_)) {
            return Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                "SET ne copie une entité que si elle a un nom : la nommer d'abord avec WITH",
            )));
        }
        *expression = LogicalExpression::FunctionCall {
            name: "properties".to_string(),
            args: vec![expression.clone()],
            distinct: false,
        };
        Ok(())
    }

    /// Les sources des propriétés d'un `SET` posé sur `entree`, qui a les colonnes `columns`.
    fn sources_d_un_set(
        &self,
        properties: &[(String, LogicalExpression)],
        entree: &LogicalOperator,
        columns: &[String],
    ) -> Result<Vec<(String, PropertySource)>> {
        let mut properties = properties.to_vec();
        for (name, expr) in &mut properties {
            if name == "*" {
                self.copier_une_entite(expr, entree)?;
            }
        }
        self.property_sources(&properties, columns)
    }

    /// Les sources des propriétés d'une écriture, sur les colonnes `columns`.
    fn property_sources(
        &self,
        properties: &[(String, LogicalExpression)],
        columns: &[String],
    ) -> Result<Vec<(String, PropertySource)>> {
        (properties.iter())
            .map(|(name, expr)| {
                Ok((
                    name.clone(),
                    self.expression_to_property_source(expr, columns)?,
                ))
            })
            .collect()
    }

    /// Converts a logical expression to a PropertySource.
    pub(super) fn expression_to_property_source(
        &self,
        expr: &LogicalExpression,
        columns: &[String],
    ) -> Result<PropertySource> {
        match expr {
            LogicalExpression::Literal(value) => Ok(PropertySource::Constant(value.clone())),
            LogicalExpression::Variable(name) => {
                let col_idx = columns.iter().position(|c| c == name).ok_or_else(|| {
                    Error::Internal(format!("Variable '{}' not found for property source", name))
                })?;
                Ok(PropertySource::Column(col_idx))
            }
            LogicalExpression::Property { variable, property } => {
                let col_idx = columns.iter().position(|c| c == variable).ok_or_else(|| {
                    Error::Internal(format!(
                        "Variable '{}' not found for property access '{}.{}'",
                        variable, variable, property
                    ))
                })?;
                Ok(PropertySource::PropertyAccess {
                    column: col_idx,
                    property: property.clone(),
                })
            }
            LogicalExpression::Parameter(name) => {
                // Parameters should be resolved before planning
                // For now, treat as a placeholder
                Ok(PropertySource::Constant(
                    obrain_common::types::Value::String(format!("${}", name).into()),
                ))
            }
            _ => {
                if let Some(value) = Self::try_fold_expression(expr) {
                    Ok(PropertySource::Constant(value))
                } else {
                    // (2026-08-30, vague 4a) Expression composée qui LIT la
                    // ligne — `SET n.x = n.x + 1` — donc non repliable à la
                    // planification. Avant : erreur `Internal`, une frontière
                    // indevinable depuis le langage (`SET n.x = n.y` passait,
                    // `SET n.x = n.y + 1` non). Désormais : le MÊME évaluateur
                    // que les filtres et projections (arithmétique gardée,
                    // comparateur canonique compris), évalué par ligne sur
                    // l'état d'AVANT l'écriture — les opérateurs de mutation
                    // résolvent toutes les sources d'une ligne avant sa
                    // première écriture.
                    let variable_columns: HashMap<String, usize> = columns
                        .iter()
                        .enumerate()
                        .map(|(i, name)| (name.clone(), i))
                        .collect();
                    let filter_expr = self.convert_expression(expr)?;
                    let predicate = ExpressionPredicate::new(
                        filter_expr,
                        variable_columns,
                        Arc::clone(&self.store) as Arc<dyn GraphStore>,
                    )
                    .with_transaction_context(self.viewing_epoch, self.transaction_id)
                    .with_session_context(self.session_context.clone());
                    Ok(PropertySource::Expression(Arc::new(predicate)))
                }
            }
        }
    }

    /// Tries to evaluate a constant expression at plan time.
    ///
    /// Recursively folds literals, unary operators, lists, and known function calls
    /// (like `vector()`) into concrete values. Returns `None` if the expression
    /// contains non-constant parts (variables, property accesses, etc.).
    pub(super) fn try_fold_expression(expr: &LogicalExpression) -> Option<Value> {
        match expr {
            LogicalExpression::Literal(v) => Some(v.clone()),
            LogicalExpression::List(items) => {
                let values: Option<Vec<Value>> =
                    items.iter().map(Self::try_fold_expression).collect();
                Some(Value::List(values?.into()))
            }
            LogicalExpression::FunctionCall { name, args, .. } => {
                match name.to_lowercase().as_str() {
                    "vector" => {
                        if args.len() != 1 {
                            return None;
                        }
                        let val = Self::try_fold_expression(&args[0])?;
                        match val {
                            Value::List(items) => {
                                let floats: Vec<f32> = items
                                    .iter()
                                    .filter_map(|v| match v {
                                        Value::Float64(f) => Some(*f as f32),
                                        Value::Int64(i) => Some(*i as f32),
                                        _ => None,
                                    })
                                    .collect();
                                if floats.len() == items.len() {
                                    Some(Value::Vector(floats.into()))
                                } else {
                                    None
                                }
                            }
                            // Already a vector (from all-numeric list folding)
                            Value::Vector(v) => Some(Value::Vector(v)),
                            _ => None,
                        }
                    }
                    "date" | "todate" => {
                        if args.len() != 1 {
                            return None;
                        }
                        let val = Self::try_fold_expression(&args[0])?;
                        match val {
                            Value::String(s) => {
                                obrain_common::types::Date::parse(&s).map(Value::Date)
                            }
                            _ => None,
                        }
                    }
                    "time" | "totime" | "local_time" => {
                        if args.len() != 1 {
                            return None;
                        }
                        let val = Self::try_fold_expression(&args[0])?;
                        match val {
                            Value::String(s) => {
                                obrain_common::types::Time::parse(&s).map(Value::Time)
                            }
                            _ => None,
                        }
                    }
                    "timestamp" => {
                        // Neo4j-compatible: returns milliseconds since Unix epoch as Int64
                        let duration = web_time::SystemTime::now()
                            .duration_since(web_time::UNIX_EPOCH)
                            .unwrap_or(std::time::Duration::ZERO);
                        Some(Value::Int64(duration.as_millis() as i64))
                    }
                    // Zoné comme au runtime (obrain#183) : décalage conservé,
                    // UTC s'il est absent.
                    "datetime" => {
                        if args.len() != 1 {
                            return None;
                        }
                        match Self::try_fold_expression(&args[0])? {
                            Value::String(s) => {
                                obrain_common::types::ZonedDatetime::parse_utc_by_default(&s)
                                    .map(Value::ZonedDatetime)
                            }
                            _ => None,
                        }
                    }
                    "localdatetime" | "local_datetime" | "todatetime" => {
                        if args.len() != 1 {
                            return None;
                        }
                        let val = Self::try_fold_expression(&args[0])?;
                        match val {
                            Value::String(s) => {
                                if let Some(d) = obrain_common::types::Date::parse(&s) {
                                    return Some(Value::Timestamp(d.to_timestamp()));
                                }
                                if let Some(pos) = s.find('T') {
                                    let (date_part, time_part) = (&s[..pos], &s[pos + 1..]);
                                    if let (Some(d), Some(t)) = (
                                        obrain_common::types::Date::parse(date_part),
                                        obrain_common::types::Time::parse(time_part),
                                    ) {
                                        return Some(Value::Timestamp(
                                            obrain_common::types::Timestamp::from_date_time(d, t),
                                        ));
                                    }
                                }
                                None
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                }
            }
            LogicalExpression::Map(entries) => {
                let folded: Option<Vec<(String, Value)>> = entries
                    .iter()
                    .map(|(k, v)| Self::try_fold_expression(v).map(|val| (k.clone(), val)))
                    .collect();
                let folded = folded?;
                let map: std::collections::BTreeMap<obrain_common::types::PropertyKey, Value> =
                    folded
                        .into_iter()
                        .map(|(k, v)| (obrain_common::types::PropertyKey::from(k), v))
                        .collect();
                Some(Value::Map(std::sync::Arc::new(map)))
            }
            LogicalExpression::Unary { op, operand } => {
                let value = Self::try_fold_expression(operand)?;
                match op {
                    UnaryOp::Neg => match value {
                        Value::Int64(n) => Some(Value::Int64(-n)),
                        Value::Float64(f) => Some(Value::Float64(-f)),
                        _ => None,
                    },
                    UnaryOp::Not => match value {
                        Value::Bool(b) => Some(Value::Bool(!b)),
                        _ => None,
                    },
                    UnaryOp::IsNull | UnaryOp::IsNotNull => None,
                }
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Error, QueryErrorKind, delete_column};

    #[test]
    fn delete_column_requires_only_the_target_to_be_unique() {
        let columns = ["x".to_owned(), "x".to_owned(), "y".to_owned()];
        assert_eq!(delete_column(&columns, "y").unwrap(), 2);
        for name in ["x", "missing"] {
            let Error::Query(err) = delete_column(&columns, name).unwrap_err() else {
                panic!("expected a query error for {name}");
            };
            assert_eq!(err.kind, QueryErrorKind::Semantic);
            assert!(err.message.contains(name));
        }
    }
}
