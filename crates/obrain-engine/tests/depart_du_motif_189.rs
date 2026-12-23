//! Un motif part du nœud d'où il lit le moins, où qu'il soit écrit (obrain#189).
//!
//! Trois sortes de preuves, aucune ne mesure une durée :
//!
//! 1. **oracle** : des motifs tirés au sort, après différentes clauses (`MATCH`, `UNWIND`, `WITH`,
//!    `OPTIONAL MATCH`, un autre motif) et à différentes places (`MATCH`, `OPTIONAL MATCH`,
//!    `EXISTS`, `COUNT`, `CALL`, `RETURN`), rendent ce qu'énumère la force brute écrite ici, que
//!    le plan garde le départ écrit, le quitte de force, ou choisisse ;
//! 2. **différentiel** : les longueurs variables, sans oracle, rendent les mêmes lignes ;
//! 3. **travail** : ce que chaque opérateur fait passer ne dépend plus de la taille du graphe.
//!
//! Le réglage est une variable d'environnement, lue à chaque planification : un verrou
//! sérialise les tests de ce binaire.
#![cfg(feature = "cypher")]

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Mutex, MutexGuard};

use obrain_common::types::Value;
use obrain_engine::ObrainDB;
use obrain_engine::database::QueryResult;

static REGLAGE: Mutex<()> = Mutex::new(());

/// Le verrou, qui rend le réglage à la fin du test, même s'il échoue.
struct Seul(#[allow(dead_code)] MutexGuard<'static, ()>);

impl Drop for Seul {
    fn drop(&mut self) {
        regler((None, None));
    }
}

fn seul() -> Seul {
    Seul(REGLAGE.lock().unwrap_or_else(|e| e.into_inner()))
}

/// `OBRAIN_DEPART`, et `OBRAIN_OPTIONAL_CORRELE`.
const REGLAGES: [(Option<&str>, Option<&str>); 7] = [
    (Some("0"), Some("0")),
    (Some("1"), Some("0")),
    (Some("1"), Some("1")),
    (Some("0"), Some("1")),
    (Some("2"), Some("0")),
    (Some("2"), Some("1")),
    (None, None),
];

#[allow(unsafe_code)]
fn regler((depart, optionnel): (Option<&str>, Option<&str>)) {
    for (nom, valeur) in [
        ("OBRAIN_DEPART", depart),
        ("OBRAIN_OPTIONAL_CORRELE", optionnel),
    ] {
        // SAFETY : écrit sous `REGLAGE`, que tient chaque test de ce binaire.
        unsafe {
            match valeur {
                Some(valeur) => std::env::set_var(nom, valeur),
                None => std::env::remove_var(nom),
            }
        }
    }
}

type Lignes = Vec<Vec<Option<i64>>>;

fn jouer(db: &ObrainDB, requete: &str) -> Lignes {
    jouer_avec(db, requete, HashMap::new())
}

fn jouer_avec(db: &ObrainDB, requete: &str, parametres: HashMap<String, Value>) -> Lignes {
    let resultat = (db.session()).execute_language(requete, "cypher", Some(parametres));
    let rendues = resultat.unwrap_or_else(|e| panic!("{requete}\n{e}")).rows;
    let entier = |valeur: &Value| match valeur {
        Value::Int64(entier) => Some(*entier),
        Value::Null => None,
        autre => panic!("{requete}\n{autre:?}"),
    };
    let mut lignes: Lignes = (rendues.iter())
        .map(|ligne| ligne.iter().map(entier).collect())
        .collect();
    lignes.sort();
    lignes
}

struct Alea(u64);

impl Alea {
    fn moins_de(&mut self, borne: usize) -> usize {
        self.0 = (self.0.wrapping_mul(6_364_136_223_846_793_005)).wrapping_add(0x5851_F42D);
        ((self.0 >> 33) % borne as u64) as usize
    }

    fn une_fois_sur(&mut self, n: usize) -> bool {
        self.moins_de(n) == 0
    }
}

struct Relation {
    de: usize,
    vers: usize,
    genre: char,
    w: i64,
}

/// Un graphe, et sa liste. Le rang d'un nœud est sa propriété `id`.
struct Graphe {
    etiquettes: Vec<char>,
    /// `None` : le nœud n'a pas de `k`.
    k: Vec<Option<i64>>,
    relations: Vec<Relation>,
    /// Les identifiants de la base, puis ceux d'un nœud supprimé et d'un nœud qui n'a jamais été.
    identifiants: Vec<i64>,
    /// `$k01` : la liste `[0, 1]` ; `$ids2_5` : celle des identifiants de rang 2, 5 et 2.
    parametres: HashMap<String, Value>,
    /// Ce qui crée le graphe, pour rejouer un échec.
    creation: String,
    db: ObrainDB,
}

impl Graphe {
    /// Boucles et relations parallèles comprises.
    fn tirer(alea: &mut Alea) -> Self {
        let n = 4 + alea.moins_de(5);
        let etiquettes = (0..n).map(|_| ['A', 'B'][alea.moins_de(2)]).collect();
        let k = (0..n)
            .map(|_| (!alea.une_fois_sur(5)).then(|| alea.moins_de(3) as i64))
            .collect();
        let relations = (0..n + alea.moins_de(2 * n))
            .map(|_| Relation {
                de: alea.moins_de(n),
                vers: alea.moins_de(n),
                genre: ['R', 'R', 'S'][alea.moins_de(3)],
                w: alea.moins_de(4) as i64,
            })
            .collect();
        let mut graphe = Self {
            etiquettes,
            k,
            relations,
            identifiants: Vec::new(),
            parametres: HashMap::new(),
            creation: String::from("CREATE "),
            db: ObrainDB::new_in_memory(),
        };
        graphe.db.create_property_index("id");
        graphe.db.create_property_index("k");
        let creation = &mut graphe.creation;
        for (id, etiquette) in graphe.etiquettes.iter().enumerate() {
            let virgule = if id == 0 { "" } else { ", " };
            let k = graphe.k[id].map_or(String::new(), |k| format!(", k: {k}"));
            let _ = write!(creation, "{virgule}(n{id}:{etiquette} {{id: {id}{k}}})");
        }
        for r in &graphe.relations {
            let (de, vers, genre, w) = (r.de, r.vers, r.genre, r.w);
            let _ = write!(creation, ", (n{de})-[:{genre} {{w: {w}}}]->(n{vers})");
        }
        // Un nœud relié, puis supprimé : ni lui ni ses relations ne doivent revenir.
        let _ = write!(
            creation,
            ";\nMATCH (n) WHERE n.id < 2 CREATE (n)-[:R {{w: 1}}]->(:A {{id: 1, k: 1, mort: true}});\n\
             MATCH (m {{mort: true}}), (n:A) CREATE (m)-[:S {{w: 2}}]->(n)"
        );
        let session = graphe.db.session();
        for instruction in graphe.creation.split(";\n") {
            session.execute_cypher(instruction).unwrap();
        }
        let lire = |requete: &str| -> Vec<i64> {
            let lues = jouer(&graphe.db, requete);
            lues.iter().map(|ligne| ligne[1].unwrap()).collect()
        };
        graphe.identifiants = lire("MATCH (n) WHERE n.mort IS NULL RETURN n.id, id(n)");
        let mort = lire("MATCH (n {mort: true}) RETURN n.id, id(n)")[0];
        let supprimer = "MATCH (n {mort: true}) DETACH DELETE n";
        session.execute_cypher(supprimer).unwrap();
        graphe.creation.push_str(&format!(";\n{supprimer}"));
        graphe.identifiants.extend([mort, mort + 40]);
        let mut donner = |nom: String, valeurs: &[i64]| {
            let liste: Vec<Value> = valeurs.iter().copied().map(Value::Int64).collect();
            graphe.parametres.insert(nom, Value::List(liste.into()));
        };
        for (v, w) in (0..3).flat_map(|v| (0..3).map(move |w| (v, w))) {
            donner(format!("k{v}{w}"), &[v, w]);
        }
        for (rang_a, a) in graphe.identifiants.iter().enumerate() {
            for (rang_b, b) in graphe.identifiants.iter().enumerate() {
                donner(format!("ids{rang_a}_{rang_b}"), &[*a, *b, *a]);
            }
        }
        graphe
    }
}

impl Graphe {
    fn jouer(&self, requete: &str) -> Lignes {
        let lus = |nom: &str| requete.contains(&format!("${nom}"));
        let parametres = self.parametres.iter().filter(|(nom, _)| lus(nom));
        let parametres = parametres.map(|(nom, liste)| (nom.clone(), liste.clone()));
        jouer_avec(&self.db, requete, parametres.collect())
    }
}

/// Une valeur de la requête : écrite, ou portée par la ligne d'avant.
#[derive(Clone, Copy)]
enum Terme {
    Ecrit(i64),
    /// `u`, une valeur.
    Valeur,
    /// `o.id`, ou `o.k`.
    De(&'static str, char),
}

enum Condition {
    /// `x.p = v`
    Egale(usize, char, Terme),
    /// `x.k IN [v, w]`, écrite ou donnée en paramètre.
    Parmi(usize, i64, i64, bool),
    /// `x.k < y.k`
    Avant(usize, usize),
    /// `(x.k = 1 OR y:A)`
    Ou(usize, usize),
    /// `r.w > v`
    Pese(usize, i64),
    /// `id(x) = 12`, l'identifiant de ce rang.
    Identifiant(usize, usize),
    /// `x = o`, ou `id(x) = id(o)`, pour un nœud `o` de la ligne.
    Meme(usize, &'static str, bool),
    /// `x.p > v`
    Plus(usize, char, i64),
    /// `x.k IS NOT NULL`, ou `x.k IS NULL`.
    Existe(usize, bool),
    /// `NOT x:A`
    PasA(usize),
    /// `id(x) IN [a, b, a]`, écrite ou donnée en paramètre, ou `id(x) >= a AND id(x) < b`, pour
    /// les identifiants de ces rangs.
    Plusieurs(usize, usize, usize, Forme),
}

#[derive(Clone, Copy, PartialEq)]
enum Forme {
    Ecrite,
    Donnee,
    Intervalle,
}

struct Noeud {
    nom: String,
    /// Porté par la ligne d'avant.
    lie: bool,
    etiquette: Option<char>,
    egal: Option<(char, Terme)>,
}

struct Saut {
    de: usize,
    vers: usize,
    /// `1` : `-->` ; `-1` : `<--` ; `0` : `--`.
    sens: i8,
    genre: Option<char>,
    longueur: &'static str,
}

/// Les relations qu'un saut parcourt, dans l'ordre, et le nœud où mène chacune.
type Parcours = Vec<(usize, usize)>;

impl Saut {
    /// Combien de relations il parcourt, au moins et au plus.
    fn bornes(&self) -> (usize, usize) {
        let longueur = self.longueur.strip_prefix('*').unwrap_or("1");
        let (min, max) = longueur.split_once("..").unwrap_or((longueur, longueur));
        (min.parse().unwrap(), max.parse().unwrap())
    }

    /// Les chemins qui partent de ce nœud. Aucun ne reprend une relation, ni l'une des `prises`.
    fn parcours(&self, graphe: &Graphe, depart: usize, prises: &[usize]) -> Vec<Parcours> {
        let (min, max) = self.bornes();
        let (mut tous, mut derniers) = (Vec::new(), vec![Parcours::new()]);
        for longueur in 0..=max {
            if longueur >= min {
                tous.extend(derniers.iter().cloned());
            }
            let mut suivants = Vec::new();
            for chemin in &derniers {
                let ici = chemin.last().map_or(depart, |(_, noeud)| *noeud);
                for (rang, r) in graphe.relations.iter().enumerate() {
                    let reprise = prises.contains(&rang) || chemin.iter().any(|(r, _)| *r == rang);
                    if reprise || self.genre.is_some_and(|genre| r.genre != genre) {
                        continue;
                    }
                    let mut arrivees = Vec::new();
                    if self.sens >= 0 && r.de == ici {
                        arrivees.push(r.vers);
                    }
                    if self.sens <= 0 && r.vers == ici && !(self.sens == 0 && r.de == r.vers) {
                        arrivees.push(r.de);
                    }
                    for arrivee in arrivees {
                        let mut chemin = chemin.clone();
                        chemin.push((rang, arrivee));
                        suivants.push(chemin);
                    }
                }
            }
            derniers = suivants;
        }
        tous
    }
}

/// Une correspondance du motif : le rang de chaque nœud, et ce que parcourt chaque saut.
struct Trouvee {
    noeuds: Vec<usize>,
    parcours: Vec<Parcours>,
}

struct Motif {
    noeuds: Vec<Noeud>,
    sauts: Vec<Saut>,
    conditions: Vec<Condition>,
    /// Le nom de ses relations, sans leur rang.
    relation: &'static str,
    /// Une relation de longueur variable a un nom aussi.
    listes: bool,
}

/// Ce que la ligne d'avant porte : `u`, puis le rang de chaque nœud lié. Un `OPTIONAL MATCH` peut
/// n'en avoir trouvé aucun.
#[derive(Clone, Default)]
struct Ligne {
    u: Option<i64>,
    noeuds: Vec<(&'static str, Option<usize>)>,
}

impl Ligne {
    fn du_noeud(o: usize) -> Self {
        Self {
            u: None,
            noeuds: vec![("o", Some(o))],
        }
    }

    fn des_noeuds(o: usize, q: Option<usize>) -> Self {
        Self {
            u: None,
            noeuds: vec![("o", Some(o)), ("q", q)],
        }
    }

    fn noms(&self) -> String {
        let u = self.u.map(|_| "u");
        let noeuds = self.noeuds.iter().map(|(nom, _)| *nom);
        u.into_iter().chain(noeuds).collect::<Vec<_>>().join(", ")
    }
}

impl Motif {
    fn tirer(
        alea: &mut Alea,
        graphe: &Graphe,
        dehors: &Ligne,
        longueurs: &[&'static str],
        (nom, relation): (&str, &'static str),
    ) -> Self {
        let (n, identifiants) = (graphe.k.len(), graphe.identifiants.len());
        let mut libres: Vec<&'static str> = dehors.noeuds.iter().map(|(nom, _)| *nom).collect();
        let mut noeuds: Vec<Noeud> = Vec::new();
        let sauts_voulus = 1 + alea.moins_de(3);
        let terme = |alea: &mut Alea, p: char| {
            let borne = if p == 'i' { n } else { 3 };
            match alea.moins_de(3) {
                0 if dehors.u.is_some() => Terme::Valeur,
                1 if !dehors.noeuds.is_empty() => {
                    let (nom, _) = dehors.noeuds[alea.moins_de(dehors.noeuds.len())];
                    Terme::De(nom, p)
                }
                _ => Terme::Ecrit(alea.moins_de(borne) as i64),
            }
        };
        let mut noeud = |alea: &mut Alea, noeuds: &mut Vec<Noeud>, dernier: bool| {
            // Tout nœud de la ligne finit par être repris par le motif.
            let repris = !libres.is_empty() && (dernier || alea.une_fois_sur(2));
            let lie = repris.then(|| libres.remove(alea.moins_de(libres.len())));
            let p = ['i', 'k'][alea.moins_de(2)];
            // Un nœud de la ligne peut recevoir une condition de plus.
            let rarete = if lie.is_none() { 3 } else { 5 };
            let egal = alea.une_fois_sur(rarete).then(|| (p, terme(alea, p)));
            noeuds.push(Noeud {
                nom: lie.map_or_else(|| format!("{nom}{}", noeuds.len()), str::to_string),
                lie: lie.is_some(),
                etiquette: (alea.une_fois_sur(rarete)).then(|| ['A', 'B'][alea.moins_de(2)]),
                egal,
            });
        };
        noeud(alea, &mut noeuds, false);
        let mut sauts = Vec::new();
        while sauts.len() < sauts_voulus {
            // Une chaîne le plus souvent, parfois une branche.
            let de = if alea.une_fois_sur(3) {
                alea.moins_de(noeuds.len())
            } else {
                noeuds.len() - 1
            };
            let vers = if noeuds.len() > 1 && alea.une_fois_sur(8) {
                alea.moins_de(noeuds.len())
            } else {
                noeud(alea, &mut noeuds, sauts.len() + 1 >= sauts_voulus);
                noeuds.len() - 1
            };
            sauts.push(Saut {
                de,
                vers,
                sens: [1, 1, -1, -1, 0][alea.moins_de(5)],
                genre: [None, Some('R'), Some('S')][alea.moins_de(3)],
                longueur: longueurs[alea.moins_de(longueurs.len())],
            });
        }
        let conditions = (0..alea.moins_de(3))
            .map(|_| {
                let (x, y) = (alea.moins_de(noeuds.len()), alea.moins_de(noeuds.len()));
                let p = ['i', 'k'][alea.moins_de(2)];
                match alea.moins_de(12) {
                    0 | 1 => Condition::Egale(x, p, terme(alea, p)),
                    2 => {
                        let (v, w) = (alea.moins_de(3) as i64, alea.moins_de(3) as i64);
                        Condition::Parmi(x, v, w, alea.une_fois_sur(2))
                    }
                    3 => Condition::Avant(x, y),
                    4 => Condition::Ou(x, y),
                    5 => Condition::Identifiant(x, alea.moins_de(identifiants)),
                    6 if !dehors.noeuds.is_empty() => {
                        let (nom, _) = dehors.noeuds[alea.moins_de(dehors.noeuds.len())];
                        Condition::Meme(x, nom, alea.une_fois_sur(2))
                    }
                    7 => Condition::Plus(x, p, alea.moins_de(3) as i64),
                    8 => Condition::Existe(x, !alea.une_fois_sur(3)),
                    9 => Condition::PasA(x),
                    10 => {
                        let (a, b) = (alea.moins_de(identifiants), alea.moins_de(identifiants));
                        let formes = [Forme::Ecrite, Forme::Donnee, Forme::Intervalle];
                        Condition::Plusieurs(x, a, b, formes[alea.moins_de(3)])
                    }
                    _ if longueurs.len() > 1 => Condition::Avant(y, x),
                    _ => Condition::Pese(alea.moins_de(sauts.len()), alea.moins_de(4) as i64),
                }
            })
            .collect();
        Self {
            noeuds,
            sauts,
            conditions,
            relation,
            listes: false,
        }
    }

    /// Chaque saut part-il d'où arrive le précédent ?
    fn une_chaine(&self) -> bool {
        self.sauts.windows(2).all(|s| s[0].vers == s[1].de)
    }

    /// Le motif et son `WHERE`, en Cypher. Chaque saut est une partie du motif.
    fn texte(&self, graphe: &Graphe) -> String {
        let propriete = |p: char| if p == 'i' { "id" } else { "k" };
        let terme = |terme: Terme| match terme {
            Terme::Ecrit(valeur) => valeur.to_string(),
            Terme::Valeur => "u".to_string(),
            Terme::De(nom, p) => format!("{nom}.{}", propriete(p)),
        };
        let mut ecrits = vec![false; self.noeuds.len()];
        let mut noeud = |rang: usize| {
            let n = &self.noeuds[rang];
            if std::mem::replace(&mut ecrits[rang], true) {
                return format!("({})", n.nom);
            }
            let etiquette = n.etiquette.map_or(String::new(), |e| format!(":{e}"));
            let egal = n.egal.map_or(String::new(), |(p, v)| {
                format!(" {{{}: {}}}", propriete(p), terme(v))
            });
            format!("({}{etiquette}{egal})", n.nom)
        };
        let mut texte = String::new();
        let mut arrivee = None;
        for (rang, saut) in self.sauts.iter().enumerate() {
            let suite = arrivee == Some(saut.de);
            if !suite {
                let virgule = if rang == 0 { "" } else { ", " };
                let _ = write!(texte, "{virgule}{}", noeud(saut.de));
            }
            let genre = saut.genre.map_or(String::new(), |g| format!(":{g}"));
            let nom = if saut.longueur.is_empty() || self.listes {
                format!("{}{rang}", self.relation)
            } else {
                String::new()
            };
            let (avant, apres) = [("<-", "-"), ("-", "-"), ("-", "->")][(saut.sens + 1) as usize];
            let vers = noeud(saut.vers);
            let _ = write!(texte, "{avant}[{nom}{genre}{}]{apres}{vers}", saut.longueur);
            arrivee = Some(saut.vers);
        }
        let conditions = self.conditions.iter().map(|condition| {
            let nom = |rang: &usize| &self.noeuds[*rang].nom;
            match condition {
                Condition::Egale(x, p, v) => {
                    format!("{}.{} = {}", nom(x), propriete(*p), terme(*v))
                }
                Condition::Parmi(x, v, w, false) => format!("{}.k IN [{v}, {w}]", nom(x)),
                Condition::Parmi(x, v, w, true) => format!("{}.k IN $k{v}{w}", nom(x)),
                Condition::Avant(x, y) => format!("{}.k < {}.k", nom(x), nom(y)),
                Condition::Ou(x, y) => format!("({}.k = 1 OR {}:A)", nom(x), nom(y)),
                Condition::Pese(r, v) => format!("{}{r}.w > {v}", self.relation),
                Condition::Identifiant(x, rang) => {
                    format!("id({}) = {}", nom(x), graphe.identifiants[*rang])
                }
                Condition::Meme(x, o, true) => format!("{} = {o}", nom(x)),
                Condition::Meme(x, o, false) => format!("id({}) = id({o})", nom(x)),
                Condition::Plus(x, p, v) => format!("{}.{} > {v}", nom(x), propriete(*p)),
                Condition::Existe(x, true) => format!("{}.k IS NOT NULL", nom(x)),
                Condition::Existe(x, false) => format!("{}.k IS NULL", nom(x)),
                Condition::PasA(x) => format!("NOT {}:A", nom(x)),
                Condition::Plusieurs(x, a, b, Forme::Donnee) => {
                    format!("id({}) IN $ids{a}_{b}", nom(x))
                }
                Condition::Plusieurs(x, a, b, forme) => {
                    let (a, b) = (graphe.identifiants[*a], graphe.identifiants[*b]);
                    let x = nom(x);
                    if *forme == Forme::Ecrite {
                        format!("id({x}) IN [{a}, {b}, {a}]")
                    } else {
                        format!("id({x}) >= {a} AND id({x}) < {b}")
                    }
                }
            }
        });
        for (rang, condition) in conditions.enumerate() {
            let mot = if rang == 0 { "WHERE" } else { "AND" };
            let _ = write!(texte, " {mot} {condition}");
        }
        texte
    }

    /// Combien de ses sauts rendent leur relation : tous, ou aucun si l'un d'eux en a plusieurs.
    fn relations_rendues(&self) -> usize {
        let simples = self.sauts.iter().all(|saut| saut.longueur.is_empty());
        if simples { self.sauts.len() } else { 0 }
    }

    /// Ce que la requête rend du motif.
    fn rendu(&self) -> Vec<String> {
        let noeuds = self.noeuds.iter().map(|n| format!("{}.id", n.nom));
        let relations = (0..self.relations_rendues()).map(|r| format!("{}{r}.w", self.relation));
        noeuds.chain(relations).collect()
    }

    /// La même chose, lue dans chaque correspondance.
    fn correspondances(&self, graphe: &Graphe, ligne: &Ligne) -> Lignes {
        let lire = |Trouvee { noeuds, parcours }: Trouvee| {
            let rendus = parcours.iter().take(self.relations_rendues());
            let poids = rendus.map(|parcours| graphe.relations[parcours[0].0].w);
            let ids = noeuds.into_iter().map(|noeud| noeud as i64);
            ids.chain(poids).map(Some).collect()
        };
        self.trouver(graphe, ligne).into_iter().map(lire).collect()
    }

    /// Les correspondances du motif pour cette ligne, énumérées une à une.
    fn trouver(&self, graphe: &Graphe, ligne: &Ligne) -> Vec<Trouvee> {
        let propriete = |noeud: usize, p: char| match p {
            'i' => Some(noeud as i64),
            _ => graphe.k[noeud],
        };
        let de_la_ligne = |nom: &str| {
            let trouve = ligne.noeuds.iter().find(|(autre, _)| *autre == nom);
            trouve.and_then(|(_, rang)| *rang)
        };
        let terme = |terme: Terme| match terme {
            Terme::Ecrit(valeur) => Some(valeur),
            Terme::Valeur => ligne.u,
            Terme::De(nom, p) => de_la_ligne(nom).and_then(|rang| propriete(rang, p)),
        };
        let egaux = |a: Option<i64>, b: Option<i64>| a.is_some() && a == b;
        let convient = |rang: usize, candidat: usize| {
            let noeud = &self.noeuds[rang];
            (!noeud.lie || de_la_ligne(&noeud.nom) == Some(candidat))
                && (noeud.etiquette).is_none_or(|e| graphe.etiquettes[candidat] == e)
                && (noeud.egal).is_none_or(|(p, v)| egaux(propriete(candidat, p), terme(v)))
        };
        let mut partielles: Vec<(Vec<Option<usize>>, Vec<Parcours>)> = (0..graphe.k.len())
            .filter(|candidat| convient(self.sauts[0].de, *candidat))
            .map(|candidat| {
                let mut noeuds = vec![None; self.noeuds.len()];
                noeuds[self.sauts[0].de] = Some(candidat);
                (noeuds, Vec::new())
            })
            .collect();
        for saut in &self.sauts {
            let mut suivantes = Vec::new();
            for (noeuds, faits) in &partielles {
                let depart = noeuds[saut.de].unwrap();
                let prises: Vec<usize> = faits.iter().flatten().map(|(rang, _)| *rang).collect();
                for parcours in saut.parcours(graphe, depart, &prises) {
                    let arrivee = parcours.last().map_or(depart, |(_, noeud)| *noeud);
                    let deja = noeuds[saut.vers];
                    if deja.map_or(convient(saut.vers, arrivee), |deja| deja == arrivee) {
                        let (mut noeuds, mut faits) = (noeuds.clone(), faits.clone());
                        noeuds[saut.vers] = Some(arrivee);
                        faits.push(parcours);
                        suivantes.push((noeuds, faits));
                    }
                }
            }
            partielles = suivantes;
        }
        let garde = |Trouvee { noeuds, parcours }: &Trouvee| {
            let k = |rang: &usize| graphe.k[noeuds[*rang]];
            self.conditions.iter().all(|condition| match condition {
                Condition::Egale(x, p, v) => egaux(propriete(noeuds[*x], *p), terme(*v)),
                Condition::Parmi(x, v, w, _) => k(x).is_some_and(|k| k == *v || k == *w),
                Condition::Avant(x, y) => k(x).zip(k(y)).is_some_and(|(x, y)| x < y),
                Condition::Ou(x, y) => k(x) == Some(1) || graphe.etiquettes[noeuds[*y]] == 'A',
                Condition::Pese(r, v) => graphe.relations[parcours[*r][0].0].w > *v,
                Condition::Identifiant(x, rang) => noeuds[*x] == *rang,
                Condition::Meme(x, o, _) => Some(noeuds[*x]) == de_la_ligne(o),
                Condition::Plus(x, p, v) => propriete(noeuds[*x], *p).is_some_and(|lue| lue > *v),
                Condition::Existe(x, existe) => k(x).is_some() == *existe,
                Condition::PasA(x) => graphe.etiquettes[noeuds[*x]] != 'A',
                Condition::Plusieurs(x, a, b, forme) => {
                    let id = |rang: usize| graphe.identifiants[rang];
                    let (x, a, b) = (id(noeuds[*x]), id(*a), id(*b));
                    match forme {
                        Forme::Intervalle => a <= x && x < b,
                        _ => x == a || x == b,
                    }
                }
            })
        };
        (partielles.into_iter())
            .map(|(noeuds, parcours)| Trouvee {
                noeuds: noeuds.into_iter().map(Option::unwrap).collect(),
                parcours,
            })
            .filter(garde)
            .collect()
    }
}

/// Le début d'une requête, les lignes qu'il donne au motif, et une ligne qui en porte les noms.
fn tirer_les_lignes(alea: &mut Alea, g: &Graphe) -> (String, Vec<Ligne>, Ligne) {
    let n = g.k.len();
    let (c, d) = (alea.moins_de(n), alea.moins_de(n));
    let des = |e: char| (0..n).filter(move |rang| g.etiquettes[*rang] == e);
    let (o, q) = (Ligne::du_noeud(0), Ligne::des_noeuds(0, None));
    // Ce qu'un `OPTIONAL MATCH (o)-[:S]->(q)` donne à un nœud de la ligne.
    let suites = |o: usize| -> Vec<Ligne> {
        let sortent = |r: &&Relation| r.de == o && r.genre == 'S';
        let trouves = g.relations.iter().filter(sortent).map(|r| Some(r.vers));
        let mut trouves: Vec<_> = trouves.collect();
        if trouves.is_empty() {
            trouves.push(None);
        }
        let ligne = |q| Ligne::des_noeuds(o, q);
        trouves.into_iter().map(ligne).collect()
    };
    match alea.moins_de(11) {
        0 => (String::new(), vec![Ligne::default()], Ligne::default()),
        1 => {
            let us = [c as i64, d as i64, c as i64];
            let lignes = us.map(|u| Ligne {
                u: Some(u),
                noeuds: Vec::new(),
            });
            let modele = lignes[0].clone();
            (format!("UNWIND {us:?} AS u "), lignes.into(), modele)
        }
        2 => {
            let lignes = des('A').map(Ligne::du_noeud).collect();
            ("MATCH (o:A) ".into(), lignes, o)
        }
        3 => {
            let paires = |o| des('B').map(move |q| Ligne::des_noeuds(o, Some(q)));
            let lignes = des('A').flat_map(paires).collect();
            ("MATCH (o:A), (q:B) ".into(), lignes, q)
        }
        4 => {
            let avant = format!("MATCH (o {{id: {c}}}), (q {{id: {d}}}) ");
            (avant, vec![Ligne::des_noeuds(c, Some(d))], q)
        }
        5 | 6 => {
            let lignes = des('A').flat_map(suites).collect();
            let avant = "MATCH (o:A) OPTIONAL MATCH (o)-[:S]->(q) ";
            (avant.into(), lignes, q)
        }
        7 => {
            let seul = Ligne::default();
            let premier = Motif::tirer(alea, g, &seul, &[""], ("y", "s"));
            let noms = ["y0", "y1", "y2", "y3"];
            let bouts = [0, premier.noeuds.len() - 1];
            let porter = |rang: &dyn Fn(usize) -> Option<usize>| Ligne {
                u: None,
                noeuds: bouts.map(|bout| (noms[bout], rang(bout))).into(),
            };
            // Deux motifs qui trouvent beaucoup donnent trop de lignes.
            let trouvees = premier.correspondances(g, &seul);
            if trouvees.len() > 30 {
                let avant = format!("MATCH (o {{id: {c}}}) ");
                return (avant, vec![Ligne::du_noeud(c)], o);
            }
            let lignes = trouvees
                .iter()
                .map(|trouvee| porter(&|bout| trouvee[bout].map(|id| id as usize)));
            let avant = format!("MATCH {} ", premier.texte(g));
            (avant, lignes.collect(), porter(&|_| None))
        }
        8 => {
            let lignes = (0..n).map(Ligne::du_noeud).collect();
            ("MATCH (o) ".into(), lignes, o)
        }
        // L'étiquette ne vaut que pour qui la porte : les autres nœuds restent dans la ligne.
        9 => {
            let lignes = (0..n).flat_map(|o| match g.etiquettes[o] {
                'A' => suites(o),
                _ => vec![Ligne::des_noeuds(o, None)],
            });
            let avant = "MATCH (o) OPTIONAL MATCH (o:A)-[:S]->(q) ";
            (avant.into(), lignes.collect(), q)
        }
        _ => {
            let avant = format!("MATCH (o {{id: {c}}}) ");
            (avant, vec![Ligne::du_noeud(c)], o)
        }
    }
}

/// Une requête autour d'un motif, et ce qu'elle doit rendre.
fn tirer_une_requete(alea: &mut Alea, g: &Graphe, longueurs: &[&'static str]) -> (String, Lignes) {
    let (mut avant, lignes, modele) = tirer_les_lignes(alea, g);
    let motif = Motif::tirer(alea, g, &modele, longueurs, ("x", "r"));
    let texte = motif.texte(g);
    let mode = if avant.is_empty() {
        0
    } else {
        alea.moins_de(9)
    };
    let noms = modele.noms();
    // Un `WHERE` se lirait sinon comme celui de la clause d'avant.
    if (3..=5).contains(&mode) || (!avant.is_empty() && alea.une_fois_sur(3)) {
        let _ = write!(avant, "WITH {noms} ");
    }
    let porte = |ligne: &Ligne| -> Vec<Option<i64>> {
        let noeuds = ligne
            .noeuds
            .iter()
            .map(|(_, rang)| rang.map(|rang| rang as i64));
        ligne.u.map(Some).into_iter().chain(noeuds).collect()
    };
    let mut rendu: Vec<String> = modele
        .noeuds
        .iter()
        .map(|(o, _)| format!("{o}.id"))
        .collect();
    if modele.u.is_some() {
        rendu.insert(0, "u".into());
    }
    let seuil = alea.moins_de(3);
    let correspondances = |ligne: &Ligne| motif.correspondances(g, ligne);
    let garder = |garde: &dyn Fn(usize) -> bool| -> Lignes {
        (lignes.iter())
            .filter(|ligne| garde(correspondances(ligne).len()))
            .map(porte)
            .collect()
    };
    let compter = |compte: &dyn Fn(usize) -> i64| -> Lignes {
        let lignes = lignes.iter().map(|ligne| {
            let mut rendue = porte(ligne);
            rendue.push(Some(compte(correspondances(ligne).len())));
            rendue
        });
        lignes.collect()
    };
    let ids = rendu.join(", ");
    let (requete, mut attendues) = match mode {
        3 => (
            format!("{avant}WHERE EXISTS {{ MATCH {texte} }} RETURN {ids}"),
            garder(&|combien| combien > 0),
        ),
        4 => (
            format!("{avant}WHERE NOT EXISTS {{ MATCH {texte} }} RETURN {ids}"),
            garder(&|combien| combien == 0),
        ),
        5 => (
            format!("{avant}WHERE COUNT {{ MATCH {texte} }} > {seuil} RETURN {ids}"),
            garder(&|combien| combien > seuil),
        ),
        6 => (
            format!(
                "{avant}CALL {{ WITH {noms} MATCH {texte} RETURN count(*) AS combien }} \
                 RETURN {ids}, combien"
            ),
            compter(&|combien| combien as i64),
        ),
        7 if alea.une_fois_sur(2) => (
            format!("{avant}RETURN {ids}, COUNT {{ MATCH {texte} }} AS combien"),
            compter(&|combien| combien as i64),
        ),
        7 => (
            format!("{avant}RETURN {ids}, CASE WHEN EXISTS {{ MATCH {texte} }} THEN 1 ELSE 0 END"),
            compter(&|combien| i64::from(combien > 0)),
        ),
        _ => {
            rendu.extend(motif.rendu());
            let optionnel = mode == 8;
            let mut attendues = Vec::new();
            for ligne in &lignes {
                let mut trouvees = correspondances(ligne);
                if optionnel && trouvees.is_empty() {
                    // Un nœud de la ligne reste ce qu'il est ; le motif n'apporte rien.
                    let noeuds = motif.noeuds.iter().map(|noeud| {
                        let lie = ligne.noeuds.iter().find(|(nom, _)| *nom == noeud.nom);
                        lie.and_then(|(_, rang)| rang.map(|rang| rang as i64))
                    });
                    let relations = vec![None; motif.relations_rendues()];
                    trouvees.push(noeuds.chain(relations).collect());
                }
                for trouvee in trouvees {
                    attendues.push(porte(ligne).into_iter().chain(trouvee).collect());
                }
            }
            let mot = if optionnel { "OPTIONAL MATCH" } else { "MATCH" };
            (
                format!("{avant}{mot} {texte} RETURN {}", rendu.join(", ")),
                attendues,
            )
        }
    };
    attendues.sort();
    (requete, attendues)
}

/// Une requête qui rend, en un nombre chacun, les nœuds et les relations d'un chemin nommé et de
/// chaque liste de relations, dans leur ordre ; et ce qu'elle doit rendre.
fn tirer_un_chemin(alea: &mut Alea, g: &Graphe, longueurs: &[&'static str]) -> (String, Lignes) {
    let (avant, lignes, modele) = tirer_les_lignes(alea, g);
    let motif = loop {
        let motif = Motif::tirer(alea, g, &modele, longueurs, ("x", "r"));
        if motif.une_chaine() {
            break Motif {
                listes: true,
                ..motif
            };
        }
    };
    let optionnel = !avant.is_empty() && alea.une_fois_sur(3);
    let mot = if optionnel { "OPTIONAL MATCH" } else { "MATCH" };
    let nombre = |liste: &str, lue: &str| format!("reduce(n = 0, e IN {liste} | n * 10 + e.{lue})");
    let mut rendu = vec![
        "length(p)".to_string(),
        nombre("nodes(p)", "id"),
        nombre("relationships(p)", "w"),
    ];
    for (rang, saut) in motif.sauts.iter().enumerate() {
        rendu.push(if saut.longueur.is_empty() {
            format!("r{rang}.w")
        } else {
            nombre(&format!("r{rang}"), "w")
        });
    }
    let texte = motif.texte(g);
    let requete = format!("{avant}{mot} p = {texte} RETURN {}", rendu.join(", "));

    let en_un_nombre =
        |chiffres: &mut dyn Iterator<Item = i64>| chiffres.fold(0, |n, c| n * 10 + c);
    let poids = |(rang, _): &(usize, usize)| g.relations[*rang].w;
    let lire = |Trouvee { noeuds, parcours }: &Trouvee| -> Vec<Option<i64>> {
        let pas = || parcours.iter().flatten();
        let depart = std::iter::once(noeuds[motif.sauts[0].de]);
        let mut ids = depart
            .chain(pas().map(|(_, noeud)| *noeud))
            .map(|id| id as i64);
        let chemin = [
            pas().count() as i64,
            en_un_nombre(&mut ids),
            en_un_nombre(&mut pas().map(poids)),
        ];
        let listes =
            (parcours.iter()).map(|parcours| en_un_nombre(&mut parcours.iter().map(poids)));
        chemin.into_iter().chain(listes).map(Some).collect()
    };
    let mut attendues = Lignes::new();
    for ligne in &lignes {
        let trouvees = motif.trouver(g, ligne);
        if optionnel && trouvees.is_empty() {
            attendues.push(vec![None; rendu.len()]);
        }
        attendues.extend(trouvees.iter().map(lire));
    }
    attendues.sort();
    (requete, attendues)
}

/// Joue sous chaque réglage `requetes` requêtes tirées au sort sur chacun des `graphes`. Une sur
/// trois au moins trouve quelque chose.
fn confronter(
    graine: u64,
    (graphes, requetes): (usize, usize),
    tirer: impl Fn(&mut Alea, &Graphe) -> (String, Lignes),
) {
    let _seul = seul();
    let mut alea = Alea(graine);
    let mut pleines = 0;
    for _ in 0..graphes {
        let graphe = Graphe::tirer(&mut alea);
        for _ in 0..requetes {
            let (requete, attendues) = tirer(&mut alea, &graphe);
            pleines += usize::from(!attendues.is_empty());
            for reglage in REGLAGES {
                regler(reglage);
                let obtenues = graphe.jouer(&requete);
                let creation = &graphe.creation;
                assert_eq!(obtenues, attendues, "{reglage:?}\n{creation}\n{requete}");
            }
        }
    }
    let total = graphes * requetes;
    assert!(
        pleines * 3 > total,
        "trop de réponses vides : {pleines} pleines sur {total}"
    );
}

/// Un chemin nommé et une liste de relations se lisent comme le motif est écrit, d'où qu'il parte.
#[test]
fn un_chemin_se_lit_dans_le_sens_ecrit() {
    confronter(18_900, (40, 30), |alea, graphe| {
        let longueurs = ["", "*1..2", "*0..2", "", "*1..3", "*2..2", "*1"];
        let combien = [1, longueurs.len()][alea.moins_de(2)];
        tirer_un_chemin(alea, graphe, &longueurs[..combien])
    });
}

#[test]
fn chaque_depart_rend_ce_qu_enumere_la_force_brute() {
    confronter(189, (60, 40), |alea, graphe| {
        tirer_une_requete(alea, graphe, &[""])
    });
}

#[test]
fn une_longueur_variable_se_parcourt_dans_les_deux_sens() {
    confronter(1890, (40, 30), |alea, graphe| {
        let longueurs = ["", "*1..2", "*0..1", "*2..2", "*1..3", "*1"];
        tirer_une_requete(alea, graphe, &longueurs)
    });
}

// ── Le travail, sur un dépôt de code ───────────────────────────────────────

/// Un projet contient des fichiers, chacun une fonction, et `g0` a cinq appelantes.
fn depot(fichiers: usize) -> ObrainDB {
    let db = depot_sans_index(fichiers);
    for propriete in ["id", "path", "name"] {
        db.create_property_index(propriete);
    }
    db
}

fn depot_sans_index(fichiers: usize) -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let texte = |valeur: String| Value::String(valeur.into());
    let s = db.session();
    let projet = s.create_node_with_props(&["Project"], [("id", texte("p".into()))]);
    let fonctions: Vec<_> = (0..fichiers)
        .map(|i| {
            let fichier = s.create_node_with_props(&["File"], [("path", texte(format!("f{i}")))]);
            let fonction =
                s.create_node_with_props(&["Function"], [("name", texte(format!("g{i}")))]);
            s.create_edge(projet, fichier, "CONTAINS");
            s.create_edge(fichier, fonction, "CONTAINS");
            fonction
        })
        .collect();
    for i in 1..fichiers {
        let appelee = if i <= 5 {
            0
        } else {
            6 + (i * 7) % (fichiers - 6)
        };
        s.create_edge(fonctions[i], fonctions[appelee], "CALLS");
    }
    db
}

/// Les lignes que tous les opérateurs font passer, d'après `PROFILE`.
fn lignes_passees(db: &ObrainDB, requete: &str) -> usize {
    let profil = db.session().execute_cypher(&format!("PROFILE {requete}"));
    lignes_du_profil(&profil.unwrap())
}

fn lignes_du_profil(profil: &QueryResult) -> usize {
    let texte = format!("{:?}", profil.rows);
    (texte.split("rows=").skip(1))
        .map(|suite| {
            let chiffres = suite.split(|c: char| !c.is_ascii_digit()).next();
            chiffres.unwrap().parse::<usize>().unwrap()
        })
        .sum()
}

#[test]
fn le_travail_ne_suit_ni_le_graphe_ni_le_projet() {
    let _seul = seul();
    let (petit, grand) = (depot(400), depot(1600));
    for (requete, attendu) in [
        // Le nœud fixé est écrit en dernier.
        (
            "MATCH (c:Function)-[:CALLS]->(g:Function {name: 'g0'}) RETURN count(c)",
            5,
        ),
        (
            "MATCH (c:Function)-[:CALLS*1..2]->(g:Function {name: 'g0'}) RETURN count(c)",
            5,
        ),
        // Les deux bouts le sont, et le premier écrit est relié à tout.
        (
            "MATCH (p:Project {id: 'p'})-[:CONTAINS]->(f:File {path: 'f7'}) RETURN count(f)",
            1,
        ),
        (
            "MATCH (p:Project {id: 'p'})-[:CONTAINS]->(f:File) WHERE f.path IN ['f1', 'f2'] \
          RETURN count(f)",
            2,
        ),
        (
            "MATCH (p:Project {id: 'p'})-[:CONTAINS*1..2]->(g:Function {name: 'g7'}) \
          RETURN count(g)",
            1,
        ),
        (
            "MATCH (p:Project {id: 'p'})-[:CONTAINS]->(f:File)-[:CONTAINS]->(c:Function)\
          -[:CALLS]->(g:Function {name: 'g0'}) RETURN count(c)",
            5,
        ),
        // Il l'est par la ligne d'avant.
        (
            "UNWIND ['f1', 'f2'] AS chemin \
          MATCH (p:Project {id: 'p'})-[:CONTAINS]->(f:File {path: chemin}) RETURN count(f)",
            2,
        ),
        (
            "MATCH (p:Project) WHERE p.id = 'p' WITH p \
          MATCH (p)-[:CONTAINS]->(f:File) WHERE f.path = 'f7' RETURN count(f)",
            1,
        ),
        (
            "MATCH (g:Function {name: 'g0'}) MATCH (c:Function)-[:CALLS*1..2]->(g) \
          RETURN count(c)",
            5,
        ),
        (
            "MATCH (g:Function {name: 'g0'}) \
          CALL { WITH g MATCH (c:Function)-[:CALLS]->(g) RETURN count(c) AS n } RETURN n",
            5,
        ),
        // Il est désigné par son identifiant, écrit, à côté d'une autre ligne.
        (
            "UNWIND [1, 2] AS u MATCH (c:Function)-[:CALLS]->(g:Function) WHERE id(g) = 3 \
             RETURN count(c)",
            10,
        ),
        // Dans une sous-requête.
        (
            "MATCH (f:File {path: 'f7'}) \
          WHERE EXISTS { (p:Project {id: 'p'})-[:CONTAINS]->(f) } RETURN count(f)",
            1,
        ),
        (
            "MATCH (f:File {path: 'f7'}) \
          WHERE COUNT { (p:Project {id: 'p'})-[:CONTAINS]->(f) } > 0 RETURN count(f)",
            1,
        ),
        (
            "MATCH (p:Project {id: 'p'}) \
          WHERE EXISTS { (p)-[:CONTAINS]->(f:File {path: 'f7'}) } RETURN count(p)",
            1,
        ),
        (
            "MATCH (p:Project {id: 'p'}) MATCH (g:Function {name: 'g0'})<-[:CALLS]-(c:Function) \
          WHERE EXISTS { (p)-[:CONTAINS*1..2]->(c) } RETURN count(c)",
            5,
        ),
        (
            "MATCH (g:Function {name: 'g0'})<-[:CALLS]-(c:Function) \
          WHERE NOT EXISTS { (p:Project {id: 'p'})-[:CONTAINS]->(:File)-[:CONTAINS]->(c) } \
          RETURN count(c)",
            0,
        ),
        // Une sous-requête simple, à côté de ce qui choisit la ligne.
        (
            "MATCH (g:Function) WHERE g.name = 'g7' AND EXISTS { (g)-[:CALLS]->() } RETURN count(g)",
            1,
        ),
        (
            "MATCH (g:Function) WHERE g.name = 'g0' AND COUNT { (g)<-[:CALLS]-() } > 4 \
          RETURN count(g)",
            1,
        ),
        // Elle est dans le `RETURN`.
        (
            "MATCH (p:Project {id: 'p'}) RETURN COUNT { (p)-[:CONTAINS]->(:File {path: 'f7'}) }",
            1,
        ),
        (
            "MATCH (f:File {path: 'f7'}) RETURN COUNT { (:Project {id: 'p'})-[:CONTAINS]->(f) }",
            1,
        ),
        // Plusieurs chemins, qui se rejoignent.
        (
            "MATCH (f:File)-[:CONTAINS]->(c:Function), (c)-[:CALLS]->(g:Function {name: 'g0'}) \
          RETURN count(f)",
            5,
        ),
        (
            "MATCH (c:Function)-[:CALLS]->(g:Function), (f:File {path: 'f0'})-[:CONTAINS]->(g) \
          RETURN count(c)",
            5,
        ),
        (
            "MATCH (f:File)-[:CONTAINS]->(c:Function), (f)<-[:CONTAINS]-(p:Project) \
          WHERE f.path = 'f7' RETURN count(p)",
            1,
        ),
        (
            "MATCH (g:Function {name: 'g0'}) WHERE EXISTS { \
          MATCH (f:File)-[:CONTAINS]->(c:Function), (c)-[:CALLS]->(g) } RETURN count(g)",
            1,
        ),
        (
            "MATCH (f:File {path: 'f7'}) WITH f \
          MATCH (f)<-[:CONTAINS]-(p:Project {id: 'p'}) RETURN count(p)",
            1,
        ),
        // Le projet, relié à tout, est au milieu.
        (
            "MATCH (a:File {path: 'f1'})<-[:CONTAINS]-(p:Project)-[:CONTAINS]->(b:File {path: 'f2'}) \
          RETURN count(p)",
            1,
        ),
        (
            "MATCH (a:File {path: 'f1'})<-[:CONTAINS]-(p:Project)-[:CONTAINS]->(b:File)\
          -[:CONTAINS]->(g:Function {name: 'g7'}) RETURN count(p)",
            1,
        ),
    ] {
        for db in [&petit, &grand] {
            assert_eq!(jouer(db, requete), [[Some(attendu)]], "{requete}");
        }
        let passees = [&petit, &grand].map(|db| lignes_passees(db, requete));
        assert!(
            passees[1] <= passees[0] && passees[1] < 80,
            "{passees:?} lignes pour 400 puis 1600 fichiers\n{requete}"
        );
    }
}

/// Un identifiant fixe le départ, même quand l'arrivée porte une étiquette : la condition
/// restait au-dessus, et chaque nœud du graphe était développé.
#[test]
fn un_identifiant_fixe_le_depart() {
    let _seul = seul();
    let db = depot(1600);
    let id = jouer(&db, "MATCH (g:Function {name: 'g7'}) RETURN id(g)")[0][0].unwrap();
    for condition in [
        format!("id(c) = {id}"),
        format!("id(c) IN [{id}, {id}]"),
        format!("{id} = id(c) AND c:Function"),
    ] {
        for motif in [
            "(c)-[:CALLS]->(g:Function)",
            "(c:Function)-[:CALLS]->(g:Function)",
        ] {
            let requete = format!("MATCH {motif} WHERE {condition} RETURN count(g)");
            assert_eq!(jouer(&db, &requete), [[Some(1)]], "{requete}");
            let passees = lignes_passees(&db, &requete);
            assert!(passees < 20, "{passees} lignes\n{requete}");
        }
    }
}

/// Une valeur donnée en paramètre désigne un nœud comme une valeur écrite, en GQL aussi.
#[test]
fn un_parametre_designe_un_noeud() {
    let _seul = seul();
    let db = depot(1600);
    let texte = |valeur: &str| Value::String(valeur.into());
    let parametres = HashMap::from([
        ("projet".to_string(), texte("p")),
        ("chemin".to_string(), texte("f7")),
        (
            "chemins".to_string(),
            Value::List(vec![texte("f1"), texte("f2")].into()),
        ),
        ("nom".to_string(), texte("g0")),
    ]);
    for (requete, attendu) in [
        (
            "MATCH (p:Project {id: $projet})-[:CONTAINS]->(f:File {path: $chemin}) RETURN count(f)",
            1,
        ),
        (
            "MATCH (p:Project)-[:CONTAINS]->(f:File) WHERE p.id = $projet AND f.path IN $chemins \
             RETURN count(f)",
            2,
        ),
        (
            "MATCH (p:Project {id: $projet})-[:CONTAINS]->(:File)-[:CONTAINS]->(c:Function)\
             -[:CALLS]->(g:Function {name: $nom}) RETURN count(c)",
            5,
        ),
    ] {
        for langage in ["cypher", "gql"] {
            let jouer = |requete: &str| {
                let rendu =
                    db.session()
                        .execute_language(requete, langage, Some(parametres.clone()));
                rendu.unwrap_or_else(|e| panic!("{langage}\n{requete}\n{e}"))
            };
            assert_eq!(
                jouer(requete).rows,
                [[Value::Int64(attendu)]],
                "{langage}\n{requete}"
            );
            let passees = lignes_du_profil(&jouer(&format!("PROFILE {requete}")));
            assert!(passees < 80, "{passees} lignes\n{langage}\n{requete}");
        }
    }
}

/// Sans index déclaré, le magasin bâtit celui d'une propriété à la deuxième demande. Quitter un
/// départ qui en attend un, ou l'attendre d'un autre, ne doit pas empêcher de le demander.
#[test]
fn un_index_bati_a_la_demande_finit_par_servir_le_choix() {
    let _seul = seul();
    for (requete, attendu) in [
        (
            "MATCH (f:File {path: 'f7'})<-[:CONTAINS]-(p:Project {id: 'p'}) RETURN count(p)",
            1,
        ),
        (
            "MATCH (p:Project {id: 'p'})-[:CONTAINS]->(f:File {path: 'f7'}) RETURN count(p)",
            1,
        ),
        (
            "UNWIND ['f1', 'f2'] AS chemin \
          MATCH (f:File {path: chemin})<-[:CONTAINS]-(p:Project {id: 'p'}) RETURN count(p)",
            2,
        ),
        (
            "MATCH (p:Project {id: 'p'}) \
          WHERE EXISTS { (p)-[:CONTAINS]->(f:File {path: 'f7'}) } RETURN count(p)",
            1,
        ),
        (
            "MATCH (p:Project {id: 'p'}) \
          WHERE EXISTS { (f:File {path: 'f7'})<-[:CONTAINS]-(p) } RETURN count(p)",
            1,
        ),
    ] {
        let db = depot_sans_index(1600);
        for _ in 0..3 {
            assert_eq!(jouer(&db, requete), [[Some(attendu)]], "{requete}");
        }
        let passees = lignes_passees(&db, requete);
        assert!(
            passees < 40,
            "{passees} lignes à la quatrième fois\n{requete}"
        );
    }
}

/// Le départ écrit reste quand il lit moins : `g0` est appelée, `p` contient tout.
#[test]
fn le_depart_ecrit_reste_s_il_lit_moins() {
    let _seul = seul();
    let db = depot(1600);
    for requete in [
        "MATCH (g:Function {name: 'g0'})<-[:CONTAINS]-(f:File)<-[:CONTAINS]-(p:Project {id: 'p'}) \
         RETURN count(p)",
        "MATCH (g:Function {name: 'g0'}) WHERE EXISTS { \
         (g)<-[:CONTAINS]-(:File)<-[:CONTAINS]-(p:Project {id: 'p'}) } RETURN count(g)",
        "MATCH (p:Project {id: 'p'}) OPTIONAL MATCH (f:File {path: 'f7'})<-[:CONTAINS]-(p) \
         RETURN count(f)",
    ] {
        assert_eq!(jouer(&db, requete), [[Some(1)]], "{requete}");
        let passees = lignes_passees(&db, requete);
        assert!(passees < 40, "{passees} lignes\n{requete}");
    }
}

#[test]
fn explain_dit_d_ou_part_le_motif() {
    let _seul = seul();
    let db = depot(400);
    let session = db.session();
    for requete in [
        "EXPLAIN MATCH (c:Function)-[:CALLS]->(g:Function {name: 'g0'}) RETURN c.name",
        "EXPLAIN MATCH (g:Function {name: 'g0'})<-[:CALLS]-(c:Function) RETURN c.name",
    ] {
        for plan in [
            session.execute_cypher(requete),
            session.execute(requete),
            session.execute_language(requete, "cypher", None),
        ] {
            let plan = format!("{:?}", plan.unwrap().rows);
            assert!(plan.contains("NodeScan (g:Function)"), "{plan}");
            assert!(!plan.contains("NodeScan (c"), "{plan}");
        }
    }
}

/// `RETURN *` rend les colonnes dans l'ordre de la requête, d'où que parte le motif, et chacune
/// une fois.
#[test]
fn les_colonnes_d_une_etoile_gardent_l_ordre_ecrit() {
    let _seul = seul();
    let db = depot(400);
    let motif = "MATCH (c:Function)-[r:CALLS]->(g:Function {name: 'g0'})";
    for (requete, attendues, combien) in [
        (format!("{motif} RETURN *"), "c r g", 5),
        (
            format!("{motif} RETURN DISTINCT * ORDER BY g.name"),
            "c r g",
            5,
        ),
        (format!("{motif} WITH g, c RETURN *"), "g c", 5),
        (
            format!("{motif} WITH * ORDER BY c.name LIMIT 2 RETURN *"),
            "c r g",
            2,
        ),
        (
            format!("{motif} WITH * ORDER BY c.name SKIP 1 LIMIT 2 RETURN *"),
            "c r g",
            2,
        ),
        (
            format!("{motif} WITH DISTINCT g AS cible, c RETURN *"),
            "cible c",
            5,
        ),
        (
            format!("{motif} WHERE EXISTS {{ MATCH (c)<--(:File)<--(:Project) }} RETURN *"),
            "c r g",
            5,
        ),
        (format!("{motif} SET c.vue = true RETURN *"), "c r g", 5),
        (
            format!("UNWIND [1, 2] AS u {motif} RETURN *"),
            "u c r g",
            10,
        ),
        (
            format!(
                "{motif} RETURN * UNION ALL MATCH (c:Function {{name: 'g9'}})-[r]->(g) RETURN *"
            ),
            "c r g",
            6,
        ),
        (
            "MATCH (c)-[r:CALLS]->(g {name: 'g0'}) MATCH (f:File)-[s:CONTAINS]->(c) RETURN *"
                .into(),
            "c r g s f",
            5,
        ),
        (
            "MATCH (p:Project) WHERE p.id = 'p' WITH p \
             MATCH (p)-[s:CONTAINS]->(f:File) WHERE f.path = 'f7' RETURN *"
                .into(),
            "p s f",
            1,
        ),
        (
            "MATCH (g {name: 'g0'}) OPTIONAL MATCH (f:File)-[s:CONTAINS]->(c)-[r:CALLS]->(g) RETURN *"
                .into(),
            "g f s c r",
            5,
        ),
    ] {
        for reglage in REGLAGES {
            regler(reglage);
            let rendu = db.session().execute_cypher(&requete).unwrap();
            assert_eq!(rendu.columns.join(" "), attendues, "{reglage:?} {requete}");
            assert_eq!(rendu.rows.len(), combien, "{reglage:?} {requete}");
            // Chaque colonne porte ce que son nom désigne.
            for (nom, valeur) in rendu.rows.iter().flat_map(|l| rendu.columns.iter().zip(l)) {
                let relation = format!("{valeur:?}").contains("_type");
                assert_eq!(
                    relation,
                    nom == "r" || nom == "s",
                    "{nom} = {valeur:?}\n{reglage:?} {requete}"
                );
            }
        }
    }
}

/// Un chemin nommé et une liste de relations se rendent dans le sens écrit, même quand le motif part
/// de leur fin, ou parcourt leurs relations dans un autre ordre.
#[test]
fn un_chemin_nomme_garde_son_sens() {
    let _seul = seul();
    let db = ObrainDB::new_in_memory();
    db.create_property_index("id");
    let s = db.session();
    s.execute_cypher(
        "CREATE (a:N {id: 1})-[:T {w: 1}]->(b:N {id: 2})-[:T {w: 2}]->(c:N {id: 3}), \
         (x:N {id: 4})-[:T {w: 3}]->(b), (c)-[:T {w: 4}]->(:N {id: 5}), (a)-[:S]->(b), (a)-[:S]->(c)",
    )
    .unwrap();
    for reglage in REGLAGES {
        regler(reglage);
        for (requete, attendu) in [
            (
                "MATCH p = (a:N {id: 1})-[:T*2..2]->(c:N {id: 3}) UNWIND nodes(p) AS n \
                 RETURN n.id",
                vec![1, 2, 3],
            ),
            (
                "MATCH p = (a:N)-[:T*1..2]->(c:N {id: 3}) WHERE a.id = 1 \
                 RETURN reduce(s = 0, n IN nodes(p) | s * 10 + n.id)",
                vec![123],
            ),
            (
                "MATCH (a:N)-[r:T*2..2]->(c:N {id: 3}) WHERE a.id = 4 UNWIND r AS x RETURN x.w",
                vec![2, 3],
            ),
            // Depuis `c`, puis `d` : la relation `S` mène au début du chemin avant qu'il ne soit
            // parcouru. Il l'est par sa fin, puis par son début.
            (
                "MATCH (a:N)-[:S]->(b:N) MATCH p = (a)-[:T]->(b)-[:T]->(c:N {id: 3}) \
                 UNWIND [reduce(s = 0, n IN nodes(p) | s * 10 + n.id), \
                         reduce(s = 0, r IN relationships(p) | s * 10 + r.w), length(p)] AS lu \
                 RETURN lu",
                vec![2, 12, 123],
            ),
            (
                "MATCH (a:N)-[:S]->(c:N) \
                 MATCH p = (a)-[:T]->(b)-[r:T*1..2]->(c)-[:T]->(d:N {id: 5}) \
                 UNWIND [reduce(s = 0, n IN nodes(p) | s * 10 + n.id), \
                         reduce(s = 0, r IN relationships(p) | s * 10 + r.w), length(p)] AS lu \
                 RETURN lu",
                vec![3, 124, 1235],
            ),
        ] {
            let obtenu: Vec<i64> = jouer(&db, requete).iter().map(|l| l[0].unwrap()).collect();
            assert_eq!(obtenu, attendu, "{reglage:?}\n{requete}");
        }
    }
}

/// Un mode de parcours vaut pour le chemin entier : ses segments se vérifient les uns contre les
/// autres, dans quelque ordre que le motif les parcoure.
#[cfg(feature = "gql")]
#[test]
fn un_mode_vaut_d_ou_que_parte_le_chemin() {
    let _seul = seul();
    let db = ObrainDB::new_in_memory();
    db.create_property_index("id");
    // Entre 1 et 2, trois relations `T` ; entre 1 et 3, une.
    let s = db.session();
    s.execute(
        "INSERT (a:N {id: 1})-[:T]->(b:N {id: 2}), (b)-[:T]->(a), (a)-[:T]->(b), \
         (a)-[:T]->(:N {id: 3}), (a)-[:S]->(b), (b)-[:S]->(a)",
    )
    .unwrap();
    let motifs = [
        "p = (s:N {id: 1})-[:T]-(u)-[:T]-(t)",
        "p = (s)-[:T]-(u)-[:T]-(t:N {id: 1})",
        "p = (s:N {id: 2})-[:T]-(u)-[:T]-(t)",
        "p = (s)-[:T]-(u)-[:T]-(t:N {id: 3})",
    ];
    let des_deux_bouts = [("1", 6, 0), ("3", 3, 3)];
    for reglage in REGLAGES {
        regler(reglage);
        let combien = |requete: String| match s.execute_language(&requete, "gql", None) {
            Ok(rendu) => rendu.rows.len(),
            Err(e) => panic!("{reglage:?}\n{requete}\n{e}"),
        };
        for (mode, attendus) in [
            ("TRAIL", [6, 6, 9, 3]),
            ("SIMPLE", [6, 6, 9, 3]),
            ("ACYCLIC", [0, 0, 3, 3]),
            ("REPEATABLE ELEMENTS", [10, 10, 12, 4]),
        ] {
            let rendus = motifs.map(|motif| combien(format!("MATCH {mode} {motif} RETURN s.id")));
            assert_eq!(rendus, attendus, "{reglage:?} {mode}");
        }
        // Le début du chemin s'atteint par `S`, et se parcourt après sa fin.
        for (bout, trail, acyclic) in des_deux_bouts {
            for (mode, attendu) in [("TRAIL", trail), ("ACYCLIC", acyclic)] {
                let requete = format!(
                    "MATCH (s:N)-[:S]->(u:N) MATCH {mode} p = (s)-[:T]-(u)-[:T]-(t:N {{id: {bout}}}) \
                     RETURN s.id"
                );
                assert_eq!(combien(requete), attendu, "{reglage:?} {mode} {bout}");
            }
        }
    }
}

/// La requête écrit sur le nœud d'où part maintenant le motif : elle voit quand même toutes ses
/// lignes, et rien de ce qu'elle crée.
#[test]
fn une_ecriture_ne_deplace_pas_le_motif_qui_la_porte() {
    let _seul = seul();
    for reglage in REGLAGES {
        regler(reglage);
        let db = depot(400);
        let motif = "MATCH (c:Function)-[r:CALLS]->(g:Function {name: 'g0'})";
        let requete = format!("{motif} SET g.name = 'autre', c.vue = 1 RETURN count(*)");
        assert_eq!(jouer(&db, &requete), [[Some(5)]], "{reglage:?}");
        let vues = "MATCH (c:Function) WHERE c.vue = 1 RETURN count(c)";
        assert_eq!(jouer(&db, vues), [[Some(5)]], "{reglage:?}");
        let motif = "MATCH (c:Function)-[r:CALLS]->(g:Function {name: 'autre'})";
        let requete = format!("{motif} CREATE (:Function {{name: 'autre'}})<-[:CALLS]-(c)");
        jouer(&db, &requete);
        assert_eq!(
            jouer(&db, &format!("{motif} RETURN count(*)")),
            [[Some(10)]]
        );
        jouer(&db, &format!("{motif} DELETE r"));
        assert_eq!(jouer(&db, &format!("{motif} RETURN count(*)")), [[Some(0)]]);
    }
}

/// `MERGE` cherche une relation depuis le bout qui en a le moins, et trouve la même.
#[test]
fn merge_trouve_la_relation_depuis_l_un_ou_l_autre_bout() {
    let _seul = seul();
    let db = depot(400);
    let relations = |genre: &str| {
        let requete = format!("MATCH (:Project)-[r:{genre}]-(:File) RETURN count(r)");
        jouer(&db, &requete)[0][0].unwrap()
    };
    let bouts = "MATCH (p:Project {id: 'p'}) MATCH (f:File {path: 'f7'})";
    for (requete, contient, autres) in [
        // Déjà là, écrite dans un sens, dans l'autre, ou sans.
        (format!("{bouts} MERGE (p)-[r:CONTAINS]->(f)"), 400, 0),
        (format!("{bouts} MERGE (f)<-[r:CONTAINS]-(p)"), 400, 0),
        (format!("{bouts} MERGE (p)-[r:CONTAINS]-(f)"), 400, 0),
        (format!("{bouts} MERGE (f)-[r:CONTAINS]-(p)"), 400, 0),
        // D'un autre type, avec une autre propriété, ou dans le sens qui manque.
        (format!("{bouts} MERGE (p)-[r:SUIT]->(f)"), 400, 1),
        (format!("{bouts} MERGE (p)-[r:SUIT]->(f)"), 400, 1),
        (format!("{bouts} MERGE (p)-[r:SUIT {{w: 1}}]->(f)"), 400, 2),
        (format!("{bouts} MERGE (p)-[r:SUIT {{w: 1}}]-(f)"), 400, 2),
        (format!("{bouts} MERGE (f)-[r:SUIT]->(p)"), 400, 3),
        // Créée par une ligne, trouvée par la suivante.
        (
            format!("UNWIND [1, 2, 3] AS u {bouts} MERGE (p)-[r:SUIT {{w: 9}}]->(f)"),
            400,
            4,
        ),
    ] {
        jouer(&db, &format!("{requete} RETURN count(r)"));
        assert_eq!(
            (relations("CONTAINS"), relations("SUIT")),
            (contient, autres),
            "{requete}"
        );
    }
}

/// Un motif de sous-requête lit un nœud de la ligne avant de l'atteindre lui-même.
#[test]
fn une_sous_requete_lit_la_ligne_avant_de_la_rejoindre() {
    let _seul = seul();
    let db = ObrainDB::new_in_memory();
    let s = db.session();
    s.execute_cypher(
        "CREATE (a:N {id: 1, k: 7}), (b:N {id: 2, k: 7}), (c:N {id: 3, k: 8}), \
         (a)-[:T]->(b), (c)-[:T]->(b), (b)-[:T]->(c)",
    )
    .unwrap();
    for (sous_requete, attendus) in [
        ("EXISTS { MATCH (x {k: o.k})-->(o) }", vec![2]),
        ("NOT EXISTS { MATCH (x {k: o.k})-->(o) }", vec![1, 3]),
        ("COUNT { MATCH (x {k: o.k})-->(o) } = 1", vec![2]),
        ("EXISTS { MATCH (x)-->(o) WHERE x.k = o.k }", vec![2]),
    ] {
        let requete = format!("MATCH (o:N) WHERE {sous_requete} RETURN o.id");
        let obtenus: Vec<i64> = jouer(&db, &requete).iter().map(|l| l[0].unwrap()).collect();
        assert_eq!(obtenus, attendus, "{requete}");
    }
}

/// Une chaîne de sauts s'arrête au premier qui ne trouve rien, même posée sur une ligne dont la
/// deuxième colonne est une relation : la requête échouait sur une erreur interne.
#[test]
fn une_chaine_sans_premier_saut_ne_rend_rien() {
    let _seul = seul();
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher("CREATE (a:N {id: 1})-[:T]->(b:N {id: 2})-[:T]->(c:N {id: 3})")
        .unwrap();
    let avant = "MATCH (o:N)-[r]->(x) WITH o, r";
    let requete = format!("{avant} MATCH (o)-[:U]->(y)-->(z) RETURN o.id");
    assert_eq!(jouer(&db, &requete), Lignes::new());
    let requete = format!("{avant} MATCH (o)-[:T]->(y)-->(z) RETURN o.id, z.id");
    assert_eq!(jouer(&db, &requete), [[Some(1), Some(3)]]);
}

/// Un nœud que la ligne porte déjà reçoit un nom de plus quand le motif le rejoint. Deux morceaux
/// d'un motif lui donnaient le même : le second ne vérifiait plus qu'il arrive à lui.
#[test]
fn deux_morceaux_d_un_motif_ne_donnent_pas_le_meme_nom() {
    let _seul = seul();
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (a:A {id: 1})-[:R]->(b:A {id: 2}), (c:B {id: 3})-[:S]->(b), \
             (d:A {id: 4})-[:R]->(a), (d)-[:T]->(c), (d)-[:R]->(:A {id: 5}), \
             (a)-[:U]->(:A {id: 6, k: 0})",
        )
        .unwrap();
    let requete = "MATCH (y)-[:R]->()<-[:S]-(z:B) \
         MATCH ({k: 0})<-[:U]-(y)<-[:R]-(x)-[:T]->(z) RETURN y.id, x.id, z.id";
    for reglage in REGLAGES {
        regler(reglage);
        let obtenues = jouer(&db, requete);
        assert_eq!(obtenues, [[Some(1), Some(4), Some(3)]], "{reglage:?}");
    }
}
