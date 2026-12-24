//! Un littéral RDF garde son texte à la réouverture, accents compris. Le journal était relu
//! octet par octet : « été » revenait « Ã©tÃ© ».
#![cfg(all(feature = "sparql", feature = "rdf", feature = "wal"))]

use std::path::Path;

use obrain_common::types::Value;
use obrain_engine::{Config, GraphModel, ObrainDB};

const TEXTES: &[&str] = &[
    "été à Noël",
    "日本語 🦀",
    "a \\\"cité\\\" « garçon »",
    "une\\nautre\\tligne",
    "C:\\\\dossier",
];

fn ouvrir(chemin: &Path) -> ObrainDB {
    ObrainDB::with_config(Config::persistent(chemin).with_graph_model(GraphModel::Rdf)).unwrap()
}

fn textes(db: &ObrainDB) -> Vec<String> {
    let requete = "SELECT ?t WHERE { ?s <http://ex.org/texte> ?t }";
    let lu = db.session().execute_sparql(requete).unwrap();
    let mut textes: Vec<String> = (lu.rows.iter())
        .map(|ligne| match &ligne[0] {
            Value::String(texte) => texte.to_string(),
            autre => panic!("{autre:?}"),
        })
        .collect();
    textes.sort();
    textes
}

#[test]
fn un_texte_accentue_survit_a_la_reouverture() {
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("base.obrain");
    let db = ouvrir(&chemin);
    for (rang, texte) in TEXTES.iter().enumerate() {
        let requete =
            format!("INSERT DATA {{ <http://ex.org/{rang}> <http://ex.org/texte> \"{texte}\" }}");
        db.session().execute_sparql(&requete).unwrap();
    }
    let ecrits = textes(&db);
    assert_eq!(ecrits.len(), TEXTES.len());
    assert!(ecrits.contains(&"été à Noël".to_string()), "{ecrits:?}");
    // Une suppression retrouve aussi le texte qu'elle vise.
    let accent = "DELETE DATA { <http://ex.org/1> <http://ex.org/texte> \"日本語 🦀\" }";
    db.session().execute_sparql(accent).unwrap();
    let gardes = textes(&db);
    assert_eq!(gardes.len(), TEXTES.len() - 1);
    db.close().unwrap();
    drop(db);

    assert_eq!(textes(&ouvrir(&chemin)), gardes);
}
