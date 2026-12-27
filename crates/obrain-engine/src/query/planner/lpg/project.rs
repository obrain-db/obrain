//! Projection, RETURN, limit, and skip planning. `ORDER BY` is in `tri`.

use std::borrow::Cow;

use super::genres::{Genre, Noms, genre_expression};
use super::{
    Arc, Error, GraphStore, HashMap, LimitOp, LogicalExpression, LogicalOperator, LogicalType,
    Operator, ProjectExpr, ProjectOperator, Result, ReturnOp, SkipOp, SortOrder, common,
    expression_to_string, value_to_logical_type,
};
use crate::query::plan::{Projection, ReturnItem};
use crate::query::translators::common::variable_porteuse;

/// Ce que le planificateur retient d'une colonne qu'un `WITH` produit.
struct Statut {
    /// Ce qu'elle désigne, si la requête le prouve.
    genre: Genre,
    /// Une valeur, telle quelle au `RETURN`.
    scalaire: bool,
    /// Une arête, d'après les ensembles.
    arete: bool,
    /// Liste d'entités, à résoudre au `RETURN` (obrain#196) : `Some(true)` des arêtes.
    liste: Option<bool>,
}

impl Statut {
    fn est_une_entite(&self) -> bool {
        matches!(self.genre, Genre::Noeud | Genre::Arete)
    }
}

impl super::Planner {
    /// Planifie l'entrée d'une projection. Sans entrée (`RETURN 2 * 3`), une ligne vide.
    pub(super) fn plan_ou_ligne_vide(
        &self,
        entree: &LogicalOperator,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        if matches!(entree, LogicalOperator::Empty) {
            let ligne = obrain_core::execution::operators::single_row::SingleRowOperator::new();
            return Ok((Box::new(ligne), Vec::new()));
        }
        self.plan_operator(entree)
    }

    /// Plans a RETURN clause.
    pub(super) fn plan_return(&self, ret: &ReturnOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (input_op, input_columns) = self.plan_ou_ligne_vide(&ret.input)?;
        let (operator, columns) =
            self.plan_return_with_input(&ret.items, &ret.input, input_op, input_columns)?;

        // Apply DISTINCT if requested
        if ret.distinct {
            let schema = vec![LogicalType::Any; columns.len()];
            Ok(common::build_distinct(operator, columns, None, schema))
        } else {
            Ok((operator, columns))
        }
    }

    /// Un `RETURN` que suit une clause : celui d'un `CALL { … }`, ou d'un énoncé GQL que
    /// prolonge `NEXT`. Ses colonnes servent d'entrée, comme celles d'un `WITH` : un nœud y
    /// reste un nœud.
    ///
    /// Rendu comme le résultat de la requête, il devenait la carte de ses propriétés. Le
    /// `MATCH` qui en partait échouait (« Expected node ID in source column »), un `SET` aussi,
    /// `OPTIONAL MATCH` ne trouvait rien et `type(r)` valait NULL, sans erreur (obrain#582).
    pub(super) fn plan_retour_interieur(
        &self,
        ret: &ReturnOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (input_op, input_columns) = self.plan_ou_ligne_vide(&ret.input)?;
        let (operator, columns) =
            self.projeter_un_retour(&ret.items, &ret.input, input_op, input_columns)?;
        if !ret.distinct {
            return Ok((operator, columns));
        }
        let schema = self.derive_schema_from_columns(&columns);
        Ok(common::build_distinct(operator, columns, None, schema))
    }

    /// Les colonnes d'un `RETURN` intérieur, sur une entrée déjà planifiée : celles d'un `WITH`.
    pub(super) fn projeter_un_retour(
        &self,
        items: &[ReturnItem],
        entree: &LogicalOperator,
        input_op: Box<dyn Operator>,
        input_columns: Vec<String>,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let projetees: Vec<Projection> = (self.sans_etoile(items, entree, &input_columns))
            .iter()
            .map(|item| Projection {
                expression: item.expression.clone(),
                alias: item.alias.clone(),
            })
            .collect();
        self.plan_project_with_input(&projetees, false, entree, input_op, input_columns)
    }

    /// Les colonnes que rend un `RETURN` : `*` vaut pour toutes celles que la requête nomme,
    /// dans l'ordre où `entree` les écrit. Celui des colonnes suit le parcours du motif, qui part
    /// d'où il lit le moins.
    pub(super) fn sans_etoile<'a>(
        &self,
        items: &'a [ReturnItem],
        entree: &LogicalOperator,
        input_columns: &[String],
    ) -> Cow<'a, [ReturnItem]> {
        if !matches!(items, [ReturnItem { expression: LogicalExpression::Variable(n), .. }] if n == "*")
        {
            return Cow::Borrowed(items);
        }
        // Skip internal columns, and the partial-path segment columns of a
        // composed named path (obrain#189): marked by the query's marker.
        let visible = |col: &&String| !col.starts_with('_') && !self.est_colonne_interne(col);
        let mut colonnes: Vec<&String> = Vec::with_capacity(input_columns.len());
        for col in input_columns.iter().filter(visible) {
            // Une jointure porte deux fois la variable qu'elle joint.
            if !colonnes.contains(&col) {
                colonnes.push(col);
            }
        }
        if let Some(ecrites) = super::ancrage::colonnes_ecrites(entree) {
            let rang = |col: &String| ecrites.iter().position(|ecrite| ecrite == col);
            if colonnes.iter().all(|col| rang(col).is_some()) {
                colonnes.sort_by_key(|col| rang(col));
            }
        }
        (colonnes.into_iter())
            .map(|col| ReturnItem {
                expression: LogicalExpression::Variable(col.clone()),
                alias: None,
            })
            .collect()
    }

    /// Plans the projection part of a RETURN clause (without DISTINCT), over an input that is
    /// already planned: `entree` says what its columns stand for.
    pub(super) fn plan_return_with_input(
        &self,
        items: &[ReturnItem],
        entree: &LogicalOperator,
        input_op: Box<dyn Operator>,
        input_columns: Vec<String>,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let items = &*self.sans_etoile(items, entree, &input_columns);

        // Build variable to column index mapping
        let variable_columns: HashMap<String, usize> = input_columns
            .iter()
            .enumerate()
            .map(|(i, name)| (name.clone(), i))
            .collect();

        // Extract column names from return items
        let columns: Vec<String> = items
            .iter()
            .map(|item| {
                item.alias.clone().unwrap_or_else(|| {
                    // Generate a default name from the expression
                    expression_to_string(&item.expression)
                })
            })
            .collect();

        // Ce que désigne chaque variable rendue.
        let noms = self.genres_visibles(entree);

        let mut projections = Vec::with_capacity(items.len());
        let mut output_types = Vec::with_capacity(items.len());
        for item in items {
            let (projection, type_) = match &item.expression {
                LogicalExpression::Variable(name) => {
                    let column = *variable_columns.get(name).ok_or_else(|| {
                        Error::Internal(format!("Variable '{name}' not found in input"))
                    })?;
                    // (obrain#196) `collect(n)` d'entités : résoudre chaque élément.
                    let rendue = if let Some(liste) = self.resolution_liste_entites(name, column) {
                        liste
                    } else if variable_porteuse(name) != name {
                        // La longueur, les nœuds ou les arêtes d'un chemin.
                        ProjectExpr::Column(column)
                    } else {
                        self.rendre_une_variable(name, column, &noms)
                    };
                    (rendue, LogicalType::Any)
                }
                expression => self.projeter_une_expression(expression, &variable_columns)?,
            };
            projections.push(projection);
            output_types.push(type_);
        }

        // Skip ProjectOperator only when all projections are plain Column pass-throughs
        // (i.e., only scalar variables with no reordering). NodeResolve/EdgeResolve
        // always require a ProjectOperator with store access.
        if projections.len() == input_columns.len()
            && (items.iter()).all(|item| matches!(item.expression, LogicalExpression::Variable(_)))
            && (projections.iter().enumerate())
                .all(|(i, p)| matches!(p, ProjectExpr::Column(c) if *c == i))
        {
            return Ok((input_op, columns));
        }
        let operator = Box::new(
            ProjectOperator::with_store(
                input_op,
                projections,
                output_types,
                Arc::clone(&self.store) as Arc<dyn GraphStore>,
            )
            .with_transaction_context(self.viewing_epoch, self.transaction_id)
            .with_read_only(self.read_only)
            .with_session_context(self.session_context.clone()),
        );
        Ok((self.resoudre_items_entites(items, operator), columns))
    }

    /// Projection d'une expression qui n'est pas une variable seule, et le type de sa colonne.
    pub(super) fn projeter_une_expression(
        &self,
        expression: &LogicalExpression,
        variable_columns: &HashMap<String, usize>,
    ) -> Result<(ProjectExpr, LogicalType)> {
        let colonne = |nom: &str| {
            variable_columns
                .get(nom)
                .copied()
                .ok_or_else(|| Error::Internal(format!("Variable '{nom}' not found in input")))
        };
        match expression {
            LogicalExpression::Property { variable, property } => {
                let lecture = ProjectExpr::PropertyAccess {
                    column: colonne(variable)?,
                    property: property.clone(),
                };
                // Property could be any type - use Any/Generic to preserve type
                return Ok((lecture, LogicalType::Any));
            }
            LogicalExpression::Literal(value) => {
                return Ok((
                    ProjectExpr::Constant(value.clone()),
                    value_to_logical_type(value),
                ));
            }
            LogicalExpression::FunctionCall { name, args, .. } => {
                let fonction = name.to_lowercase();
                // `length(p)`, `nodes(p)`, `edges(p)` : le motif qui lie `p` a posé la réponse
                // dans une colonne.
                let (prefixe, type_) = match fonction.as_str() {
                    "length" => ("_path_length_", LogicalType::Int64),
                    "nodes" => ("_path_nodes_", LogicalType::Any),
                    "edges" | "relationships" => ("_path_edges_", LogicalType::Any),
                    _ => ("", LogicalType::String),
                };
                match args.as_slice() {
                    [LogicalExpression::Variable(relation)] if fonction == "type" => {
                        let column = colonne(relation)?;
                        return Ok((ProjectExpr::EdgeType { column }, type_));
                    }
                    [LogicalExpression::Variable(chemin)] if !prefixe.is_empty() => {
                        if let Some(&posee) = variable_columns.get(&format!("{prefixe}{chemin}")) {
                            return Ok((ProjectExpr::Column(posee), type_));
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        let evaluee = ProjectExpr::Expression {
            expr: self.convert_expression(expression)?,
            variable_columns: variable_columns.clone(),
        };
        Ok((evaluee, LogicalType::Any))
    }

    /// Projection d'une variable au `RETURN` : le nœud ou l'arête qu'elle désigne,
    /// ou sa valeur telle quelle. Une entité déjà matérialisée (rendue par un
    /// `CALL`, ou venue d'une autre base) traverse la résolution inchangée.
    fn rendre_une_variable(&self, name: &str, column: usize, noms: &Noms) -> ProjectExpr {
        match self.sorte_d_entite(name, noms) {
            Some(true) => ProjectExpr::EdgeResolve { column },
            Some(false) => ProjectExpr::NodeResolve { column },
            None => ProjectExpr::Column(column),
        }
    }

    /// Plans a project operator (for WITH clause).
    pub(super) fn plan_project(
        &self,
        project: &crate::query::plan::ProjectOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (input_op, input_columns) = self.plan_ou_ligne_vide(&project.input)?;
        self.plan_project_with_input(
            &project.projections,
            project.pass_through_input,
            &project.input,
            input_op,
            input_columns,
        )
    }

    /// Comme [`Self::plan_project`], sur une entrée déjà planifiée : `entree` dit ce que
    /// désignent ses colonnes.
    pub(super) fn plan_project_with_input(
        &self,
        projetees: &[Projection],
        pass_through_input: bool,
        entree: &LogicalOperator,
        input_op: Box<dyn Operator>,
        input_columns: Vec<String>,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // Build variable to column index mapping
        let variable_columns: HashMap<String, usize> = input_columns
            .iter()
            .enumerate()
            .map(|(i, name)| (name.clone(), i))
            .collect();

        // Build projections and new column names
        let capacity = if pass_through_input {
            input_columns.len() + projetees.len()
        } else {
            projetees.len()
        };
        let mut projections = Vec::with_capacity(capacity);
        let mut output_types = Vec::with_capacity(capacity);
        let mut output_columns = Vec::with_capacity(capacity);
        // (obrain#189, T8) Variables recopiées SOUS LEUR NOM (`WITH p`). Si l'une d'elles
        // est un alias de chemin, ses colonnes cachées doivent la suivre, sinon
        // `length(p)` après le `WITH` ne trouve plus `_path_length_p`. Paires
        // (source, sortie) : `WITH p AS q` reporte `_path_length_p` sous `_path_length_q`.
        let mut variables_recopiees: Vec<(String, String)> = Vec::new();

        // When pass_through_input is set (e.g. LET clause), first pass through
        // all existing input columns so they remain accessible to downstream
        // operators. The explicit projections are then appended as new columns.
        if pass_through_input {
            for (idx, col_name) in input_columns.iter().enumerate() {
                projections.push(ProjectExpr::Column(idx));
                output_types.push(LogicalType::Any);
                output_columns.push(col_name.clone());
            }
        }

        // Ce que désigne chaque nom de l'ENTRÉE. Les statuts des colonnes produites
        // ne sont notés qu'après la boucle : dans `WITH r AS b, b AS r`, `b` se lit
        // encore comme avant quand vient son tour.
        let noms = self.genres_visibles(entree);
        let mut statuts: Vec<(String, Statut)> = Vec::with_capacity(projetees.len());

        for projection in projetees {
            // Determine the output column name (alias or expression string)
            let col_name = projection
                .alias
                .clone()
                .unwrap_or_else(|| expression_to_string(&projection.expression));
            let statut = self.statut_de_colonne(
                &projection.expression,
                genre_expression(&projection.expression, &noms),
            );

            match &projection.expression {
                LogicalExpression::Variable(name) => {
                    let col_idx = *variable_columns.get(name).ok_or_else(|| {
                        Error::Internal(format!("Variable '{}' not found in input", name))
                    })?;
                    projections.push(ProjectExpr::Column(col_idx));
                    // ── LE TYPE D'UNE VARIABLE PROJETÉE N'EST PAS TOUJOURS UN NŒUD ──
                    // Défaut mesuré le 2026-09-17 : cette ligne disait
                    // `LogicalType::Node` pour TOUTE variable projetée. Un nœud est
                    // bien le cas le plus fréquent, mais une variable de projection
                    // porte aussi des SCALAIRES (résultat d'agrégat, propriété
                    // calculée, alias) — et le type déclaré décide du VECTEUR de
                    // sortie. Recopier une liste (`WITH collect(n.v) AS vals RETURN
                    // vals`) dans un vecteur de nœuds la perdait silencieusement :
                    // mesuré, `RETURN vals` rendait `Int64(0)` et `size(vals)` rendait
                    // null, alors que la même requête en Cypher rendait `[10, 20]`
                    // (Cypher passe par un autre chemin de planification). Le plan,
                    // lui, portait la bonne valeur : c'est la COPIE qui la perdait.
                    //
                    // L'information existe déjà dans le planificateur (les mêmes
                    // ensembles que le conventionnel « ni scalaire ni arête ⇒ nœud »),
                    // et le planificateur d'agrégats y inscrit ses colonnes de sortie.
                    // On s'en sert au lieu de la supposer.
                    output_types.push(if statut.est_une_entite() {
                        statut.genre.type_de_colonne()
                    } else if statut.scalaire {
                        // GÉNÉRIQUE : accepte nombres, chaînes ET listes. Un type
                        // scalaire précis (Int64) perdrait les autres.
                        LogicalType::Any
                    } else if statut.arete {
                        LogicalType::Edge
                    } else {
                        LogicalType::Node
                    });
                }
                LogicalExpression::Property { variable, property } => {
                    let col_idx = *variable_columns.get(variable).ok_or_else(|| {
                        Error::Internal(format!("Variable '{}' not found in input", variable))
                    })?;
                    projections.push(ProjectExpr::PropertyAccess {
                        column: col_idx,
                        property: property.clone(),
                    });
                    // Une propriété est une valeur ; le champ d'une carte
                    // (`WITH {e: r} AS m WITH m.e AS q`) peut être une entité.
                    output_types.push(statut.genre.type_de_colonne());
                }
                LogicalExpression::Literal(value) => {
                    projections.push(ProjectExpr::Constant(value.clone()));
                    output_types.push(value_to_logical_type(value));
                }
                _ => {
                    // For complex expressions, use full expression evaluation
                    let filter_expr = self.convert_expression(&projection.expression)?;
                    projections.push(ProjectExpr::Expression {
                        expr: filter_expr,
                        variable_columns: variable_columns.clone(),
                    });
                    // `head(rs)`, `coalesce(r, null)`, `CASE … THEN r END` : la
                    // valeur n'est plus qu'un entier, sa colonne dit de quelle sorte.
                    output_types.push(statut.genre.type_de_colonne());
                }
            }

            if let LogicalExpression::Variable(source) = &projection.expression {
                variables_recopiees.push((source.clone(), col_name.clone()));
            }
            statuts.push((col_name.clone(), statut));
            output_columns.push(col_name);
        }
        for (nom, statut) in &statuts {
            self.noter_une_colonne(nom, statut);
        }

        // (obrain#189, T8) Un chemin nommé traverse un `WITH` : on reporte ses trois
        // colonnes cachées. Rien n'est ajouté pour une variable qui n'est pas un chemin
        // (aucune colonne `_path_*_<nom>` en entrée), ni si la colonne existe déjà
        // (`pass_through_input`).
        for (source, sortie) in &variables_recopiees {
            for prefixe in ["_path_length_", "_path_nodes_", "_path_edges_"] {
                let cachee = format!("{prefixe}{sortie}");
                if output_columns.contains(&cachee) {
                    continue;
                }
                if let Some(&idx) = variable_columns.get(&format!("{prefixe}{source}")) {
                    projections.push(ProjectExpr::Column(idx));
                    output_types.push(LogicalType::Any);
                    output_columns.push(cachee);
                }
            }
        }

        let operator = Box::new(
            ProjectOperator::with_store(
                input_op,
                projections,
                output_types,
                Arc::clone(&self.store) as Arc<dyn GraphStore>,
            )
            .with_transaction_context(self.viewing_epoch, self.transaction_id)
            .with_read_only(self.read_only)
            .with_session_context(self.session_context.clone()),
        );

        Ok((operator, output_columns))
    }

    /// Ce qu'il faut retenir d'une colonne qui porte la valeur de `expression`.
    fn statut_de_colonne(&self, expression: &LogicalExpression, genre: Genre) -> Statut {
        let (scalaire, arete) = match expression {
            LogicalExpression::Variable(source) => (
                self.scalar_columns.borrow().contains(source)
                    || matches!(
                        genre,
                        Genre::Valeur | Genre::Liste(_) | Genre::Carte(..) | Genre::Chemin
                    ),
                self.edge_columns.borrow().contains(source),
            ),
            // Le résultat d'une expression est une valeur, sauf preuve du contraire.
            _ => (true, false),
        };
        Statut {
            genre,
            scalaire,
            arete,
            // Une tranche, un filtre ou une concaténation de listes d'entités en
            // reste une.
            liste: self.genre_liste_entites(expression),
        }
    }

    /// Retient ce que porte la colonne `nom`, qu'un `WITH` vient de produire.
    fn noter_une_colonne(&self, nom: &str, statut: &Statut) {
        if self.noter_une_entite(nom, &statut.genre) {
            return;
        }
        if statut.scalaire {
            self.scalar_columns.borrow_mut().insert(nom.to_string());
        } else if statut.arete {
            self.edge_columns.borrow_mut().insert(nom.to_string());
        }
        self.oublier_liste_entites(nom);
        match statut.liste {
            Some(true) => {
                self.edge_list_columns.borrow_mut().insert(nom.to_string());
            }
            Some(false) => {
                self.node_list_columns.borrow_mut().insert(nom.to_string());
            }
            None => {}
        }
    }

    /// Plans a LIMIT operator.
    pub(super) fn plan_limit(&self, limit: &LimitOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // Un `CountExpr::Parameter` encore présent ici signifie que la
        // requête portait `LIMIT $k` mais qu'aucun paramètre n'a été fourni
        // (chemin `execute()` sans substitution). Erreur propre plutôt que
        // le panic de `count.value()` plus bas.
        limit.count.try_value().map_err(|msg| {
            Error::Query(obrain_common::utils::error::QueryError::new(
                obrain_common::utils::error::QueryErrorKind::Semantic,
                msg,
            ))
        })?;
        // Les K nœuds les plus reliés : le même plan, sur ces nœuds seuls.
        if self.restriction_scan.borrow().is_none()
            && let Some(restriction) = super::typed_degree_rewrite::les_plus_relies(self, limit)
        {
            *self.restriction_scan.borrow_mut() = Some(restriction);
            let planifie = self.plan_limit(limit);
            *self.restriction_scan.borrow_mut() = None;
            return planifie;
        }

        // T17h+ fast-path : `Limit(N) → NodeScan(label)` (no Sort, no Filter
        // in between). We can push the LIMIT down into the scan via
        // `nodes_by_label_capped`. Without this, the scan iterates every
        // slot of the store (1.35M for `po`) before the LimitOperator on
        // top trims to N — observed 3-9s on big labels.
        //
        // SAFETY constraints (any of these → fall through to generic plan) :
        //  - Input is NOT a direct NodeScan (could be Filter, Sort, Aggregate…)
        //  - NodeScan has its own child input (cross-join pattern)
        //  - count == 0 (degenerate)
        // T17i : the fast-path below only ever matched `Limit → NodeScan`, a
        // shape the GQL translator never produces — it applies `wrap_return`
        // BEFORE `wrap_skip`/`wrap_limit`, so a real query is always
        // `Limit → Return → NodeScan`. The push-down was therefore dead code
        // for every user query: `MATCH (n:SupervisorObjective) RETURN n.id
        // LIMIT 5` measured 447 ms on 31 357 nodes because the scan
        // materialised the whole label before the LimitOperator trimmed to 5.
        //
        // We push the LIMIT *under* the projection when the projection is
        // row-preserving, then let the recursion hit the NodeScan fast-path.
        // Row-preserving means, structurally :
        //  - not DISTINCT (DISTINCT can collapse rows → N inputs may yield <N)
        //  - every item is a plain variable or property read. Any other shape
        //    (function call, subquery…) may not be 1:1, and the aggregate path
        //    builds an Aggregate node under the Return anyway, so requiring a
        //    direct NodeScan already excludes it.
        if limit.count.value() > 0
            && let crate::query::plan::LogicalOperator::Return(ret) = limit.input.as_ref()
            && !ret.distinct
            && ret.items.iter().all(|item| {
                matches!(
                    &item.expression,
                    LogicalExpression::Variable(_) | LogicalExpression::Property { .. }
                )
            })
            && let crate::query::plan::LogicalOperator::NodeScan(scan) = ret.input.as_ref()
            && scan.input.is_none()
        {
            // (2026-09-11) L'EXIGENCE D'ETIQUETTE EST LEVEE. Elle valait
            // `scan.label.is_some()` et rendait ce chemin inapplicable a
            // `MATCH (n) RETURN ... LIMIT k` — la forme exacte du `LIMIT 30`
            // de production, qui payait donc 3,5 millions de slots pour 30
            // lignes.
            //
            // CE QUI TIENT LA SURETE, ce n'est pas l'etiquette : c'est la
            // FORME STRUCTURELLE exigee juste au-dessus. `ret.input` doit
            // etre un `NodeScan` DIRECT. Un `WHERE` construit un
            // `LogicalOperator::Filter` — un variant distinct, qui ne peut
            // pas s'unifier avec `NodeScan` et fait donc tomber la requete
            // dans le plan generique. Verifie aussi cote structure :
            // `NodeScanOp` ne porte AUCUN predicat (variable, label, input,
            // pushdown_hint) — il ne peut pas cacher un filtre. Idem pour
            // Sort, Join, Aggregate, Distinct, tous des variants distincts,
            // et `ret.distinct` est deja exclu.
            //
            // Autrement dit le plafond ne descend que si RIEN entre le scan
            // et le LIMIT ne reduit le nombre de lignes.
            let pushed = LogicalOperator::Return(ReturnOp {
                items: ret.items.clone(),
                distinct: ret.distinct,
                input: Box::new(LogicalOperator::Limit(LimitOp {
                    count: limit.count.clone(),
                    input: ret.input.clone(),
                })),
            });
            let (input_op, columns) = self.plan_operator(&pushed)?;
            let schema = self.derive_schema_from_columns(&columns);
            return Ok(crate::query::planner::common::build_limit(
                input_op,
                columns,
                limit.count.value(),
                schema,
            ));
        }

        // (NATIF-J6) ROUTE ORDER BY <prop> LIMIT k VIA L INDEX ORDONNE PAR
        // VALEUR : lit ~k slots au lieu de N. Prend le pas sur la descente de
        // limite ci-dessous ; si non eligible, elle rend None et le heap borne
        // (identique a l'ancien comportement) reprend la main.
        if self.lecture_precoce_permise()
            && let Some(result) = self.try_plan_order_by_index(limit)
        {
            return Ok(result);
        }

        // (2026-08-21) DESCENTE DE LA LIMITE DANS LE TRI.
        //
        // `SortOperator` matérialisait TOUT et triait TOUT, quelle que soit la
        // limite au-dessus. Mesuré sur la forme de production
        // `ORDER BY … LIMIT k` : `LIMIT 8` coûtait 126,2 ms et `LIMIT 20000`
        // 129,4 ms — un rapport de 0,98. Rendre huit lignes coûtait le prix de
        // seize mille.
        //
        // POURQUOI C'EST SÛR. `bounded_top_k` porte sa preuve : l'ordre utilisé
        // est (clés de tri, ordinal d'arrivée). Les ordinaux étant distincts,
        // cet ordre est TOTAL — aucune paire n'est égale, donc les k plus
        // petits forment un ensemble unique dans une séquence unique. Or un tri
        // stable produit exactement cette séquence. Le borné rend donc le
        // préfixe exact du complet, ex æquo compris
        // (`test_limit_matches_full_sort_prefix_*`).
        //
        // POURQUOI SEULEMENT UN `Sort` DIRECT. Un `Skip(s)` intercalé ferait de
        // la limite utile `s + k`, pas `k` ; un `Distinct` au-dessus du tri
        // pourrait réduire le nombre de lignes et en exiger plus que k. Ces
        // formes tombent dans le chemin générique, où rien ne change.
        //
        // L'enveloppe `build_limit` est CONSERVÉE — même prudence que les
        // chemins rapides voisins : la borne du tri est une optimisation, pas
        // le contrat de sortie.
        if limit.count.value() > 0
            && let crate::query::plan::LogicalOperator::Sort(sort) = limit.input.as_ref()
        {
            let (input_op, columns) = self.plan_sort(sort, Some(limit.count.value()))?;
            let schema = self.derive_schema_from_columns(&columns);
            return Ok(crate::query::planner::common::build_limit(
                input_op,
                columns,
                limit.count.value(),
                schema,
            ));
        }

        // Meme leve d'exigence que le chemin A, meme justification : c'est le
        // `NodeScan` DIRECT sous le `Limit` qui porte la surete, pas
        // l'etiquette. Le cas sans etiquette emprunte
        // `ScanOperator::new` + `with_max_rows`, que `load_batch` route vers
        // `node_ids_capped` sous ses trois gardes.
        if let crate::query::plan::LogicalOperator::NodeScan(scan) = limit.input.as_ref()
            && scan.input.is_none()
            && limit.count.value() > 0
        {
            let store = std::sync::Arc::clone(&self.store)
                as std::sync::Arc<dyn crate::query::planner::lpg::GraphStore>;
            let base = match &scan.label {
                Some(label) => crate::query::planner::lpg::ScanOperator::with_label(store, label),
                None => crate::query::planner::lpg::ScanOperator::new(store),
            };
            let scan_op = base
                .with_max_rows(limit.count.value())
                .with_transaction_context(self.viewing_epoch, self.transaction_id);
            let scan_box: Box<dyn Operator> = Box::new(scan_op);
            // Still wrap in a LIMIT operator for safety (the cap is a
            // store-level hint, but visibility filtering or
            // chunk-boundary effects can produce slightly more rows).
            let columns = vec![scan.variable.clone()];
            let schema = self.derive_schema_from_columns(&columns);
            return Ok(crate::query::planner::common::build_limit(
                scan_box,
                columns,
                limit.count.value(),
                schema,
            ));
        }

        // (LIMIT-croissant) `Limit -> [Return|Project] -> Expand -> NodeScan` :
        // pose un plafond sur le scan source. Le scan le fait croître tant que
        // le consommateur n'a pas `limit` lignes (jamais de sous-livraison) —
        // un `LIMIT k` sur une expansion cesse de balayer tous les nœuds.
        if limit.count.value() > 0
            && let Some(var) = Self::cap_expand_scan_variable(&limit.input)
        {
            *self.limit_scan_cap.borrow_mut() = Some((var, limit.count.value()));
        }
        let planned = self.plan_operator(&limit.input);
        *self.limit_scan_cap.borrow_mut() = None;
        let (input_op, columns) = planned?;
        let schema = self.derive_schema_from_columns(&columns);
        Ok(crate::query::planner::common::build_limit(
            input_op,
            columns,
            limit.count.value(),
            schema,
        ))
    }

    /// (LIMIT-croissant) Variable du `NodeScan` NU atteint par
    /// `Limit -> [Return|Project] -> Expand(1 saut) -> NodeScan`, ou `None`.
    /// Sert à poser un plafond croissant sur ce scan pour un `LIMIT k`.
    fn cap_expand_scan_variable(op: &crate::query::plan::LogicalOperator) -> Option<String> {
        let mut cur = op;
        loop {
            match cur {
                crate::query::plan::LogicalOperator::Return(r) => cur = r.input.as_ref(),
                crate::query::plan::LogicalOperator::Project(p) => cur = p.input.as_ref(),
                _ => break,
            }
        }
        if let crate::query::plan::LogicalOperator::Expand(exp) = cur
            && exp.une_seule_relation()
            && let crate::query::plan::LogicalOperator::NodeScan(scan) = exp.input.as_ref()
            && scan.input.is_none()
        {
            return Some(scan.variable.clone());
        }
        None
    }

    /// (NATIF-J6) Route `ORDER BY n.<prop> [ASC|DESC] LIMIT k` via l'index
    /// ORDONNE PAR VALEUR : au lieu de balayer les N noeuds puis d'en garder k
    /// (heap borne), on demande a l'index les k NodeId extremes et on les
    /// injecte comme feuille (`NodeListOperator`) SOUS la meme projection et le
    /// meme `SortOperator.with_limit(k)`. Le resultat est donc IDENTIQUE au tri
    /// complet (memes lignes, meme ordre, ex-aequo compris — le tri final
    /// depart par la valeur puis l'ordre d'arrivee = slot, comme le heap), mais
    /// ne lit que ~k slots.
    ///
    /// `None` (repli sur le heap borne, jamais faux) des qu'une condition
    /// manque : transaction active ou ecritures en attente (le jeu visible
    /// pourrait differer du jeu committe), cle de tri multiple ou non-Property,
    /// entree qui n'est pas un NodeScan NU de la meme variable (WHERE, label,
    /// entree propre, DISTINCT), propriete non indexee par valeur, ou NULL
    /// possibles en TETE du resultat (placement NULLS FIRST sur store mixte) —
    /// voir la garde NULL NATIF-J6B ci-dessous : en NULLS LAST la route reste
    /// engagee malgre les NULLs des que l'index rend k ids.
    fn try_plan_order_by_index(&self, limit: &LimitOp) -> Option<(Box<dyn Operator>, Vec<String>)> {
        let k = limit.count.try_value().ok()?;
        if k == 0 {
            return None;
        }
        // Sans ecriture en attente et EN VUE DE L'EPOQUE COURANTE, le jeu
        // visible == le jeu vivant committe == le contenu de l'index : aucun
        // filtrage de visibilite n'est requis (donc pas d'over-fetch). Une
        // transaction de LECTURE seule est admise (comme les fast-paths count /
        // min-max, qui ne gardent que has_pending_writes) ; une vue time-travel
        // (epoque != courante) ou des ecritures en attente font renoncer.
        // (NATIF-J8) Garde consciente de l'EPOQUE DE L'INDEX. En plus des deux
        // conditions historiques (aucune ecriture en attente ; vue au present),
        // on exige que l'index ORDONNE PAR VALEUR couvre TOUT l'etat committe
        // courant. `has_pending_writes` seul etait aveugle aux ecritures
        // auto-commit (SYSTEM), qui commitent sans l'armer mais font avancer le
        // WAL : l'index (bati sur disque) restait en retard sur la requete et
        // pouvait rendre une ligne perimee/disparue. `couvre_courant`
        // reconfronte FRAICHEMENT les ancres de l'index a l'etat present ; des
        // qu'une ecriture a suivi la derniere fusion, il rend faux -> balayage.
        if self.store.has_pending_writes()
            || self.viewing_epoch != self.store.current_epoch()
            || !self.store.index_ord_valeur_couvre_courant()
        {
            return None;
        }
        let LogicalOperator::Sort(sort) = limit.input.as_ref() else {
            return None;
        };
        if sort.keys.len() != 1 {
            return None;
        }
        let LogicalExpression::Property { variable, property } = &sort.keys[0].expression else {
            return None;
        };
        // L'entree du tri doit descendre DIRECTEMENT sur un NodeScan NU de la
        // meme variable : `Sort -> Return(non distinct) -> NodeScan` ou
        // `Sort -> NodeScan`. Un Filter (WHERE), un label, une entree propre ou
        // un DISTINCT font renoncer (variants distincts, ne s'unifient pas).
        let scan_ok = match sort.input.as_ref() {
            LogicalOperator::Return(ret) if !ret.distinct => matches!(
                ret.input.as_ref(),
                LogicalOperator::NodeScan(s)
                    if s.input.is_none() && s.label.is_none() && &s.variable == variable
            ),
            LogicalOperator::NodeScan(s) => {
                s.input.is_none() && s.label.is_none() && &s.variable == variable
            }
            _ => false,
        };
        if !scan_ok {
            return None;
        }
        // GARDE NULL (NATIF-J6B) : l'index ne porte que les valeurs non-null.
        // Placement effectif des NULL = clause explicite, sinon defaut par
        // direction (convention PostgreSQL/Neo4j : ASC->LAST, DESC->FIRST).
        //
        // * NULLS LAST : les NULL sortent en QUEUE du tri ; les k premieres
        //   lignes sont les k valeurs non-null extremes. La route est EXACTE
        //   des que l'index rend k ids — MEME en presence de NULLs (store
        //   mixte, la forme de production). S'il en rend moins, des NULL
        //   completeraient la queue du resultat => repli.
        // * NULLS FIRST : les NULL sortent en TETE, l'index ne peut pas les
        //   servir => route seulement si AUCUN NULL (nb == node_count) — ce
        //   qui ne tient pas sur un store mixte => repli, jamais faux.
        let ascending = matches!(sort.keys[0].order, SortOrder::Ascending);
        let nulls_en_queue = match sort.keys[0].nulls {
            Some(crate::query::plan::NullsOrdering::Last) => true,
            Some(crate::query::plan::NullsOrdering::First) => false,
            None => ascending,
        };
        if !nulls_en_queue
            && self.store.nb_valeurs_ordonnees(property) != Some(self.store.node_count())
        {
            return None;
        }
        let ids = if ascending {
            self.store.premiers_k_ordonnes(property, k)?
        } else {
            self.store.derniers_k_ordonnes(property, k)?
        };
        // NULLS LAST : il faut k ids pleins — ou tout le store si
        // node_count < k, cas ou s'il existe des NULLs on a nb < node_count et
        // cette meme borne fait replier. NULLS FIRST : sans NULL (garde
        // ci-dessus), l'index rend min(k, node_count).
        if ids.len() < k.min(self.store.node_count()) {
            return None;
        }
        // Injecte la feuille et laisse le plan de tri INCHANGE l'envelopper —
        // c'est ce qui garantit l'identite des resultats.
        *self.restriction_scan.borrow_mut() = Some((variable.clone(), ids));
        let planned = self.plan_sort(sort, Some(k));
        *self.restriction_scan.borrow_mut() = None;
        let (input_op, columns) = planned.ok()?;
        let schema = self.derive_schema_from_columns(&columns);
        Some(crate::query::planner::common::build_limit(
            input_op, columns, k, schema,
        ))
    }

    /// Plans a SKIP operator.
    pub(super) fn plan_skip(&self, skip: &SkipOp) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // Même garde que `plan_limit` : `SKIP $k` sans paramètre fourni doit
        // échouer proprement, pas paniquer dans `count.value()`.
        skip.count.try_value().map_err(|msg| {
            Error::Query(obrain_common::utils::error::QueryError::new(
                obrain_common::utils::error::QueryErrorKind::Semantic,
                msg,
            ))
        })?;
        let (input_op, columns) = self.plan_operator(&skip.input)?;
        let schema = self.derive_schema_from_columns(&columns);
        Ok(crate::query::planner::common::build_skip(
            input_op,
            columns,
            skip.count.value(),
            schema,
        ))
    }

    /// (obrain#196, D1) Projection de sortie d'une colonne `collect(n)` /
    /// `collect(r)` d'entités : chaque identifiant de la liste est résolu en
    /// nœud ou en arête, comme `RETURN n` le fait hors agrégation. `None` pour
    /// toute autre colonne.
    fn resolution_liste_entites(&self, name: &str, column: usize) -> Option<ProjectExpr> {
        if self.node_list_columns.borrow().contains(name) {
            Some(ProjectExpr::NodeListResolve { column })
        } else if self.edge_list_columns.borrow().contains(name) {
            Some(ProjectExpr::EdgeListResolve { column })
        } else {
            None
        }
    }

    /// (obrain#196, D1) Genre de l'expression si elle rend une LISTE
    /// d'identifiants d'entités : `Some(false)` nœuds, `Some(true)` arêtes.
    ///
    /// Formes reconnues, celles des requêtes de PO : la colonne d'un
    /// `collect` d'entités, sa tranche (`l[0..3]`), un filtre qui garde les
    /// éléments (`[x IN l WHERE …]`) et la concaténation de deux listes du
    /// même genre (`a + b`). Toute autre forme rend `None` : sa valeur sort
    /// telle quelle, comme avant.
    pub(super) fn genre_liste_entites(&self, expr: &LogicalExpression) -> Option<bool> {
        match expr {
            LogicalExpression::Variable(v) => {
                if self.node_list_columns.borrow().contains(v) {
                    Some(false)
                } else if self.edge_list_columns.borrow().contains(v) {
                    Some(true)
                } else {
                    None
                }
            }
            LogicalExpression::SliceAccess { base, .. } => self.genre_liste_entites(base),
            LogicalExpression::ListComprehension {
                variable,
                list_expr,
                map_expr,
                ..
            } if matches!(map_expr.as_ref(), LogicalExpression::Variable(m) if m == variable) => {
                self.genre_liste_entites(list_expr)
            }
            LogicalExpression::Binary {
                left,
                op: super::BinaryOp::Add | super::BinaryOp::Concat,
                right,
            } => {
                let g = self.genre_liste_entites(left)?;
                (self.genre_liste_entites(right)? == g).then_some(g)
            }
            _ => None,
        }
    }

    /// (obrain#196, D1) Genre de l'expression si elle rend UN élément d'une
    /// liste d'entités : `l[i]`, `head(l)`, `last(l)`.
    fn genre_element_entite(&self, expr: &LogicalExpression) -> Option<bool> {
        match expr {
            LogicalExpression::IndexAccess { base, .. } => self.genre_liste_entites(base),
            LogicalExpression::FunctionCall { name, args, .. }
                if args.len() == 1
                    && (name.eq_ignore_ascii_case("head") || name.eq_ignore_ascii_case("last")) =>
            {
                self.genre_liste_entites(&args[0])
            }
            _ => None,
        }
    }

    /// (obrain#196, D1) Résolution, APRÈS la projection du RETURN, des items
    /// calculés qui rendent des identifiants d'entités (tranche, filtre,
    /// concaténation, élément d'un `collect` d'entités). Les items qui sont
    /// des variables sont déjà résolus dans la projection elle-même. Rend
    /// l'opérateur inchangé quand aucun item n'est concerné.
    fn resoudre_items_entites(
        &self,
        items: &[crate::query::plan::ReturnItem],
        operator: Box<dyn Operator>,
    ) -> Box<dyn Operator> {
        let mut concerne = false;
        let projections: Vec<ProjectExpr> = items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                if matches!(item.expression, LogicalExpression::Variable(_)) {
                    return ProjectExpr::Column(i);
                }
                if let Some(arete) = self.genre_liste_entites(&item.expression) {
                    concerne = true;
                    return if arete {
                        ProjectExpr::EdgeListResolve { column: i }
                    } else {
                        ProjectExpr::NodeListResolve { column: i }
                    };
                }
                if let Some(arete) = self.genre_element_entite(&item.expression) {
                    concerne = true;
                    return if arete {
                        ProjectExpr::EdgeResolve { column: i }
                    } else {
                        ProjectExpr::NodeResolve { column: i }
                    };
                }
                ProjectExpr::Column(i)
            })
            .collect();
        if !concerne {
            return operator;
        }
        let types = vec![LogicalType::Any; projections.len()];
        Box::new(
            ProjectOperator::with_store(
                operator,
                projections,
                types,
                Arc::clone(&self.store) as Arc<dyn GraphStore>,
            )
            .with_transaction_context(self.viewing_epoch, self.transaction_id)
            .with_read_only(self.read_only)
            .with_session_context(self.session_context.clone()),
        )
    }

    /// Derives a schema from column names (uses Any type to handle all value types).
    pub(super) fn derive_schema_from_columns(&self, columns: &[String]) -> Vec<LogicalType> {
        columns.iter().map(|_| LogicalType::Any).collect()
    }

    /// Schéma d'une sortie de JOINTURE : une colonne d'ARÊTE garde le type
    /// `Edge` (identifiant d'arête typé), et non `Any`.
    ///
    /// Avec `Any`, la copie du join stockait l'identifiant d'arête comme un
    /// `Int64` dans une colonne générique ; la lecture de propriété testait
    /// alors d'abord « est-ce un nœud ? » (un `Int64` en est un) et cherchait
    /// la propriété sur le mauvais nœud : `r.c * 2` rendait NULL après un
    /// `WHERE EXISTS { … }` (obrain#184). Les listes de longueur variable
    /// restent `Any` : leur colonne n'est pas un identifiant unique.
    pub(super) fn derive_schema_joint(&self, columns: &[String]) -> Vec<LogicalType> {
        let aretes = self.edge_columns.borrow();
        let listes = self.group_list_variables.borrow();
        columns
            .iter()
            .map(|c| {
                if aretes.contains(c) && !listes.contains(c) {
                    LogicalType::Edge
                } else {
                    LogicalType::Any
                }
            })
            .collect()
    }
}
