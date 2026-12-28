//! Chercher comme on écrit : en entier d'abord, mais aussi pendant qu'on tape, et avec une faute.
//!
//! BM25 additionne ce que rapporte chaque mot : un document qui répète un mot de la question passe
//! devant celui qui les a tous. Ici, ce qu'un document a de la question décide d'abord ([`WordHit::coverage`]),
//! et BM25 départage.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};

use obrain_common::types::NodeId;

use super::inverted_index::{InvertedIndex, RETIRE, melange};
use super::liste::Liste;
use super::tokenizer::runs;

/// A document found by [`InvertedIndex::search_words`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WordHit {
    /// The node of the document.
    pub node: NodeId,
    /// How much of the query the document has, from 0 excluded to 1: the share of its words, each
    /// for what it says (a word that every document has says next to nothing). A word that only
    /// begins like that of the query, or that is some letters away from it, counts for a little less.
    pub coverage: f64,
    /// The BM25 score, on the same words.
    pub score: f64,
}

/// Ce que vaut un mot trouvé autrement qu'en toutes lettres.
const ACCOLE: f64 = 0.95;
const COMMENCE: f64 = 0.9;
const UNE_FAUTE: f64 = 0.8;
const DEUX_FAUTES: f64 = 0.6;

/// À partir de combien de lettres un mot peut porter une faute, puis deux.
const POUR_UNE_FAUTE: usize = 5;
const POUR_DEUX_FAUTES: usize = 9;

/// Combien de mots différents, au plus, pour un mot que l'on tape ou qui porte une faute. Les plus
/// répandus restent.
const SUITES: usize = 64;
const VOISINS: usize = 16;

/// Un mot de la question, et tout ce qui le trouve, le meilleur d'abord.
struct Mot<'i> {
    poids: f64,
    trouve_par: Vec<(&'i Liste, f64)>,
}

/// Ce qu'un document a de la question, pendant qu'on la lit.
#[derive(Clone, Copy, Default)]
struct Case {
    couverture: f64,
    score: f64,
    /// Le rang, à partir de un, du dernier mot trouvé. Zéro : aucun.
    dernier: u32,
}

/// Une case par document, gardée d'une recherche à l'autre et rendue vide.
#[derive(Default)]
struct Brouillon {
    cases: Vec<Case>,
    touches: Vec<u32>,
}

thread_local! {
    static BROUILLON: RefCell<Brouillon> = RefCell::default();
}

/// Un document à prendre ou à laisser. Le plus grand est le meilleur.
struct Candidat(WordHit);

impl Ord for Candidat {
    fn cmp(&self, autre: &Self) -> Ordering {
        (self.0.coverage)
            .total_cmp(&autre.0.coverage)
            .then_with(|| self.0.score.total_cmp(&autre.0.score))
            .then_with(|| melange(autre.0.node).cmp(&melange(self.0.node)))
    }
}

impl PartialOrd for Candidat {
    fn partial_cmp(&self, autre: &Self) -> Option<Ordering> {
        Some(self.cmp(autre))
    }
}

impl PartialEq for Candidat {
    fn eq(&self, autre: &Self) -> bool {
        self.cmp(autre) == Ordering::Equal
    }
}

impl Eq for Candidat {}

impl InvertedIndex {
    /// The `k` documents that have the most of `query`, the best first, among those that `keep`
    /// accepts.
    ///
    /// `keep` is asked about a document only when it would be one of them: a filter that few
    /// documents pass costs one question for each document found.
    ///
    /// - The last word may be one that is still being typed: it also finds the words that begin
    ///   like it, unless something follows it.
    /// - Two words of the query also find them written as one: `web socket` finds `websocket`.
    /// - A word that fewer than `k` documents have also finds those that are one letter away from it
    ///   (two from nine letters on), but not under five letters, nor with a digit, nor when the
    ///   first letter differs.
    pub fn search_words(
        &self,
        query: &str,
        k: usize,
        mut keep: impl FnMut(NodeId) -> bool,
    ) -> Vec<WordHit> {
        let mots = self.mots_de(query, k);
        if mots.is_empty() || k == 0 || self.live_docs == 0 {
            return Vec::new();
        }
        let total: f64 = mots.iter().map(|m| m.poids).sum();
        let longueur_moyenne = self.total_length as f64 / self.live_docs as f64;
        let (k1, b) = (self.config.k1, self.config.b);

        let mut candidats = BROUILLON.with_borrow_mut(|Brouillon { cases, touches }| {
            if cases.len() < self.doc_lengths.len() {
                cases.resize(self.doc_lengths.len(), Case::default());
            }
            for (rang, mot) in (1..).zip(&mots) {
                for &(liste, valeur) in &mot.trouve_par {
                    for p in liste.iter() {
                        let longueur = self.doc_lengths[p.doc as usize];
                        let case = &mut cases[p.doc as usize];
                        // Déjà trouvé, d'une façon qui vaut au moins celle-ci.
                        if longueur == RETIRE || case.dernier == rang {
                            continue;
                        }
                        if case.dernier == 0 {
                            touches.push(p.doc);
                        }
                        case.dernier = rang;
                        case.couverture += mot.poids * valeur;
                        let freq = f64::from(p.freq);
                        let norme = 1.0 - b + b * f64::from(longueur) / longueur_moyenne;
                        case.score +=
                            mot.poids * valeur * (freq * (k1 + 1.0)) / (freq + k1 * norme);
                    }
                }
            }
            let candidats: Vec<Candidat> = (touches.drain(..))
                .map(|doc| {
                    let case = std::mem::take(&mut cases[doc as usize]);
                    Candidat(WordHit {
                        node: self.doc_ids[doc as usize],
                        coverage: (case.couverture / total).min(1.0),
                        score: case.score,
                    })
                })
                .collect();
            BinaryHeap::from(candidats)
        });

        let mut trouves = Vec::with_capacity(k.min(candidats.len()));
        while trouves.len() < k
            && let Some(Candidat(hit)) = candidats.pop()
        {
            if keep(hit.node) {
                trouves.push(hit);
            }
        }
        trouves
    }

    /// Les mots de la question, une fois chacun, avec ce qui les trouve.
    fn mots_de(&self, query: &str, k: usize) -> Vec<Mot<'_>> {
        // Chaque mot, avec le nom dont il est une partie.
        let mut dits: Vec<(String, Option<String>)> = Vec::new();
        for suite in runs(query) {
            let mut mots = self.tokenizer.tokenize(suite);
            let nom = mots.first().filter(|nom| mots[1..].concat() == **nom);
            if let Some(nom) = nom.cloned() {
                // Un nom d'une seule pièce se cherche par ses parties, qu'il ait été écrit
                // `webSocket`, `web_socket` ou `websocket`.
                mots.remove(0);
                dits.extend(mots.into_iter().map(|mot| (mot, Some(nom.clone()))));
            } else {
                dits.extend(mots.into_iter().map(|mot| (mot, None)));
            }
        }
        let paires: Vec<[String; 3]> = dits
            .windows(2)
            .map(|d| {
                [
                    d[0].0.clone(),
                    d[1].0.clone(),
                    format!("{}{}", d[0].0, d[1].0),
                ]
            })
            .collect();
        // Le mot que l'on écrit encore : la question finit par lui.
        let s_ecrit = (query.chars().next_back().filter(|c| c.is_alphanumeric()))
            .and(dits.last())
            .map(|(mot, _)| mot.clone());
        let mut vus = HashSet::new();
        dits.retain(|(mot, _)| vus.insert(mot.clone()));

        (dits.iter())
            .map(|(dit, nom)| {
                let accoles = (paires.iter())
                    .filter(|[a, b, _]| a == dit || b == dit)
                    .map(|[_, _, accole]| accole);
                self.mot(
                    dit,
                    nom.iter().chain(accoles),
                    s_ecrit.as_ref() == Some(dit),
                    k,
                )
            })
            .collect()
    }

    /// Ce qui trouve `dit` : lui-même, les `noms` qui le contiennent, et ce qui y ressemble.
    fn mot<'n>(
        &self,
        dit: &str,
        noms: impl Iterator<Item = &'n String>,
        s_ecrit: bool,
        k: usize,
    ) -> Mot<'_> {
        let mut trouve_par: Vec<(&Liste, f64)> = Vec::new();
        let mut portee = 0;
        let mut ajouter = |liste, valeur| {
            let documents = self.portee(liste);
            if documents > 0 {
                trouve_par.push((liste, valeur));
            }
            portee += documents;
            portee
        };
        let mut trouves = 0;
        if let Some(liste) = self.publications(dit) {
            trouves = ajouter(liste, 1.0);
        }
        for liste in noms.filter_map(|nom| self.publications(nom)) {
            trouves = ajouter(liste, ACCOLE);
        }
        if s_ecrit {
            let suites = self.vocabulaire.qui_commencent(dit).map(|mot| (mot, 1));
            for (liste, _) in self.les_plus_repandus(suites, SUITES) {
                trouves = ajouter(liste, COMMENCE);
            }
        }
        let fautes = match dit.chars().count() {
            _ if trouves >= k || dit.chars().any(char::is_numeric) => 0,
            POUR_DEUX_FAUTES.. => 2,
            POUR_UNE_FAUTE.. => 1,
            _ => 0,
        };
        if fautes > 0 {
            let mut voisins = self.vocabulaire.a_quelques_fautes(dit, fautes);
            if voisins.iter().any(|(_, fautes)| *fautes == 1) {
                voisins.retain(|(_, fautes)| *fautes == 1);
            }
            for (liste, fautes) in self.les_plus_repandus(voisins, VOISINS) {
                let valeur = if fautes == 1 { UNE_FAUTE } else { DEUX_FAUTES };
                trouves = ajouter(liste, valeur);
            }
        }
        // Ce que dit le mot sous toutes ses formes : l'IDF de BM25.
        let n = self.live_docs as f64;
        let df = (trouves as f64).min(n);
        Mot {
            poids: ((n - df + 0.5) / (df + 0.5) + 1.0).ln(),
            trouve_par,
        }
    }

    /// Les listes de ces termes, chacun avec ses fautes, les plus longues d'abord.
    fn les_plus_repandus(
        &self,
        termes: impl IntoIterator<Item = (u32, usize)>,
        combien: usize,
    ) -> Vec<(&Liste, usize)> {
        let mut listes: Vec<(u32, usize)> = termes.into_iter().collect();
        listes.sort_by(|(a, _), (b, _)| {
            let longueur = |n: &u32| self.postings[*n as usize].len();
            (longueur(b).cmp(&longueur(a)))
                .then_with(|| self.vocabulaire.mot(*a).cmp(self.vocabulaire.mot(*b)))
        });
        listes.truncate(combien);
        (listes.into_iter())
            .map(|(numero, fautes)| (&self.postings[numero as usize], fautes))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::BM25Config;
    use super::*;

    fn index(textes: &[&str]) -> InvertedIndex {
        let mut index = InvertedIndex::new(BM25Config::default());
        for (i, texte) in textes.iter().enumerate() {
            index.insert(NodeId::new(i as u64), texte);
        }
        index
    }

    fn trouves(index: &InvertedIndex, question: &str) -> Vec<u64> {
        (index.search_words(question, 10, |_| true).iter())
            .map(|hit| hit.node.as_u64())
            .collect()
    }

    #[test]
    fn celui_qui_a_tous_les_mots_passe_devant_celui_qui_en_repete_un() {
        let index = index(&[
            "graphe graphe graphe graphe graphe graphe",
            "un long texte qui parle du verrou, puis de bien autre chose, et enfin du graphe",
            "verrou",
        ]);
        let hits = index.search_words("verrou du graphe", 10, |_| true);
        assert_eq!(hits[0].node, NodeId::new(1));
        assert!((hits[0].coverage - 1.0).abs() < 1e-12);
        assert!(hits[1].coverage < 1.0);
        assert_eq!(hits.len(), 3);
    }

    #[test]
    fn un_mot_rare_compte_plus_qu_un_mot_que_tous_ont() {
        let mut textes = vec!["comment faire la chose"; 40];
        textes.push("obrain");
        let index = index(&textes);
        let hits = index.search_words("comment faire obrain", 3, |_| true);
        assert_eq!(hits[0].node, NodeId::new(40), "{hits:?}");
    }

    #[test]
    fn un_mot_se_trouve_pendant_qu_on_l_ecrit() {
        let index = index(&["la migration de la base", "migrer", "une autre note"]);
        assert_eq!(trouves(&index, "migrat"), [0]);
        assert_eq!(trouves(&index, "migr").len(), 2);
        assert_eq!(trouves(&index, "migr "), [0u64; 0], "un mot fini");
        assert_eq!(
            trouves(&index, "migr base"),
            [0],
            "ce n'est plus le dernier"
        );
        // Le mot entier vaut mieux que celui qui ne fait que commencer pareil.
        let entier = super::tests::index(&["orchestrator", "orchestra"]);
        assert_eq!(trouves(&entier, "orchestra"), [1, 0]);
    }

    #[test]
    fn un_mot_se_trouve_avec_une_faute() {
        let index = index(&["obrain", "orchestrator", "plan", "abc12345"]);
        assert_eq!(trouves(&index, "obrian "), [0]);
        assert_eq!(trouves(&index, "orchetsrattor "), [1], "deux fautes");
        assert_eq!(
            trouves(&index, "obrxxn "),
            [0u64; 0],
            "deux, c'est trop pour six lettres"
        );
        assert_eq!(trouves(&index, "plam "), [0u64; 0], "trop court");
        assert_eq!(
            trouves(&index, "abc12346 "),
            [0u64; 0],
            "un numéro est celui-là"
        );
        let deux = super::tests::index(&["obrain", "obrian"]);
        assert_eq!(trouves(&deux, "obrian "), [1, 0], "le mot exact d'abord");
    }

    #[test]
    fn un_nom_se_trouve_quelle_que_soit_la_facon_de_l_ecrire() {
        let index = index(&["WebSocket", "web_socket", "websocket", "le web", "Socket"]);
        for question in ["web socket", "webSocket", "WebSocket", "web-socket"] {
            let mut trois = trouves(&index, question);
            trois.truncate(3);
            trois.sort_unstable();
            assert_eq!(trois, [0, 1, 2], "{question}");
        }
        let hits = index.search_words("websocket", 10, |_| true);
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.coverage == 1.0));
    }

    #[test]
    fn un_filtre_ne_coute_aucun_resultat() {
        let textes: Vec<String> = (0..1_000).map(|i| format!("note numero{i}")).collect();
        let textes: Vec<&str> = textes.iter().map(String::as_str).collect();
        let index = index(&textes);
        let mut demandes = 0;
        let hits = index.search_words("note ", 5, |n| {
            demandes += 1;
            n.as_u64() % 100 == 7
        });
        assert_eq!(hits.len(), 5);
        assert!(demandes <= 1_000);
        assert_eq!(
            index
                .search_words("note ", 20, |n| n.as_u64() % 100 == 7)
                .len(),
            10
        );
    }

    /// Ce qui a été retiré ne se trouve plus, et ne compte plus : la même réponse qu'un index neuf.
    #[test]
    fn un_index_modifie_repond_comme_un_neuf() {
        let texte = |i: u64| format!("note {} sur {} et graphe{}", i % 7, i % 13, i % 5);
        let mut modifie = InvertedIndex::new(BM25Config::default());
        for i in 0..900 {
            modifie.insert(NodeId::new(i), &texte(i * 31));
        }
        for i in 0..900 {
            if i % 3 == 0 {
                modifie.remove(NodeId::new(i));
            } else {
                modifie.insert(NodeId::new(i), &texte(i));
            }
        }
        let mut neuf = InvertedIndex::new(BM25Config::default());
        for i in (0..900).filter(|i| i % 3 != 0) {
            neuf.insert(NodeId::new(i), &texte(i));
        }
        for question in [
            "graphe3",
            "note 5 sur 12",
            "graph",
            "sur 4 et graphe",
            "rien",
        ] {
            let lire = |i: &InvertedIndex| i.search_words(question, 25, |_| true);
            assert_eq!(lire(&modifie), lire(&neuf), "{question}");
        }
        assert!(neuf.search_words("", 10, |_| true).is_empty());
        assert!(neuf.search_words("… —", 10, |_| true).is_empty());
        assert!(neuf.search_words("note", 0, |_| true).is_empty());
    }
}
