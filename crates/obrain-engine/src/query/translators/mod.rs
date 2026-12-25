//! Query language translators.
//!
//! Each submodule translates a parsed AST from a specific query language
//! (GQL, Cypher, SPARQL, etc.) into the shared [`LogicalPlan`](crate::query::plan::LogicalPlan) IR.

pub(crate) mod common;
mod ecritures;
mod motif_ecriture;
pub(crate) mod sous_requetes;
pub(crate) mod tri;

pub mod gql;

#[cfg(feature = "cypher")]
pub mod cypher;

#[cfg(any(feature = "sparql", feature = "rdf"))]
pub(super) mod iri;
#[cfg(feature = "sparql")]
pub mod sparql;

#[cfg(feature = "gremlin")]
pub mod gremlin;

#[cfg(feature = "graphql")]
pub mod graphql;

#[cfg(feature = "sql-pgq")]
pub mod sql_pgq;

#[cfg(all(feature = "graphql", feature = "rdf"))]
pub mod graphql_rdf;
