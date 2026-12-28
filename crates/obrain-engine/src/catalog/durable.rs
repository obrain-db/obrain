//! Le catalogue en mémoire, repris de ce que la base garde sur disque : types et contraintes
//! (`substrate.typecat`), procédures (`substrate.proccat`).
//!
//! À l'ouverture, puis chaque fois qu'un autre processus change le schéma d'une base en écriture
//! partagée (`obrain_substrate::ChangementDeSchema`). Une définition se remplace d'un seul geste :
//! aucune écriture concurrente ne trouve un type sans ses contraintes le temps de la reprise.

use std::sync::atomic::Ordering;

use obrain_common::utils::hash::FxHashSet;
use obrain_substrate::SubstrateStore;

use super::{Catalog, EdgeTypeDefinition, NodeTypeDefinition, ProcedureDefinition};

/// Genre d'un type déclaré, tel qu'il est persisté.
pub(crate) const GENRE_NOEUD: &str = "node";
/// Genre d'un type déclaré, tel qu'il est persisté.
pub(crate) const GENRE_ARETE: &str = "edge";

/// Ce qui vient du disque : ce qui n'y est plus se retire, le reste est à ce processus.
#[derive(Default)]
pub(super) struct Durables {
    noeuds: FxHashSet<String>,
    aretes: FxHashSet<String>,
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
        let (mut noeuds, mut aretes) = (FxHashSet::default(), FxHashSet::default());
        for decl in declarations {
            let illisible = |e: serde_json::Error| {
                tracing::warn!(erreur = %e, nom = %decl.nom, "définition de type illisible, ignorée");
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
                    noeuds.insert(nom);
                }
                GENRE_ARETE => match serde_json::from_str::<EdgeTypeDefinition>(&decl.definition) {
                    Ok(def) => {
                        aretes.insert(def.name.clone());
                        self.register_or_replace_edge_type_def(def);
                    }
                    Err(e) => illisible(e),
                },
                autre => tracing::warn!(genre = %autre, "genre de type inconnu, ignoré"),
            }
        }
        for nom in durables.noeuds.difference(&noeuds) {
            if let Some(def) = self.get_node_type(nom) {
                let _ = self.drop_node_type(nom);
                self.sync_constraint_flags(nom, &def.constraints);
            }
        }
        for nom in durables.aretes.difference(&aretes) {
            let _ = self.drop_edge_type_def(nom);
        }
        durables.noeuds = noeuds;
        durables.aretes = aretes;
    }
}
