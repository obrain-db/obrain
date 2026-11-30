//! Contrat de la propagation et de l'introspection cognitives en lecture seule.

#![cfg(all(feature = "cognitive", feature = "algos"))]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use obrain_common::types::{NodeId, Value};
use obrain_common::utils::error::{Error, TransactionError};
use obrain_engine::ObrainDB;

const INCIDENCE: &str = "substrate.synapse_incidence";
const POSTINGS: &str = "substrate.synapse_postings";

/// (est_fichier, octets) — un répertoire porte des octets vides.
type Inventaire = BTreeMap<PathBuf, (bool, Vec<u8>)>;

/// Inventaire récursif de la base : chemins relatifs, type de chaque entrée
/// et octets des fichiers. Les sous-dossiers sont listés aussi, pour qu'un
/// ajout, un retrait ou un changement de type soit détecté en lecture seule.
fn fichiers(base: &Path) -> Inventaire {
    fn rec(base: &Path, dossier: &Path, out: &mut Inventaire) {
        for entree in std::fs::read_dir(dossier).expect("lister la base") {
            let entree = entree.expect("entrée du répertoire");
            let chemin = entree.path();
            let rel = chemin
                .strip_prefix(base)
                .expect("chemin relatif")
                .to_path_buf();
            if entree.file_type().expect("type de l'entrée").is_dir() {
                out.insert(rel, (false, Vec::new()));
                rec(base, &chemin, out);
            } else {
                out.insert(
                    rel,
                    (true, std::fs::read(&chemin).expect("lire les octets")),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    rec(base, base, &mut out);
    out
}

fn verifier_octets(base: &Path, avant: Inventaire) {
    let apres = fichiers(base);
    assert_eq!(
        avant.keys().collect::<Vec<_>>(),
        apres.keys().collect::<Vec<_>>(),
        "la lecture seule ne crée ni ne supprime ni fichier ni sous-dossier"
    );
    for (chemin, (est_fichier, octets)) in avant {
        assert_eq!(
            apres[&chemin].0,
            est_fichier,
            "type modifié (fichier/répertoire) : {}",
            chemin.display()
        );
        assert_eq!(
            &apres[&chemin].1,
            &octets,
            "octets modifiés : {}",
            chemin.display()
        );
    }
}

fn propager(db: &ObrainDB, source: NodeId) -> BTreeMap<i64, f64> {
    db.session()
        .execute(&format!(
            "CALL obrain.cognitive.spread([{}], {{hops: 1}}) YIELD activated, energy RETURN activated, energy",
            source.0,
        ))
        .expect("propagation en lecture seule")
        .rows
        .into_iter()
        .map(|ligne| match ligne.as_slice() {
            [Value::Int64(id), Value::Float64(energie)] => (*id, *energie),
            _ => panic!("résultat inattendu de spread : {ligne:?}"),
        })
        .collect()
}

#[test]
fn spread_sans_synapse_ne_cree_pas_de_sidecar() {
    let dir = tempfile::tempdir().expect("dossier de test");
    let chemin = dir.path().join("base");
    let db = ObrainDB::open_substrate(&chemin).expect("ouvrir en écriture");
    let source = db.create_node(&["Audit"]);
    let cible = db.create_node(&["Audit"]);
    db.create_edge(source, cible, "CONCERNE");
    db.close().expect("fermer le producteur");
    drop(db);
    assert!(!chemin.join(INCIDENCE).exists());
    assert!(!chemin.join(POSTINGS).exists());

    let avant = fichiers(&chemin);
    let lecture = ObrainDB::open_read_only(&chemin).expect("ouvrir en lecture seule");
    assert_eq!(
        propager(&lecture, source),
        BTreeMap::from([(source.0 as i64, 1.0)])
    );
    lecture.close().expect("fermer le lecteur");
    drop(lecture);
    verifier_octets(&chemin, avant);
}

#[test]
fn spread_relit_une_synapse_persistante_sans_modifier_la_base() {
    let dir = tempfile::tempdir().expect("dossier de test");
    let chemin = dir.path().join("base");
    let db = ObrainDB::open_substrate(&chemin).expect("ouvrir en écriture");
    let source = db.create_node(&["Audit"]);
    let cible = db.create_node(&["Audit"]);
    let renforcement = format!(
        "CALL obrain.cognitive.reinforce({}, {}, {{amount: 0.8}})",
        source.0, cible.0,
    );
    db.session().execute(&renforcement).expect("renforcer");
    db.close().expect("fermer le producteur");
    drop(db);
    assert!(chemin.join(INCIDENCE).is_file());
    assert!(chemin.join(POSTINGS).is_file());

    let avant = fichiers(&chemin);
    let lecture = ObrainDB::open_read_only(&chemin).expect("rouvrir en lecture seule");
    let energies = propager(&lecture, source);
    assert_eq!(energies.len(), 2);
    assert_eq!(energies.get(&(source.0 as i64)), Some(&1.0));
    assert!(energies[&(cible.0 as i64)] > 0.0);
    assert!(matches!(
        lecture.session().execute(&renforcement),
        Err(Error::Transaction(TransactionError::ReadOnly))
    ));
    lecture.close().expect("fermer le lecteur");
    drop(lecture);
    verifier_octets(&chemin, avant);
}

#[cfg(feature = "cognitive-engram")]
#[test]
fn introspection_cognitive_lit_un_engramme_persistant_sans_modifier_la_base() {
    use obrain_core::graph::traits::GraphStoreMut;
    use obrain_substrate::SubstrateStore;

    let dir = tempfile::tempdir().expect("dossier de test");
    let chemin = dir.path().join("base");
    {
        let store = SubstrateStore::create(&chemin).expect("créer la base");
        let a = store.create_node(&["Audit"]);
        let b = store.create_node(&["Audit"]);
        store
            .writer_arc()
            .set_engram_state(13, vec![a.0 as u32, b.0 as u32], vec![0.7, 0.9])
            .expect("écrire les membres et les poids de l'engramme");
        store.close().expect("fermer le producteur");
    }

    let avant = fichiers(&chemin);
    let lecture = ObrainDB::open_read_only(&chemin).expect("rouvrir en lecture seule");
    let session = lecture.session();
    for prefixe in ["obrain.", ""] {
        for appel in ["engrams.list()", "engrams.inspect(13)"] {
            let lignes = session
                .execute(&format!(
                    "CALL {prefixe}{appel} YIELD id, ensemble_size RETURN id, ensemble_size"
                ))
                .expect("introspection de l'engramme en lecture seule")
                .rows;
            assert_eq!(lignes, vec![vec![Value::Int64(13), Value::Int64(2)]]);
        }
        let metriques = session
            .execute(&format!("CALL {prefixe}cognitive.metrics()"))
            .expect("métriques en lecture seule");
        assert_eq!(metriques.rows.len(), 1);
        assert!(metriques.columns.iter().any(|nom| nom == "engrams_active"));
        assert!(matches!(
            session.execute(&format!("CALL {prefixe}engrams.forget(13)")),
            Err(Error::Transaction(TransactionError::ReadOnly))
        ));
    }
    drop(session);
    lecture.close().expect("fermer le lecteur");
    drop(lecture);
    verifier_octets(&chemin, avant);
}
