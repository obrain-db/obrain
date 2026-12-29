//! Chercher comme on écrit : en entier d'abord, mais aussi pendant qu'on tape, et avec une faute.
//!
//! BM25 additionne ce que rapporte chaque mot : un document qui répète un mot de la question passe
//! devant celui qui les a tous. Ici, ce qu'un document a de la question décide d'abord ([`WordHit::coverage`]),
//! puis où ses mots s'y trouvent ([`WordHit::closeness`]) et BM25, ensemble ([`WordHit::tie_break`]).

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};
use std::sync::Arc;

use obrain_common::types::NodeId;
use obrain_common::utils::hash::FxHashMap;

use super::inverted_index::{InvertedIndex, RETIRE, melange};
use super::tokenizer::{Tokenizer, runs};

/// A document found by [`InvertedIndex::word_candidates`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WordHit {
    /// The node of the document.
    pub node: NodeId,
    /// How much of the query the document has, from 0 excluded to 1: the share of its words, each
    /// for what it says (a word that every document has says next to nothing). A word that only
    /// begins like that of the query, or that is some letters away from it, counts for a little less.
    pub coverage: f64,
    /// Where the words of the query are in the text, from 0 to 1: the more closely they follow one
    /// another, and the earlier they come, the more. Always 0 for a query of one word, and for a
    /// document whose text was not read.
    pub closeness: f64,
    /// The BM25 score, on the same words.
    pub score: f64,
}

impl WordHit {
    /// What tells apart two documents that have as much of the query, from 0 to 1.
    ///
    /// Words that follow one another are most often a passage that somebody remembers; words from
    /// here and there are not, and BM25 knows better. The shares were measured on the notes, the
    /// decisions and the code of a real base, looked for by a few of their words.
    pub fn tie_break(&self) -> f64 {
        (3.0 * self.closeness + 4.0 * self.score / (1.0 + self.score)) / 7.0
    }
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

/// Combien de documents, au plus, sont relus pour savoir si les mots s'y suivent.
const RELUS: usize = 64;
/// Et combien d'octets de chacun : ce que l'on cherche est rarement plus loin.
const RELU: usize = 16 * 1024;
/// À partir de combien de mots d'écart deux mots ne se suivent plus.
const LOIN: usize = 8;
/// Le mot après lequel un autre compte deux fois moins que s'il venait en premier.
const TOT: f64 = 50.0;
/// Ce que vaut que les mots se suivent, à côté de ce que vaut qu'ils viennent tôt.
const SE_SUIVENT: f64 = 2.0 / 3.0;

/// Un mot de la question, et les termes qui le trouvent, le meilleur d'abord.
struct Mot {
    poids: f64,
    trouve_par: Vec<(u32, f64)>,
}

/// The documents that have the most of a query, before their text is read
/// ([`InvertedIndex::word_candidates`]). It holds nothing of the index.
pub struct WordCandidates {
    hits: Vec<WordHit>,
    k: usize,
    tokenizer: Arc<dyn Tokenizer>,
    /// Les termes qui trouvent chaque mot de la question, et le rang de ces mots.
    rangs: FxHashMap<String, Vec<usize>>,
    mots: usize,
}

impl WordCandidates {
    /// The `k` best, the best first: those that have the most of the query, and among these by
    /// [`WordHit::tie_break`]. `text` gives the text of a document as it was indexed; it is asked
    /// only for a query of several words: of `k` documents, or of the 64 best when `k` is less.
    pub fn ranked<T: AsRef<str>>(
        mut self,
        mut text: impl FnMut(NodeId) -> Option<T>,
    ) -> Vec<WordHit> {
        if self.mots > 1 {
            for hit in &mut self.hits {
                let lu = text(hit.node);
                hit.closeness = lu.map_or(0.0, |lu| {
                    places(&*self.tokenizer, &self.rangs, self.mots, lu.as_ref())
                });
            }
        }
        self.hits
            .sort_by_key(|hit| std::cmp::Reverse(Candidat(*hit)));
        self.hits.truncate(self.k);
        self.hits
    }
}

/// Où sont les `combien` mots de la question dans `texte` ([`WordHit::closeness`]) : l'écart entre
/// chacun et le suivant, là où il est le plus petit, et la première place de chacun.
fn places(
    tokenizer: &dyn Tokenizer,
    rangs: &FxHashMap<String, Vec<usize>>,
    combien: usize,
    texte: &str,
) -> f64 {
    let debut = &texte[..texte.floor_char_boundary(RELU)];
    let mut premiere: Vec<Option<usize>> = vec![None; combien];
    let mut derniere = premiere.clone();
    let mut ecarts = vec![LOIN; combien - 1];
    tokenizer.visit(debut, &mut |place, terme| {
        for &rang in rangs.get(terme).into_iter().flatten() {
            if let Some(avant) = rang.checked_sub(1).and_then(|avant| derniere[avant]) {
                ecarts[rang - 1] = ecarts[rang - 1].min((place - avant).max(1));
            }
            // À l'envers, ils sont un peu plus loin.
            if let Some(apres) = derniere.get(rang + 1).copied().flatten() {
                ecarts[rang] = ecarts[rang].min(place - apres + 1);
            }
            premiere[rang].get_or_insert(place);
            derniere[rang] = Some(place);
        }
    });
    let suite: usize = ecarts.iter().map(|ecart| LOIN - ecart).sum();
    let suite = suite as f64 / (ecarts.len() * (LOIN - 1)) as f64;
    let tot = premiere
        .iter()
        .flatten()
        .map(|place| 1.0 / (1.0 + *place as f64 / TOT));
    let tot = tot.sum::<f64>() / combien as f64;
    SE_SUIVENT * suite + (1.0 - SE_SUIVENT) * tot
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
            .then_with(|| self.0.tie_break().total_cmp(&autre.0.tie_break()))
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
    /// The documents that have the most of `query`, among those that `keep` accepts: enough of them
    /// for the `k` best to be among them. [`WordCandidates::ranked`] says which.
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
    pub fn word_candidates(
        &self,
        query: &str,
        k: usize,
        mut keep: impl FnMut(NodeId) -> bool,
    ) -> WordCandidates {
        let mots = self.mots_de(query, k);
        let mut rangs: FxHashMap<String, Vec<usize>> = FxHashMap::default();
        for (rang, mot) in mots.iter().enumerate() {
            for &(terme, _) in &mot.trouve_par {
                let terme = self.vocabulaire.mot(terme).to_string();
                rangs.entry(terme).or_default().push(rang);
            }
        }
        let mut candidats = WordCandidates {
            hits: Vec::new(),
            k,
            tokenizer: self.tokenizer.clone(),
            rangs,
            mots: mots.len(),
        };
        if !mots.is_empty() && k > 0 && self.live_docs > 0 {
            candidats.hits = self.trouver_les_mots(&mots, k, &mut keep);
        }
        candidats
    }

    /// Les `k` premiers, et ceux que rien ne distingue du dernier d'entre eux avant de les relire.
    fn trouver_les_mots(
        &self,
        mots: &[Mot],
        k: usize,
        keep: &mut impl FnMut(NodeId) -> bool,
    ) -> Vec<WordHit> {
        let total: f64 = mots.iter().map(|m| m.poids).sum();
        let longueur_moyenne = self.total_length as f64 / self.live_docs as f64;
        let (k1, b) = (self.config.k1, self.config.b);

        let mut candidats = BROUILLON.with_borrow_mut(|Brouillon { cases, touches }| {
            if cases.len() < self.doc_lengths.len() {
                cases.resize(self.doc_lengths.len(), Case::default());
            }
            for (rang, mot) in (1..).zip(mots) {
                for &(terme, valeur) in &mot.trouve_par {
                    for p in self.postings[terme as usize].iter() {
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
                        closeness: 0.0,
                        score: case.score,
                    })
                })
                .collect();
            BinaryHeap::from(candidats)
        });

        // Un seul mot n'a rien à suivre.
        let au_plus = if mots.len() > 1 { k.max(RELUS) } else { k };
        let mut trouves: Vec<WordHit> = Vec::with_capacity(k.min(candidats.len()));
        while trouves.len() < au_plus
            && let Some(Candidat(hit)) = candidats.pop()
        {
            if trouves
                .get(k - 1)
                .is_some_and(|dernier| hit.coverage < dernier.coverage)
            {
                break;
            }
            if keep(hit.node) {
                trouves.push(hit);
            }
        }
        trouves
    }

    /// Les mots de la question, une fois chacun, avec ce qui les trouve.
    fn mots_de(&self, query: &str, k: usize) -> Vec<Mot> {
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
    ) -> Mot {
        let mut trouve_par: Vec<(u32, f64)> = Vec::new();
        let mut portee = 0;
        let mut ajouter = |terme: u32, valeur| {
            let documents = self.portee(&self.postings[terme as usize]);
            if documents > 0 {
                trouve_par.push((terme, valeur));
            }
            portee += documents;
            portee
        };
        let mut trouves = 0;
        if let Some(terme) = self.vocabulaire.trouver(dit) {
            trouves = ajouter(terme, 1.0);
        }
        for terme in noms.filter_map(|nom| self.vocabulaire.trouver(nom)) {
            trouves = ajouter(terme, ACCOLE);
        }
        if s_ecrit {
            let suites = self.vocabulaire.qui_commencent(dit).map(|mot| (mot, 1));
            for (terme, _) in self.les_plus_repandus(suites, SUITES) {
                trouves = ajouter(terme, COMMENCE);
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
            for (terme, fautes) in self.les_plus_repandus(voisins, VOISINS) {
                let valeur = if fautes == 1 { UNE_FAUTE } else { DEUX_FAUTES };
                trouves = ajouter(terme, valeur);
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

    /// Ces termes, chacun avec ses fautes, ceux qui ont le plus de documents d'abord.
    fn les_plus_repandus(
        &self,
        termes: impl IntoIterator<Item = (u32, usize)>,
        combien: usize,
    ) -> Vec<(u32, usize)> {
        let mut termes: Vec<(u32, usize)> = termes.into_iter().collect();
        termes.sort_by(|(a, _), (b, _)| {
            let longueur = |n: &u32| self.postings[*n as usize].len();
            (longueur(b).cmp(&longueur(a)))
                .then_with(|| self.vocabulaire.mot(*a).cmp(self.vocabulaire.mot(*b)))
        });
        termes.truncate(combien);
        termes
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

    /// La question posée à l'index seul, sans relire les textes.
    fn chercher(
        index: &InvertedIndex,
        question: &str,
        k: usize,
        garder: impl FnMut(NodeId) -> bool,
    ) -> Vec<WordHit> {
        index
            .word_candidates(question, k, garder)
            .ranked(|_| None::<String>)
    }

    fn trouves(index: &InvertedIndex, question: &str) -> Vec<u64> {
        (chercher(index, question, 10, |_| true).iter())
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
        let hits = chercher(&index, "verrou du graphe", 10, |_| true);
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
        let hits = chercher(&index, "comment faire obrain", 3, |_| true);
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
        let hits = chercher(&index, "websocket", 10, |_| true);
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.coverage == 1.0));
    }

    /// La question posée à l'index, les textes relus.
    fn classer(textes: &[&str], question: &str, k: usize) -> Vec<WordHit> {
        let texte = |n: NodeId| textes.get(n.as_u64() as usize).map(|t| (*t).to_string());
        (index(textes).word_candidates(question, k, |_| true)).ranked(texte)
    }

    #[test]
    fn a_egalite_celui_ou_les_mots_se_suivent_passe_devant() {
        // BM25 préfère le plus court.
        let textes = [
            "base du plan, puis de quoi copier autre chose dans la nuit",
            "on a fini par copier la base entière avant de relire tout ce qui restait à dire",
        ];
        let sans = index(&textes).word_candidates("copier la base", 2, |_| true);
        assert_eq!(sans.ranked(|_| None::<String>)[0].node, NodeId::new(0));
        let hits = classer(&textes, "copier la base", 2);
        assert_eq!(hits[0].node, NodeId::new(1), "{hits:?}");
        assert!(hits[0].closeness > hits[1].closeness);
        // Ce qu'un document a de la question décide toujours d'abord.
        let hits = classer(
            &[
                "le graphe du verrou",
                "graphe, et bien plus loin un verrou de la base",
            ],
            "graphe base",
            2,
        );
        assert_eq!(hits[0].node, NodeId::new(1), "{hits:?}");
    }

    #[test]
    fn a_l_envers_ou_loin_les_mots_se_suivent_moins() {
        let suite = |texte: &str| classer(&[texte, texte], "web socket", 1)[0].closeness;
        let loin = suite("web a b c d e f g h i socket");
        let envers = suite("socket web a b c d e f g h i");
        let droit = suite("web socket a b c d e f g h i");
        assert!(loin < envers && envers < droit, "{loin} {envers} {droit}");
        // Un nom d'une seule pièce a ses parties l'une contre l'autre.
        assert!(suite("webSocket a b c d e f g h i") > envers);
        assert!((0.0..=1.0).contains(&droit));
        // Un texte qu'on ne rend pas, ou une question d'un mot : rien à dire.
        assert_eq!(
            classer(&["web socket", "web socket"], "web", 1)[0].closeness,
            0.0
        );
    }

    /// Les `k` rendus sont ceux que l'on aurait en relisant tout : au bord, ceux qui ont autant de la
    /// question que le dernier sont relus aussi.
    #[test]
    fn le_dernier_rendu_n_est_pas_tire_au_sort() {
        let mut textes: Vec<String> = (0..30)
            .map(|i| format!("base numero{i} puis d'autres mots, et enfin copier"))
            .collect();
        textes
            .push("tout ce qu'il faut savoir pour bien copier base et le reste, longuement".into());
        let textes: Vec<&str> = textes.iter().map(String::as_str).collect();
        let hits = classer(&textes, "copier base ", 1);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].node, NodeId::new(30), "{hits:?}");
    }

    #[test]
    fn un_filtre_ne_coute_aucun_resultat() {
        let textes: Vec<String> = (0..1_000).map(|i| format!("note numero{i}")).collect();
        let textes: Vec<&str> = textes.iter().map(String::as_str).collect();
        let index = index(&textes);
        let mut demandes = 0;
        let hits = chercher(&index, "note ", 5, |n| {
            demandes += 1;
            n.as_u64() % 100 == 7
        });
        assert_eq!(hits.len(), 5);
        assert!(demandes <= 1_000);
        assert_eq!(
            chercher(&index, "note ", 20, |n| n.as_u64() % 100 == 7).len(),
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
            let lire = |i: &InvertedIndex| chercher(i, question, 25, |_| true);
            assert_eq!(lire(&modifie), lire(&neuf), "{question}");
        }
        assert_eq!(chercher(&neuf, "", 10, |_| true), []);
        assert_eq!(chercher(&neuf, "… —", 10, |_| true), []);
        assert_eq!(chercher(&neuf, "note", 0, |_| true), []);
    }
}
