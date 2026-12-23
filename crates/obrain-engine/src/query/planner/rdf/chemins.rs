//! Les chemins de propriétés de longueur libre (`p+`, `p*`, `p?`), suivis dans le magasin
//! (obrain#570).
//!
//! Ils se traduisaient en une union de jointures, une par longueur, jusqu'à dix. SPARQL 1.1
//! (section 9.3) demande autre chose : chaque nœud atteint, une fois, à toute distance. Un
//! parcours en largeur le fait, depuis le bout que l'on connaît.

use std::collections::VecDeque;
use std::sync::Arc;

use obrain_common::types::{LogicalType, TransactionId, Value};
use obrain_common::utils::hash::{FxHashMap, FxHashSet};
use obrain_core::execution::DataChunk;
use obrain_core::execution::operators::{Operator, OperatorError};
use obrain_core::graph::rdf::{RdfStore, Term, Triple, TriplePattern};

use super::term_to_string;
use crate::query::plan::RdfPath;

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

/// Les termes d'un graphe que le texte d'une colonne peut désigner.
///
/// Une colonne RDF ne garde que le texte d'un terme. Un IRI et un nœud anonyme s'en déduisent ;
/// un littéral a pu perdre son type ou sa langue, et se cherche parmi ceux du graphe.
#[derive(Default)]
struct Litteraux(Option<FxHashMap<String, Vec<Term>>>);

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
    litteraux: FxHashMap<Option<String>, Litteraux>,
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

/// Ce que l'on sait d'un bout : le terme, ou le texte qu'une colonne en a gardé.
#[derive(Clone)]
enum Connu {
    Terme(Term),
    Texte(String),
}

#[derive(Clone)]
enum Arrivee {
    Connue(Connu),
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
                let voulu = match &ligne[*colonne] {
                    Value::Null => None,
                    valeur => Some(texte(valeur)),
                };
                let mut noms = self.store.graph_names();
                noms.retain(|nom| voulu.as_ref().is_none_or(|voulu| voulu == nom));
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
                ligne[*colonne] = Value::from(nom.as_str());
            }
            let connu = |bout: &Bout| match bout {
                Bout::Fixe(terme) => Some(Connu::Terme(terme.clone())),
                Bout::Variable(colonne) => match &ligne[*colonne] {
                    Value::Null => None,
                    valeur => Some(Connu::Texte(texte(valeur))),
                },
            };
            let (sujet, objet) = (connu(&self.sujet), connu(&self.objet));
            // On part du bout que l'on connaît ; sinon, de chaque nœud qui peut commencer.
            let (departs, a_rebours, arrivee) = match (sujet, objet) {
                (Some(sujet), objet) => (
                    self.termes(&nom, &graphe, sujet),
                    false,
                    objet.map_or(Arrivee::Libre, Arrivee::Connue),
                ),
                (None, Some(objet)) => (self.termes(&nom, &graphe, objet), true, Arrivee::Libre),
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

    /// Les termes du graphe que désigne un bout connu.
    fn termes(&mut self, nom: &Option<String>, graphe: &Graphe, bout: Connu) -> Vec<Term> {
        let texte = match bout {
            Connu::Terme(terme) => return vec![terme],
            Connu::Texte(texte) => texte,
        };
        let noeud = match texte.strip_prefix("_:") {
            Some(id) => Term::blank(id),
            None => Term::iri(texte.as_str()),
        };
        if !(graphe.trouver(Some(&noeud), None, None)).is_empty()
            || !(graphe.trouver(None, None, Some(&noeud))).is_empty()
        {
            return vec![noeud];
        }
        let litteraux = self.etat.litteraux.entry(nom.clone()).or_default();
        let par_texte = litteraux.0.get_or_insert_with(|| {
            let mut par_texte = FxHashMap::<String, Vec<Term>>::default();
            let triplets = graphe.trouver(None, None, None);
            for terme in distincts(triplets.iter().map(|t| t.object().clone())) {
                if matches!(terme, Term::Literal(_)) {
                    par_texte
                        .entry(term_to_string(&terme))
                        .or_default()
                        .push(terme);
                }
            }
            par_texte
        });
        // Inconnu du graphe, un nœud n'y mène qu'à lui-même, par un chemin de longueur zéro.
        par_texte
            .get(&texte)
            .cloned()
            .unwrap_or_else(|| vec![noeud])
    }

    fn atteints(&mut self, suivi: &Suivi) -> Arc<Vec<Term>> {
        if let Some((dernier, atteints)) = &self.etat.dernier
            && dernier == suivi
        {
            return Arc::clone(atteints);
        }
        let graphe = self.graphe(suivi.graphe.as_deref());
        let atteints = Arc::new(graphe.map_or_else(Vec::new, |graphe| {
            graphe.atteints(&self.chemin, &suivi.noeud, suivi.a_rebours)
        }));
        self.etat.dernier = Some((suivi.clone(), Arc::clone(&atteints)));
        atteints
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
            let atteints = self.atteints(&depart.suivi);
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
                    Arrivee::Connue(Connu::Terme(voulu)) => terme == voulu,
                    Arrivee::Connue(Connu::Texte(voulu)) => term_to_string(terme) == *voulu,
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
    ligne[*colonne] = Value::from(term_to_string(terme));
    Some(*colonne)
}

/// Le texte d'une valeur, tel que les colonnes RDF le comparent.
fn texte(valeur: &Value) -> String {
    match valeur {
        Value::String(texte) => texte.to_string(),
        autre => autre.to_string(),
    }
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
    fn atteints(&self, chemin: &RdfPath, depart: &Term, a_rebours: bool) -> Vec<Term> {
        let voisins = |predicat: Option<&str>, a_rebours: bool| {
            if a_rebours {
                self.trouver(None, predicat, Some(depart))
            } else {
                self.trouver(Some(depart), predicat, None)
            }
        };
        match chemin {
            RdfPath::Predicate(predicat) => {
                let triplets = voisins(Some(predicat), a_rebours);
                distincts(triplets.iter().map(|t| bout_atteint(t, a_rebours)))
            }
            RdfPath::Inverse(chemin) => self.atteints(chemin, depart, !a_rebours),
            RdfPath::Sequence(etapes) => {
                let mut noeuds = vec![depart.clone()];
                for i in 0..etapes.len() {
                    let etape = &etapes[if a_rebours { etapes.len() - 1 - i } else { i }];
                    noeuds = distincts(
                        (noeuds.iter()).flat_map(|noeud| self.atteints(etape, noeud, a_rebours)),
                    );
                }
                noeuds
            }
            RdfPath::Alternative(choix) => {
                distincts((choix.iter()).flat_map(|un| self.atteints(un, depart, a_rebours)))
            }
            RdfPath::Negated { forward, inverse } => {
                let sauf = |exclus: &Option<Vec<String>>, a_rebours: bool| -> Vec<Term> {
                    let Some(exclus) = exclus else {
                        return Vec::new();
                    };
                    (voisins(None, a_rebours).iter())
                        .filter(|t| !exclus.contains(&term_to_string(t.predicate())))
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
                    let suivants: Vec<Term> = (front.iter())
                        .flat_map(|noeud| self.atteints(path, noeud, a_rebours))
                        .filter(|noeud| vus.insert(noeud.clone()))
                        .collect();
                    atteints.extend(suivants.iter().cloned());
                    if !*many || suivants.is_empty() {
                        return atteints;
                    }
                    front = suivants;
                }
            }
        }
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
