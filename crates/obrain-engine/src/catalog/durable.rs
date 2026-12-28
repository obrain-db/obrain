//! Le catalogue en mémoire, repris de ce que la base garde sur disque : types, contraintes, graph
//! types et schémas (`substrate.typecat`), procédures (`substrate.proccat`).
//!
//! À l'ouverture, puis chaque fois qu'un autre processus change le schéma d'une base en écriture
//! partagée (`obrain_substrate::ChangementDeSchema`). Une définition se remplace d'un seul geste :
//! aucune écriture concurrente ne trouve un type sans ses contraintes le temps de la reprise.

use std::sync::atomic::Ordering;

use obrain_common::utils::hash::FxHashSet;
use obrain_substrate::SubstrateStore;

use super::{
    Catalog, EdgeTypeDefinition, GraphTypeDefinition, NodeTypeDefinition, ProcedureDefinition,
};

/// Genre d'un type déclaré, tel qu'il est persisté.
pub(crate) const GENRE_NOEUD: &str = "node";
/// Genre d'un type déclaré, tel qu'il est persisté.
pub(crate) const GENRE_ARETE: &str = "edge";
/// Un graph type, qui nomme des types de nœuds et de relations.
pub(crate) const GENRE_GRAPHE: &str = "graph";
/// Un graphe nommé, et le nom de son graph type.
pub(crate) const GENRE_LIEN: &str = "graph_type_of";
/// Un schéma, qui n'a que son nom.
pub(crate) const GENRE_SCHEMA: &str = "schema";

/// Ce qui vient du disque : ce qui n'y est plus se retire, le reste est à ce processus.
#[derive(Default)]
pub(super) struct Durables {
    /// Leur genre et leur nom.
    types: FxHashSet<(String, String)>,
    procedures: FxHashSet<String>,
}

impl Catalog {
    /// La génération du schéma que ce catalogue reflète.
    pub(crate) fn generation_lue(&self) -> u64 {
        self.generation_lue.load(Ordering::Acquire)
    }

    /// Reprend tout ce que la base garde. L'appelant tient [`Self::ddl_guard`].
    ///
    /// `reparer` : réécrire les contraintes sans nom ou en double d'une base ancienne.
    ///
    /// Un fichier illisible laisse le catalogue comme il est : perdre un type dégrade une
    /// vérification, il ne doit empêcher ni l'ouverture ni une requête.
    pub(crate) fn reprendre(&self, sub: &SubstrateStore, reparer: bool) {
        // Lue avant les fichiers : ce qui change pendant leur lecture se verra au prochain tour.
        let generation = sub.generation_du_schema().unwrap_or(0);
        let mut durables = self.durables.lock();
        match sub.declarations_type_strict() {
            Ok(declarations) => self.reprendre_les_types(sub, declarations, reparer, &mut durables),
            Err(e) => tracing::warn!(erreur = %e, "catalogue de types illisible, ignoré"),
        }
        match sub.declarations_procedure_strict() {
            Ok(declarations) => {
                let mut lues = FxHashSet::default();
                for d in declarations {
                    let nom = d.name.clone();
                    let def = ProcedureDefinition {
                        name: d.name,
                        params: d.params,
                        returns: d.returns,
                        body: d.body,
                    };
                    match self.replace_procedure(def) {
                        Ok(()) => _ = lues.insert(nom),
                        Err(e) => {
                            tracing::warn!(erreur = %e, nom = %nom, "procédure ignorée");
                        }
                    }
                }
                for nom in durables.procedures.difference(&lues) {
                    let _ = self.drop_procedure(nom);
                }
                durables.procedures = lues;
            }
            Err(e) => tracing::warn!(erreur = %e, "catalogue de procédures illisible, ignoré"),
        }
        self.generation_lue.store(generation, Ordering::Release);
    }

    fn reprendre_les_types(
        &self,
        sub: &SubstrateStore,
        declarations: Vec<obrain_substrate::DeclarationType>,
        reparer: bool,
        durables: &mut Durables,
    ) {
        // Un lien ne se pose que sur un graph type connu.
        let (liens, types): (Vec<_>, Vec<_>) =
            (declarations.into_iter()).partition(|decl| decl.genre == GENRE_LIEN);
        let mut lues = FxHashSet::default();
        for decl in types.into_iter().chain(liens) {
            let illisible = |e: serde_json::Error| {
                tracing::warn!(erreur = %e, genre = %decl.genre, nom = %decl.nom,
                    "déclaration illisible, ignorée");
            };
            match &*decl.genre {
                GENRE_NOEUD => {
                    let mut def: NodeTypeDefinition = match serde_json::from_str(&decl.definition) {
                        Ok(def) => def,
                        Err(e) => {
                            illisible(e);
                            continue;
                        }
                    };
                    // Une base écrite avant que la redéclaration soit idempotente porte plusieurs
                    // copies de la même contrainte, sans nom : fondues en une, et nommées.
                    let reparee = def.normalize_constraints();
                    if reparee && reparer {
                        let ecrit = (serde_json::to_string(&def).map_err(|e| e.to_string()))
                            .and_then(|json| {
                                sub.declarer_type(GENRE_NOEUD, &def.name, &json)
                                    .map_err(|e| e.to_string())
                            });
                        match ecrit {
                            Ok(()) => {
                                tracing::info!(nom = %def.name, "contraintes réparées et réécrites");
                            }
                            Err(e) => tracing::warn!(erreur = %e, nom = %def.name,
                                "contraintes réparées en mémoire mais PAS réécrites"),
                        }
                    }
                    let nom = def.name.clone();
                    let mut touchees = def.constraints.clone();
                    touchees.extend(
                        self.get_node_type(&nom)
                            .into_iter()
                            .flat_map(|d| d.constraints),
                    );
                    self.register_or_replace_node_type(def);
                    self.sync_constraint_flags(&nom, &touchees);
                }
                GENRE_ARETE => match serde_json::from_str::<EdgeTypeDefinition>(&decl.definition) {
                    Ok(def) => self.register_or_replace_edge_type_def(def),
                    Err(e) => {
                        illisible(e);
                        continue;
                    }
                },
                GENRE_GRAPHE => match serde_json::from_str::<GraphTypeDefinition>(&decl.definition)
                {
                    Ok(def) => self.register_or_replace_graph_type(def),
                    Err(e) => {
                        illisible(e);
                        continue;
                    }
                },
                GENRE_LIEN => match serde_json::from_str::<String>(&decl.definition) {
                    Ok(type_) => {
                        if let Err(e) = self.bind_graph_type(&decl.nom, type_) {
                            tracing::warn!(erreur = %e, graphe = %decl.nom, "lien ignoré");
                        }
                    }
                    Err(e) => {
                        illisible(e);
                        continue;
                    }
                },
                GENRE_SCHEMA => _ = self.register_schema_namespace(decl.nom.clone()),
                autre => {
                    tracing::warn!(genre = %autre, "genre de type inconnu, ignoré");
                    continue;
                }
            }
            lues.insert((decl.genre, decl.nom));
        }
        for (genre, nom) in durables.types.difference(&lues) {
            match &**genre {
                GENRE_NOEUD => {
                    if let Some(def) = self.get_node_type(nom) {
                        let _ = self.drop_node_type(nom);
                        self.sync_constraint_flags(nom, &def.constraints);
                    }
                }
                GENRE_ARETE => _ = self.drop_edge_type_def(nom),
                GENRE_GRAPHE => _ = self.drop_graph_type(nom),
                GENRE_LIEN => self.unbind_graph(nom),
                _ => _ = self.drop_schema_namespace(nom),
            }
        }
        durables.types = lues;
    }
}
