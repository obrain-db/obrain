//! Ce qu'une instruction a modifié et qui, au moment de l'écriture, ne tenait pas ses
//! contraintes de type ou d'existence (obrain#673).
//!
//! Le verdict attend la fin de l'instruction : dans `SET n:P, n.nom = 'b'`, le nœud entre
//! sous `:P` avant d'avoir son nom. Une entité en règle n'est jamais retenue. L'unicité,
//! elle, se juge avant d'écrire, sous le verrou de `MERGE`.

use std::sync::Arc;

use obrain_common::types::{EdgeId, NodeId, PropertyKey, Value};
use obrain_core::execution::operators::{Ecrites, OperatorError};
use obrain_core::graph::GraphStoreMut;
use parking_lot::Mutex;

use super::{Catalog, TypeConstraint, TypedProperty, check_eval};

#[derive(Clone, Copy)]
pub(super) enum Entite {
    Noeud(NodeId),
    Relation(EdgeId),
}

/// Ce qui a pu cesser de tenir.
enum Touche {
    /// Ces propriétés-là. Une autre, déjà en défaut avant l'instruction, ne la refuse pas :
    /// l'import en masse n'applique aucune contrainte.
    Cles(Vec<String>),
    /// Toutes les propriétés.
    Tout,
    /// Toutes, pour ces étiquettes que le nœud vient de recevoir.
    Etiquettes(Vec<String>),
}

struct Suspecte {
    catalogue: Arc<Catalog>,
    store: Arc<dyn GraphStoreMut>,
    entite: Entite,
    touche: Touche,
}

impl Suspecte {
    fn lire(&self, cle: &str) -> Option<Value> {
        let cle_lue = PropertyKey::new(cle);
        match self.entite {
            Entite::Noeud(id) => self.store.get_node_property(id, &cle_lue),
            Entite::Relation(id) => self.store.get_edge_property(id, &cle_lue),
        }
        .filter(|v| !matches!(v, Value::Null))
    }

    fn toutes(&self) -> Vec<(String, Value)> {
        let en_paires =
            |(cle, valeur): (&PropertyKey, &Value)| (cle.as_str().to_string(), valeur.clone());
        match self.entite {
            Entite::Noeud(id) => {
                (self.store.get_node(id)).map(|n| n.properties.iter().map(en_paires).collect())
            }
            Entite::Relation(id) => {
                (self.store.get_edge(id)).map(|r| r.properties.iter().map(en_paires).collect())
            }
        }
        .unwrap_or_default()
    }

    /// L'entité tient-elle ses contraintes, dans son état présent ? Supprimée, elle n'en a
    /// plus.
    fn juger(&self) -> Result<(), OperatorError> {
        match self.entite {
            Entite::Noeud(id) => {
                for etiquette in self.store.get_node_labels(id).into_iter().flatten() {
                    let etiquette = etiquette.as_str();
                    self.catalogue
                        .selon_le_type(etiquette, |proprietes, contraintes| {
                            self.juger_selon(etiquette, proprietes, contraintes)
                        })?;
                }
            }
            Entite::Relation(id) => {
                if let Some(nom) = self.store.edge_type(id)
                    && let Some(def) = self.catalogue.get_edge_type_def(&nom)
                {
                    self.juger_selon(&nom, &def.properties, &def.constraints)?;
                }
            }
        }
        Ok(())
    }

    fn juger_selon(
        &self,
        nom: &str,
        proprietes: &[TypedProperty],
        contraintes: &[TypeConstraint],
    ) -> Result<(), OperatorError> {
        let touchee = |cle: &str| match &self.touche {
            Touche::Cles(cles) => cles.iter().any(|c| c == cle),
            Touche::Tout => true,
            Touche::Etiquettes(recues) => recues.iter().any(|e| e == nom),
        };
        let refus = |pourquoi: String| Err(OperatorError::ConstraintViolation(pourquoi));
        for p in proprietes.iter().filter(|p| touchee(&p.name)) {
            match self.lire(&p.name) {
                None if !p.nullable => {
                    return refus(format!(
                        "property '{}' on :{nom} is NOT NULL and has no value",
                        p.name
                    ));
                }
                Some(valeur) if !p.data_type.matches(&valeur) => {
                    return refus(format!(
                        "property '{}' on :{nom} expects {:?}, got {valeur:?}",
                        p.name, p.data_type
                    ));
                }
                _ => {}
            }
        }
        for contrainte in contraintes {
            match contrainte {
                TypeConstraint::NotNull(cle) => {
                    if touchee(cle) && self.lire(cle).is_none() {
                        return refus(format!(
                            "missing required property '{cle}' on :{nom} (NOT NULL constraint)"
                        ));
                    }
                }
                TypeConstraint::PrimaryKey(cles) => {
                    if let Some(cle) =
                        (cles.iter()).find(|cle| touchee(cle) && self.lire(cle).is_none())
                    {
                        return refus(format!("missing primary key property '{cle}' on :{nom}"));
                    }
                }
                TypeConstraint::Check { name, expression } => {
                    let name = name.as_deref().unwrap_or("unnamed");
                    match check_eval::evaluate_check(expression, &self.toutes()) {
                        Ok(true) => {}
                        Ok(false) => {
                            return refus(format!("CHECK constraint '{name}' violated on :{nom}"));
                        }
                        Err(e) => return refus(format!("CHECK constraint evaluation error: {e}")),
                    }
                }
                TypeConstraint::Unique(_) => {}
            }
        }
        Ok(())
    }
}

/// Au-delà, les suspectes en règle depuis sont oubliées avant d'en retenir d'autres.
const TRI: usize = 16_384;

#[derive(Default)]
struct Liste {
    suspectes: Vec<Suspecte>,
    /// Combien le dernier tri en a laissé.
    en_defaut: usize,
}

/// Les entités suspectes de l'instruction en cours.
#[derive(Default)]
pub(crate) struct Suspectes(Mutex<Liste>);

impl Suspectes {
    /// `entite` vient d'être écrite : la retenir si elle ne tient plus ses contraintes.
    pub(super) fn examiner(
        &self,
        catalogue: &Arc<Catalog>,
        store: &Arc<dyn GraphStoreMut>,
        entite: Entite,
        ecrites: Ecrites<'_>,
    ) {
        let suspecte = Suspecte {
            catalogue: Arc::clone(catalogue),
            store: Arc::clone(store),
            entite,
            touche: match ecrites {
                Ecrites::Cles(cles) => Touche::Cles(cles.to_vec()),
                Ecrites::Tout => Touche::Tout,
                Ecrites::Etiquettes(recues) => Touche::Etiquettes(recues.to_vec()),
            },
        };
        if suspecte.juger().is_ok() {
            return;
        }
        let mut liste = self.0.lock();
        // `SET n:P, n.nom = 'b'` sur un million de nœuds les rend suspects un à un, et les
        // remet en règle au lot suivant.
        if liste.suspectes.len() >= 2 * liste.en_defaut + TRI {
            liste.suspectes.retain(|s| s.juger().is_err());
            liste.en_defaut = liste.suspectes.len();
        }
        liste.suspectes.push(suspecte);
    }

    /// L'instruction a échoué : ce qu'elle a mis en défaut est défait avec elle.
    pub(crate) fn oublier(&self) {
        *self.0.lock() = Liste::default();
    }

    /// L'instruction est finie : ce qu'elle a mis en défaut est-il en règle maintenant ?
    pub(crate) fn juger(&self) -> Result<(), OperatorError> {
        let liste = std::mem::take(&mut *self.0.lock());
        liste.suspectes.iter().try_for_each(Suspecte::juger)
    }
}
