//! Un index persisté d'un autre état de la base, ou d'une autre base, n'est jamais servi.
#![cfg(all(
    feature = "text-index",
    feature = "vector-index",
    feature = "algos",
    feature = "cypher"
))]

use std::path::Path;

use obrain_common::types::{NodeId, Value};
use obrain_engine::ObrainDB;

fn ouvrir(dir: &Path) -> ObrainDB {
    ObrainDB::open(dir).unwrap_or_else(|e| panic!("ouvrir : {e}"))
}

/// Le checkpoint que la base fait seule quand son WAL grossit : il le tronque.
fn tronquer_le_wal(db: &ObrainDB) {
    let store = db.substrate_handle().expect("base sur disque");
    store.definir_seuil_checkpoint(1);
    store.checkpoint_si_wal_trop_gros();
}

/// Ce qu'un arrêt brutal laisse : les fichiers tels quels, sans fermeture.
fn copier(de: &Path, vers: &Path) {
    std::fs::create_dir(vers).unwrap();
    for f in std::fs::read_dir(de).unwrap() {
        let f = f.unwrap();
        if f.file_type().unwrap().is_file() {
            std::fs::copy(f.path(), vers.join(f.file_name())).unwrap();
        }
    }
}

/// Tronqué, le WAL repasse par la position de la dernière fermeture, avec autant de nœuds.
#[test]
fn un_index_texte_d_avant_le_checkpoint_ne_sert_plus() {
    let td = tempfile::tempdir().unwrap();
    let (base, morte) = (td.path().join("base"), td.path().join("morte"));
    let ids: Vec<NodeId>;
    {
        let db = ouvrir(&base);
        ids = (0..50)
            .map(|i| {
                let id = db.create_node(&["Doc"]);
                db.set_node_property(id, "texte", Value::from(format!("ancien mot{i}")));
                id
            })
            .collect();
        db.create_text_index("Doc", "texte").unwrap();
        tronquer_le_wal(&db);
        db.close().unwrap();
    }
    {
        let db = ouvrir(&base);
        for (i, id) in ids.iter().enumerate() {
            db.set_node_property(*id, "texte", Value::from(format!("nouveau terme{i}")));
        }
        tronquer_le_wal(&db);
        copier(&base, &morte);
    }
    let db = ouvrir(&morte);
    let trouves = |mot: &str| db.text_search("Doc", "texte", mot, 100).unwrap().len();
    assert_eq!((trouves("ancien"), trouves("nouveau")), (0, 50));
}

/// Un cycle de `n` nœuds et une étoile à autant de relations : le rôle du nœud 1 n'y est pas
/// le même.
fn graphe(dir: &Path, etoile: bool) -> (ObrainDB, Vec<NodeId>) {
    let db = ouvrir(dir);
    let ids: Vec<NodeId> = (0..12).map(|_| db.create_node(&["N"])).collect();
    for i in 0..12 {
        let (de, vers) = if etoile {
            (0, (i + 1) % 12)
        } else {
            (i, (i + 1) % 12)
        };
        db.create_edge(ids[de], ids[vers], "T");
    }
    (db, ids)
}

fn roles(db: &ObrainDB, ancre: NodeId) -> Vec<(u64, u32)> {
    (db.search_by_role(ancre.0, 100, None).unwrap().iter())
        .map(|r| (r.node_id, r.distance.to_bits()))
        .collect()
}

/// Les descripteurs de rôle étaient gardés sous l'ADRESSE du store et son nombre de relations.
#[test]
fn les_roles_d_une_base_ne_servent_pas_a_une_autre() {
    let td = tempfile::tempdir().unwrap();
    for tour in 0..20 {
        let attendu = {
            let (db, ids) = graphe(&td.path().join(format!("temoin{tour}")), true);
            roles(&db, ids[1])
        };
        {
            let (db, ids) = graphe(&td.path().join(format!("cycle{tour}")), false);
            roles(&db, ids[1]);
        }
        let (db, ids) = graphe(&td.path().join(format!("etoile{tour}")), true);
        assert_eq!(roles(&db, ids[1]), attendu, "tour {tour}");
    }
}

/// Supprimer des relations, ajouter un nœud : le nombre de places de relations ne bouge pas.
#[test]
fn les_roles_suivent_les_suppressions_et_les_nouveaux_noeuds() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("b");
    let (db, ids) = graphe(&chemin, false);
    let avant = roles(&db, ids[1]);
    db.execute_cypher("MATCH (a)-[r:T]->(b) WHERE id(a) % 2 = 0 DELETE r")
        .unwrap();
    let apres = roles(&db, ids[1]);
    assert_ne!(apres, avant);
    let neuf = db.create_node(&["N"]);
    assert!(
        roles(&db, neuf).len() >= 12,
        "un nœud neuf est au classement"
    );
    let dernier = roles(&db, ids[1]);
    db.close().unwrap();
    assert_eq!(roles(&ouvrir(&chemin), ids[1]), dernier, "relus du disque");
}

/// Une étiquette peut porter un `:`, comme un nom de schéma RDF. Ses index sont suivis à
/// chaque écriture et ne se confondent pas avec ceux d'un autre couple.
#[test]
fn les_index_d_une_etiquette_a_deux_points_suivent_les_ecritures() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("b");
    let verifier = |db: &ObrainDB, mot: &str, lon: f64, quand: &str| {
        for (etiquette, propriete) in [("s:Lieu", "p"), ("s", "Lieu:p")] {
            let mien = format!("{mot}{}", etiquette.len());
            let textes = db.text_search(etiquette, propriete, &mien, 10).unwrap();
            assert_eq!(textes.len(), 1, "texte {etiquette}({propriete}), {quand}");
        }
        let ici = db.spatial_search("s:Lieu:pos", lon, 48.0, 1.0).unwrap();
        assert_eq!(ici.len(), 1, "point, {quand}");
        let proche = |v: &[f32]| db.vector_search("s:Lieu", "emb", v, 1, None, None).unwrap()[0].1;
        let vise = [lon as f32, 1.0, 0.0];
        assert!(proche(&vise) < 1e-5, "vecteur, {quand}");
    };
    let ecrire = |db: &ObrainDB, ids: &[NodeId; 2], mot: &str, lon: f64| {
        db.set_node_property(ids[0], "p", Value::from(format!("{mot}6")));
        db.set_node_property(ids[1], "Lieu:p", Value::from(format!("{mot}1")));
        let v = vec![lon as f32, 1.0, 0.0];
        db.set_node_property(ids[0], "emb", Value::Vector(v.into()));
        db.execute(&format!(
            "MATCH (n:`s:Lieu`) SET n.pos = point({lon}, 48.0)"
        ))
        .unwrap();
    };
    let ids;
    {
        let db = ouvrir(&chemin);
        ids = [db.create_node(&["s:Lieu"]), db.create_node(&["s"])];
        ecrire(&db, &ids, "alpha", 2.0);
        db.create_text_index("s:Lieu", "p").unwrap();
        db.create_text_index("s", "Lieu:p").unwrap();
        db.create_vector_index("s:Lieu", "emb", Some(3), Some("cosine"), None, None)
            .unwrap();
        db.execute("CREATE INDEX lieux FOR (n:`s:Lieu`) ON (n.pos) USING SPATIAL")
            .unwrap();
        verifier(&db, "alpha", 2.0, "à la création");
        ecrire(&db, &ids, "beta", 30.0);
        verifier(&db, "beta", 30.0, "après une écriture");
        db.close().unwrap();
    }
    let db = ouvrir(&chemin);
    verifier(&db, "beta", 30.0, "à la réouverture");
    ecrire(&db, &ids, "gamma", 60.0);
    verifier(&db, "gamma", 60.0, "puis après une écriture");
}
