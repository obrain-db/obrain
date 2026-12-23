//! SPARQL rend chaque valeur sous sa variable, et chaque solution le bon nombre de fois
//! (obrain#570).
//!
//! Une union rangeait les colonnes de ses branches par position. Les chemins `p+` et `p*`, qui
//! se traduisaient en union, rendaient donc le premier voisin, et s'arrêtaient à dix relations.
#![cfg(all(feature = "sparql", feature = "rdf"))]

use std::collections::BTreeSet;

use obrain_common::types::Value;
use obrain_core::graph::rdf::{Term, Triple};
use obrain_engine::{Config, GraphModel, ObrainDB, Session};

/// Une base RDF. `a`, dans un triplet, s'écrit `<http://e/a>`.
fn base(triplets: &str) -> ObrainDB {
    let config = Config::in_memory().with_graph_model(GraphModel::Rdf);
    let db = ObrainDB::with_config(config).unwrap();
    jouer(&db, &format!("INSERT DATA {{ {triplets} }}"));
    db
}

fn jouer(db: &ObrainDB, requete: &str) -> Vec<String> {
    jouer_dans(&db.session(), requete)
}

/// Joue une requête, où `:a` est `<http://e/a>`. Les lignes, triées ; NULL s'y écrit `-`.
fn jouer_dans(session: &Session, requete: &str) -> Vec<String> {
    let requete = format!("PREFIX : <http://e/> {requete}");
    let resultat = session.execute_sparql(&requete);
    let resultat = resultat.unwrap_or_else(|e| panic!("{requete} : {e}"));
    let mut lignes: Vec<String> = (resultat.rows.iter())
        .map(|ligne| {
            let valeurs = ligne.iter().map(|valeur| match valeur {
                Value::Null => "-".to_string(),
                Value::String(texte) => texte.trim_start_matches("http://e/").to_string(),
                autre => autre.to_string(),
            });
            valeurs.collect::<Vec<_>>().join(" ")
        })
        .collect();
    lignes.sort();
    lignes
}

fn verifier(db: &ObrainDB, cas: &[(&str, &[&str])]) {
    for (requete, attendu) in cas {
        assert_eq!(&jouer(db, requete), attendu, "{requete}");
    }
}

/// `a → b → c → d` par `:s`, et `a → z` par `:t`.
const CHAINE: &str = ":a :s :b . :b :s :c . :c :s :d . :a :t :z";

#[test]
fn une_union_range_ses_colonnes_par_nom() {
    verifier(
        &base(CHAINE),
        &[
            (
                "SELECT ?x ?y WHERE { { ?x :s ?y } UNION { ?y :s ?x } }",
                &["a b", "b a", "b c", "c b", "c d", "d c"],
            ),
            // Ce qu'une branche ne lie pas est NULL.
            (
                "SELECT ?x ?y ?z WHERE { { ?x :s ?y } UNION { ?x :t ?z } }",
                &["a - z", "a b -", "b c -", "c d -"],
            ),
            (
                "SELECT * WHERE { { ?x :t ?z } UNION { ?y :s :d } }",
                &["- - c", "a z -"],
            ),
            (
                "SELECT ?x ?y WHERE { { ?x :t ?y } UNION { ?y :t ?x } UNION { :c :s ?y } }",
                &["- d", "a z", "z a"],
            ),
            (
                "SELECT ?x ?n WHERE { VALUES (?x ?n) { (:a 1) (:b UNDEF) (UNDEF 3) } }",
                &["- 3", "a 1", "b -"],
            ),
            // La suite de la requête lit la bonne colonne.
            (
                "SELECT ?x ?y ?w WHERE { { { ?x :s ?y } UNION { ?y :t ?x } } ?y :s ?w }",
                &["a b c", "b c d", "z a b"],
            ),
            (
                "SELECT ?x (COUNT(*) AS ?n) \
                 WHERE { { ?x :s ?y } UNION { ?y :s ?x } } GROUP BY ?x",
                &["a 1", "b 2", "c 2", "d 1"],
            ),
        ],
    );
}

#[test]
fn un_chemin_rend_son_arrivee() {
    verifier(
        &base(CHAINE),
        &[
            ("SELECT ?x WHERE { :a :s+ ?x }", &["b", "c", "d"]),
            ("SELECT ?x WHERE { :a :s* ?x }", &["a", "b", "c", "d"]),
            ("SELECT ?x WHERE { :a :s? ?x }", &["a", "b"]),
            ("SELECT ?x WHERE { ?x :s+ :d }", &["a", "b", "c"]),
            (
                "SELECT ?x ?y WHERE { ?x :s+ ?y }",
                &["a b", "a c", "a d", "b c", "b d", "c d"],
            ),
            // `*` relie chaque nœud du graphe à lui-même.
            (
                "SELECT ?x ?y WHERE { ?x :t* ?y }",
                &["a a", "a z", "b b", "c c", "d d", "z z"],
            ),
            // Un terme écrit dans la requête aussi, connu du graphe ou non.
            ("SELECT ?x WHERE { :ailleurs :s* ?x }", &["ailleurs"]),
            ("SELECT ?x WHERE { :ailleurs :s+ ?x }", &[]),
            // Dans une suite, un choix, à l'envers.
            ("SELECT ?x WHERE { :a :s+/:s ?x }", &["c", "d"]),
            ("SELECT ?x WHERE { :a :t|:s+ ?x }", &["b", "c", "d", "z"]),
            ("SELECT ?x WHERE { :d ^:s+ ?x }", &["a", "b", "c"]),
            ("SELECT ?x WHERE { :a (:s/:s)+ ?x }", &["c"]),
            ("SELECT ?x WHERE { :z (^:t/:s)* ?x }", &["b", "z"]),
        ],
    );
}

/// La question la plus courante : à quelles classes appartient un nœud, de près ou de loin ?
#[test]
fn un_chemin_remonte_les_classes() {
    verifier(
        &base(":x a :Chat . :y a :Chien . :Chat :sous :Felin . :Felin :sous :Animal"),
        &[
            (
                "SELECT ?c WHERE { :x a/:sous* ?c }",
                &["Animal", "Chat", "Felin"],
            ),
            ("SELECT ?i WHERE { ?i a/:sous* :Animal }", &["x"]),
            ("SELECT ?i WHERE { ?i a :Chien }", &["y"]),
            ("SELECT ?i WHERE { ?i a+ ?c }", &["x", "y"]),
        ],
    );
}

/// Une chaîne de cinquante relations : le chemin s'arrêtait à dix.
#[test]
fn un_chemin_n_a_pas_de_borne() {
    let triplets: Vec<String> = (0..50).map(|i| format!(":n{i} :s :n{}", i + 1)).collect();
    let db = base(&triplets.join(" . "));
    let compter = |motif: &str| jouer(&db, &format!("SELECT (COUNT(*) AS ?c) WHERE {{ {motif} }}"));
    assert_eq!(compter(":n0 :s+ ?x"), ["50"]);
    assert_eq!(compter(":n0 :s* ?x"), ["51"]);
    assert_eq!(compter("?x :s+ :n50"), ["50"]);
    assert_eq!(compter("?x :s+ ?y"), [(50 * 51 / 2).to_string()]);
    assert_eq!(compter(":n0 :s+ :n50"), ["1"]);
    assert_eq!(compter(":n50 :s+ :n0"), ["0"]);
}

#[test]
fn un_chemin_reste_dans_son_graphe() {
    let db = base(":a :s :b . GRAPH :g { :b :s :c . :c :s :d } GRAPH :h { :c :s :e }");
    verifier(
        &db,
        &[
            ("SELECT ?x WHERE { :a :s+ ?x }", &["b"]),
            ("SELECT ?x WHERE { GRAPH :g { :b :s+ ?x } }", &["c", "d"]),
            ("SELECT ?x WHERE { GRAPH :absent { :b :s* ?x } }", &[]),
            (
                "SELECT ?g ?x ?y WHERE { GRAPH ?g { ?x :s+ ?y } }",
                &["g b c", "g b d", "g c d", "h c e"],
            ),
            // `?g` est déjà lié, ou le devient ensuite.
            (
                "SELECT ?g ?y WHERE { VALUES ?g { :h } GRAPH ?g { :c :s+ ?y } }",
                &["h e"],
            ),
            (
                "SELECT ?g ?y WHERE { GRAPH ?g { ?x :s :c . ?x :s+ ?y } }",
                &["g c", "g d"],
            ),
        ],
    );
}

/// Un chemin suit les triplets que la transaction ouverte a posés, et plus ceux qu'elle a retirés.
#[test]
fn un_chemin_lit_la_transaction_ouverte() {
    let db = base(&format!("{CHAINE} . GRAPH :g {{ :a :s :b }}"));
    let de_a = "SELECT ?x WHERE { :a :s+ ?x }";
    let dans_g = "SELECT ?x ?y WHERE { GRAPH ?g { ?x :s+ ?y } }";
    let mut session = db.session();
    session.begin_transaction().unwrap();
    for ecriture in [
        "DELETE DATA { :c :s :d }",
        "INSERT DATA { :c :s 7 . GRAPH :g { :b :s :e } }",
        "INSERT { :a :vu ?x } WHERE { :a :s+ ?x }",
    ] {
        jouer_dans(&session, ecriture);
    }
    let pendant = [
        (de_a, vec!["7", "b", "c"]),
        ("SELECT ?x WHERE { :a :vu ?x }", vec!["7", "b", "c"]),
        // Le littéral, retrouvé par son texte, n'est encore que dans la transaction.
        (
            "SELECT ?x WHERE { :c :s ?v . ?x :s+ ?v }",
            vec!["a", "b", "c"],
        ),
        (dans_g, vec!["a b", "a e", "b e"]),
    ];
    for (requete, attendu) in &pendant {
        assert_eq!(&jouer_dans(&session, requete), attendu, "{requete}");
    }
    verifier(&db, &[(de_a, &["b", "c", "d"]), (dans_g, &["a b"])]);

    session.commit().unwrap();
    for (requete, attendu) in &pendant {
        assert_eq!(&jouer(&db, requete), attendu, "{requete}");
    }
}

/// Les colonnes ne gardent que le texte d'un terme : un littéral se retrouve par lui.
#[test]
fn un_chemin_passe_par_les_litteraux() {
    let db = base(":a :s :b . :a :n 5 . :b :n \"cinq\"@fr . :c :n 5");
    db.rdf_store().insert(Triple::new(
        Term::blank("x"),
        Term::iri("http://e/s"),
        Term::iri("http://e/a"),
    ));
    verifier(
        &db,
        &[
            (
                "SELECT ?x ?v WHERE { :b :n ?v . ?x (:s|:n)+ ?v }",
                &["_:x cinq", "a cinq", "b cinq"],
            ),
            ("SELECT ?x WHERE { :a :n ?v . ?x :n+ ?v }", &["a", "c"]),
            ("SELECT ?x WHERE { ?x :n+ 5 }", &["a", "c"]),
            ("SELECT ?x WHERE { :a :n ?v . ?v :n* ?x }", &["5"]),
            // Le nœud anonyme est lié par une autre partie de la requête.
            ("SELECT ?x WHERE { ?b :s :a . ?b :s+ ?x }", &["a", "b"]),
        ],
    );
}

/// Un chemin après un `OPTIONAL` : une variable restée NULL n'est pas liée.
#[test]
fn un_chemin_part_d_une_variable_restee_nulle() {
    verifier(
        &base(CHAINE),
        &[(
            "SELECT ?x ?y ?w WHERE { { ?x :s :d OPTIONAL { ?x :t ?y } } ?y :t+ ?w }",
            &["c a z"],
        )],
    );
}

#[test]
fn une_variable_repetee_n_a_qu_une_valeur() {
    verifier(
        &base(":a :s :a . :a :s :b . :b :s :a . :p :p :p . :p :p :a"),
        &[
            ("SELECT ?x WHERE { ?x :s ?x }", &["a"]),
            ("SELECT ?p WHERE { ?p ?p ?p }", &["p"]),
            ("SELECT ?p ?x WHERE { ?p ?p ?x }", &["p a", "p p"]),
            ("SELECT ?x WHERE { ?x :s+ ?x }", &["a", "b"]),
            ("SELECT ?x WHERE { ?x :s? ?x }", &["a", "b", "p"]),
            ("SELECT ?x WHERE { ?x :s/:s ?x }", &["a", "a", "b"]),
        ],
    );
}

/// `FILTER EXISTS` garde une solution, ou la retire. Il la répétait à chaque correspondance.
#[test]
fn exists_ne_repete_pas_une_solution() {
    verifier(
        &base(":a :s :b . :a :s :c . :a :t :z . :b :t :z"),
        &[
            (
                "SELECT ?x WHERE { ?x :t :z FILTER EXISTS { ?x :s ?y } }",
                &["a"],
            ),
            (
                "SELECT ?x WHERE { ?x :t :z FILTER NOT EXISTS { ?x :s ?y } }",
                &["b"],
            ),
            (
                "SELECT ?x WHERE { ?x :t :z FILTER EXISTS { :a :s ?y } }",
                &["a", "b"],
            ),
            (
                "SELECT ?x WHERE { ?x :t :z FILTER EXISTS { :b :s ?y } }",
                &[],
            ),
        ],
    );
}

// ---------------------------------------------------------------------------
// Des chemins au hasard, contre leur définition
// ---------------------------------------------------------------------------

/// `relie[x][y]` : le chemin mène de `x` à `y`. Le nœud 6 marque les autres, par `:r`.
type Relie = [[bool; NOEUDS]; NOEUDS];
const NOEUDS: usize = 7;
const PREDICATS: [&str; 3] = ["p", "q", "r"];

struct Hasard(u64);

impl Hasard {
    fn tirer(&mut self, borne: usize) -> usize {
        self.0 = (self.0)
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(self.0 >> 33).unwrap() % borne
    }

    /// Un chemin et ce qu'il relie, d'après les triplets `(x, predicat, y)`.
    fn chemin(
        &mut self,
        triplets: &BTreeSet<(usize, usize, usize)>,
        profondeur: usize,
    ) -> (String, Relie) {
        let relier = |garde: &dyn Fn(usize, usize, usize) -> bool| -> Relie {
            std::array::from_fn(|x| {
                std::array::from_fn(|y| (0..PREDICATS.len()).any(|p| garde(x, p, y)))
            })
        };
        let forme = if profondeur == 0 {
            self.tirer(4)
        } else {
            self.tirer(10)
        };
        let p = self.tirer(PREDICATS.len());
        let nom = PREDICATS[p];
        match forme {
            0 | 1 => (
                format!(":{nom}"),
                relier(&|x, q, y| q == p && triplets.contains(&(x, q, y))),
            ),
            2 => (
                format!("!(:{nom})"),
                relier(&|x, q, y| q != p && triplets.contains(&(x, q, y))),
            ),
            3 => {
                let autre = self.tirer(PREDICATS.len());
                (
                    format!("!(:{nom}|^:{})", PREDICATS[autre]),
                    relier(&|x, q, y| {
                        (q != p && triplets.contains(&(x, q, y)))
                            || (q != autre && triplets.contains(&(y, q, x)))
                    }),
                )
            }
            4 => {
                let (texte, relie) = self.chemin(triplets, profondeur - 1);
                (
                    format!("^({texte})"),
                    std::array::from_fn(|x| std::array::from_fn(|y| relie[y][x])),
                )
            }
            5 | 6 => {
                let (un, premier) = self.chemin(triplets, profondeur - 1);
                let (deux, second) = self.chemin(triplets, profondeur - 1);
                if forme == 5 {
                    let relie = std::array::from_fn(|x| {
                        std::array::from_fn(|y| (0..NOEUDS).any(|m| premier[x][m] && second[m][y]))
                    });
                    (format!("(({un})/({deux}))"), relie)
                } else {
                    let relie = std::array::from_fn(|x| {
                        std::array::from_fn(|y| premier[x][y] || second[x][y])
                    });
                    (format!("(({un})|({deux}))"), relie)
                }
            }
            _ => {
                let (texte, un_pas) = self.chemin(triplets, profondeur - 1);
                let mut relie = un_pas;
                if forme != 7 {
                    for m in 0..NOEUDS {
                        for x in 0..NOEUDS {
                            for y in 0..NOEUDS {
                                relie[x][y] |= relie[x][m] && relie[m][y];
                            }
                        }
                    }
                }
                if forme != 9 {
                    for (x, ligne) in relie.iter_mut().enumerate() {
                        ligne[x] = true;
                    }
                }
                (format!("({texte}){}", ["?", "*", "+"][forme - 7]), relie)
            }
        }
    }
}

#[test]
fn un_chemin_relie_ce_que_dit_sa_definition() {
    let mut hasard = Hasard(0x0570);
    let mut suivis = 0;
    for _ in 0..12 {
        // Des triplets entre les nœuds 0 à 5, et `:n :r :n6` pour certains d'entre eux.
        let mut triplets: BTreeSet<(usize, usize, usize)> = (0..7)
            .map(|_| (hasard.tirer(6), hasard.tirer(2), hasard.tirer(6)))
            .collect();
        triplets.extend((0..3).map(|_| (hasard.tirer(6), 2, 6)));
        let texte: Vec<String> = (triplets.iter())
            .map(|(x, p, y)| format!(":n{x} :{} :n{y}", PREDICATS[*p]))
            .collect();
        let db = base(&texte.join(" . "));
        let du_graphe: BTreeSet<usize> = triplets.iter().flat_map(|(x, _, y)| [*x, *y]).collect();
        let marques: BTreeSet<usize> = (triplets.iter())
            .filter(|(_, p, y)| (*p, *y) == (2, 6))
            .map(|(x, _, _)| *x)
            .collect();

        for _ in 0..40 {
            let (chemin, relie) = hasard.chemin(&triplets, 3);
            // Un chemin dont la dernière opération est une répétition ne rend rien deux fois.
            let sans_doublon = chemin.ends_with(['?', '*', '+']);
            suivis += u32::from(sans_doublon);
            let verifier = |motif: &str, colonnes: &str, attendu: Vec<String>| {
                let requete = format!("SELECT {colonnes} WHERE {{ {motif} }}");
                let mut rendu = jouer(&db, &requete);
                if !sans_doublon {
                    rendu.dedup();
                }
                assert_eq!(rendu, attendu, "{requete} sur {}", texte.join(" . "));
            };
            let couples = |x_convient: &dyn Fn(usize) -> bool,
                           y_convient: &dyn Fn(usize) -> bool| {
                let mut couples: Vec<String> = (du_graphe.iter())
                    .flat_map(|x| du_graphe.iter().map(move |y| (*x, *y)))
                    .filter(|(x, y)| x_convient(*x) && y_convient(*y) && relie[*x][*y])
                    .map(|(x, y)| format!("n{x} n{y}"))
                    .collect();
                couples.sort();
                couples
            };
            let tous = |_: usize| true;
            let marque = |x: usize| marques.contains(&x);
            // Aucun bout connu ; un bout, ou les deux, donnés par une autre partie de la requête.
            verifier(&format!("?x {chemin} ?y"), "?x ?y", couples(&tous, &tous));
            verifier(
                &format!("?x :r :n6 . ?x {chemin} ?y"),
                "?x ?y",
                couples(&marque, &tous),
            );
            verifier(
                &format!("?x {chemin} ?y . ?y :r :n6"),
                "?x ?y",
                couples(&tous, &marque),
            );
            verifier(
                &format!("?x :r :n6 . ?x {chemin} ?y . ?y :r :n6"),
                "?x ?y",
                couples(&marque, &marque),
            );
            // Un bout écrit dans la requête, puis les deux.
            let mut noeud = || *du_graphe.iter().nth(hasard.tirer(du_graphe.len())).unwrap();
            let (x, y) = (noeud(), noeud());
            let atteints = |garde: &dyn Fn(usize) -> bool| {
                (0..NOEUDS)
                    .filter(|n| garde(*n))
                    .map(|n| format!("n{n}"))
                    .collect()
            };
            verifier(
                &format!(":n{x} {chemin} ?y"),
                "?y",
                atteints(&|y| relie[x][y]),
            );
            verifier(
                &format!("?x {chemin} :n{y}"),
                "?x",
                atteints(&|x| relie[x][y]),
            );
            verifier(
                &format!("?z :r :n6 . :n{x} {chemin} :n{y}"),
                "?z",
                if relie[x][y] {
                    atteints(&marque)
                } else {
                    Vec::new()
                },
            );
            verifier(
                &format!("?x {chemin} ?x"),
                "?x",
                atteints(&|x| du_graphe.contains(&x) && relie[x][x]),
            );
        }
    }
    assert!(suivis > 100, "{suivis}");
}
