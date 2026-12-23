//! Les chemins de propriétés de longueur libre (`p+`, `p*`, `p?`), suivis dans le magasin
//! (obrain#570).
//!
//! Ils se traduisaient en une union de jointures, une par longueur, jusqu'à dix. SPARQL 1.1
//! (section 9.3) demande autre chose : chaque nœud atteint, une fois, à toute distance. Un
//! parcours en largeur le fait, depuis le bout que l'on connaît.

use std::collections::VecDeque;
use std::sync::Arc;

use obrain_common::types::{LogicalType, Value};
use obrain_common::utils::hash::{FxHashMap, FxHashSet};
use obrain_core::execution::DataChunk;
use obrain_core::execution::operators::{Operator, OperatorError};
use obrain_core::graph::rdf::{RdfStore, Term, TriplePattern};

use super::term_to_string;
use crate::query::plan::RdfPath;

/// Un bout du chemin.
pub(super) enum Bout {
    /// Un terme écrit dans la requête.
    Fixe(Term),
    /// Une colonne des lignes d'entrée.
    Colonne(usize),
    /// Une variable que rien ne lie encore : elle a sa colonne de sortie, après les autres.
    Libre(usize),
}

/// Les graphes où le chemin se suit. Un chemin ne passe pas d'un graphe à l'autre.
pub(super) enum Graphes {
    Defaut,
    Nomme(String),
    /// `GRAPH ?g { … }` : chaque graphe nommé, et la colonne de `?g`.
    Tous(usize),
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

#[derive(Clone)]
enum Arrivee {
    Terme(Term),
    Texte(String),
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
        let graphes: Vec<(Option<String>, Arc<RdfStore>)> = match &self.graphes {
            Graphes::Defaut => vec![(None, Arc::clone(&self.store))],
            Graphes::Nomme(nom) => (self.store.graph(nom).into_iter())
                .map(|graphe| (Some(nom.clone()), graphe))
                .collect(),
            Graphes::Tous(colonne) => {
                let voulu = match &ligne[*colonne] {
                    Value::Null => None,
                    valeur => Some(texte(valeur)),
                };
                let mut noms = self.store.graph_names();
                noms.retain(|nom| voulu.as_ref().is_none_or(|voulu| voulu == nom));
                noms.sort_unstable();
                (noms.into_iter())
                    .filter_map(|nom| self.store.graph(&nom).map(|graphe| (Some(nom), graphe)))
                    .collect()
            }
        };

        for (nom, graphe) in graphes {
            let mut ligne = ligne.to_vec();
            if let (Graphes::Tous(colonne), Some(nom)) = (&self.graphes, &nom) {
                ligne[*colonne] = Value::from(nom.as_str());
            }
            let connu = |bout: &Bout| match bout {
                Bout::Fixe(terme) => Some(Arrivee::Terme(terme.clone())),
                Bout::Colonne(colonne) => match &ligne[*colonne] {
                    Value::Null => None,
                    valeur => Some(Arrivee::Texte(texte(valeur))),
                },
                Bout::Libre(_) => None,
            };
            let (sujet, objet) = (connu(&self.sujet), connu(&self.objet));
            // On part du bout que l'on connaît ; sinon, de chaque nœud qui peut commencer.
            let (departs, a_rebours, arrivee) = match (sujet, objet) {
                (Some(sujet), objet) => (
                    self.termes(&nom, &graphe, sujet),
                    false,
                    objet.unwrap_or(Arrivee::Libre),
                ),
                (None, Some(objet)) => (self.termes(&nom, &graphe, objet), true, Arrivee::Libre),
                (None, None) if self.meme_variable() => {
                    (departs(&graphe, &self.chemin), false, Arrivee::Depart)
                }
                (None, None) => (departs(&graphe, &self.chemin), false, Arrivee::Libre),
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

    /// `?x p+ ?x`.
    fn meme_variable(&self) -> bool {
        let colonne = |bout: &Bout| match bout {
            Bout::Fixe(_) => None,
            Bout::Colonne(colonne) | Bout::Libre(colonne) => Some(*colonne),
        };
        colonne(&self.sujet).is_some() && colonne(&self.sujet) == colonne(&self.objet)
    }

    /// Les termes du graphe que désigne un bout connu.
    fn termes(&mut self, nom: &Option<String>, graphe: &RdfStore, bout: Arrivee) -> Vec<Term> {
        let texte = match bout {
            Arrivee::Terme(terme) => return vec![terme],
            Arrivee::Texte(texte) => texte,
            Arrivee::Depart | Arrivee::Libre => return Vec::new(),
        };
        let noeud = match texte.strip_prefix("_:") {
            Some(id) => Term::blank(id),
            None => Term::iri(texte.as_str()),
        };
        let porte = |sujet, object| {
            let motif = TriplePattern {
                subject: sujet,
                predicate: None,
                object,
            };
            !graphe.find(&motif).is_empty()
        };
        if porte(Some(noeud.clone()), None) || porte(None, Some(noeud.clone())) {
            return vec![noeud];
        }
        let litteraux = self.etat.litteraux.entry(nom.clone()).or_default();
        let par_texte = litteraux.0.get_or_insert_with(|| {
            let mut par_texte = FxHashMap::<String, Vec<Term>>::default();
            for terme in distincts(graphe.triples().iter().map(|t| t.object().clone())) {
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
        let graphe = match &suivi.graphe {
            None => Some(Arc::clone(&self.store)),
            Some(nom) => self.store.graph(nom),
        };
        let atteints = Arc::new(graphe.map_or_else(Vec::new, |graphe| {
            atteints(&graphe, &self.chemin, &suivi.noeud, suivi.a_rebours)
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
                    Arrivee::Terme(voulu) => terme == voulu,
                    Arrivee::Texte(voulu) => term_to_string(terme) == *voulu,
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
    let (Bout::Colonne(colonne) | Bout::Libre(colonne)) = bout else {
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

/// Les nœuds d'où `chemin` peut partir.
fn departs(graphe: &RdfStore, chemin: &RdfPath) -> Vec<Term> {
    let porteurs = |predicat: &String| {
        graphe.find(&TriplePattern {
            subject: None,
            predicate: Some(Term::iri(predicat.as_str())),
            object: None,
        })
    };
    let premier_pas = match chemin {
        RdfPath::Repeat {
            path, zero: false, ..
        } => &**path,
        _ => chemin,
    };
    match premier_pas {
        RdfPath::Predicate(predicat) => {
            distincts(porteurs(predicat).iter().map(|t| t.subject().clone()))
        }
        RdfPath::Inverse(chemin) => match &**chemin {
            RdfPath::Predicate(predicat) => {
                distincts(porteurs(predicat).iter().map(|t| t.object().clone()))
            }
            _ => tous_les_noeuds(graphe),
        },
        _ => tous_les_noeuds(graphe),
    }
}

/// Les sujets et les objets du graphe : `nodes(G)`, dans la norme.
fn tous_les_noeuds(graphe: &RdfStore) -> Vec<Term> {
    let triplets = graphe.triples();
    distincts((triplets.iter()).flat_map(|t| [t.subject().clone(), t.object().clone()]))
}

/// Les nœuds que `chemin` atteint depuis `depart`, chacun une fois. `a_rebours` : ceux d'où il
/// mène à `depart`.
fn atteints(graphe: &RdfStore, chemin: &RdfPath, depart: &Term, a_rebours: bool) -> Vec<Term> {
    let voisins = |predicat: Option<&String>, a_rebours: bool| {
        let (subject, object) = if a_rebours {
            (None, Some(depart.clone()))
        } else {
            (Some(depart.clone()), None)
        };
        let predicate = predicat.map(|predicat| Term::iri(predicat.as_str()));
        graphe.find(&TriplePattern {
            subject,
            predicate,
            object,
        })
    };
    let bout = |t: &obrain_core::graph::rdf::Triple, a_rebours: bool| {
        if a_rebours {
            t.subject().clone()
        } else {
            t.object().clone()
        }
    };
    match chemin {
        RdfPath::Predicate(predicat) => {
            let triplets = voisins(Some(predicat), a_rebours);
            distincts(triplets.iter().map(|t| bout(t, a_rebours)))
        }
        RdfPath::Inverse(chemin) => atteints(graphe, chemin, depart, !a_rebours),
        RdfPath::Sequence(etapes) => {
            let mut noeuds = vec![depart.clone()];
            for i in 0..etapes.len() {
                let etape = &etapes[if a_rebours { etapes.len() - 1 - i } else { i }];
                noeuds = distincts(
                    (noeuds.iter()).flat_map(|noeud| atteints(graphe, etape, noeud, a_rebours)),
                );
            }
            noeuds
        }
        RdfPath::Alternative(choix) => {
            distincts((choix.iter()).flat_map(|un| atteints(graphe, un, depart, a_rebours)))
        }
        RdfPath::Negated { forward, inverse } => {
            let sauf = |exclus: &Option<Vec<String>>, a_rebours: bool| {
                let Some(exclus) = exclus else {
                    return Vec::new();
                };
                (voisins(None, a_rebours).iter())
                    .filter(|t| !exclus.contains(&term_to_string(t.predicate())))
                    .map(|t| bout(t, a_rebours))
                    .collect()
            };
            distincts(
                sauf(forward, a_rebours)
                    .into_iter()
                    .chain(sauf(inverse, !a_rebours)),
            )
        }
        RdfPath::Repeat { path, zero, many } => {
            let mut vus = FxHashSet::default();
            let mut atteints_ici = Vec::new();
            if *zero {
                vus.insert(depart.clone());
                atteints_ici.push(depart.clone());
            }
            let mut front = vec![depart.clone()];
            loop {
                let suivants: Vec<Term> = (front.iter())
                    .flat_map(|noeud| atteints(graphe, path, noeud, a_rebours))
                    .filter(|noeud| vus.insert(noeud.clone()))
                    .collect();
                atteints_ici.extend(suivants.iter().cloned());
                if !*many || suivants.is_empty() {
                    return atteints_ici;
                }
                front = suivants;
            }
        }
    }
}
