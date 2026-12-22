//! `=~` et `LIKE` ne recompilent plus leur motif à chaque ligne
//! (obrain-db/obrain#189, reste relevé le 21/11 sur `topo_03`).
//!
//! L'opérateur de filtre reçoit le motif comme une valeur, ligne par ligne, et
//! compilait la regex à chaque fois : sur les 34 516 fichiers de `topo_03`,
//! 34 516 compilations du même motif. Les regex compilées sont maintenant
//! gardées par fil.
//!
//! On compte le TRAVAIL, pas les millisecondes : le nombre de compilations ne
//! doit plus suivre le nombre de lignes. Le compteur est global au processus ;
//! ce fichier ne porte donc qu'UN test, pour que rien d'autre ne compile de
//! regex pendant la mesure.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher --test regex_compilee_une_fois_189
//! ```

#![cfg(feature = "cypher")]

use std::collections::HashMap;

use obrain_common::types::Value;
use obrain_core::execution::operators::compilations_de_regex;
use obrain_engine::ObrainDB;

/// Nombre de fichiers : assez pour que « une compilation par ligne » et
/// « une compilation par fil » ne se confondent pas.
const N: i64 = 5_000;

/// Plafond de compilations admis pour UNE requête : une par fil d'exécution au
/// plus, et l'on ne connaît pas leur nombre ici. Cent fois moins que `N`.
const PLAFOND: u64 = 50;

/// Les entiers de 1 à 5 000 dont l'écriture décimale commence par `chiffre` :
/// 1 à un chiffre, 10 à deux, 100 à trois, 1 000 à quatre.
const ATTENDUS: i64 = 1_111;

#[test]
fn le_nombre_de_compilations_ne_suit_plus_le_nombre_de_lignes() {
    let db = ObrainDB::new_in_memory();
    let s = db.session();
    s.execute_cypher(&format!(
        "UNWIND range(1, {N}) AS i CREATE (:File {{path: 'f' + toString(i)}})"
    ))
    .unwrap();

    let compte = |lignes: Vec<Vec<Value>>| lignes[0][0].clone();
    let mesurer = |nom: &str, requete: &mut dyn FnMut() -> Value| {
        let avant = compilations_de_regex();
        let rendu = requete();
        let faites = compilations_de_regex() - avant;
        assert_eq!(rendu, Value::Int64(ATTENDUS), "{nom} : résultat");
        assert!(
            (1..=PLAFOND).contains(&faites),
            "{nom} : {faites} compilations pour {N} lignes (attendu : entre 1 et {PLAFOND})"
        );
        faites
    };

    // `=~` avec un motif littéral.
    let litteral = mesurer("=~ littéral", &mut || {
        compte(
            s.execute_cypher("MATCH (f:File) WHERE f.path =~ 'f1[0-9]*' RETURN count(f)")
                .unwrap()
                .rows,
        )
    });

    // `=~` avec un paramètre : le traducteur ancre par `'^(?:' || $rs || ')$'`,
    // une chaîne reconstruite à chaque ligne mais toujours la même.
    let parametre = mesurer("=~ paramètre", &mut || {
        let params = HashMap::from([("rs".to_string(), Value::from("f2[0-9]*"))]);
        compte(
            db.execute_cypher_with_params(
                "MATCH (f:File) WHERE f.path =~ $rs RETURN count(f)",
                params,
            )
            .unwrap()
            .rows,
        )
    });

    // `LIKE` (GQL) : le motif est d'abord traduit en regex, puis gardé de même.
    let like = mesurer("LIKE", &mut || {
        compte(
            s.execute("MATCH (f:File) WHERE f.path LIKE 'f3%' RETURN count(f)")
                .unwrap()
                .rows,
        )
    });

    // Rejouer la même requête ne recompile rien sur un fil qui l'a déjà vue :
    // jamais plus que la première fois.
    let rejoue = {
        let avant = compilations_de_regex();
        let rendu = compte(
            s.execute_cypher("MATCH (f:File) WHERE f.path =~ 'f1[0-9]*' RETURN count(f)")
                .unwrap()
                .rows,
        );
        assert_eq!(rendu, Value::Int64(ATTENDUS));
        compilations_de_regex() - avant
    };
    assert!(
        rejoue <= litteral,
        "rejouer la requête a compilé {rejoue} fois, contre {litteral} la première"
    );

    eprintln!(
        "compilations pour {N} lignes — =~ littéral : {litteral}, =~ paramètre : {parametre}, \
         LIKE : {like}, =~ littéral rejoué : {rejoue}"
    );
}
