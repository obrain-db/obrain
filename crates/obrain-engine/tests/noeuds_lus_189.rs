//! Une requête ne lit que les nœuds et les relations que sa ligne, son étiquette ou un index
//! désignent (obrain#189).
//!
//! Aucune durée : on compte les nœuds balayés, les relations lues, ou les fois où un sous-plan est
//! rejoué. Le réglage et ce dernier compteur sont ceux du processus : un verrou sérialise les
//! tests.
#![cfg(feature = "cypher")]

use std::sync::{Mutex, MutexGuard};

use obrain_common::types::{NodeId, Value};
use obrain_core::execution::operators::{
    lectures_d_etiquettes, noeuds_balayes, relations_lues, travail_des_apply_optionnels,
};
use obrain_engine::ObrainDB;

static REGLAGE: Mutex<()> = Mutex::new(());

/// Le verrou, qui rend le réglage à la fin du test, même s'il échoue.
struct Seul(#[allow(dead_code)] MutexGuard<'static, ()>);

impl Drop for Seul {
    fn drop(&mut self) {
        regler(None);
    }
}

fn seul() -> Seul {
    Seul(REGLAGE.lock().unwrap_or_else(|e| e.into_inner()))
}

/// `OBRAIN_DEPART` et `OBRAIN_OPTIONAL_CORRELE` : `0` joue une sous-requête une fois pour toutes
/// les lignes, `1` la rejoue pour chacune ; sans réglage, le planificateur choisit.
#[allow(unsafe_code)]
fn regler(valeur: Option<&str>) {
    for nom in ["OBRAIN_DEPART", "OBRAIN_OPTIONAL_CORRELE"] {
        // SAFETY : écrit sous `REGLAGE`, que tient chaque test de ce binaire.
        unsafe {
            match valeur {
                Some(valeur) => std::env::set_var(nom, valeur),
                None => std::env::remove_var(nom),
            }
        }
    }
}

const REGLAGES: [Option<&str>; 3] = [Some("0"), Some("1"), None];

type Lignes = Vec<Vec<Option<i64>>>;

fn jouer(db: &ObrainDB, requete: &str) -> Lignes {
    let rendu = db.session().execute_cypher(requete);
    let rendues = rendu.unwrap_or_else(|e| panic!("{requete}\n{e}")).rows;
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

/// Les lignes, et combien de nœuds un scan a donnés pour les trouver.
fn lire(db: &ObrainDB, requete: &str) -> (Lignes, u64) {
    let avant = noeuds_balayes();
    let lignes = jouer(db, requete);
    (lignes, noeuds_balayes() - avant)
}

fn noeud(db: &ObrainDB, label: &str, id: i64) -> NodeId {
    (db.session()).create_node_with_props(&[label], [("id", Value::Int64(id))])
}

/// Trois conversations, les deux dernières venues de la première, parmi deux mille messages dont
/// deux la citent.
fn conversations() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let messages: Vec<_> = (0..2000).map(|id| noeud(&db, "Message", id)).collect();
    let chats: Vec<_> = (0..3).map(|id| noeud(&db, "Chat", id)).collect();
    let s = db.session();
    for (de, vers, genre) in [
        (chats[1], chats[0], "VIENT_DE"),
        (chats[2], chats[0], "VIENT_DE"),
        (messages[7], chats[0], "CITE"),
        (messages[8], chats[0], "CITE"),
    ] {
        s.create_edge(de, vers, genre);
    }
    db
}

/// La sous-requête ne redit pas l'étiquette de `c` : elle lisait chaque nœud du graphe.
#[test]
fn une_sous_requete_lit_ce_que_l_etiquette_de_la_ligne_permet() {
    let _seul = seul();
    let db = conversations();
    let sans_origine = "NOT EXISTS { (c)-[:VIENT_DE]->() } RETURN c.id";
    let origines = "OPTIONAL MATCH (c)-[:VIENT_DE]->(o) RETURN c.id, o.id";
    let (seule, toutes) = (vec![vec![0]], vec![vec![0, -1], vec![1, 0], vec![2, 0]]);
    for (requete, attendues) in [
        (format!("MATCH (c:Chat) WHERE {sans_origine}"), &seule),
        (format!("MATCH (c) WHERE c:Chat AND {sans_origine}"), &seule),
        (format!("MATCH (c:Chat) {origines}"), &toutes),
        (
            "MATCH (c:Chat) RETURN c.id, COUNT { (c)-[:VIENT_DE]->() }".into(),
            &vec![vec![0, 0], vec![1, 1], vec![2, 1]],
        ),
        (
            "MATCH (c:Chat) WHERE COUNT { (c)-[:VIENT_DE]->() } < 1 RETURN c.id".into(),
            &seule,
        ),
        // À travers ce qui garde les lignes.
        (
            format!("MATCH (d:Chat) WITH d AS c WHERE {sans_origine}"),
            &seule,
        ),
        (
            format!("MATCH (c:Chat) WITH DISTINCT c WHERE {sans_origine}"),
            &seule,
        ),
        (
            format!("MATCH (c:Chat) WITH c ORDER BY c.id SKIP 1 LIMIT 1 {origines}"),
            &vec![vec![1, 0]],
        ),
        (
            format!("MATCH (c:Chat) WITH c, count(*) AS n WHERE {sans_origine}"),
            &seule,
        ),
        (
            format!("MATCH (c:Chat) UNWIND [1] AS u WITH c, u WHERE {sans_origine}"),
            &seule,
        ),
        // Un nœud qu'un saut, un autre motif ou un `OPTIONAL MATCH` apporte.
        (
            format!("MATCH (d:Chat {{id: 1}})-[:VIENT_DE]->(c:Chat) WITH c WHERE {sans_origine}"),
            &seule,
        ),
        (
            format!("MATCH (d:Chat {{id: 1}}), (c:Chat) WITH c WHERE {sans_origine}"),
            &seule,
        ),
        (
            format!(
                "MATCH (d:Chat {{id: 1}}) OPTIONAL MATCH (d)-[:VIENT_DE]->(c:Chat) \
                 WITH c WHERE {sans_origine}"
            ),
            &seule,
        ),
    ] {
        let attendues: Lignes = (attendues.iter())
            .map(|ligne| ligne.iter().map(|v| (*v >= 0).then_some(*v)).collect())
            .collect();
        for reglage in REGLAGES {
            regler(reglage);
            let (lignes, lus) = lire(&db, &requete);
            assert_eq!(lignes, attendues, "{reglage:?}\n{requete}");
            assert!(lus <= 12, "{lus} nœuds lus\n{reglage:?}\n{requete}");
        }
    }
}

/// L'étiquette n'est pas sûre : elle ne borne rien, et la ligne garde ce qu'elle trouvait.
#[test]
fn une_etiquette_incertaine_ne_retire_aucune_ligne() {
    let _seul = seul();
    for reglage in REGLAGES {
        regler(reglage);
        let db = ObrainDB::new_in_memory();
        let [a, b, c, d] =
            [("A", 1), ("B", 2), ("C", 3), ("D", 4)].map(|(label, id)| noeud(&db, label, id));
        for (de, vers, genre) in [(a, b, "R"), (c, d, "S"), (a, d, "S")] {
            db.session().create_edge(de, vers, genre);
        }
        let suites = vec![
            vec![Some(1), Some(4)],
            vec![Some(2), None],
            vec![Some(3), Some(4)],
            vec![Some(4), None],
        ];
        for (requete, attendues) in [
            // `C` n'est pas `A`, et reste dans la ligne.
            (
                "MATCH (n) OPTIONAL MATCH (n:A)-[:R]->(m) \
                 OPTIONAL MATCH (n)-[:S]->(x) RETURN n.id, x.id",
                &suites,
            ),
            (
                "MATCH (n) OPTIONAL MATCH (m)<-[:R]-(n:A) \
                 WITH n, m WHERE NOT EXISTS { (n)-[:S]->() } RETURN n.id",
                &vec![vec![Some(2)], vec![Some(4)]],
            ),
            // Écrit en dernier : la requête d'après ne trouve plus `A`.
            (
                "MATCH (a:A) REMOVE a:A WITH a OPTIONAL MATCH (a)-[:S]->(x) RETURN a.id, x.id",
                &vec![vec![Some(1), Some(4)]],
            ),
        ] {
            assert_eq!(&jouer(&db, requete), attendues, "{reglage:?}\n{requete}");
        }
    }
}

/// Deux mille fichiers et trois compétences ont le même projet : l'index les désigne tous.
#[test]
fn un_index_ne_sert_que_s_il_designe_moins_que_l_etiquette() {
    let _seul = seul();
    let db = ObrainDB::new_in_memory();
    let s = db.session();
    for i in 0..2000_i64 {
        let etat = ["fait", "ouvert"][usize::from(i % 2 == 0)];
        let proprietes = [
            ("id", Value::Int64(i)),
            ("projet", Value::Int64(1)),
            ("etat", Value::String(etat.into())),
        ];
        let label = if i < 3 { "Skill" } else { "File" };
        s.create_node_with_props(&[label], proprietes);
    }
    for propriete in ["id", "projet", "etat"] {
        db.create_property_index(propriete);
    }
    for (motif, attendu, acces) in [
        ("(k:Skill {projet: 1})", 3, "[label-first]"),
        (
            "(k:Skill) WHERE k.projet = 1 AND k.etat = 'ouvert'",
            2,
            "[label-first]",
        ),
        ("(k:Skill) WHERE k.etat IN ['ouvert', 'fait']", 3, ""),
        ("(k) WHERE k.projet = 1 AND k:Skill", 3, "[label-first]"),
        // La plus sélective des deux égalités compte.
        ("(k:Skill {projet: 1, id: 2})", 1, "[index: id]"),
        ("(k:Skill) WHERE k.id IN [1, 2]", 2, ""),
        // Aucune étiquette à lire à la place.
        ("(k {projet: 1})", 2000, "[index: projet]"),
        ("(k:File {projet: 1})", 1997, "[label-first]"),
    ] {
        let requete = format!("MATCH {motif} RETURN count(k)");
        assert_eq!(jouer(&db, &requete), [[Some(attendu)]], "{requete}");
        let plan = db.session().execute_cypher(&format!("EXPLAIN {requete}"));
        let plan = format!("{:?}", plan.unwrap().rows);
        assert!(plan.contains(acces), "{requete}\n{plan}");
    }
}

/// `c` a au plus une ligne par conversation : partir d'elle évite de lire les messages.
#[test]
fn une_ligne_sans_condition_se_compte_par_son_etiquette() {
    let _seul = seul();
    let db = conversations();
    let citations = "OPTIONAL MATCH (m:Message)-[:CITE]->(c) RETURN c.id, m.id";
    let citee = [[Some(0), Some(7)], [Some(0), Some(8)]];
    let toutes: Lignes = (citee.iter().map(|ligne| ligne.to_vec()))
        .chain([vec![Some(1), None], vec![Some(2), None]])
        .collect();
    for lignes in [
        "MATCH (c:Chat)",
        "MATCH (c:Chat) WHERE c.id < 9",
        "MATCH (c:Chat) WITH DISTINCT c",
        "MATCH (c:Chat) WITH c ORDER BY c.id SKIP 0 LIMIT 9",
        "MATCH (c:Chat) WITH c, count(*) AS n",
        "MATCH (c:Chat) MATCH (c)",
    ] {
        let requete = format!("{lignes} {citations}");
        let (obtenues, lus) = lire(&db, &requete);
        assert_eq!(obtenues, toutes, "{requete}");
        assert!(lus <= 6, "{lus} nœuds lus\n{requete}");
    }
}

/// Dix messages citent la même conversation : ce qui part d'elle ne se joue qu'une fois.
#[test]
fn un_sous_plan_ne_se_rejoue_pas_pour_la_meme_valeur() {
    let _seul = seul();
    let db = ObrainDB::new_in_memory();
    let [c, d] = [1, 2].map(|id| noeud(&db, "Chat", id));
    let s = db.session();
    for id in 0..10 {
        s.create_edge(noeud(&db, "Message", id), c, "CITE");
        s.create_edge(noeud(&db, "Auteur", id), c, "SUIT");
    }
    s.create_edge(d, c, "VIENT_DE");
    regler(Some("1"));
    let messages = "MATCH (c:Chat {id: 1})<-[:CITE]-(m:Message)";
    for (suite, attendu, rejeux) in [
        ("OPTIONAL MATCH (c)<-[:SUIT]-(a) RETURN count(a)", 100, 1),
        ("OPTIONAL MATCH (c)-[:ABSENT]->(a) RETURN count(*)", 10, 1),
        // Le message change à chaque ligne.
        ("OPTIONAL MATCH (m)-[:CITE]->(a) RETURN count(a)", 10, 10),
    ] {
        let avant = travail_des_apply_optionnels().0;
        let requete = format!("{messages} {suite}");
        assert_eq!(jouer(&db, &requete), [[Some(attendu)]], "{requete}");
        let joues = travail_des_apply_optionnels().0 - avant;
        assert_eq!(joues, rejeux, "{requete}");
    }
    // Un tirage et une écriture se refont à chaque ligne.
    for (requete, attendu) in [
        (
            format!("{messages} CALL {{ WITH c RETURN rand() AS r }} RETURN count(DISTINCT r)"),
            10,
        ),
        (
            format!(
                "{messages} CALL {{ WITH c CREATE (c)-[:A]->(n:Note) RETURN 1 AS n }} RETURN count(n)"
            ),
            10,
        ),
        ("MATCH (n:Note) RETURN count(n)".into(), 10),
    ] {
        assert_eq!(jouer(&db, &requete), [[Some(attendu)]], "{requete}");
    }
}

/// Un projet est relié à mille fichiers, et une personne les connaît tous. Un motif qui les
/// rejoint les lisait en entier à chaque ligne.
#[test]
fn rejoindre_un_noeud_relie_a_tout_ne_le_relit_pas_a_chaque_ligne() {
    let _seul = seul();
    let db = ObrainDB::new_in_memory();
    let s = db.session();
    let (projet, personne) = (noeud(&db, "Projet", 5000), noeud(&db, "Personne", 6000));
    let fichiers: Vec<_> = (0..1000).map(|id| noeud(&db, "Fichier", id)).collect();
    for fichier in &fichiers {
        s.create_edge(projet, *fichier, "CONTIENT");
        s.create_edge(personne, *fichier, "CONNAIT");
    }
    for deux in fichiers[..40].chunks(2) {
        s.create_edge(deux[0], deux[1], "VOISIN");
    }
    let taches: Vec<_> = (0..20).map(|id| noeud(&db, "Tache", 7000 + id)).collect();
    for (rang, quatre) in taches.chunks(4).enumerate() {
        let plan = noeud(&db, "Plan", 8000 + rang as i64);
        s.create_edge(projet, plan, "A_PLAN");
        for tache in quatre {
            s.create_edge(plan, *tache, "A_TACHE");
        }
    }
    for deux in taches.windows(2) {
        s.create_edge(deux[0], deux[1], "DEPEND");
    }
    db.create_property_index("id");
    for (requete, attendu, au_plus) in [
        // Les deux bouts sont dans la ligne.
        (
            "MATCH (p:Projet {id: 5000}), (f:Fichier) WHERE f.id IN [1, 2, 3] \
             MATCH (p)-[:CONTIENT]->(f) RETURN count(*)",
            3,
            20,
        ),
        // La seconde branche rejoint une tâche de la première : elle part d'elle.
        (
            "MATCH (p:Projet {id: 5000})-[:A_PLAN]->(:Plan)-[:A_TACHE]->(t)-[:DEPEND]->(d) \
             MATCH (p)-[:A_PLAN]->(:Plan)-[:A_TACHE]->(d) RETURN count(*)",
            19,
            1_400,
        ),
        // Deux fichiers de la ligne, reliés par qui les connaît tous.
        (
            "MATCH (a:Fichier)-[:VOISIN]->(b:Fichier) WITH DISTINCT a, b \
             OPTIONAL MATCH (q:Personne {id: 6000})-[:CONNAIT]->(a), (q)-[:CONNAIT]->(b) \
             RETURN count(q)",
            20,
            1_400,
        ),
    ] {
        let avant = relations_lues();
        assert_eq!(jouer(&db, requete), [[Some(attendu)]], "{requete}");
        let lues = relations_lues() - avant;
        assert!(lues <= au_plus, "{lues} relations lues\n{requete}");
    }
}

/// Le nom d'une fonction se lit sans égard à la casse, sans être recopié en mémoire à chaque
/// ligne : celui du test d'étiquette, un nom court, un nom long.
#[test]
fn le_nom_d_une_fonction_se_lit_sans_egard_a_la_casse() {
    let _seul = seul();
    let db = ObrainDB::new_in_memory();
    (db.session())
        .execute_cypher("CREATE (:A {id: 1, t: 'x'}), (:B {id: 2, t: 'y'}), (:C {id: 3, t: 'z'})")
        .unwrap();
    for (requete, attendu) in [
        ("MATCH (n) WHERE n:A OR n:B RETURN count(n)", 2),
        ("MATCH (n) WHERE NOT (n:A OR n:B) RETURN count(n)", 1),
        (
            "MATCH (n) WHERE toUpper(n.t) = 'X' OR TOUPPER(n.t) = 'Y' RETURN count(n)",
            2,
        ),
        (
            "MATCH (n) WHERE ToUpper(n.t) = 'Z' AND size(n.t) = 1 RETURN count(n)",
            1,
        ),
    ] {
        assert_eq!(jouer(&db, requete), [[Some(attendu)]], "{requete}");
    }
    // Une fonction inconnue est nommée, quelle que soit la forme de son nom.
    let long = "UneFonctionDontLeNomDepasseDeLoinCeQueGardeLeTamponDeLecture";
    for nom in ["Inconnue", long] {
        let requete = format!("MATCH (n:A) WHERE {nom}(n.t) = 1 RETURN count(n)");
        let refus = db
            .session()
            .execute_cypher(&requete)
            .unwrap_err()
            .to_string();
        assert!(refus.contains(&nom.to_lowercase()), "{requete}\n{refus}");
    }
}

/// Un nœud cherché par une valeur de la ligne se cherche à chaque ligne. La première requête
/// d'un processus relisait l'étiquette pour chacune ; elle ne la lit qu'une fois, et la suivante
/// bâtit l'index.
#[test]
fn une_liste_deroulee_ne_relit_pas_l_etiquette_a_chaque_ligne() {
    let _seul = seul();
    let db = ObrainDB::new_in_memory();
    let creer = "UNWIND range(1, 300) AS i CREATE (:K {cle: i, autre: i, tiers: i, rang: i})";
    db.session().execute_cypher(creer).unwrap();
    // Une étiquette qui fait toute la base s'indexerait aussitôt : c'est la même lecture.
    let autres = "UNWIND range(1, 100) AS i CREATE (:Autre {id: i})";
    db.session().execute_cypher(autres).unwrap();
    for (propriete, requete, attendu) in [
        (
            "cle",
            "UNWIND range(1, 100) AS i MATCH (k:K {cle: i}) RETURN count(k)",
            100,
        ),
        (
            "autre",
            "UNWIND [7, 8, 9000] AS i MATCH (k:K {autre: i}) RETURN count(k)",
            2,
        ),
        (
            "tiers",
            "UNWIND [7, 8] AS i WITH i MATCH (k:K {tiers: i}) RETURN count(k)",
            2,
        ),
        (
            "rang",
            "UNWIND [7] AS i MATCH (k:K {rang: i}) RETURN count(k)",
            1,
        ),
    ] {
        let avant = noeuds_balayes();
        assert_eq!(jouer(&db, requete), [[Some(attendu)]], "{requete}");
        assert_eq!(noeuds_balayes() - avant, 300, "{requete}");
        assert!(!db.has_property_index(propriete), "{propriete}");
        let avant = noeuds_balayes();
        assert_eq!(jouer(&db, requete), [[Some(attendu)]], "{requete}");
        assert_eq!(noeuds_balayes() - avant, 0, "{requete}");
        assert!(db.has_property_index(propriete), "{requete}");
    }
}

/// `n:A OR n:B OR n:C` pose une question d'étiquettes par ligne, pas une par étiquette, et
/// rend les mêmes lignes : seule, sous un `NOT`, à côté d'un autre test, avec une étiquette
/// que la base ne connaît pas, dans un `RETURN`, sur une variable restée NULL.
#[test]
fn une_disjonction_d_etiquettes_pose_une_question_par_ligne() {
    let _seul = seul();
    let db = ObrainDB::new_in_memory();
    // Une source reliée à 40 nœuds : 10 :A, 10 :B dont 5 aussi :C, 10 :C, 10 :D.
    (db.session())
        .execute_cypher(
            "CREATE (s:Source {id: 0}) WITH s UNWIND range(1, 40) AS i \
             CREATE (s)-[:R]->(n:Cible {id: i}) \
             FOREACH (_ IN CASE WHEN i <= 10 THEN [1] ELSE [] END | SET n:A) \
             FOREACH (_ IN CASE WHEN i > 10 AND i <= 20 THEN [1] ELSE [] END | SET n:B) \
             FOREACH (_ IN CASE WHEN i > 15 AND i <= 30 THEN [1] ELSE [] END | SET n:C) \
             FOREACH (_ IN CASE WHEN i > 30 THEN [1] ELSE [] END | SET n:D)",
        )
        .unwrap();
    let motif = "MATCH (:Source)-[:R]->(n)";
    for (condition, attendu) in [
        ("n:A OR n:B OR n:C", 30),
        ("n:A OR n:B", 20),
        ("NOT (n:A OR n:B)", 20),
        ("(n:A OR n:D) AND n.id <> 1", 19),
        ("n:A OR n:D OR n.id = 25", 21),
        ("n:A OR n:Inconnue", 10),
        ("n:Inconnue OR n:AutreInconnue", 0),
        ("n:B AND (n:C OR n:D)", 5),
        ("(n:A OR n:B) XOR (n:B OR n:C)", 20),
    ] {
        let requete = format!("{motif} WHERE {condition} RETURN count(n)");
        assert_eq!(jouer(&db, &requete), [[Some(attendu)]], "{requete}");
    }
    // Dans un RETURN : vrai, faux, et NULL sur une variable qu'un OPTIONAL MATCH n'a pas liée.
    assert_eq!(
        jouer(
            &db,
            &format!("{motif} RETURN sum(CASE WHEN n:B OR n:C THEN 1 ELSE 0 END)")
        ),
        [[Some(20)]]
    );
    assert_eq!(
        jouer(
            &db,
            "MATCH (s:Source) OPTIONAL MATCH (s)-[:ABSENTE]->(x) \
             RETURN CASE WHEN (x:A OR x:B) IS NULL THEN 1 ELSE 0 END"
        ),
        [[Some(1)]]
    );

    // Une question par ligne. Les 40 voisins passent le filtre un par un.
    let questions = |condition: &str| {
        let requete = format!("{motif} WHERE {condition} RETURN count(n)");
        let avant = lectures_d_etiquettes();
        jouer(&db, &requete);
        lectures_d_etiquettes() - avant
    };
    // Étiquette par étiquette (`OBRAIN_ETIQUETTES_GROUPEES=0`), ces trois formes en posent
    // 120, 80 et 80.
    for condition in [
        "n:A OR n:B OR n:C",
        "n:A OR n:B",
        "(n:A OR n:D) AND n.id <> 1",
    ] {
        assert_eq!(questions(condition), 40, "{condition}");
    }
}
