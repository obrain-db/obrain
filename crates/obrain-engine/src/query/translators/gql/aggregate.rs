//! Aggregate extraction from RETURN items.

#[allow(clippy::wildcard_imports)]
use super::*;

impl GqlTranslator {
    /// Extracts aggregate and group-by expressions from RETURN items.
    ///
    /// Returns `(aggregates, group_by, post_return)` where `post_return` is
    /// `Some(...)` when any return item wraps an aggregate in a binary/unary
    /// expression (e.g. `count(n) > 0 AS exists`).
    pub(super) fn extract_aggregates_and_groups(
        &self,
        input: &mut LogicalOperator,
        items: &[ast::ReturnItem],
        pour_un_return: bool,
    ) -> Result<(
        Vec<AggregateExpr>,
        Vec<LogicalExpression>,
        Option<Vec<ReturnItem>>,
    )> {
        let mut aggregates = Vec::new();
        let mut group_by = Vec::new();
        let mut post_items = Vec::new();
        let mut agg_counter: u32 = 0;

        for item in items {
            if let Some(agg_expr) = self.try_extract_aggregate(&item.expression, &item.alias)? {
                // Direct aggregate (e.g. `count(n) AS cnt`)
                post_items.push(AggregateItem::Direct {
                    position: aggregates.len(),
                    alias: item.alias.clone(),
                });
                aggregates.push(agg_expr);
                agg_counter += 1;
            } else if contains_aggregate(&item.expression) {
                // Wrapped aggregate (e.g. `count(n) > 0 AS exists`)
                let synthetic_alias = format!("_agg_{agg_counter}");
                agg_counter += 1;

                let mut item_aggs = Vec::new();
                let substitute = self.extract_wrapped_aggregates_into(
                    &item.expression,
                    &synthetic_alias,
                    &mut item_aggs,
                )?;
                aggregates.append(&mut item_aggs);
                post_items.push(AggregateItem::Wrapped(ReturnItem {
                    expression: substitute,
                    alias: item.alias.clone(),
                }));
            } else {
                // Non-aggregate expression: group-by key. The post-projection
                // references the Aggregate's output column by its name, it
                // never re-evaluates the expression.
                post_items.push(AggregateItem::GroupKey {
                    position: group_by.len(),
                    alias: item.alias.clone(),
                });
                group_by.push(self.translate_expression(&item.expression)?);
            }
        }

        self.releveur(|r| r.sous_l_agregat(input, &mut group_by, &mut aggregates))?;

        // Alias, clés calculées homonymes, agrégats sans alias : la règle de la
        // projection d'après-agrégat est commune à Cypher et à GQL.
        let post_return =
            finalize_aggregate_projection(&mut aggregates, &group_by, post_items, pour_un_return);
        Ok((aggregates, group_by, post_return))
    }

    /// Extracts EVERY aggregate contained in a wrapping expression.
    ///
    /// Chaque agrégat rencontré est poussé dans `aggs` et substitué, dans
    /// l'expression post-agrégat rendue, par la variable de sa colonne de
    /// sortie. Le premier agrégat reçoit `synthetic_alias` tel quel
    /// (comportement historique, aucune sortie existante ne change), les
    /// suivants `{synthetic_alias}_{n}`.
    ///
    /// C'est ce qui permet à `sum(x) / count(x)` de plannifier ses DEUX
    /// agrégats : l'ancienne version n'extrayait que le premier et
    /// traduisait l'autre côté en simple FunctionCall, que le post-Return
    /// évaluait en NULL.
    pub(super) fn extract_wrapped_aggregates_into(
        &self,
        expr: &ast::Expression,
        synthetic_alias: &str,
        aggs: &mut Vec<AggregateExpr>,
    ) -> Result<LogicalExpression> {
        let mut hisse = expr.clone();
        self.hisser_les_agregats(&mut hisse, synthetic_alias, aggs)?;
        self.translate_expression(&hisse)
    }

    /// Remplace dans `expr` chaque agrégat par la variable de sa colonne.
    fn hisser_les_agregats(
        &self,
        expr: &mut ast::Expression,
        synthetic_alias: &str,
        aggs: &mut Vec<AggregateExpr>,
    ) -> Result<()> {
        let alias = if aggs.is_empty() {
            synthetic_alias.to_string()
        } else {
            format!("{synthetic_alias}_{}", aggs.len())
        };
        if let Some(agg) = self.try_extract_aggregate(expr, &Some(alias.clone()))? {
            aggs.push(agg);
            *expr = ast::Expression::Variable(alias);
            return Ok(());
        }
        for partie in parties_mut(expr) {
            self.hisser_les_agregats(partie, synthetic_alias, aggs)?;
        }
        Ok(())
    }

    /// Tries to extract an aggregate expression from an AST expression.
    pub(super) fn try_extract_aggregate(
        &self,
        expr: &ast::Expression,
        alias: &Option<String>,
    ) -> Result<Option<AggregateExpr>> {
        match expr {
            ast::Expression::FunctionCall {
                name,
                args,
                distinct,
            } => {
                if let Some(func) = to_aggregate_function(name) {
                    let agg_expr = if args.is_empty() {
                        // COUNT(*) case
                        AggregateExpr {
                            function: func,
                            expression: None,
                            expression2: None,
                            distinct: *distinct,
                            alias: alias.clone(),
                            percentile: None,
                            separator: None,
                        }
                    } else {
                        // COUNT(x), SUM(x), etc.
                        // For COUNT with an expression, use CountNonNull to ensure we fetch values
                        let actual_func = if func == AggregateFunction::Count {
                            AggregateFunction::CountNonNull
                        } else {
                            func
                        };
                        // Extract percentile parameter for percentile functions
                        let percentile = if matches!(
                            actual_func,
                            AggregateFunction::PercentileDisc | AggregateFunction::PercentileCont
                        ) && args.len() >= 2
                        {
                            // Second argument is the percentile value
                            if let ast::Expression::Literal(ast::Literal::Float(p)) = &args[1] {
                                Some((*p).clamp(0.0, 1.0))
                            } else if let ast::Expression::Literal(ast::Literal::Integer(p)) =
                                &args[1]
                            {
                                Some((*p as f64).clamp(0.0, 1.0))
                            } else {
                                Some(0.5) // Default to median
                            }
                        } else {
                            None
                        };
                        // Extract second argument for binary set functions
                        let expression2 = if is_binary_set_function(actual_func) && args.len() >= 2
                        {
                            Some(self.translate_expression(&args[1])?)
                        } else {
                            None
                        };
                        // Extract separator for LISTAGG / GROUP_CONCAT
                        let upper_name = name.to_uppercase();
                        let separator = if actual_func == AggregateFunction::GroupConcat {
                            if args.len() >= 2 {
                                // Second argument is the separator string
                                if let ast::Expression::Literal(ast::Literal::String(s)) = &args[1]
                                {
                                    Some(s.clone())
                                } else if upper_name == "LISTAGG" {
                                    Some(",".to_string())
                                } else {
                                    None // GROUP_CONCAT default (space) handled in AggregateState
                                }
                            } else if upper_name == "LISTAGG" {
                                Some(",".to_string()) // ISO GQL default for LISTAGG
                            } else {
                                None // GROUP_CONCAT default (space) handled in AggregateState
                            }
                        } else {
                            None
                        };
                        AggregateExpr {
                            function: actual_func,
                            expression: Some(self.translate_expression(&args[0])?),
                            expression2,
                            distinct: *distinct,
                            alias: alias.clone(),
                            percentile,
                            separator,
                        }
                    };
                    Ok(Some(agg_expr))
                } else {
                    Ok(None)
                }
            }
            _ => Ok(None),
        }
    }
}

/// Checks if an AST expression contains an aggregate function call.
pub(super) fn contains_aggregate(expr: &ast::Expression) -> bool {
    matches!(expr, ast::Expression::FunctionCall { name, .. } if is_aggregate_function(name))
        || parties(expr).into_iter().any(contains_aggregate)
}

macro_rules! parties {
    ($nom:ident $(, $mut:tt)?) => {
        /// Les sous-expressions directes. Ni le corps d'une sous-requête, ni un `LET … IN`, dont
        /// les noms se remplacent en traduisant.
        fn $nom(expr: &$($mut)? ast::Expression) -> Vec<&$($mut)? ast::Expression> {
            use ast::Expression as E;
            match expr {
                E::FunctionCall { args, .. } | E::List(args) => args.into_iter().collect(),
                E::Map(champs) => champs.into_iter().map(|(_, valeur)| valeur).collect(),
                E::Unary { operand, .. } => vec![operand],
                E::Binary { left, right, .. } => vec![left, right],
                E::IndexAccess { base, index } => vec![base, index],
                E::Case {
                    input,
                    whens,
                    else_clause,
                } => {
                    let mut parties: Vec<&$($mut)? ast::Expression> = Vec::new();
                    if let Some(e) = input {
                        parties.push(e);
                    }
                    for (condition, valeur) in whens {
                        parties.extend([condition, valeur]);
                    }
                    if let Some(e) = else_clause {
                        parties.push(e);
                    }
                    parties
                }
                E::ListComprehension {
                    list_expr,
                    filter_expr,
                    map_expr,
                    ..
                } => {
                    let mut parties: Vec<&$($mut)? ast::Expression> = vec![list_expr];
                    if let Some(e) = filter_expr {
                        parties.push(e);
                    }
                    parties.push(map_expr);
                    parties
                }
                E::ListPredicate {
                    list_expr,
                    predicate,
                    ..
                } => vec![list_expr, predicate],
                E::Reduce {
                    initial,
                    list,
                    expression,
                    ..
                } => vec![initial, list, expression],
                E::Literal(_)
                | E::Variable(_)
                | E::Parameter(_)
                | E::PropertyAccess { .. }
                | E::LetIn { .. }
                | E::ExistsSubquery { .. }
                | E::CountSubquery { .. }
                | E::ValueSubquery { .. }
                | E::PatternComprehension { .. } => Vec::new(),
            }
        }
    };
}
parties!(parties);
parties!(parties_mut, mut);
