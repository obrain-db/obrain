//! Un index tenu en mémoire suit ce qu'un autre processus écrit, sans rouvrir la base
//! (obrain#708).
//!
//! `index_texte_deux_processus` et `vector_index_deux_processus` gardent la réouverture. Ici,
//! le processus qui cherche reste ouvert pendant que l'autre écrit.

#![cfg(all(
    feature = "text-index",
    feature = "vector-index",
    feature = "hybrid-search",
    feature = "cypher",
    feature = "gql"
))]

use std::path::{Path, PathBuf};
use std::process::Command;

use obrain_common::types::{NodeId, Value};
use obrain_engine::ObrainDB;
use tempfile::tempdir;

const DOSSIER: &str = "OBRAIN_TEST_INDEX_VIVANTS";
const ACTION: &str = "OBRAIN_TEST_INDEX_VIVANTS_ACTION";

fn axe(i: usize) -> Vec<f32> {
    (0..8).map(|j| if i == j { 1.0 } else { 0.0 }).collect()
}

fn vecteur(i: usize) -> String {
    let v: Vec<String> = axe(i).iter().map(|x| format!("{x:.1}")).collect();
    format!("vector([{}])", v.join(", "))
}

fn jouer(db: &ObrainDB, requete: &str) {
    db.session()
        .execute_cypher(requete)
        .unwrap_or_else(|e| panic!("{requete} : {e}"));
}

/// Joue `action` dans un autre processus, qui rejoue le test en cours.
fn ailleurs(dossier: &Path, action: &str) {
    let test = std::thread::current().name().unwrap().to_string();
    let statut = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &test, "--nocapture"])
        .env(DOSSIER, dossier)
        .env(ACTION, action)
        .status()
        .unwrap();
    assert!(statut.success(), "{action}");
}

/// Le rôle de l'autre processus. `true` : c'est lui qui joue ce test.
fn je_suis_l_autre() -> bool {
    let Ok(action) = std::env::var(ACTION) else {
        return false;
    };
    let db = ObrainDB::open_shared_write(PathBuf::from(std::env::var(DOSSIER).unwrap())).unwrap();
    let doc = |k: i64| -> NodeId {
        let trouves = db.find_nodes_by_property("k", &Value::Int64(k));
        assert_eq!(trouves.len(), 1, "k = {k}");
        trouves[0]
    };
    let texte = |t: &str| Value::from(t);
    match action.as_str() {
        "direct: créer" => {
            db.create_node_with_props(
                &["Doc"],
                [
                    ("k", Value::Int64(5)),
                    ("t", texte("mot5")),
                    ("v", Value::Vector(axe(5).into())),
                    ("ou", point(5)),
                ],
            );
        }
        "direct: réécrire" => {
            db.set_node_property(doc(0), "t", texte("change"));
            db.set_node_property(doc(0), "v", Value::Vector(axe(6).into()));
            db.set_node_property(doc(0), "ou", point(6));
        }
        "direct: étiqueter" => assert!(db.add_node_label(doc(9), "Doc")),
        "direct: désétiqueter" => assert!(db.remove_node_label(doc(1), "Doc")),
        "direct: retirer" => {
            for cle in ["t", "v", "ou"] {
                assert!(db.remove_node_property(doc(2), cle));
            }
        }
        "direct: supprimer" => assert!(db.delete_node(doc(3))),
        "annuler" => {
            let mut session = db.session();
            session.begin_transaction().unwrap();
            let v = vecteur(5);
            for requete in [
                &format!("CREATE (:Doc {{k: 5, t: 'mot5', v: {v}, ou: point(5.0, 0.0)}})"),
                "MATCH (d:Doc {k: 0}) SET d.t = 'change'",
                "MATCH (d:Doc {k: 1}) REMOVE d:Doc",
                "MATCH (d:Doc {k: 2}) REMOVE d.v",
                "MATCH (d:Doc {k: 3}) DELETE d",
            ] {
                session.execute_cypher(requete).unwrap();
            }
            session.rollback().unwrap();
        }
        "point de contrôle" => {
            db.substrate_handle().unwrap().checkpoint().unwrap();
        }
        requete => jouer(&db, requete),
    }
    db.close().unwrap();
    true
}

/// À `k` degrés de longitude sur l'équateur.
fn point(k: i64) -> Value {
    Value::List(vec![Value::Float64(k as f64), Value::Float64(0.0)].into())
}

/// Ce que chaque index rend du document `i` : ses `k`, par le texte `terme`, par le vecteur
/// de l'axe `i`, par la position à `i` degrés, puis par les deux premiers depuis une requête.
fn trouves(db: &ObrainDB, terme: &str, i: usize) -> [Vec<i64>; 4] {
    let numeros = |ids: Vec<NodeId>| {
        let mut l: Vec<i64> = ids
            .into_iter()
            .map(|id| match db.store().get_node_property(id, &"k".into()) {
                Some(Value::Int64(k)) => k,
                autre => panic!("{id:?} rendu, k = {autre:?}"),
            })
            .collect();
        l.sort_unstable();
        l
    };
    let texte = db.text_search("Doc", "t", terme, 10).unwrap();
    let vecteurs = (db
        .vector_search("Doc", "v", &axe(i), 10, None, None)
        .unwrap())
    .into_iter()
    .filter(|(_, d)| *d < 1e-3);
    let lieux = db.spatial_search("Doc:ou", i as f64, 0.0, 1000.0).unwrap();
    let hybride = db
        .session()
        .execute(&format!(
            "CALL obrain.hybrid_search('Doc', 't', 'v', '{terme}') YIELD node_id RETURN node_id"
        ))
        .unwrap();
    [
        numeros(texte.into_iter().map(|(id, _)| id).collect()),
        numeros(vecteurs.map(|(id, _)| id).collect()),
        numeros(lieux.into_iter().map(|(id, _)| id).collect()),
        numeros(
            (hybride.rows.iter())
                .map(|l| match l[0] {
                    Value::Int64(id) => NodeId(id as u64),
                    ref autre => panic!("{autre:?}"),
                })
                .collect(),
        ),
    ]
}

fn seul(k: i64) -> [Vec<i64>; 4] {
    [vec![k], vec![k], vec![k], vec![k]]
}

fn aucun() -> [Vec<i64>; 4] {
    Default::default()
}

/// Cinq `:Doc`, un `:Autre`, et les trois index.
fn base(chemin: &Path) {
    let db = ObrainDB::open(chemin).unwrap();
    let creer = |etiquette: &str, k: i64, t: &str, axe: usize| {
        let v = vecteur(axe);
        jouer(
            &db,
            &format!(
                "CREATE (:{etiquette} {{k: {k}, t: '{t}', v: {v}, \
                 ou: point({axe}.0, 0.0)}})"
            ),
        );
    };
    for k in 0..5 {
        creer("Doc", k, &format!("mot{k}"), k as usize);
    }
    creer("Autre", 9, "neuf", 7);
    db.create_text_index("Doc", "t").unwrap();
    db.create_vector_index("Doc", "v", Some(8), Some("cosine"), None, None)
        .unwrap();
    db.create_spatial_index("Doc", "ou").unwrap();
    db.close().unwrap();
}

/// `a` reste ouverte, et ses index chargés, pendant que les autres processus écrivent.
fn suivre(chemin: &Path, a: &ObrainDB, actions: [&str; 6]) {
    let [creer, reecrire, etiqueter, desetiqueter, retirer, supprimer] = actions;
    for k in 0..5 {
        assert_eq!(trouves(a, &format!("mot{k}"), k), seul(k as i64));
    }
    ailleurs(chemin, "annuler");
    for k in 0..5 {
        assert_eq!(trouves(a, &format!("mot{k}"), k), seul(k as i64), "annulé");
    }
    assert_eq!(trouves(a, "mot5", 5), aucun(), "création annulée");

    ailleurs(chemin, creer);
    assert_eq!(trouves(a, "mot5", 5), seul(5), "{creer}");
    ailleurs(chemin, reecrire);
    assert_eq!(trouves(a, "change", 6), seul(0), "{reecrire}");
    assert_eq!(trouves(a, "mot0", 0), aucun(), "l'ancien, {reecrire}");
    ailleurs(chemin, etiqueter);
    assert_eq!(trouves(a, "neuf", 7), seul(9), "{etiqueter}");
    ailleurs(chemin, desetiqueter);
    assert_eq!(trouves(a, "mot1", 1), aucun(), "{desetiqueter}");
    ailleurs(chemin, retirer);
    assert_eq!(trouves(a, "mot2", 2), aucun(), "{retirer}");
    ailleurs(chemin, supprimer);
    assert_eq!(trouves(a, "mot3", 3), aucun(), "{supprimer}");
    // Le segment du WAL change : ce qu'il disait est relu dans les zones.
    ailleurs(chemin, "MATCH (d:Doc {k: 4}) SET d.t = 'dernier'");
    ailleurs(chemin, "point de contrôle");
    assert_eq!(
        trouves(a, "dernier", 4),
        seul(4),
        "après un point de contrôle"
    );
    assert_eq!(trouves(a, "mot4", 0)[0], [0i64; 0]);
}

/// Les mêmes changements, par requête.
fn requetes() -> [String; 6] {
    let (v5, v6) = (vecteur(5), vecteur(6));
    let ou = |i: usize| format!("point({i}.0, 0.0)");
    [
        format!("CREATE (:Doc {{k: 5, t: 'mot5', v: {v5}, ou: {}}})", ou(5)),
        format!(
            "MATCH (d:Doc {{k: 0}}) SET d.t = 'change', d.v = {v6}, d.ou = {}",
            ou(6)
        ),
        "MATCH (n:Autre) SET n:Doc".into(),
        "MATCH (d:Doc {k: 1}) REMOVE d:Doc".into(),
        "MATCH (d:Doc {k: 2}) REMOVE d.t, d.v, d.ou".into(),
        "MATCH (d:Doc {k: 3}) DELETE d".into(),
    ]
}

const DIRECTES: [&str; 6] = [
    "direct: créer",
    "direct: réécrire",
    "direct: étiqueter",
    "direct: désétiqueter",
    "direct: retirer",
    "direct: supprimer",
];

#[derive(Clone, Copy, PartialEq)]
enum Je {
    Ecris,
    /// Seul avec l'autre processus, qui tronque le WAL en se fermant.
    Lis,
    /// Un écrivain reste ouvert à côté : le WAL s'allonge.
    LisPresDUnEcrivain,
}

fn rester_ouvert(je: Je, actions: [&str; 6]) {
    if je_suis_l_autre() {
        return;
    }
    let td = tempdir().unwrap();
    let chemin = td.path().join("base");
    base(&chemin);
    let _ecrivain = (je == Je::LisPresDUnEcrivain).then(|| ObrainDB::open_shared_write(&chemin));
    let a = match je {
        Je::Ecris => ObrainDB::open_shared_write(&chemin),
        Je::Lis | Je::LisPresDUnEcrivain => ObrainDB::open_read_only(&chemin),
    };
    suivre(&chemin, &a.unwrap(), actions);
}

#[test]
fn un_ecrivain_suit_les_requetes_d_un_autre() {
    rester_ouvert(Je::Ecris, requetes().each_ref().map(String::as_str));
}

#[test]
fn un_ecrivain_suit_les_ecritures_directes_d_un_autre() {
    rester_ouvert(Je::Ecris, DIRECTES);
}

#[test]
fn un_lecteur_suit_les_requetes() {
    rester_ouvert(Je::Lis, requetes().each_ref().map(String::as_str));
}

#[test]
fn un_lecteur_suit_les_ecritures_directes() {
    rester_ouvert(Je::Lis, DIRECTES);
}

#[test]
fn un_lecteur_pres_d_un_ecrivain_suit_les_requetes() {
    let requetes = requetes();
    rester_ouvert(
        Je::LisPresDUnEcrivain,
        requetes.each_ref().map(String::as_str),
    );
}

#[test]
fn un_lecteur_pres_d_un_ecrivain_suit_les_ecritures_directes() {
    rester_ouvert(Je::LisPresDUnEcrivain, DIRECTES);
}
