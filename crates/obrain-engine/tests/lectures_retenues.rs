//! Une requête qui n'écrit pas ne relit pas les propriétés d'un nœud qui revient de ligne en
//! ligne (obrain-db/obrain#189).
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_core::execution::operators::lectures_resservies;
use obrain_engine::ObrainDB;

const SOURCES: i64 = 40;
const NOTES: i64 = 50;

/// `NOTES` notes, toutes liées à chacune des `SOURCES` fonctions, elles-mêmes liées au fichier.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let jouer = |requete: String| db.session().execute_cypher(&requete).unwrap();
    jouer("CREATE (:File {nom: 'f', poids: 1})".into());
    jouer(format!(
        "MATCH (f:File) UNWIND range(1, {SOURCES}) AS i CREATE (:Fn {{nom: 's' + i, poids: i}})-[:CALLS]->(f)"
    ));
    jouer(format!(
        "UNWIND range(1, {NOTES}) AS i CREATE (:Note {{nom: 'n' + i, poids: i, actif: i % 2 = 0}})"
    ));
    jouer("MATCH (n:Note), (s:Fn) CREATE (n)-[:LINKED_TO]->(s)".into());
    db
}

fn entiers(db: &ObrainDB, requete: &str) -> Vec<Option<i64>> {
    let lignes = db.session().execute_cypher(requete).unwrap().rows;
    (lignes[0].iter()).map(Value::as_int64).collect()
}

const CHEMINS: &str = "MATCH p = (n:Note)-[:LINKED_TO]->(s:Fn)-[:CALLS]->(f:File)";

/// Filtre, projection et parcours des éléments du chemin : les mêmes sommes qu'à la main.
#[test]
fn une_lecture_ne_relit_pas_ce_qui_revient() {
    let db = base();
    let avant = lectures_resservies();
    let requete = format!(
        "{CHEMINS} WHERE n.actif \
         WITH CASE WHEN n.poids > 10 THEN n.poids ELSE 0 END AS lourd, \
              reduce(t = 0, x IN nodes(p) | t + x.poids) AS poids, \
              size([r IN relationships(p) WHERE type(r) = 'CALLS' | 1]) AS appels \
         RETURN count(*), sum(lourd), sum(poids), sum(appels)"
    );
    let actives = (1..=NOTES).filter(|i| i % 2 == 0);
    let lignes = actives.clone().count() as i64 * SOURCES;
    let lourd = actives.clone().filter(|i| *i > 10).sum::<i64>() * SOURCES;
    let des_sources = (1..=SOURCES).sum::<i64>() * actives.clone().count() as i64;
    let poids = actives.sum::<i64>() * SOURCES + des_sources + lignes;
    let attendu = [lignes, lourd, poids, lignes].map(Some);
    assert_eq!(entiers(&db, &requete), attendu);
    let resservies = lectures_resservies() - avant;
    // Mille chemins de trois nœuds, 91 nœuds en tout.
    assert!(resservies > 2_900, "{resservies} lectures resservies");
}

/// Une requête qui écrit relit : elle voit ce qu'elle vient d'écrire.
#[test]
fn une_ecriture_relit_toujours() {
    let db = base();
    let avant = lectures_resservies();
    let requete = format!(
        "{CHEMINS} SET f.poids = f.poids + 1 WITH [x IN nodes(p) | x.poids] AS poids, f \
         RETURN max(last(poids)), max(f.poids)"
    );
    let attendu = 1 + NOTES * SOURCES;
    assert_eq!(entiers(&db, &requete), [Some(attendu), Some(attendu)]);
    assert_eq!(lectures_resservies(), avant);
}
