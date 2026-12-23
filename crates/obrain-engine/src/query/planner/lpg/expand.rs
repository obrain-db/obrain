//! Relationship expansion and factorized chain planning.

use super::ancrage::meme_noeud_que;
use super::genres::Genre;
use super::{
    Arc, Error, ExecutionPathMode, ExpandDirection, ExpandOp, ExpandOperator, ExpandStep, FilterOp,
    GraphStore, HashMap, LazyFactorizedChainOperator, LogicalOperator, Operator, PathMode, Result,
    VariableLengthExpandOperator,
};
use crate::query::plan::{lire_alias_de_segment, rang_qui_manque};

/// Les colonnes où sont les morceaux d'un chemin nommé que le segment `alias` prolonge : celui qui
/// s'écrit juste avant lui, et celui qui le suit. Le plan les parcourt dans n'importe quel ordre.
fn morceaux_voisins(
    alias: &str,
    marqueur: &str,
    colonnes: &[String],
) -> (Option<usize>, Option<usize>) {
    let (chemin, rang) = lire_alias_de_segment(alias, marqueur);
    // Le rang des segments déjà parcourus, et la colonne de chacun.
    let parcourus: HashMap<usize, usize> = (colonnes.iter().enumerate())
        .filter_map(
            |(colonne, nom)| match lire_alias_de_segment(nom, marqueur) {
                (du_chemin, Some(rang)) if du_chemin == chemin => Some((rang, colonne)),
                _ => None,
            },
        )
        .collect();
    let rang = rang.unwrap_or_else(|| rang_qui_manque(|rang| parcourus.contains_key(&rang)));
    // Un morceau est dans la colonne de celui de ses segments qui a été parcouru le dernier.
    let morceau = |rangs: &mut dyn Iterator<Item = usize>| {
        rangs.map_while(|rang| parcourus.get(&rang).copied()).max()
    };
    (morceau(&mut (0..rang).rev()), morceau(&mut (rang + 1..)))
}

impl super::Planner {
    /// Combien de chemins un motif sans borne haute peut énumérer depuis un nœud, avant
    /// d'échouer. `OBRAIN_MAX_CHEMINS` le règle ; `0` lève la limite.
    pub(super) fn plafond_chemins() -> Option<usize> {
        let choisi = std::env::var("OBRAIN_MAX_CHEMINS").ok();
        match choisi.and_then(|v| v.trim().parse::<usize>().ok()) {
            Some(0) => None,
            Some(limite) => Some(limite),
            None => Some(5_000_000),
        }
    }

    /// Retient ce que porte la colonne `nom` de la relation d'un motif : une relation, ou la
    /// liste de celles d'un chemin (`plusieurs`).
    pub(super) fn noter_une_relation(&self, nom: &str, plusieurs: bool, nommee: bool) {
        self.edge_columns.borrow_mut().insert(nom.to_string());
        if plusieurs {
            (self.group_list_variables.borrow_mut()).insert(nom.to_string());
            if nommee {
                // Liste d'identifiants d'aretes : `RETURN rs` resout chaque
                // element (EdgeListResolve), comme `collect(r)`.
                self.edge_list_columns.borrow_mut().insert(nom.to_string());
            }
        }
    }

    /// Le mode de parcours, tel que l'exécution le connaît.
    pub(super) fn mode_de_parcours(mode: PathMode) -> ExecutionPathMode {
        match mode {
            PathMode::Walk => ExecutionPathMode::Walk,
            PathMode::Trail => ExecutionPathMode::Trail,
            PathMode::Simple => ExecutionPathMode::Simple,
            PathMode::Acyclic => ExecutionPathMode::Acyclic,
        }
    }

    /// Plans an expand operator.
    pub(super) fn plan_expand(
        &self,
        expand: &ExpandOp,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        self.plan_expand_guided(expand, self.fermeture(expand).as_deref())
    }

    /// Joue `planifier` en retenant sur quel nœud `filtre` ferme le saut qu'il porte, s'il en
    /// ferme un : `(a)-->(b)` où la ligne donne déjà `b` se traduit par un saut vers un nœud
    /// neuf, puis par leur égalité.
    pub(super) fn avec_la_fermeture<T>(
        &self,
        filtre: &FilterOp,
        planifier: impl FnOnce() -> T,
    ) -> T {
        let mut saut = &*filtre.input;
        while let LogicalOperator::Filter(dessous) = saut {
            saut = &dessous.input;
        }
        let ferme = match saut {
            LogicalOperator::Expand(saut)
                if saut.une_seule_relation() && saut.path_alias.is_none() =>
            {
                let mut conjoints = Vec::new();
                Self::decouper_conjoints(&filtre.predicate, &mut conjoints);
                let memes = conjoints
                    .iter()
                    .filter_map(|c| meme_noeud_que(c, &saut.to_variable));
                let noeud = |nom: &&str| {
                    matches!(
                        self.genres_visibles(&saut.input).get(*nom),
                        Some(Genre::Noeud)
                    )
                };
                (memes.filter(noeud).next())
                    .map(|nom| (std::ptr::from_ref(saut) as usize, nom.to_string()))
            }
            _ => None,
        };
        let avant = self.fermetures.borrow().len();
        self.fermetures.borrow_mut().extend(ferme);
        let planifie = planifier();
        self.fermetures.borrow_mut().truncate(avant);
        planifie
    }

    /// Le nœud déjà lié que `saut` rejoint, d'après les filtres posés sur lui.
    pub(super) fn fermeture(&self, saut: &ExpandOp) -> Option<String> {
        let ici = std::ptr::from_ref(saut) as usize;
        let fermetures = self.fermetures.borrow();
        (fermetures.iter().find(|(adresse, _)| *adresse == ici)).map(|(_, noeud)| noeud.clone())
    }

    /// Planifie une expansion. `target_variable` : variable DEJA liee dans
    /// l'entree qu'un filtre d'egalite pose sur la cible de l'expansion
    /// (fermeture `...-[*0..2]->(t)`, obrain#189) — l'expansion de longueur
    /// variable en est guidee (voir `VariableLengthExpandOperator::with_target_column`).
    pub(super) fn plan_expand_guided(
        &self,
        expand: &ExpandOp,
        target_variable: Option<&str>,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        // Plan the input operator first
        let (input_op, input_columns) = self.plan_operator(&expand.input)?;

        // Find the source column index
        let source_column = input_columns
            .iter()
            .position(|c| c == &expand.from_variable)
            .ok_or_else(|| {
                Error::Internal(format!(
                    "Source variable '{}' not found in input columns",
                    expand.from_variable
                ))
            })?;

        // Convert expand direction
        let direction = self.sens(expand.direction);

        // Check if this is a variable-length path
        let is_variable_length = !expand.une_seule_relation();

        // Use VariableLengthExpandOperator when multi-hop OR when a named path
        // needs path detail columns (length, nodes, edges)
        let needs_path_details = expand.path_alias.is_some();

        let columns_before = input_columns.clone();
        let operator: Box<dyn Operator> = if is_variable_length || needs_path_details {
            // Use VariableLengthExpandOperator for multi-hop paths or named paths
            let min_hops = if is_variable_length {
                expand.min_hops
            } else {
                1
            };
            // Un motif sans borne haute va au bout : il s'arrêtait à dix relations de plus
            // que sa borne basse, sans le dire (obrain#535).
            let max_hops = if is_variable_length {
                expand.max_hops.unwrap_or(u32::MAX)
            } else {
                1
            };
            let exec_path_mode = Self::mode_de_parcours(expand.path_mode);

            let mut expand_op = VariableLengthExpandOperator::new(
                Arc::clone(&self.store) as Arc<dyn GraphStore>,
                input_op,
                source_column,
                direction,
                expand.edge_types.clone(),
                min_hops,
                max_hops,
            )
            .with_path_mode(exec_path_mode)
            .with_transaction_context(self.viewing_epoch, self.transaction_id)
            .with_read_only(self.read_only)
            // Aretes inter-bases (V2) : contrat trivalue sur source
            // distante — voir VariableLengthExpandOperator.
            .with_session_context(self.session_context.clone());

            if is_variable_length
                && expand.max_hops.is_none()
                && let Some(limite) = Self::plafond_chemins()
            {
                expand_op = expand_op.with_path_limit(limite);
            }

            // (obrain#189) Cible exacte deja liee : on guide l'expansion.
            if is_variable_length
                && expand.direction != ExpandDirection::Both
                && let Some(column) =
                    target_variable.and_then(|v| columns_before.iter().position(|c| c == v))
            {
                expand_op = expand_op.with_target_column(column);
            }

            // (obrain#189) Une variable d'arete de longueur variable lie la
            // LISTE des aretes du chemin : le filtre d'unicite
            // `all(x IN rs WHERE x <> r)` (#182) et `size(rs)` / `RETURN rs`
            // la lisent comme telle. Sans cela la colonne portait la seule
            // derniere arete et tout motif mixte rendait zero ligne.
            if is_variable_length && expand.edge_variable.is_some() {
                expand_op = expand_op.with_edge_list_output();
            }
            if expand.backwards {
                expand_op = expand_op.with_backwards();
            }

            // If a path alias is set, enable path length and detail output
            if needs_path_details {
                expand_op = expand_op
                    .with_path_length_output()
                    .with_path_detail_output();

                // (obrain#189) Un segment de motif nomme compose (`p` + marqueur + `i`)
                // reprend les morceaux du chemin deja parcourus qui le touchent : sans
                // cela chaque segment repartait de sa source et la colonne `p` ne
                // gardait que le dernier.
                let marqueur = self.marqueur_segment.borrow().clone();
                let (avant, apres) = match (expand.path_alias.as_deref(), marqueur.as_deref()) {
                    (Some(alias), Some(marqueur)) => {
                        morceaux_voisins(alias, marqueur, &columns_before)
                    }
                    // Sans marqueur, un alias portant la forme réservée (U+0001) ne peut
                    // venir que d'un point d'appel sans texte : refus explicite, jamais une
                    // composition silencieuse.
                    (Some(alias), None) if alias.contains('\u{1}') => {
                        use obrain_common::utils::error::{QueryError, QueryErrorKind};
                        return Err(QueryError::new(
                            QueryErrorKind::Semantic,
                            "chemin nommé composé sans marqueur de requête : planification refusée",
                        )
                        .into());
                    }
                    _ => (None, None),
                };
                if let Some(colonne) = avant {
                    expand_op = expand_op.with_path_prefix(colonne);
                }
                if let Some(colonne) = apres {
                    expand_op = expand_op.with_path_suffix(colonne);
                }
            }

            Box::new(expand_op)
        } else {
            // Use simple ExpandOperator for single-hop paths without named paths
            let mut expand_op = ExpandOperator::new(
                Arc::clone(&self.store) as Arc<dyn GraphStore>,
                input_op,
                source_column,
                direction,
                expand.edge_types.clone(),
            )
            .with_transaction_context(self.viewing_epoch, self.transaction_id)
            .with_read_only(self.read_only)
            // Aretes inter-bases (V2) : le registre multi-store voyage dans
            // le contexte de session — sans lui, comportement historique.
            .with_session_context(self.session_context.clone());
            // Demandé en dernier : la première fois, la réponse se construit.
            if let Some(cible) = target_variable
                && let Some(colonne) = columns_before.iter().position(|c| c == cible)
                && self.store.has_backward_adjacency()
            {
                expand_op = expand_op.with_target_column(colonne);
            }
            Box::new(expand_op)
        };

        // Build output columns: [input_columns..., edge, target, (path_length)?]
        // Preserve all input columns and add edge + target to match ExpandOperator output
        let mut columns = input_columns;

        // Generate edge column name - use provided name or generate anonymous name
        let edge_col_name = expand.edge_variable.clone().unwrap_or_else(|| {
            let count = self.anon_edge_counter.get();
            self.anon_edge_counter.set(count + 1);
            format!("_anon_edge_{}", count)
        });
        self.noter_une_relation(
            &edge_col_name,
            is_variable_length,
            expand.edge_variable.is_some(),
        );
        columns.push(edge_col_name);

        columns.push(expand.to_variable.clone());

        // If a path alias is set, add columns for path length, nodes, edges, and the path itself
        if let Some(ref path_alias) = expand.path_alias {
            let length_col = format!("_path_length_{}", path_alias);
            let nodes_col = format!("_path_nodes_{}", path_alias);
            let edges_col = format!("_path_edges_{}", path_alias);
            // Mark as scalar so plan_return uses Column pass-through, not NodeResolve
            self.scalar_columns.borrow_mut().insert(length_col.clone());
            self.scalar_columns.borrow_mut().insert(nodes_col.clone());
            self.scalar_columns.borrow_mut().insert(edges_col.clone());
            // The path alias itself is also a scalar column containing Value::Path
            self.scalar_columns.borrow_mut().insert(path_alias.clone());
            columns.push(length_col);
            columns.push(nodes_col);
            columns.push(edges_col);
            columns.push(path_alias.clone());
        }

        Ok((operator, columns))
    }

    /// Plans a chain of consecutive expand operations using factorized execution.
    ///
    /// This avoids the Cartesian product explosion that occurs with separate expands.
    /// For a 2-hop query with degree d, this uses O(d) memory instead of O(d^2).
    ///
    /// The chain is executed lazily at query time, not during planning. This ensures
    /// that any filters applied above the expand chain are properly respected.
    pub(super) fn plan_expand_chain(
        &self,
        op: &LogicalOperator,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let expands = Self::collect_expand_chain(op);
        if expands.is_empty() {
            return Err(Error::Internal("Empty expand chain".to_string()));
        }

        // Get the base operator (before first expand)
        let first_expand = expands[0];
        let (base_op, base_columns) = self.plan_operator(&first_expand.input)?;

        let mut columns = base_columns.clone();
        let mut steps = Vec::new();

        // Track the level-local source column for each expand
        // For the first expand, it's the column in the input (base_columns)
        // For subsequent expands, the target from the previous level is always at index 1
        // (each level adds [edge, target], so target is at index 1)
        let mut is_first = true;

        for expand in &expands {
            // Find source column for this expand
            let source_column = if is_first {
                // For first expand, find in base columns
                base_columns
                    .iter()
                    .position(|c| c == &expand.from_variable)
                    .ok_or_else(|| {
                        Error::Internal(format!(
                            "Source variable '{}' not found in base columns",
                            expand.from_variable
                        ))
                    })?
            } else {
                // For subsequent expands, the target from the previous level is at index 1
                // (each level adds [edge, target], so target is the second column)
                1
            };

            // Convert direction
            let direction = self.sens(expand.direction);

            // Add expand step configuration
            steps.push(ExpandStep {
                source_column,
                direction,
                edge_types: expand.edge_types.clone(),
            });

            // Add edge and target columns
            let edge_col_name = expand.edge_variable.clone().unwrap_or_else(|| {
                let count = self.anon_edge_counter.get();
                self.anon_edge_counter.set(count + 1);
                format!("_anon_edge_{}", count)
            });
            columns.push(edge_col_name);
            columns.push(expand.to_variable.clone());

            is_first = false;
        }

        // Create lazy operator that executes at query time, not planning time
        let mut lazy_op = LazyFactorizedChainOperator::new(
            Arc::clone(&self.store) as Arc<dyn GraphStore>,
            base_op,
            steps,
        )
        .with_read_only(self.read_only);

        if let Some(transaction_id) = self.transaction_id {
            lazy_op = lazy_op.with_transaction_context(self.viewing_epoch, Some(transaction_id));
        } else {
            lazy_op = lazy_op.with_transaction_context(self.viewing_epoch, None);
        }

        Ok((Box::new(lazy_op), columns))
    }
}

#[cfg(test)]
mod tests {
    use super::morceaux_voisins;

    /// `p = (a)-->(b)-->(c)-->(d)-->(e)` : les segments portent leur rang, sauf le dernier
    /// parcouru. Chacun prolonge ce qui le touche, dans la colonne où ce morceau est entier.
    #[test]
    fn un_segment_prolonge_les_morceaux_qui_le_touchent() {
        let voisins = |alias: &str, colonnes: &[&str]| {
            let colonnes: Vec<String> = colonnes.iter().map(ToString::to_string).collect();
            morceaux_voisins(alias, "#", &colonnes)
        };
        // Dans l'ordre écrit, puis à l'envers.
        assert_eq!(voisins("p#0", &["a"]), (None, None));
        assert_eq!(voisins("p#1", &["a", "p#0", "b"]), (Some(1), None));
        assert_eq!(voisins("p", &["p#0", "p#1", "p#2"]), (Some(2), None));
        assert_eq!(voisins("p#2", &["e", "p#3"]), (None, Some(1)));
        assert_eq!(voisins("p", &["p#3", "p#2", "p#1"]), (None, Some(2)));
        // Du milieu : les deux bouts d'abord, puis ce qui les rejoint.
        assert_eq!(voisins("p#0", &["p#3"]), (None, None));
        assert_eq!(voisins("p#2", &["p#3", "p#0"]), (None, Some(0)));
        assert_eq!(voisins("p", &["p#3", "p#0", "p#2"]), (Some(1), Some(2)));
        // Le morceau qu'un segment a rejoint est dans la colonne de celui-ci.
        assert_eq!(voisins("p", &["p#2", "p#0", "p#1"]), (Some(2), None));
        // Les segments d'un autre chemin n'en sont pas.
        assert_eq!(voisins("p", &["q#0", "pp#0", "q"]), (None, None));
    }
}
