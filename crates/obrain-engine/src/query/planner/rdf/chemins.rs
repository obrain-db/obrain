//! Les chemins de propriétés de longueur libre (`p+`, `p*`, `p?`), suivis dans le magasin
//! (obrain#570).
//!
//! Ils se traduisaient en une union de jointures, une par longueur, jusqu'à dix. SPARQL 1.1
//! (section 9.3) demande autre chose : chaque nœud atteint, une fois, à toute distance. Un
//! parcours en largeur le fait, depuis le bout que l'on connaît.

use std::collections::VecDeque;
use std::sync::Arc;

use obrain_common::types::{LogicalType, TransactionId, Value};
use obrain_common::utils::cancel::{self, Cancelled};
use obrain_common::utils::hash::FxHashSet;
use obrain_core::execution::DataChunk;
use obrain_core::execution::operators::{Operator, OperatorError};
use obrain_core::graph::rdf::{RdfStore, Term, Triple, TriplePattern};

use super::termes::{en_terme, en_valeur};
use crate::query::plan::RdfPath;
use crate::query::rdf_valeur;

/// Un bout du chemin.
pub(super) enum Bout {
    /// Un terme écrit dans la requête.
    Fixe(Term),
    /// La colonne d'une variable. Elle est NULL tant que rien ne la lie.
    Variable(usize),
}

/// Les graphes où le chemin se suit. Un chemin ne passe pas d'un graphe à l'autre.
pub(super) enum Graphes {
    Defaut,
    Nomme(String),
    /// `GRAPH ?g { … }` : chaque graphe nommé, et la colonne de `?g`.
    Tous(usize),
}

/// Un graphe, tel que le voit la transaction de la requête.
struct Graphe {
    store: Arc<RdfStore>,
    transaction: Option<TransactionId>,
}

/// Le chemin entre deux bouts, pour chaque ligne d'entrée.
pub(super) struct PathScanOperator {
    pub store: Arc<RdfStore>,
    /// La transaction de la requête, dont les écritures en attente se lisent aussi.
    pub transaction: Option<TransactionId>,
    pub chemin: RdfPath,
    pub sujet: Bout,
    pub objet: Bout,
    pub graphes: Graphes,
    /// Les lignes d'entrée. Sans elles, une seule ligne, vide.
    pub entree: Option<Box<dyn Operator>>,
    /// Le nombre de colonnes d'une ligne de sortie. Les premières sont celles de l'entrée.
    pub colonnes: usize,
    pub chunk_size: usize,
    pub etat: Etat,
}

#[derive(Default)]
pub(super) struct Etat {
    /// Le morceau d'entrée en cours, et ses lignes encore à lire.
    morceau: Option<(DataChunk, VecDeque<usize>)>,
    entree_finie: bool,
    /// Ce qu'il reste à suivre : une ligne d'entrée, un graphe, et un départ.
    a_suivre: VecDeque<Depart>,
    /// Le dernier départ suivi. Des lignes qui se suivent partent souvent du même nœud.
    dernier: Option<(Suivi, Arc<Vec<Term>>)>,
}

#[derive(Clone)]
struct Depart {
    ligne: Vec<Value>,
    suivi: Suivi,
    /// Ce que l'autre bout doit être.
    arrivee: Arrivee,
}

/// Un nœud d'où suivre le chemin, ou le remonter.
#[derive(Clone, PartialEq)]
struct Suivi {
    graphe: Option<String>,
    noeud: Term,
    a_rebours: bool,
}

#[derive(Clone)]
enum Arrivee {
    Connue(Term),
    /// Le nœud de départ : `?x p+ ?x`.
    Depart,
    Libre,
}

impl PathScanOperator {
    /// Lit la ligne d'entrée suivante, et dit d'où partir pour elle. `false` : il n'y en a plus.
    fn ligne_suivante(&mut self) -> Result<bool, OperatorError> {
        let mut ligne = vec![Value::Null; self.colonnes];
        if let Some(entree) = &mut self.entree {
            loop {
                if let Some((morceau, lignes)) = &mut self.etat.morceau
                    && let Some(rang) = lignes.pop_front()
                {
                    for (colonne, valeur) in ligne.iter_mut().enumerate() {
                        if let Some(lue) = morceau.column(colonne).and_then(|c| c.get_value(rang)) {
                            *valeur = lue;
                        }
                    }
                    break;
                }
                let Some(morceau) = entree.next()? else {
                    return Ok(false);
                };
                let lignes = morceau.selected_indices().collect();
                self.etat.morceau = Some((morceau, lignes));
            }
        } else if std::mem::replace(&mut self.etat.entree_finie, true) {
            return Ok(false);
        }
        self.partir(&ligne);
        Ok(true)
    }

    fn partir(&mut self, ligne: &[Value]) {
        let noms: Vec<Option<String>> = match &self.graphes {
            Graphes::Defaut => vec![None],
            Graphes::Nomme(nom) => vec![Some(nom.clone())],
            Graphes::Tous(colonne) => {
                let voulu = en_terme(&ligne[*colonne]);
                let mut noms = self.store.graph_names();
                noms.retain(|nom| voulu.as_ref().is_none_or(|v| *v == Term::iri(nom.as_str())));
                noms.sort_unstable();
                noms.into_iter().map(Some).collect()
            }
        };

        for nom in noms {
            let Some(graphe) = self.graphe(nom.as_deref()) else {
                continue;
            };
            let mut ligne = ligne.to_vec();
            if let (Graphes::Tous(colonne), Some(nom)) = (&self.graphes, &nom) {
                ligne[*colonne] = rdf_valeur::iri(nom);
            }
            let connu = |bout: &Bout| match bout {
                Bout::Fixe(terme) => Some(terme.clone()),
                Bout::Variable(colonne) => en_terme(&ligne[*colonne]),
            };
            let (sujet, objet) = (connu(&self.sujet), connu(&self.objet));
            // On part du bout que l'on connaît ; sinon, de chaque nœud qui peut commencer.
            let (departs, a_rebours, arrivee) = match (sujet, objet) {
                (Some(sujet), objet) => (
                    vec![sujet],
                    false,
                    objet.map_or(Arrivee::Libre, Arrivee::Connue),
                ),
                (None, Some(objet)) => (vec![objet], true, Arrivee::Libre),
                (None, None) => {
                    let arrivee = if self.meme_variable() {
                        Arrivee::Depart
                    } else {
                        Arrivee::Libre
                    };
                    (graphe.departs(&self.chemin), false, arrivee)
                }
            };
            for noeud in departs {
                self.etat.a_suivre.push_back(Depart {
                    ligne: ligne.clone(),
                    suivi: Suivi {
                        graphe: nom.clone(),
                        noeud,
                        a_rebours,
                    },
                    arrivee: arrivee.clone(),
                });
            }
        }
    }

    /// Un graphe nommé, ou celui par défaut.
    fn graphe(&self, nom: Option<&str>) -> Option<Graphe> {
        let store = match nom {
            None => Arc::clone(&self.store),
            Some(nom) => self.store.graph(nom)?,
        };
        Some(Graphe {
            store,
            transaction: self.transaction,
        })
    }

    /// `?x p+ ?x`.
    fn meme_variable(&self) -> bool {
        matches!((&self.sujet, &self.objet), (Bout::Variable(x), Bout::Variable(y)) if x == y)
    }

    fn atteints(&mut self, suivi: &Suivi) -> Result<Arc<Vec<Term>>, Cancelled> {
        if let Some((dernier, atteints)) = &self.etat.dernier
            && dernier == suivi
        {
            return Ok(Arc::clone(atteints));
        }
        let atteints = Arc::new(match self.graphe(suivi.graphe.as_deref()) {
            Some(graphe) => graphe.atteints(&self.chemin, &suivi.noeud, suivi.a_rebours)?,
            None => Vec::new(),
        });
        self.etat.dernier = Some((suivi.clone(), Arc::clone(&atteints)));
        Ok(atteints)
    }
}

impl Operator for PathScanOperator {
    fn next(&mut self) -> Result<Option<DataChunk>, OperatorError> {
        let types = vec![LogicalType::Any; self.colonnes];
        let mut sortie = DataChunk::with_capacity(&types, self.chunk_size);
        let mut lignes = 0;
        while lignes < self.chunk_size {
            let Some(depart) = self.etat.a_suivre.pop_front() else {
                if self.ligne_suivante()? {
                    continue;
                }
                break;
            };
            let atteints = self.atteints(&depart.suivi)?;
            let mut ligne = depart.ligne;
            let (de, vers) = if depart.suivi.a_rebours {
                (&self.objet, &self.sujet)
            } else {
                (&self.sujet, &self.objet)
            };
            lier(&mut ligne, de, &depart.suivi.noeud);
            for terme in atteints.iter() {
                let convient = match &depart.arrivee {
                    Arrivee::Libre => true,
                    Arrivee::Depart => *terme == depart.suivi.noeud,
                    Arrivee::Connue(voulu) => terme == voulu,
                };
                if !convient {
                    continue;
                }
                let liee = lier(&mut ligne, vers, terme);
                for (colonne, valeur) in ligne.iter().enumerate() {
                    if let Some(colonne) = sortie.column_mut(colonne) {
                        colonne.push_value(valeur.clone());
                    }
                }
                lignes += 1;
                if let Some(colonne) = liee {
                    ligne[colonne] = Value::Null;
                }
            }
        }
        sortie.set_count(lignes);
        Ok((lignes > 0).then_some(sortie))
    }

    fn reset(&mut self) {
        if let Some(entree) = &mut self.entree {
            entree.reset();
        }
        self.etat = Etat::default();
    }

    fn name(&self) -> &'static str {
        "RdfPathScan"
    }
}

/// Donne à la variable d'un bout le terme trouvé, si rien ne la liait. Rend alors sa colonne.
fn lier(ligne: &mut [Value], bout: &Bout, terme: &Term) -> Option<usize> {
    let Bout::Variable(colonne) = bout else {
        return None;
    };
    if !ligne[*colonne].is_null() {
        return None;
    }
    ligne[*colonne] = en_valeur(terme);
    Some(*colonne)
}

/// Chaque terme une fois, dans l'ordre de sa première venue.
fn distincts(termes: impl IntoIterator<Item = Term>) -> Vec<Term> {
    let mut vus = FxHashSet::default();
    (termes.into_iter())
        .filter(|terme| vus.insert(terme.clone()))
        .collect()
}

/// Le bout où mène un triplet, quand on le suit, ou qu'on le remonte.
fn bout_atteint(triplet: &Triple, a_rebours: bool) -> Term {
    if a_rebours {
        triplet.subject().clone()
    } else {
        triplet.object().clone()
    }
}

impl Graphe {
    fn trouver(
        &self,
        sujet: Option<&Term>,
        predicat: Option<&str>,
        objet: Option<&Term>,
    ) -> Vec<Arc<Triple>> {
        let motif = TriplePattern {
            subject: sujet.cloned(),
            predicate: predicat.map(Term::iri),
            object: objet.cloned(),
        };
        self.store.find_with_pending(&motif, self.transaction)
    }

    /// Les sujets et les objets : `nodes(G)`, dans la norme.
    fn noeuds(&self) -> Vec<Term> {
        let triplets = self.trouver(None, None, None);
        distincts((triplets.iter()).flat_map(|t| [t.subject().clone(), t.object().clone()]))
    }

    /// Les nœuds d'où `chemin` peut partir.
    fn departs(&self, chemin: &RdfPath) -> Vec<Term> {
        let premier_pas = match chemin {
            RdfPath::Repeat {
                path, zero: false, ..
            } => &**path,
            _ => chemin,
        };
        let (pas, a_rebours) = match premier_pas {
            RdfPath::Inverse(pas) => (&**pas, true),
            _ => (premier_pas, false),
        };
        let RdfPath::Predicate(predicat) = pas else {
            return self.noeuds();
        };
        let triplets = self.trouver(None, Some(predicat), None);
        distincts(triplets.iter().map(|t| bout_atteint(t, !a_rebours)))
    }

    /// Les nœuds que `chemin` atteint depuis `depart`, chacun une fois. `a_rebours` : ceux d'où
    /// il mène à `depart`.
    ///
    /// Un parcours peut visiter tout le graphe : chaque nœud suivi est l'occasion de s'arrêter.
    fn atteints(
        &self,
        chemin: &RdfPath,
        depart: &Term,
        a_rebours: bool,
    ) -> Result<Vec<Term>, Cancelled> {
        cancel::check()?;
        let voisins = |predicat: Option<&str>, a_rebours: bool| {
            if a_rebours {
                self.trouver(None, predicat, Some(depart))
            } else {
                self.trouver(Some(depart), predicat, None)
            }
        };
        Ok(match chemin {
            RdfPath::Predicate(predicat) => {
                let triplets = voisins(Some(predicat), a_rebours);
                distincts(triplets.iter().map(|t| bout_atteint(t, a_rebours)))
            }
            RdfPath::Inverse(chemin) => self.atteints(chemin, depart, !a_rebours)?,
            RdfPath::Sequence(etapes) => {
                let mut noeuds = vec![depart.clone()];
                for i in 0..etapes.len() {
                    let etape = &etapes[if a_rebours { etapes.len() - 1 - i } else { i }];
                    noeuds = self.nouveaux(etape, &noeuds, a_rebours, &mut FxHashSet::default())?;
                }
                noeuds
            }
            RdfPath::Alternative(choix) => {
                let mut vus = FxHashSet::default();
                let mut atteints = Vec::new();
                for un in choix {
                    let depart = std::slice::from_ref(depart);
                    atteints.extend(self.nouveaux(un, depart, a_rebours, &mut vus)?);
                }
                atteints
            }
            RdfPath::Negated { forward, inverse } => {
                let sauf = |exclus: &Option<Vec<String>>, a_rebours: bool| -> Vec<Term> {
                    let Some(exclus) = exclus else {
                        return Vec::new();
                    };
                    let est_exclu = |predicat: &Term| matches!(predicat, Term::Iri(iri) if exclus.iter().any(|e| e == iri.as_str()));
                    (voisins(None, a_rebours).iter())
                        .filter(|t| !est_exclu(t.predicate()))
                        .map(|t| bout_atteint(t, a_rebours))
                        .collect()
                };
                distincts((sauf(forward, a_rebours).into_iter()).chain(sauf(inverse, !a_rebours)))
            }
            RdfPath::Repeat { path, zero, many } => {
                let mut vus = FxHashSet::default();
                let mut atteints = Vec::new();
                if *zero {
                    vus.insert(depart.clone());
                    atteints.push(depart.clone());
                }
                let mut front = vec![depart.clone()];
                loop {
                    let suivants = self.nouveaux(path, &front, a_rebours, &mut vus)?;
                    atteints.extend(suivants.iter().cloned());
                    if !*many || suivants.is_empty() {
                        break atteints;
                    }
                    front = suivants;
                }
            }
        })
    }

    /// Ce que `chemin` atteint depuis ces nœuds, et que `vus` n'avait pas.
    fn nouveaux(
        &self,
        chemin: &RdfPath,
        noeuds: &[Term],
        a_rebours: bool,
        vus: &mut FxHashSet<Term>,
    ) -> Result<Vec<Term>, Cancelled> {
        let mut nouveaux = Vec::new();
        for noeud in noeuds {
            let atteints = self.atteints(chemin, noeud, a_rebours)?;
            nouveaux.extend((atteints.into_iter()).filter(|terme| vus.insert(terme.clone())));
        }
        Ok(nouveaux)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use obrain_core::graph::rdf::Triple;

    /// Une jointure peut rejouer son côté : le chemin repart alors de zéro.
    #[test]
    fn un_chemin_se_rejoue() {
        let noeud = |nom: &str| Term::iri(format!("http://e/{nom}"));
        let store = Arc::new(RdfStore::new());
        for (sujet, objet) in [("a", "b"), ("b", "c")] {
            store.insert(Triple::new(noeud(sujet), noeud("p"), noeud(objet)));
        }
        let chemin = RdfPath::Repeat {
            path: Box::new(RdfPath::Predicate("http://e/p".to_string())),
            zero: false,
            many: true,
        };
        let scan = |entree, sujet, objet| PathScanOperator {
            store: Arc::clone(&store),
            transaction: None,
            chemin: chemin.clone(),
            sujet,
            objet,
            graphes: Graphes::Defaut,
            entree,
            colonnes: 2,
            // Une ligne à la fois : l'état passe d'un morceau à l'autre.
            chunk_size: 1,
            etat: Etat::default(),
        };
        let compter = |operateur: &mut dyn Operator| {
            let mut lignes = 0;
            while let Some(morceau) = operateur.next().unwrap() {
                lignes += morceau.row_count();
            }
            lignes
        };

        let premier = scan(None, Bout::Fixe(noeud("a")), Bout::Variable(0));
        let mut suite = scan(
            Some(Box::new(premier)),
            Bout::Variable(0),
            Bout::Variable(1),
        );
        assert_eq!(suite.name(), "RdfPathScan");
        // `a` mène à `b` et `c` ; `b` mène à `c`, et `c` à rien.
        assert_eq!(compter(&mut suite), 1);
        assert_eq!(compter(&mut suite), 0);
        suite.reset();
        assert_eq!(compter(&mut suite), 1);
    }
}
