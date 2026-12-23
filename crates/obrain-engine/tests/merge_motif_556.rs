//! `MERGE` joue tout son motif : la direction de la flèche, chaque relation du chemin, et un
//! bout sans variable (obrain#556).
//!
//! `MERGE (a)<-[:R]-(b)` écrivait la relation de `a` vers `b`, et
//! `MERGE (a)-[:R]->(b)-[:S]->(c)` s'arrêtait à la première, sans erreur.
#![cfg(all(feature = "cypher", feature = "gql"))]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const DEUX: [&str; 2] = ["cypher", "gql"];

/// Trois nœuds, et la relation `(b)-[:R {k: 5}]->(a)`.
const DEPART: &[&str] = &[
    "INSERT (:A {id: 'a'}), (:B {id: 'b'}), (:C {id: 'c'})",
    "MATCH (a:A), (b:B) INSERT (b)-[:R {k: 5}]->(a)",
];

/// Les lignes d'une requête, triées, les valeurs séparées d'une virgule.
fn jouer(db: &ObrainDB, langage: &str, requete: &str) -> Result<Vec<String>, String> {
    let rendu = db.session().execute_language(requete, langage, None);
    let mut lignes: Vec<String> = (rendu.map_err(|e| e.to_string())?.rows.iter())
        .map(|ligne| {
            let valeurs = ligne.iter().map(|valeur| match valeur {
                Value::String(texte) => texte.to_string(),
                autre => autre.to_string(),
            });
            valeurs.collect::<Vec<_>>().join(",")
        })
        .collect();
    lignes.sort();
    Ok(lignes)
}

fn depart() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    for ecriture in DEPART {
        jouer(&db, "gql", ecriture).unwrap();
    }
    db
}

/// Le graphe entier : chaque relation, puis chaque nœud.
fn graphe(db: &ObrainDB) -> (Vec<String>, Vec<String>) {
    let relations = "MATCH (x)-[r]->(y) RETURN x.id, type(r), y.id";
    let noeuds = "MATCH (n) RETURN n.id";
    (
        jouer(db, "gql", relations).unwrap(),
        jouer(db, "gql", noeuds).unwrap(),
    )
}

/// Joue chaque écriture deux fois : la seconde ne doit rien ajouter.
fn verifier(ecriture: &str, relations: &[&str], noeuds: &[&str]) {
    for langage in DEUX {
        let db = depart();
        for passage in 1..=2 {
            jouer(&db, langage, ecriture)
                .unwrap_or_else(|e| panic!("{langage} : {ecriture} : {e}"));
            let (lues, presents) = graphe(&db);
            assert_eq!(lues, relations, "{langage}, passage {passage} : {ecriture}");
            assert_eq!(
                presents, noeuds,
                "{langage}, passage {passage} : {ecriture}"
            );
        }
    }
}

const TROIS: &[&str] = &["a", "b", "c"];

#[test]
fn la_fleche_donne_le_sens() {
    let cas: [(&str, &[&str]); 6] = [
        // Déjà là : rien de neuf.
        ("MATCH (a:A), (b:B) MERGE (a)<-[:R]-(b)", &["b,R,a"]),
        ("MATCH (a:A), (b:B) MERGE (b)-[:R]->(a)", &["b,R,a"]),
        // L'autre sens est une autre relation.
        (
            "MATCH (a:A), (b:B) MERGE (a)-[:R]->(b)",
            &["a,R,b", "b,R,a"],
        ),
        (
            "MATCH (a:A), (c:C) MERGE (a)<-[:R]-(c)",
            &["b,R,a", "c,R,a"],
        ),
        // Sans flèche : l'un ou l'autre sens convient, et une création va de gauche à droite.
        ("MATCH (a:A), (b:B) MERGE (a)-[:R]-(b)", &["b,R,a"]),
        ("MATCH (a:A), (c:C) MERGE (c)-[:R]-(a)", &["b,R,a", "c,R,a"]),
    ];
    for (ecriture, relations) in cas {
        verifier(ecriture, relations, TROIS);
    }
}

#[test]
fn chaque_relation_du_chemin_s_ecrit() {
    let cas: [(&str, &[&str], &[&str]); 4] = [
        (
            "MATCH (a:A), (b:B), (c:C) MERGE (a)<-[:R]-(b)-[:S]->(c)",
            &["b,R,a", "b,S,c"],
            TROIS,
        ),
        (
            "MERGE (x:X {id: 'x'})-[:R]->(y:Y {id: 'y'})<-[:S]-(z:Z {id: 'z'})",
            &["b,R,a", "x,R,y", "z,S,y"],
            &["a", "b", "c", "x", "y", "z"],
        ),
        // Le chemin revient à son départ.
        (
            "MATCH (a:A) MERGE (a)-[:S]->(y:Y {id: 'y'})-[:S]->(a)",
            &["a,S,y", "b,R,a", "y,S,a"],
            &["a", "b", "c", "y"],
        ),
        // Deux relations sans variable, de même type, entre les mêmes nœuds : une seule suffit.
        (
            "MATCH (a:A), (b:B) MERGE (a)-[:R]-(b)-[:R]-(a)",
            &["b,R,a"],
            TROIS,
        ),
    ];
    for (ecriture, relations, noeuds) in cas {
        verifier(ecriture, relations, noeuds);
    }
}

#[test]
fn un_bout_sans_variable_se_decrit() {
    let cas: [(&str, &[&str], &[&str]); 3] = [
        (
            "MATCH (a:A) MERGE (a)-[:S]->(:C {id: 'c'})",
            &["a,S,c", "b,R,a"],
            TROIS,
        ),
        (
            "MATCH (a:A) MERGE (:N {id: 'n'})-[:S]->(a)",
            &["b,R,a", "n,S,a"],
            &["a", "b", "c", "n"],
        ),
        ("MERGE (:B)-[:R]->(:A)", &["b,R,a"], TROIS),
    ];
    for (ecriture, relations, noeuds) in cas {
        verifier(ecriture, relations, noeuds);
    }
}

#[test]
fn les_actions_suivent_le_sens() {
    for langage in DEUX {
        for (motif, nouvelle) in [("(a)<-[r:R]-(b)", false), ("(a)<-[r:S]-(b)", true)] {
            let db = depart();
            let ecriture = format!(
                "MATCH (a:A), (b:B) MERGE {motif} ON CREATE SET r.etat = 'créée' ON MATCH SET r.etat = 'vue'"
            );
            jouer(&db, langage, &ecriture).unwrap();
            let lues = jouer(
                &db,
                langage,
                "MATCH (b:B)-[r]->(:A) RETURN type(r), r.k, r.etat",
            );
            let attendues = if nouvelle {
                vec!["R,5,NULL".to_string(), "S,NULL,créée".to_string()]
            } else {
                vec!["R,5,vue".to_string()]
            };
            assert_eq!(lues.unwrap(), attendues, "{langage} : {ecriture}");
        }
    }
}

/// `5` et `5.0` sont égaux pour `MATCH`, et pour le `MERGE` d'un nœud : pour celui d'une
/// relation aussi.
#[test]
fn une_propriete_de_relation_se_compare_comme_dans_match() {
    for valeur in ["5", "5.0"] {
        verifier(
            &format!("MATCH (a:A), (b:B) MERGE (b)-[:R {{k: {valeur}}}]->(a)"),
            &["b,R,a"],
            TROIS,
        );
    }
    verifier(
        "MATCH (a:A), (b:B) MERGE (b)-[:R {k: 6}]->(a)",
        &["b,R,a", "b,R,a"],
        TROIS,
    );
}

#[test]
fn un_motif_que_merge_ne_sait_pas_jouer_est_refuse() {
    for langage in DEUX {
        for (ecriture, message) in [
            // Rien ne dit quel nœud chercher.
            ("MATCH (a:A) MERGE (a)-[:R]->()", "requires a target node"),
            ("MATCH (a:A) MERGE ()-[:R]->(a)", "requires a source node"),
            // Le chemin n'est ni créé ni trouvé d'un bloc.
            (
                "MATCH (a:A), (b:B), (c:C) MERGE (a)-[r:R]->(b)-[:S]->(c) ON CREATE SET r.k = 1",
                "ON CREATE and ON MATCH apply to one relationship",
            ),
            (
                "MATCH (a:A), (b:B), (c:C) MERGE (a)-[r:R]->(b)-[:S]->(c) ON MATCH SET r.k = 1",
                "ON CREATE and ON MATCH apply to one relationship",
            ),
        ] {
            let db = depart();
            let avant = graphe(&db);
            let erreur = jouer(&db, langage, ecriture).expect_err(ecriture);
            assert!(
                erreur.contains(message),
                "{langage} : {ecriture} : {erreur}"
            );
            assert_eq!(graphe(&db), avant, "{langage} : {ecriture}");
        }
    }
}

/// Les refus propres à la grammaire GQL : un chemin répété, et une cible d'une autre base.
#[test]
fn merge_refuse_un_motif_repete_ou_une_cible_mal_placee() {
    for (motif, message) in [
        ("(a)-[]->(b:B)", "requires an edge type"),
        ("((a)-[:R]->(b)){2}", "quantified or union patterns"),
        ("(ref(\"autre\", \"k\"))", "ref("),
        ("(ref(\"autre\", \"k\"))-[:R]->(a)", "ref("),
        ("(a)<-[:R]-(ref(\"autre\", \"k\"))", "ref("),
        ("(a)-[:R]-(ref(\"autre\", \"k\"))", "ref("),
        ("(a)-[r:R]->(ref(\"autre\", \"k\"))", "arete"),
        ("(a)-[:R {k: 1}]->(ref(\"autre\", \"k\"))", "arete"),
        (
            "(a)-[:R]->(ref(\"autre\", \"k\")) ON CREATE SET a.k = 1",
            "arete",
        ),
        ("(a)-[]->(ref(\"autre\", \"k\"))", "exige un type"),
        (
            "(a)-[:R]->(b:B)-[:S]->(ref(\"autre\", \"k\"))",
            "termine un motif",
        ),
        ("(a)-[:R]->(b IN \"autre\":B)", "motif de LECTURE"),
        ("(a IN \"autre\":A)", "motif de LECTURE"),
    ] {
        let db = depart();
        let avant = graphe(&db);
        let ecriture = format!("MATCH (a:A) MERGE {motif}");
        let erreur = jouer(&db, "gql", &ecriture).expect_err(&ecriture);
        assert!(erreur.contains(message), "{ecriture} : {erreur}");
        assert_eq!(graphe(&db), avant, "{ecriture}");
    }
    // Cypher exige aussi un type.
    let sans_type = "MATCH (a:A) MERGE (a)-[]->(b:B)";
    let erreur = jouer(&depart(), "cypher", sans_type).expect_err(sans_type);
    assert!(erreur.contains("requires a relationship type"), "{erreur}");
}
