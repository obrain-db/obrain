//! `text_search_words` : à égalité de mots, le passage que l'on se rappelle passe devant.
#![cfg(feature = "text-index")]

use obrain_common::types::{NodeId, Value};
use obrain_engine::ObrainDB;

fn remplir(db: &ObrainDB) -> Vec<NodeId> {
    let textes = [
        "base du plan, puis de quoi copier autre chose dans la nuit",
        "on a fini par copier la base entière avant de relire tout ce qui restait à dire",
        "rien de tout cela",
    ];
    let noeuds = textes.map(|texte| {
        let noeud = db.create_node(&["Note"]);
        db.set_node_property(noeud, "texte", Value::from(texte));
        noeud
    });
    db.create_text_index("Note", "texte").unwrap();
    noeuds.to_vec()
}

fn trouves(db: &ObrainDB, question: &str) -> Vec<NodeId> {
    let hits = db.text_search_words("Note", "texte", question, 5, |_| true);
    hits.unwrap().iter().map(|hit| hit.node).collect()
}

#[test]
fn les_mots_qui_se_suivent_passent_devant() {
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("base");
    let sur_disque = ObrainDB::open(&chemin).unwrap();
    for db in [&sur_disque, &ObrainDB::new_in_memory()] {
        let noeuds = remplir(db);
        // BM25 préfère le plus court.
        assert_eq!(
            db.text_search("Note", "texte", "copier la base", 1)
                .unwrap()[0]
                .0,
            noeuds[0]
        );
        assert_eq!(trouves(db, "copier la base"), [noeuds[1], noeuds[0]]);
        // Le texte relu est celui d'après l'écriture.
        db.set_node_property(
            noeuds[1],
            "texte",
            Value::from("copier, un jour, si on y pense encore, une base"),
        );
        db.set_node_property(noeuds[0], "texte", Value::from("copier la base"));
        assert_eq!(trouves(db, "copier la base")[0], noeuds[0]);
    }
    sur_disque.close().unwrap();
    drop(sur_disque);
    let relue = ObrainDB::open(&chemin).unwrap();
    assert_eq!(trouves(&relue, "copier la base").len(), 2);
}
