//! Un index vectoriel suit les écritures, d'où qu'elles viennent (obrain-db/obrain#697).
#![cfg(all(feature = "vector-index", feature = "cypher"))]

use obrain_common::types::{NodeId, Value};
use obrain_engine::ObrainDB;

const DIM: usize = 8;

fn axe(rang: usize) -> Value {
    let v: Vec<f32> = (0..DIM)
        .map(|i| if i == rang { 1.0 } else { 0.0 })
        .collect();
    Value::Vector(v.into())
}

/// Les nœuds que `:Doc(v)` rend, tous, triés.
fn indexes(db: &ObrainDB) -> Vec<NodeId> {
    let trouves = db
        .vector_search("Doc", "v", &[0.5; DIM], 100, None, None)
        .unwrap();
    let mut noeuds: Vec<NodeId> = trouves.into_iter().map(|(id, _)| id).collect();
    noeuds.sort_unstable();
    noeuds
}

/// Deux `:Doc` et un `:Autre`, chacun avec un vecteur et son numéro.
fn remplir(db: &ObrainDB) -> [NodeId; 3] {
    let noeud = |label: &str, n: usize| {
        let proprietes = [("v", axe(n)), ("n", Value::Int64(n as i64))];
        db.create_node_with_props(&[label], proprietes)
    };
    let noeuds = [noeud("Doc", 0), noeud("Doc", 1), noeud("Autre", 2)];
    db.create_vector_index("Doc", "v", None, None, None, None)
        .unwrap();
    noeuds
}

#[test]
fn une_etiquette_posee_ou_retiree_par_requete_atteint_l_index() {
    let db = ObrainDB::new_in_memory();
    let [un, deux, trois] = remplir(&db);
    let jouer = |requete: &str| db.session().execute_cypher(requete).unwrap();
    assert_eq!(indexes(&db), [un, deux]);
    jouer("MATCH (a:Autre) SET a:Doc");
    assert_eq!(indexes(&db), [un, deux, trois]);
    jouer("MATCH (d:Doc {n: 0}) REMOVE d:Doc");
    assert_eq!(indexes(&db), [deux, trois]);
    jouer("MATCH (d {n: 0}) SET d:Doc");
    jouer("MATCH (d:Doc {n: 1}) DETACH DELETE d");
    assert_eq!(indexes(&db), [un, trois]);
}

/// Un texte, un vecteur d'une autre dimension ou rien à la place du vecteur : le nœud sort.
#[test]
fn un_vecteur_remplace_ou_retire_sort_de_l_index() {
    for suite in ["= 'texte'", "= vector([1.0, 2.0])", "= null"] {
        let db = ObrainDB::new_in_memory();
        let [un, deux, _] = remplir(&db);
        let jouer = |requete: &str| db.session().execute_cypher(requete).unwrap();
        jouer(&format!("MATCH (d:Doc {{n: 0}}) SET d.v {suite}"));
        assert_eq!(indexes(&db), [deux], "SET d.v {suite}");
        db.set_node_property(un, "v", axe(3));
        assert_eq!(indexes(&db), [un, deux], "le vecteur revient");
    }
}

#[test]
fn une_transaction_annulee_le_laisse_comme_avant() {
    let db = ObrainDB::new_in_memory();
    let noeuds = remplir(&db);
    for requete in [
        "MATCH (d:Doc {n: 0}) DETACH DELETE d",
        "MATCH (d:Doc {n: 0}) REMOVE d:Doc",
        "MATCH (d:Doc {n: 0}) REMOVE d.v",
        "MATCH (d:Doc {n: 0}) SET d.v = 'texte'",
        "CREATE (:Doc {v: vector([1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0])})",
        "MATCH (a:Autre) SET a:Doc",
    ] {
        let mut session = db.session();
        session.begin_transaction().unwrap();
        session.execute_cypher(requete).unwrap();
        session.rollback().unwrap();
        assert_eq!(indexes(&db), noeuds[..2], "après l'annulation de {requete}");
    }
}

/// L'index écrit à la fermeture est celui que l'on rouvre : il doit avoir vu les étiquettes.
#[test]
fn la_reouverture_garde_ce_que_les_etiquettes_ont_change() {
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("base");
    let (un, trois) = {
        let db = ObrainDB::open(&chemin).unwrap();
        let [un, deux, trois] = remplir(&db);
        let jouer = |requete: &str| db.session().execute_cypher(requete).unwrap();
        jouer("MATCH (a:Autre) SET a:Doc");
        jouer("MATCH (d:Doc {n: 1}) REMOVE d:Doc");
        assert_eq!(indexes(&db), [un, trois], "{deux:?} n'est plus un :Doc");
        db.close().unwrap();
        (un, trois)
    };
    let db = ObrainDB::open(&chemin).unwrap();
    assert_eq!(indexes(&db), [un, trois]);
}

/// Un nœud écrit pendant que l'index se bâtit y est, avec sa dernière valeur : les écrivains ne
/// l'attendent pas, et le balayage est peut-être passé.
#[test]
fn une_ecriture_pendant_la_construction_n_est_pas_perdue() {
    const DOCUMENTS: usize = 3_000;
    let db = ObrainDB::new_in_memory();
    let noeuds: Vec<NodeId> = (0..DOCUMENTS)
        .map(|_| db.create_node_with_props(&["Doc"], [("v", axe(0))]))
        .collect();
    let depart = std::sync::Barrier::new(2);
    std::thread::scope(|fils| {
        fils.spawn(|| {
            depart.wait();
            for (i, id) in noeuds.iter().enumerate() {
                match i % 3 {
                    0 => db.set_node_property(*id, "v", axe(1)),
                    1 => {
                        db.remove_node_label(*id, "Doc");
                    }
                    _ => {
                        db.create_node_with_props(&["Doc"], [("v", axe(1))]);
                    }
                }
            }
        });
        depart.wait();
        db.create_vector_index("Doc", "v", None, None, None, None)
            .unwrap();
    });
    let trouves = db
        .vector_search("Doc", "v", &[0.5; DIM], 3 * DOCUMENTS, None, None)
        .unwrap();
    let mut noeuds: Vec<NodeId> = trouves.into_iter().map(|(id, _)| id).collect();
    noeuds.sort_unstable();
    let mut attendus = db.graph_store().nodes_by_label("Doc");
    attendus.sort_unstable();
    assert_eq!(noeuds.len(), attendus.len());
    assert_eq!(noeuds, attendus);
}
