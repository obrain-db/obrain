//! `OPTIONAL MATCH` dont une variable est déjà liée : le motif part d'elle
//! (obrain-db/obrain#189).
//!
//! Avant : le côté optionnel était planifié SEUL (`NodeScan` du label entier,
//! puis `Expand`) et joint après coup par hachage — le coût du graphe pour une
//! ligne de gauche. Maintenant : un sous-plan corrélé rejoué par ligne de gauche.
//!
//! Trois familles de preuves, aucune ne mesure une durée :
//!
//! 1. **oracle** : sur des graphes aléatoires semés, chaque forme est comparée à
//!    une énumération en force brute écrite ici, indépendante du moteur ;
//! 2. **différentiel** : un corpus plus large rend les mêmes lignes avec le plan
//!    corrélé forcé (`OBRAIN_OPTIONAL_CORRELE=1`), la jointure par hachage (`=0`)
//!    et le choix du planificateur (variable absente), y compris pour les
//!    formes que la réécriture refuse ;
//! 3. **travail** : le côté optionnel rejoue autant de lignes qu'il y en a à
//!    gauche et rend autant de lignes que le voisinage en contient, à deux
//!    tailles de graphe ; et le planificateur garde la jointure par hachage
//!    dans les deux cas où elle est le petit côté.
//!
//! `OBRAIN_OPTIONAL_CORRELE` est lu à chaque planification : un verrou sérialise
//! tous les tests de ce binaire.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher --test optional_match_correle_189
//! ```
#![cfg(feature = "cypher")]

use std::fmt::Write as _;
use std::sync::Mutex;

use obrain_common::types::Value;
use obrain_core::execution::operators::travail_des_apply_optionnels;
use obrain_engine::ObrainDB;

/// Sérialise les tests : le choix du plan est une variable d'environnement et
/// le travail un compteur de processus.
static PLAN: Mutex<()> = Mutex::new(());

/// Le réglage de `OBRAIN_OPTIONAL_CORRELE`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Plan {
    /// `1` : corrélé dès que la forme le permet, sans regarder la taille de la
    /// gauche. C'est ce réglage qui exerce la réécriture sur les petits graphes.
    Correle,
    /// `0` : toujours la jointure externe par hachage.
    Hachage,
    /// Variable absente : le choix du planificateur.
    Auto,
}

const TOUS_LES_PLANS: [Plan; 3] = [Plan::Correle, Plan::Hachage, Plan::Auto];

#[allow(unsafe_code)]
fn regler(plan: Plan) {
    // SAFETY : écrit sous le verrou `PLAN`, que chaque test de ce binaire tient
    // pendant toute sa durée ; aucun autre fil ne lit ni n'écrit
    // l'environnement pendant ce temps.
    unsafe {
        match plan {
            Plan::Correle => std::env::set_var("OBRAIN_OPTIONAL_CORRELE", "1"),
            Plan::Hachage => std::env::set_var("OBRAIN_OPTIONAL_CORRELE", "0"),
            Plan::Auto => std::env::remove_var("OBRAIN_OPTIONAL_CORRELE"),
        }
    }
}

/// Lignes d'une requête, triées : l'ordre de sortie n'est pas un contrat.
fn lignes(db: &ObrainDB, requete: &str) -> Vec<Vec<Value>> {
    let mut r = db
        .session()
        .execute_cypher(requete)
        .unwrap_or_else(|e| panic!("{requete}\n{e}"))
        .rows;
    r.sort_by_key(|l| format!("{l:?}"));
    r
}

fn triees(mut attendu: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    attendu.sort_by_key(|l| format!("{l:?}"));
    attendu
}

fn i(v: i64) -> Value {
    Value::Int64(v)
}

// ── Graphe aléatoire semé, et son double en mémoire pour l'oracle ──────────

struct Arete {
    de: i64,
    vers: i64,
    genre: char,
    w: i64,
}

struct Graphe {
    /// `true` : label `A` ; `false` : label `B`. L'indice est la propriété `id`.
    est_a: Vec<bool>,
    aretes: Vec<Arete>,
}

struct Alea(u64);

impl Alea {
    fn suivant(&mut self, borne: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % borne
    }
}

impl Graphe {
    /// Sans boucle (`de != vers`), avec arêtes parallèles : une arête par
    /// correspondance, donc les multiplicités comptent.
    fn aleatoire(graine: u64) -> Self {
        let mut alea = Alea(graine.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let n = 6 + alea.suivant(9) as i64;
        let est_a = (0..n).map(|_| alea.suivant(2) == 0).collect();
        let m = n + alea.suivant(2 * n as u64) as i64;
        let aretes = (0..m)
            .map(|_| {
                let de = alea.suivant(n as u64) as i64;
                let vers = (de + 1 + alea.suivant(n as u64 - 1) as i64) % n;
                Arete {
                    de,
                    vers,
                    genre: if alea.suivant(5) < 3 { 'R' } else { 'S' },
                    w: alea.suivant(10) as i64,
                }
            })
            .collect();
        Self { est_a, aretes }
    }

    fn base(&self) -> ObrainDB {
        let mut creation = String::from("CREATE ");
        for (id, est_a) in self.est_a.iter().enumerate() {
            let label = if *est_a { "A" } else { "B" };
            let _ = write!(creation, "(n{id}:{label} {{id: {id}}}), ");
        }
        for a in &self.aretes {
            let _ = write!(
                creation,
                "(n{})-[:{} {{w: {}}}]->(n{}), ",
                a.de, a.genre, a.w, a.vers
            );
        }
        creation.truncate(creation.len() - 2);
        let db = ObrainDB::new_in_memory();
        db.session().execute_cypher(&creation).unwrap();
        db
    }

    fn noeuds(&self, label: Option<bool>) -> impl Iterator<Item = i64> + '_ {
        self.est_a
            .iter()
            .enumerate()
            .filter(move |(_, est_a)| label.is_none_or(|l| **est_a == l))
            .map(|(id, _)| id as i64)
    }

    fn sortantes(&self, de: i64, genre: char) -> impl Iterator<Item = &Arete> + '_ {
        self.aretes
            .iter()
            .filter(move |a| a.de == de && a.genre == genre)
    }

    fn entrantes(&self, vers: i64, genre: char) -> impl Iterator<Item = &Arete> + '_ {
        self.aretes
            .iter()
            .filter(move |a| a.vers == vers && a.genre == genre)
    }

    fn a_le_label_a(&self, id: i64) -> bool {
        self.est_a[id as usize]
    }
}

/// Une ligne de gauche et ses correspondances : sans correspondance, une ligne
/// complétée de `largeur` NULL — la définition d'`OPTIONAL MATCH`.
fn optionnel(
    attendu: &mut Vec<Vec<Value>>,
    gauche: &[Value],
    correspondances: Vec<Vec<Value>>,
    largeur: usize,
) {
    if correspondances.is_empty() {
        let mut ligne = gauche.to_vec();
        ligne.extend(std::iter::repeat_n(Value::Null, largeur));
        attendu.push(ligne);
    }
    for c in correspondances {
        let mut ligne = gauche.to_vec();
        ligne.extend(c);
        attendu.push(ligne);
    }
}

/// Chaque forme : la requête, et son énumération en force brute.
type Oracle = fn(&Graphe) -> Vec<Vec<Value>>;

const FORMES_AVEC_ORACLE: &[(&str, &str, Oracle)] = &[
    (
        "départ lié, expression sur l'arête optionnelle",
        "MATCH (a:A) OPTIONAL MATCH (a)-[r:R]->(b:B) RETURN a.id, b.id, r.w * 2",
        |g| {
            let mut attendu = Vec::new();
            for a in g.noeuds(Some(true)) {
                let c = g
                    .sortantes(a, 'R')
                    .filter(|e| !g.a_le_label_a(e.vers))
                    .map(|e| vec![i(e.vers), i(e.w * 2)])
                    .collect();
                optionnel(&mut attendu, &[i(a)], c, 2);
            }
            attendu
        },
    ),
    (
        "arrivée liée : le saut est retourné",
        "MATCH (b:B) OPTIONAL MATCH (a:A)-[r:R]->(b) RETURN b.id, a.id, r.w + 1",
        |g| {
            let mut attendu = Vec::new();
            for b in g.noeuds(Some(false)) {
                let c = g
                    .entrantes(b, 'R')
                    .filter(|e| g.a_le_label_a(e.de))
                    .map(|e| vec![i(e.de), i(e.w + 1)])
                    .collect();
                optionnel(&mut attendu, &[i(b)], c, 2);
            }
            attendu
        },
    ),
    (
        "deux extrémités liées",
        "MATCH (a:A), (b:B) OPTIONAL MATCH (a)-[r:R]->(b) RETURN a.id, b.id, r.w",
        |g| {
            let mut attendu = Vec::new();
            for a in g.noeuds(Some(true)) {
                for b in g.noeuds(Some(false)) {
                    let c = g
                        .sortantes(a, 'R')
                        .filter(|e| e.vers == b)
                        .map(|e| vec![i(e.w)])
                        .collect();
                    optionnel(&mut attendu, &[i(a), i(b)], c, 1);
                }
            }
            attendu
        },
    ),
    (
        "deux sauts depuis le départ lié",
        "MATCH (a:A) OPTIONAL MATCH (a)-[:R]->(m)-[:S]->(c) RETURN a.id, m.id, c.id",
        |g| {
            let mut attendu = Vec::new();
            for a in g.noeuds(Some(true)) {
                let c = g
                    .sortantes(a, 'R')
                    .flat_map(|e1| {
                        g.sortantes(e1.vers, 'S')
                            .map(move |e2| vec![i(e1.vers), i(e2.vers)])
                    })
                    .collect();
                optionnel(&mut attendu, &[i(a)], c, 2);
            }
            attendu
        },
    ),
    (
        "deux sauts retournés depuis l'arrivée liée",
        "MATCH (c:B) OPTIONAL MATCH (a:A)-[:R]->(m)-[:S]->(c) RETURN c.id, a.id, m.id",
        |g| {
            let mut attendu = Vec::new();
            for c in g.noeuds(Some(false)) {
                let corr = g
                    .entrantes(c, 'S')
                    .flat_map(|e2| {
                        g.entrantes(e2.de, 'R')
                            .filter(|e1| g.a_le_label_a(e1.de))
                            .map(move |e1| vec![i(e1.de), i(e2.de)])
                    })
                    .collect();
                optionnel(&mut attendu, &[i(c)], corr, 2);
            }
            attendu
        },
    ),
    (
        "deux sauts de même type depuis le départ (chaîne rejouée par ligne)",
        "MATCH (a:A) OPTIONAL MATCH (a)-[:R]->(m)-[:R]->(c) RETURN a.id, m.id, c.id",
        |g| {
            let mut attendu = Vec::new();
            for a in g.noeuds(Some(true)) {
                let c = g
                    .sortantes(a, 'R')
                    .flat_map(|e1| {
                        g.sortantes(e1.vers, 'R')
                            .map(move |e2| vec![i(e1.vers), i(e2.vers)])
                    })
                    .collect();
                optionnel(&mut attendu, &[i(a)], c, 2);
            }
            attendu
        },
    ),
    (
        "deux sauts de même type retournés",
        "MATCH (c:B) OPTIONAL MATCH (a)-[:R]->(m)-[:R]->(c) RETURN c.id, a.id, m.id",
        |g| {
            let mut attendu = Vec::new();
            for c in g.noeuds(Some(false)) {
                let corr = g
                    .entrantes(c, 'R')
                    .flat_map(|e2| {
                        g.entrantes(e2.de, 'R')
                            .map(move |e1| vec![i(e1.de), i(e2.de)])
                    })
                    .collect();
                optionnel(&mut attendu, &[i(c)], corr, 2);
            }
            attendu
        },
    ),
    (
        "filtre du motif sur l'arête",
        "MATCH (a:A) OPTIONAL MATCH (a)-[r:R]->(b) WHERE r.w > 4 RETURN a.id, b.id",
        |g| {
            let mut attendu = Vec::new();
            for a in g.noeuds(Some(true)) {
                let c = g
                    .sortantes(a, 'R')
                    .filter(|e| e.w > 4)
                    .map(|e| vec![i(e.vers)])
                    .collect();
                optionnel(&mut attendu, &[i(a)], c, 1);
            }
            attendu
        },
    ),
    (
        "label redéclaré sur la variable liée",
        "MATCH (a) OPTIONAL MATCH (a:A)-[:S]->(b) RETURN a.id, b.id",
        |g| {
            let mut attendu = Vec::new();
            for a in g.noeuds(None) {
                let c = if g.a_le_label_a(a) {
                    g.sortantes(a, 'S').map(|e| vec![i(e.vers)]).collect()
                } else {
                    Vec::new()
                };
                optionnel(&mut attendu, &[i(a)], c, 1);
            }
            attendu
        },
    ),
    (
        "deux OPTIONAL enchaînés : la variable liée peut être NULL",
        "MATCH (a:A) OPTIONAL MATCH (a)-[:R]->(b) OPTIONAL MATCH (b)-[:S]->(c) \
         RETURN a.id, b.id, c.id",
        |g| {
            let mut attendu = Vec::new();
            for a in g.noeuds(Some(true)) {
                let mut premier = Vec::new();
                let c = g.sortantes(a, 'R').map(|e| vec![i(e.vers)]).collect();
                optionnel(&mut premier, &[i(a)], c, 1);
                for ligne in premier {
                    let c = match &ligne[1] {
                        Value::Int64(b) => g.sortantes(*b, 'S').map(|e| vec![i(e.vers)]).collect(),
                        _ => Vec::new(),
                    };
                    optionnel(&mut attendu, &ligne, c, 1);
                }
            }
            attendu
        },
    ),
    (
        "arête EXTERNE lue par une expression après l'OPTIONAL",
        "MATCH (a:A)-[r:R]->(x) OPTIONAL MATCH (y:B)-[:S]->(x) RETURN a.id, x.id, r.w * 3, y.id",
        |g| {
            let mut attendu = Vec::new();
            for a in g.noeuds(Some(true)) {
                for e in g.sortantes(a, 'R') {
                    let c = g
                        .entrantes(e.vers, 'S')
                        .filter(|s| !g.a_le_label_a(s.de))
                        .map(|s| vec![i(s.de)])
                        .collect();
                    optionnel(&mut attendu, &[i(a), i(e.vers), i(e.w * 3)], c, 1);
                }
            }
            attendu
        },
    ),
];

#[test]
fn chaque_forme_egale_son_enumeration_en_force_brute() {
    let _verrou = PLAN.lock().unwrap_or_else(|e| e.into_inner());
    for graine in 1..=40 {
        let graphe = Graphe::aleatoire(graine);
        let db = graphe.base();
        for (nom, requete, oracle) in FORMES_AVEC_ORACLE {
            let attendu = triees(oracle(&graphe));
            for plan in TOUS_LES_PLANS {
                regler(plan);
                assert_eq!(
                    lignes(&db, requete),
                    attendu,
                    "graine {graine}, {nom}, plan {plan:?}\n{requete}"
                );
            }
        }
    }
    regler(Plan::Auto);
}

/// Formes sans oracle écrit ici : le plan corrélé et la jointure par hachage
/// doivent rendre les mêmes lignes — que la réécriture s'applique ou refuse.
const FORMES_DIFFERENTIELLES: &[&str] = &[
    // Longueur variable : gardée depuis le départ, refusée à retourner.
    "MATCH (a:A) OPTIONAL MATCH (a)-[:R*1..2]->(b) RETURN a.id, b.id",
    "MATCH (b:B) OPTIONAL MATCH (a)-[:R*1..2]->(b) RETURN b.id, a.id",
    // Sens libre, et sens libre retourné.
    "MATCH (a:A) OPTIONAL MATCH (a)-[r]-(b) RETURN a.id, b.id, r.w",
    "MATCH (b:B) OPTIONAL MATCH (a:A)-[r:S]-(b) RETURN b.id, a.id, r.w",
    // Variable liée au milieu du motif : refusée.
    "MATCH (m:B) OPTIONAL MATCH (a)-[:R]->(m)-[:S]->(c) RETURN m.id, a.id, c.id",
    // Deux sauts, les deux extrémités liées ; puis le milieu ET l'arrivée liés
    // (le chemin est retourné, le nœud du milieu vérifié au passage).
    "MATCH (a:A), (c:B) OPTIONAL MATCH (a)-[:R]->(m)-[:S]->(c) RETURN a.id, c.id, m.id",
    "MATCH (m)-[:S]->(c:B) OPTIONAL MATCH (a:A)-[:R]->(m)-[:S]->(c) RETURN m.id, c.id, a.id",
    // Chemin nommé.
    "MATCH (a:A) OPTIONAL MATCH p = (a)-[:R]->(b) RETURN a.id, b.id, length(p)",
    // Deux motifs dans la même clause.
    "MATCH (a:A) OPTIONAL MATCH (a)-[:R]->(b), (b)-[:S]->(c) RETURN a.id, b.id, c.id",
    // Propriété en ligne sur le nœud neuf et sur la variable liée.
    "MATCH (a:A) OPTIONAL MATCH (a)-[:R]->(b {id: 2}) RETURN a.id, b.id",
    "MATCH (a:A) OPTIONAL MATCH (a {id: 1})-[:R]->(b) RETURN a.id, b.id",
    // Agrégats au-dessus.
    "MATCH (a:A) OPTIONAL MATCH (a)-[r:R]->(b) RETURN a.id, count(b), sum(r.w)",
    "MATCH (b:B) OPTIONAL MATCH (a:A)-[:R]->(b) RETURN count(*), count(a)",
    // WHERE : prédicat de droite, prédicat sur la variable liée, prédicat croisé,
    // EXISTS qui lit la gauche. La sémantique de ces prédicats ne change pas ici.
    "MATCH (a:A) OPTIONAL MATCH (a)-[r:R]->(b:B) WHERE b.id > 3 RETURN a.id, b.id",
    "MATCH (a:A) OPTIONAL MATCH (a)-[:R]->(b) WHERE a.id > 2 RETURN a.id, b.id",
    "MATCH (a:A), (z:B {id: 1}) OPTIONAL MATCH (a)-[:R]->(b) WHERE b.id > z.id RETURN a.id, b.id",
    "MATCH (a:A) OPTIONAL MATCH (x)-[:R]->(a) WHERE x IS NOT NULL AND EXISTS { MATCH (x)-[:S]->(a) } \
     RETURN a.id, x.id",
    // Trois OPTIONAL enchaînés, dont un retourné.
    "MATCH (a:A) OPTIONAL MATCH (a)-[:R]->(b) OPTIONAL MATCH (c)-[:S]->(b) OPTIONAL MATCH (c)-[:R]->(d) \
     RETURN a.id, b.id, c.id, d.id",
    // Tri, limite, DISTINCT et WITH au-dessus.
    "MATCH (a:A) OPTIONAL MATCH (a)-[:R]->(b) WITH a, b ORDER BY a.id, b.id LIMIT 7 RETURN a.id, b.id",
    "MATCH (a:A) OPTIONAL MATCH (x:B)-[:S]->(a) RETURN DISTINCT x.id",
    // Nœuds entiers et arête entière rendus.
    "MATCH (a:A {id: 0}) OPTIONAL MATCH (a)-[r:R]->(b) RETURN a, r, b",
    "MATCH (a:A) OPTIONAL MATCH (a)-[r:R]->(b) RETURN id(a), type(r), labels(b)",
    // OPTIONAL MATCH en tête : rien n'est lié, la jointure externe reste.
    "OPTIONAL MATCH (a:A)-[:R]->(b:B) RETURN a.id, b.id",
    // Revue #508 : des noms d'utilisateur qui ressemblent aux noms frais
    // (`<variable>__opt<n>`) : nœud, arête, alias de chemin, colonne de gauche.
    "MATCH (a:A {id: 1})-[:S]->(b) OPTIONAL MATCH (a)-[:R]->(b)-[:R]->(b__opt1) RETURN b.id, b__opt1.id",
    "MATCH (a:A)-[:S]->(b) OPTIONAL MATCH (a)-[b__opt1:R]->(b) RETURN a.id, b.id, b__opt1.w",
    "MATCH (a:A)-[:S]->(b) OPTIONAL MATCH b__opt1 = (a)-[:R]->(b) RETURN a.id, b.id, length(b__opt1)",
    "MATCH (a:A)-[:S]->(b), (a)-[:R]->(b__opt1) OPTIONAL MATCH (a)-[:R]->(b) RETURN a.id, b.id, b__opt1.id",
    // MATCH après l'OPTIONAL, sur sa variable.
    "MATCH (a:A) OPTIONAL MATCH (a)-[:R]->(b) MATCH (a)-[:S]->(c) RETURN a.id, b.id, c.id",
];

#[test]
fn le_plan_correle_et_la_jointure_par_hachage_rendent_les_memes_lignes() {
    let _verrou = PLAN.lock().unwrap_or_else(|e| e.into_inner());
    for graine in 101..=112 {
        let graphe = Graphe::aleatoire(graine);
        let db = graphe.base();
        // Une boucle et une arête parallèle de plus : hors de l'oracle, dans le
        // différentiel.
        db.session()
            .execute_cypher(
                "MATCH (n {id: 0}), (m {id: 1}) \
                 CREATE (n)-[:R {w: 11}]->(n), (n)-[:S {w: 12}]->(n), (n)-[:R {w: 13}]->(m)",
            )
            .unwrap();
        for requete in FORMES_DIFFERENTIELLES
            .iter()
            .copied()
            .chain(FORMES_AVEC_ORACLE.iter().map(|(_, q, _)| *q))
        {
            regler(Plan::Hachage);
            let hachage = lignes(&db, requete);
            for plan in [Plan::Correle, Plan::Auto] {
                regler(plan);
                assert_eq!(
                    lignes(&db, requete),
                    hachage,
                    "graine {graine}, plan {plan:?}\n{requete}"
                );
            }
        }
    }
    regler(Plan::Auto);
}

/// Revue #508 : oracle écrit à la main sur un graphe fixe. `b__opt1` est un nom
/// d'utilisateur ; la réécriture ne doit ni le recouvrir ni le retirer de la sortie.
#[test]
fn un_nom_d_utilisateur_en_collision_avec_un_nom_frais_garde_sa_valeur() {
    let _verrou = PLAN.lock().unwrap_or_else(|e| e.into_inner());
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (a:A {id: 1}), (b:B {id: 2}), (c:B {id: 3}), \
             (a)-[:S]->(b), (a)-[:R]->(b), (b)-[:R]->(c)",
        )
        .unwrap();
    let requete = "MATCH (a:A {id: 1})-[:S]->(b) \
                   OPTIONAL MATCH (a)-[:R]->(b)-[:R]->(b__opt1) \
                   RETURN b.id, b__opt1.id";
    // a(1) -S-> b(2) ; a -R-> b -R-> c(3) : une seule correspondance.
    let attendu = triees(vec![vec![i(2), i(3)]]);
    for plan in TOUS_LES_PLANS {
        regler(plan);
        assert_eq!(lignes(&db, requete), attendu, "plan {plan:?}\n{requete}");
    }
    // Preuve causale : forcé, le plan corrélé est bien celui qui s'applique (une
    // ligne de gauche rejouée) ; sans cela le test ne couvrirait que la jointure.
    // Attendu écrit à la main, non exécuté.
    regler(Plan::Correle);
    let (resultat, rejeux) = travail(&db, requete);
    assert_eq!(resultat, attendu);
    assert_eq!(rejeux.0, 1, "corrélé forcé : une ligne de gauche rejouée");
    regler(Plan::Hachage);
    assert_eq!(travail(&db, requete).1, (0, 0), "hachage : aucun rejeu");
    regler(Plan::Auto);
}

// ── Le travail du côté optionnel ───────────────────────────────────────────

/// Projet ⊃ fichiers ⊃ 3 fonctions ; `fn0_0` a 5 appelants fixes, le reste des
/// `CALLS` est un bruit de fond qui croît avec `fichiers`.
fn base_de_code(fichiers: u64) -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let s = db.session();
    let projet = s.create_node_with_props(&["Project"], [("id", Value::String("p1".into()))]);
    let mut fonctions = Vec::new();
    for f in 0..fichiers {
        let fichier =
            s.create_node_with_props(&["File"], [("path", Value::String(format!("f{f}").into()))]);
        s.create_edge(projet, fichier, "CONTAINS");
        for j in 0..3 {
            let fonction = s.create_node_with_props(
                &["Function"],
                [("name", Value::String(format!("fn{f}_{j}").into()))],
            );
            s.create_edge(fichier, fonction, "CONTAINS");
            fonctions.push(fonction);
        }
    }
    let n = fonctions.len();
    for k in 1..=5 {
        s.create_edge(fonctions[(k * 7) % n], fonctions[0], "CALLS");
    }
    for a in 1..n {
        for cible in [(a * 5 + 1) % n, (a * 11 + 3) % n] {
            if cible != a && cible != 0 {
                s.create_edge(fonctions[a], fonctions[cible], "CALLS");
            }
        }
    }
    db
}

/// Résultat et travail `(lignes de gauche rejouées, lignes internes rendues)`
/// d'une exécution.
fn travail(db: &ObrainDB, requete: &str) -> (Vec<Vec<Value>>, (u64, u64)) {
    let avant = travail_des_apply_optionnels();
    let resultat = lignes(db, requete);
    let apres = travail_des_apply_optionnels();
    (resultat, (apres.0 - avant.0, apres.1 - avant.1))
}

const APPELANTS: &str = "MATCH (f:Function {name: 'fn0_0'}) \
     OPTIONAL MATCH (caller:Function)-[:CALLS]->(f) RETURN count(caller)";

#[test]
fn le_cote_optionnel_suit_le_voisinage_pas_la_taille_du_graphe() {
    let _verrou = PLAN.lock().unwrap_or_else(|e| e.into_inner());
    for fichiers in [200, 2_000] {
        let db = base_de_code(fichiers);
        regler(Plan::Auto);
        // Arrivée liée : une ligne de gauche, ses 5 appelants — à 200 comme à
        // 2 000 fichiers (600 et 6 000 fonctions, 1 200 et 12 000 `CALLS`).
        assert_eq!(
            travail(&db, APPELANTS),
            (vec![vec![i(5)]], (1, 5)),
            "{fichiers} fichiers, arrivée liée"
        );
        // Départ lié, écrit dans l'autre sens : même travail.
        assert_eq!(
            travail(
                &db,
                "MATCH (f:Function {name: 'fn0_0'}) \
                 OPTIONAL MATCH (f)<-[:CALLS]-(caller:Function) RETURN count(caller)"
            ),
            (vec![vec![i(5)]], (1, 5)),
            "{fichiers} fichiers, départ lié"
        );
        // Sans correspondance : la ligne de gauche est rejouée, rien n'est rendu,
        // et elle sort complétée de NULL.
        assert_eq!(
            travail(
                &db,
                "MATCH (f:File {path: 'f3'}) \
                 OPTIONAL MATCH (caller:Function)-[:CALLS]->(f) RETURN f.path, caller"
            ),
            (vec![vec![Value::String("f3".into()), Value::Null]], (1, 0)),
            "{fichiers} fichiers, sans correspondance"
        );
        // La forme de `code_33` : le filtre de droite reste dans le sous-plan,
        // l'EXISTS qui lit la gauche reste au-dessus.
        assert_eq!(
            travail(
                &db,
                "MATCH (f:Function {name: 'fn0_0'})<-[:CONTAINS]-(:File)<-[:CONTAINS]-(p:Project {id: 'p1'}) \
                 OPTIONAL MATCH (caller:Function)-[:CALLS]->(f) \
                 WHERE caller IS NOT NULL AND EXISTS { MATCH (caller)<-[:CONTAINS]-(:File)<-[:CONTAINS]-(p) } \
                 RETURN count(caller)"
            ),
            (vec![vec![i(5)]], (1, 5)),
            "{fichiers} fichiers, forme de code_33"
        );
        // Deux chemins, dont le premier part d'un nœud que la ligne n'a pas.
        assert_eq!(
            travail(
                &db,
                "MATCH (f:Function {name: 'fn0_0'}) \
                 OPTIONAL MATCH (x:File)-[:CONTAINS]->(c:Function), (c)-[:CALLS]->(f) \
                 RETURN count(x)"
            ),
            (vec![vec![i(5)]], (1, 5)),
            "{fichiers} fichiers, deux chemins"
        );
        // Le projet est seul de son étiquette, mais relié à tout : le balayer ne
        // coûte rien, en partir coûte tous ses fichiers.
        assert_eq!(
            travail(
                &db,
                "MATCH (m:File {path: 'f1'}) \
                 OPTIONAL MATCH (p:Project)-[:CONTAINS]->(m)-[:CONTAINS]->(g:Function) \
                 RETURN count(g)"
            ),
            (vec![vec![i(3)]], (1, 3)),
            "{fichiers} fichiers, départ écrit relié à tout"
        );
        // Coupée, la réécriture ne laisse aucun rejeu : c'est la jointure par
        // hachage qui répond, avec le même résultat.
        regler(Plan::Hachage);
        assert_eq!(
            travail(&db, APPELANTS),
            (vec![vec![i(5)]], (0, 0)),
            "{fichiers} fichiers, réécriture coupée"
        );
    }
    regler(Plan::Auto);
}

/// Partir de la variable liée n'est pas toujours le petit côté : le
/// planificateur ne prend le plan corrélé que pour une gauche ANCRÉE (partie
/// d'un scan fixé par une égalité), et pas quand le départ du motif a sa
/// propre ancre, d'où il lit moins.
#[test]
fn le_planificateur_garde_la_jointure_quand_elle_est_le_petit_cote() {
    let _verrou = PLAN.lock().unwrap_or_else(|e| e.into_inner());
    let db = base_de_code(200);

    // 1. La gauche est un label entier, sans ancre : 600 lignes à rejouer
    //    contre un seul balayage. Forcé, le plan corrélé rejoue bien les 600 ;
    //    laissé au planificateur, aucun rejeu. Même résultat.
    let tout_le_label =
        "MATCH (n:Function) OPTIONAL MATCH (n)-[:CALLS]->(m:Function) RETURN count(m)";
    regler(Plan::Correle);
    let (force, rejeux_forces) = travail(&db, tout_le_label);
    assert_eq!(
        rejeux_forces.0, 600,
        "forcé : une ligne de gauche par fonction"
    );
    regler(Plan::Auto);
    let (auto, rejeux_auto) = travail(&db, tout_le_label);
    assert_eq!(rejeux_auto, (0, 0), "gauche sans ancre");
    assert_eq!(auto, force);

    // 1 bis. Même chose quand la gauche est une traversée partie d'un label
    //    entier : sa taille est inconnue du planificateur, il garde la jointure.
    let traversee = "MATCH (h:File)-[:CONTAINS]->(g:Function) \
         OPTIONAL MATCH (c:Function)-[:CALLS]->(g) RETURN count(c)";
    regler(Plan::Correle);
    let (force, rejeux_forces) = travail(&db, traversee);
    assert_eq!(
        rejeux_forces.0, 600,
        "forcé : une ligne par fonction contenue"
    );
    regler(Plan::Auto);
    let (auto, rejeux_auto) = travail(&db, traversee);
    assert_eq!(rejeux_auto, (0, 0), "gauche aussi large que le scan évité");
    assert_eq!(auto, force);

    // 2. Le départ du motif a sa propre ancre sélective : la jointure part de
    //    `g` par son nom ; retourner le chemin parcourrait tout le projet. Le
    //    planificateur le sait : `p` contient les 200 fichiers.
    let depart_ancre = "MATCH (p:Project {id: 'p1'}) \
         OPTIONAL MATCH (g:Function {name: 'fn1_1'})<-[:CONTAINS]-(h:File)<-[:CONTAINS]-(p) \
         RETURN count(g)";
    for (plan, rejeux) in [(Plan::Correle, (1, 1)), (Plan::Auto, (0, 0))] {
        regler(plan);
        assert_eq!(
            travail(&db, depart_ancre),
            (vec![vec![i(1)]], rejeux),
            "plan {plan:?}"
        );
    }
    // Sans cette ancre, le même chemin est retourné depuis `p`.
    regler(Plan::Auto);
    let (resultat, rejeux) = travail(
        &db,
        "MATCH (p:Project {id: 'p1'}) \
         OPTIONAL MATCH (g:Function)<-[:CONTAINS]-(h:File)<-[:CONTAINS]-(p) RETURN count(g)",
    );
    assert_eq!(resultat, vec![vec![i(600)]]);
    assert_eq!(rejeux, (1, 600));
}

#[test]
fn une_forme_refusee_garde_la_jointure_par_hachage() {
    let _verrou = PLAN.lock().unwrap_or_else(|e| e.into_inner());
    regler(Plan::Correle);
    let db = base_de_code(50);
    // Un filtre à sous-requête reste à la jointure.
    let (resultat, rejeux) = travail(
        &db,
        "MATCH (m:File {path: 'f1'}) \
         OPTIONAL MATCH (p:Project)-[:CONTAINS]->(m) \
         WHERE p.id = 'p1' OR EXISTS { (p)-[:ABSENT]->() } RETURN count(p)",
    );
    assert_eq!(resultat, vec![vec![i(1)]]);
    assert_eq!(
        rejeux,
        (0, 0),
        "aucun rejeu : la jointure externe est restée"
    );
    // Un chemin nommé part aussi de l'arrivée, seule liée, et se lit depuis son départ.
    let (resultat, rejeux) = travail(
        &db,
        "MATCH (m:File {path: 'f1'}) \
         OPTIONAL MATCH c = (p:Project)-[:CONTAINS]->(m) \
         RETURN length(c), head(nodes(c)).id = p.id, last(nodes(c)).path = m.path",
    );
    let vrai = || Value::Bool(true);
    assert_eq!(resultat, vec![vec![i(1), vrai(), vrai()]]);
    assert_eq!(rejeux, (1, 1));
    // La variable liée peut être au MILIEU du motif : il part d'elle.
    let (resultat, rejeux) = travail(
        &db,
        "MATCH (m:File {path: 'f1'}) \
         OPTIONAL MATCH (p:Project)-[:CONTAINS]->(m)-[:CONTAINS]->(g:Function) RETURN count(g)",
    );
    assert_eq!(resultat, vec![vec![i(3)]]);
    assert_eq!(rejeux, (1, 3));
    // OPTIONAL MATCH en tête de requête : rien n'est lié.
    let (resultat, rejeux) = travail(
        &db,
        "OPTIONAL MATCH (p:Project)-[:CONTAINS]->(m:File {path: 'f1'}) RETURN count(m)",
    );
    assert_eq!(resultat, vec![vec![i(1)]]);
    assert_eq!(rejeux, (0, 0));
    regler(Plan::Auto);
}

/// Sous `PROFILE`, la jointure par hachage reste en place : le profil de `main`
/// attend un opérateur physique par nœud du plan logique, et le sous-plan
/// réécrit n'a pas cette forme. Limite assumée, à lever avec le profil
/// reconstruit par profondeur.
#[test]
fn sous_profile_la_jointure_par_hachage_reste_en_place() {
    let _verrou = PLAN.lock().unwrap_or_else(|e| e.into_inner());
    regler(Plan::Correle);
    let db = base_de_code(50);
    let requete = "MATCH (f:File) OPTIONAL MATCH (p:Project)-[:CONTAINS]->(f) RETURN f.path, p.id";
    // Sans PROFILE : corrélé, une ligne de gauche par fichier.
    let (resultat, rejeux) = travail(&db, requete);
    assert_eq!(resultat.len(), 50);
    assert_eq!(rejeux, (50, 50));
    // Avec PROFILE : un profil, et aucun rejeu.
    let avant = travail_des_apply_optionnels();
    let profil = db
        .session()
        .execute_cypher(&format!("PROFILE {requete}"))
        .unwrap();
    assert_eq!(profil.columns, vec!["profile".to_string()]);
    assert_eq!(travail_des_apply_optionnels(), avant);
    regler(Plan::Auto);
}

/// `OBRAIN_DEBUG_OPTIONNEL=1` imprime le choix et la raison d'un refus ; il ne
/// change ni le plan ni le résultat.
#[test]
#[allow(unsafe_code)]
fn le_mode_bavard_ne_change_ni_le_plan_ni_le_resultat() {
    let _verrou = PLAN.lock().unwrap_or_else(|e| e.into_inner());
    regler(Plan::Auto);
    let db = base_de_code(50);
    let refusee = "MATCH (m:File {path: 'f1'}) OPTIONAL MATCH (p:Project)-[:CONTAINS]->(m) \
         WHERE p.id = 'p1' OR EXISTS { (p)-[:ABSENT]->() } RETURN count(p)";
    let silencieux = (travail(&db, APPELANTS), travail(&db, refusee));
    // SAFETY : écrit sous le verrou `PLAN`, comme `regler`.
    unsafe { std::env::set_var("OBRAIN_DEBUG_OPTIONNEL", "1") };
    let bavard = (travail(&db, APPELANTS), travail(&db, refusee));
    regler(Plan::Hachage);
    let coupe = travail(&db, APPELANTS);
    // SAFETY : idem.
    unsafe { std::env::remove_var("OBRAIN_DEBUG_OPTIONNEL") };
    regler(Plan::Auto);
    assert_eq!(bavard, silencieux);
    assert_eq!(silencieux.0, (vec![vec![i(5)]], (1, 5)));
    assert_eq!(silencieux.1, (vec![vec![i(1)]], (0, 0)));
    assert_eq!(coupe, (vec![vec![i(5)]], (0, 0)));
}

/// Une expression sur une propriété de relation, après un `OPTIONAL MATCH`,
/// rendait NULL avec la jointure par hachage : l'identifiant d'arête y était
/// recopié dans une colonne générique, et lu ensuite comme un identifiant de
/// nœud (la cause d'obrain#184, sur la jointure externe).
#[test]
fn expression_sur_propriete_de_relation_apres_optional_match() {
    let _verrou = PLAN.lock().unwrap_or_else(|e| e.into_inner());
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (a:X {k: 'a'})-[:R {c: 0.85}]->(b:X {k: 'b'}), \
             (a)-[:R {c: 0.5}]->(c:X {k: 'c'}), (a)-[:R {c: 0.2}]->(d:X {k: 'd'}), \
             (b)-[:S {w: 7}]->(:Y {n: 1}), (c)-[:S {w: 8}]->(:Y {n: 2})",
        )
        .unwrap();
    let s = |texte: &str| Value::String(texte.into());
    for plan in TOUS_LES_PLANS {
        regler(plan);
        // Arête liée AVANT l'OPTIONAL.
        assert_eq!(
            lignes(
                &db,
                "MATCH (a:X {k: 'a'})-[r:R]->(x:X) OPTIONAL MATCH (x)-[:S]->(y:Y) \
                 RETURN x.k, r.c * 2, y.n"
            ),
            vec![
                vec![s("b"), Value::Float64(1.7), i(1)],
                vec![s("c"), Value::Float64(1.0), i(2)],
                vec![s("d"), Value::Float64(0.4), Value::Null],
            ],
            "arête externe, plan {plan:?}"
        );
        // Arête liée PAR l'OPTIONAL.
        assert_eq!(
            lignes(
                &db,
                "MATCH (x:X) OPTIONAL MATCH (x)-[s:S]->(y:Y) RETURN x.k, s.w + 1"
            ),
            vec![
                vec![s("a"), Value::Null],
                vec![s("b"), i(8)],
                vec![s("c"), i(9)],
                vec![s("d"), Value::Null],
            ],
            "arête optionnelle, plan {plan:?}"
        );
        // Un filtre sur l'expression ne perd plus de lignes.
        assert_eq!(
            lignes(
                &db,
                "MATCH (a:X {k: 'a'})-[r:R]->(x:X) OPTIONAL MATCH (x)-[:S]->(y:Y) \
                 WITH x, r, y WHERE r.c * 2 > 0.9 RETURN x.k"
            ),
            vec![vec![s("b")], vec![s("c")]],
            "filtre sur l'expression, plan {plan:?}"
        );
    }
    regler(Plan::Auto);
}
