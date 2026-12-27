//! Un index que l'usage réclame ne fait pas attendre la requête qui passe le seuil
//! (obrain-db/obrain#703).
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// Assez pour qu'un index se bâtisse à côté : au-delà de 50 000 nœuds.
const NOEUDS: i64 = 60_000;
const CIBLES: i64 = 6_000;

fn base(db: &ObrainDB) {
    let jouer = |requete: String| db.session().execute_cypher(&requete).unwrap();
    jouer(format!(
        "UNWIND range(1, {}) AS i CREATE (:Autre {{cle: -i}})",
        NOEUDS - CIBLES
    ));
    jouer(format!(
        "UNWIND range(1, {CIBLES}) AS i CREATE (:Cible {{cle: i}})"
    ));
}

fn chercher(db: &ObrainDB, cle: i64) -> Vec<Vec<Value>> {
    let requete = format!("MATCH (c:Cible {{cle: {cle}}}) RETURN c.cle");
    db.session().execute_cypher(&requete).unwrap().rows.clone()
}

/// Cherche jusqu'à ce que l'index soit réclamé, en vérifiant chaque réponse. Rend le nombre de
/// recherches.
fn reclamer(db: &ObrainDB) -> i64 {
    for cle in 1..200 {
        assert_eq!(chercher(db, cle), [[Value::Int64(cle)]]);
        if db.attendre_preparation_index() {
            return cle;
        }
    }
    panic!("aucun index réclamé");
}

#[test]
fn l_index_se_batit_a_cote_et_sert_ensuite() {
    let db = ObrainDB::new_in_memory();
    base(&db);
    let store = db.substrate_handle().unwrap().clone();
    assert!(!db.has_property_index("cle"));
    let recherches = reclamer(&db);
    // Relu deux fois la base, 6 000 nœuds à la fois.
    assert!((15..=30).contains(&recherches), "{recherches} recherches");
    assert_eq!(store.passes_de_construction_index(), 1);
    assert!(db.has_property_index("cle"));
    db.session()
        .execute_cypher("CREATE (:Cible {cle: 7})")
        .unwrap();
    assert_eq!(chercher(&db, 7).len(), 2, "il suit les écritures");
    assert_eq!(chercher(&db, -7).len(), 0);
    assert!(!db.attendre_preparation_index(), "bâti une fois");
}

/// Ce qui s'écrit pendant qu'il se bâtit s'y trouve, et les réponses restent justes.
#[test]
fn les_ecritures_pendant_la_construction_y_sont() {
    let db = ObrainDB::new_in_memory();
    base(&db);
    for tour in 0..40i64 {
        let cle = 1_000_000 + tour;
        let creer = format!("CREATE (:Cible {{cle: {cle}}})");
        db.session().execute_cypher(&creer).unwrap();
        for lue in [cle, 1 + tour] {
            assert_eq!(chercher(&db, lue), [[Value::Int64(lue)]], "tour {tour}");
        }
        let changer = format!("MATCH (c:Cible {{cle: {cle}}}) SET c.cle = {}", -cle);
        db.session().execute_cypher(&changer).unwrap();
        assert_eq!(chercher(&db, cle).len(), 0, "tour {tour}");
    }
    db.attendre_preparation_index();
    assert!(db.has_property_index("cle"));
    for tour in 0..40i64 {
        assert_eq!(chercher(&db, 1_000_000 + tour).len(), 0);
        assert_eq!(chercher(&db, -1_000_000 - tour).len(), 1);
    }
}

/// Fermer pendant la construction ne l'attend pas jusqu'au bout, et la base se rouvre.
#[test]
fn fermer_pendant_la_construction() {
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("base");
    let db = ObrainDB::open(&chemin).unwrap();
    base(&db);
    for cle in 1..30 {
        assert_eq!(chercher(&db, cle), [[Value::Int64(cle)]]);
    }
    db.close().unwrap();
    drop(db);
    let db = ObrainDB::open(&chemin).unwrap();
    assert_eq!(chercher(&db, 5), [[Value::Int64(5)]]);
}

/// Des nœuds nommés, assez pour que l'index de `CONTAINS` se bâtisse à côté.
fn noms(db: &ObrainDB) {
    db.session()
        .execute_cypher(&format!(
            "UNWIND range(1, {NOEUDS}) AS i CREATE (:Fiche {{rang: i, nom: 'fiche-' + toString(100000 + i)}})"
        ))
        .unwrap();
}

/// Les rangs des fiches dont le nom contient `texte`, et le nombre de nœuds balayés pour cela.
fn contient(db: &ObrainDB, texte: &str) -> (Vec<i64>, u64) {
    use obrain_core::execution::operators::noeuds_balayes;
    let avant = noeuds_balayes();
    let requete =
        format!("MATCH (f:Fiche) WHERE f.nom CONTAINS '{texte}' RETURN f.rang ORDER BY f.rang");
    let r = db.session().execute_cypher(&requete).unwrap();
    let rangs = r.rows.iter().map(|l| l[0].as_int64().unwrap()).collect();
    (rangs, noeuds_balayes() - avant)
}

/// Cherche jusqu'à ce que l'index de `CONTAINS` soit bâti, en vérifiant chaque réponse.
fn attendre_contains(db: &ObrainDB) {
    for rang in 1..RENOMMEES {
        assert_eq!(contient(db, &format!("-{}", 100_000 + rang)).0, [rang]);
        if db.attendre_preparation_index() {
            return;
        }
    }
    panic!("aucun index réclamé");
}

#[test]
fn contains_ne_batit_pas_son_index_dans_la_requete() {
    let dossier = tempfile::tempdir().unwrap();
    let chemin = dossier.path().join("base");
    let db = ObrainDB::open(&chemin).unwrap();
    noms(&db);
    // Le fichier de l'index ne sert plus après la troncature du WAL où il commence : qu'elle ait
    // lieu ici, et pas à la fermeture.
    db.substrate_handle().unwrap().checkpoint().unwrap();
    assert!(contient(&db, "-100007").1 >= NOEUDS as u64, "elle balaie");
    attendre_contains(&db);
    assert_eq!(
        contient(&db, "-100007"),
        (vec![7], 0),
        "elle ne balaie plus"
    );
    db.close().unwrap();
    drop(db);

    // Gardé sur disque : le processus suivant n'a rien à bâtir. Il suit ses écritures.
    let db = ObrainDB::open(&chemin).unwrap();
    assert_eq!(contient(&db, "-100008"), (vec![8], 0));
    assert!(!db.attendre_preparation_index());
    let jouer = |requete: &str| db.session().execute_cypher(requete).unwrap();
    jouer("MATCH (f:Fiche {rang: 7}) SET f.nom = 'autre-nom'");
    jouer("CREATE (:Fiche {rang: 0, nom: 'encore-autre-nom'})");
    assert_eq!(contient(&db, "-100007"), (vec![], 0));
    assert_eq!(contient(&db, "autre-nom"), (vec![0, 7], 0));
}

const DOSSIER: &str = "OBRAIN_TEST_INDEX_A_COTE";
/// Le premier rang que l'autre processus renomme.
const RENOMMEES: i64 = 200;

/// Un autre processus renomme des fiches, l'une après l'autre, avant, pendant et après la
/// construction de l'index : aucune ne manque, ni sous son nom neuf, ni sous l'ancien.
#[test]
fn contains_n_oublie_rien_de_ce_qu_un_autre_processus_ecrit() {
    if let Ok(chemin) = std::env::var(DOSSIER) {
        let chemin = std::path::PathBuf::from(chemin);
        let db = ObrainDB::open_shared_write(chemin.join("base")).unwrap();
        let mut renommees = 0;
        while !chemin.join("assez").exists() && renommees < 20_000 {
            let rang = RENOMMEES + renommees;
            db.session()
                .execute_cypher(&format!(
                    "MATCH (f:Fiche {{rang: {rang}}}) SET f.nom = 'neuf-{renommees:05}.'"
                ))
                .unwrap();
            renommees += 1;
            std::fs::write(chemin.join("commence"), "").unwrap();
        }
        db.close().unwrap();
        std::fs::write(chemin.join("renommees"), renommees.to_string()).unwrap();
        return;
    }
    for lecture_seule in [true, false] {
        let dossier = tempfile::tempdir().unwrap();
        let chemin = dossier.path().join("base");
        {
            let db = ObrainDB::open(&chemin).unwrap();
            noms(&db);
            db.close().unwrap();
        }
        let db = if lecture_seule {
            ObrainDB::open_read_only(&chemin).unwrap()
        } else {
            ObrainDB::open_shared_write(&chemin).unwrap()
        };
        let mut autre = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "contains_n_oublie_rien_de_ce_qu_un_autre_processus_ecrit",
            ])
            .env(DOSSIER, dossier.path())
            .spawn()
            .unwrap();
        while !dossier.path().join("commence").exists() {
            assert!(autre.try_wait().unwrap().is_none(), "l'autre est tombé");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        attendre_contains(&db);
        std::fs::write(dossier.path().join("assez"), "").unwrap();
        assert!(autre.wait().unwrap().success());
        let renommees = std::fs::read_to_string(dossier.path().join("renommees")).unwrap();
        let renommees: i64 = renommees.parse().unwrap();
        for i in 0..renommees {
            let cas = format!("lecture seule {lecture_seule}, écriture {i} sur {renommees}");
            let (rang, neuf) = (RENOMMEES + i, format!("neuf-{i:05}."));
            assert_eq!(contient(&db, &neuf), (vec![rang], 0), "{cas}");
            let ancien = format!("-{}", 100_000 + rang);
            assert_eq!(contient(&db, &ancien), (vec![], 0), "{cas}");
        }
    }
}
