//! Ce qu'un motif d'écriture (`CREATE`, `INSERT`, `MERGE`) sait écrire, et ce qu'il refuse.
//!
//! Il ignorait le reste sans erreur : `MATCH (a) CREATE (a:B)-[:R]->(c:C)` créait un nœud `:B`
//! relié à rien, et `-[:R|S]->` n'écrivait que `R`.

use std::collections::HashSet;

use super::common::visible_variables;
use crate::query::plan::LogicalOperator;
use obrain_common::utils::error::{Error, QueryError, QueryErrorKind, Result};

/// Les variables liées au fil d'un motif d'écriture : celles de la requête, puis les siennes.
pub(super) struct Liees {
    clause: &'static str,
    noms: HashSet<String>,
}

/// Une relation d'un motif d'écriture.
pub(super) struct Relation<'a> {
    pub(super) variable: Option<&'a String>,
    pub(super) types: &'a [String],
    /// `-[:R*2]->`, `->?`.
    pub(super) repetee: bool,
    /// `-[r:R WHERE …]->`.
    pub(super) filtree: bool,
}

impl Liees {
    /// Les variables que `clause` trouve liées.
    pub(super) fn a_l_entree(clause: &'static str, entree: &LogicalOperator) -> Self {
        Self {
            clause,
            noms: visible_variables(entree).into_keys().collect(),
        }
    }

    /// Lie un nœud que le motif décrit. Déjà liée, sa variable désigne un autre nœud, que
    /// l'écriture laisserait de côté.
    pub(super) fn lier_un_noeud(&mut self, variable: &str) -> Result<()> {
        if self.noms.insert(variable.to_string()) {
            return Ok(());
        }
        self.refuser(&format!(
            "would create another node for '{variable}', which is already bound. Write \
             ({variable}) in a path to use it, SET to change it, or take another variable"
        ))
    }

    /// Lie une relation, après avoir vérifié que le motif n'en dit pas plus qu'on n'en écrit.
    pub(super) fn lier_une_relation(&mut self, relation: &Relation) -> Result<()> {
        if relation.types.len() > 1 {
            return self.refuser(&format!(
                "writes one relationship type, not {}",
                relation.types.len()
            ));
        }
        if relation.repetee {
            return self.refuser("cannot repeat a relationship: write each one in the path");
        }
        if relation.filtree {
            return self.refuser_un_filtre();
        }
        match relation.variable {
            Some(variable) if !self.noms.insert(variable.clone()) => self.refuser(&format!(
                "needs another variable for its relationship: '{variable}' is already bound"
            )),
            _ => Ok(()),
        }
    }

    /// `(n:T WHERE …)`, `-[r:R WHERE …]->`.
    pub(super) fn refuser_un_filtre<T>(&self) -> Result<T> {
        self.refuser("does not filter its pattern: put the condition in a MATCH before it")
    }

    /// Une erreur qui nomme la clause.
    pub(super) fn refuser<T>(&self, raison: &str) -> Result<T> {
        Err(Error::Query(QueryError::new(
            QueryErrorKind::Semantic,
            format!("{} {raison}", self.clause),
        )))
    }
}
