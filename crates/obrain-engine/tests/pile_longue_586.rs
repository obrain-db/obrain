//! Une requête longue ne déborde plus la pile d'un fil de travail (obrain#586).
//!
//! Chaque forme est une écriture qui s'empile sans crochets : un opérateur répété, une suite
//! de clauses, un long motif. Elle est jouée sur un fil de 2 Mio, la pile que reçoit un fil de
//! `std::thread` ou de tokio, dans un processus à part : un débordement de pile arrête ce
//! processus-là, et le test le dit au lieu de s'arrêter avec lui.
//!
//! Sans le correctif, toutes ces formes débordent, sauf celles que leur commentaire signale.
#![cfg(not(target_arch = "wasm32"))]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// Le nom de la forme que ce processus doit jouer, quand il est l'enfant d'un test.
const ENFANT: &str = "OBRAIN_PILE_586_FORME";

/// Ce que la base contient : deux nœuds `N` (`id` 1 et 2, `a` 1 et 2) et une relation `T`.
const BASE: &str = "INSERT (:N {id: 1, a: 1})-[:T]->(:N {id: 2, a: 2})";

/// Joue `requete` deux fois, la seconde depuis le cache de plans, puis ferme la session et la
/// base : le plan gardé en cache se libère là aussi. Une requête qui écrit `$un` reçoit ce
/// paramètre.
fn jouer(langue: &'static str, requete: &str) -> String {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    session.execute(BASE).unwrap();
    let parametres = requete
        .contains("$un")
        .then(|| std::collections::HashMap::from([("un".to_string(), Value::Int64(1))]));
    let rendus: Vec<String> = (0..2)
        .map(
            |_| match session.execute_language(requete, langue, parametres.clone()) {
                Ok(rendu) => match rendu.rows.as_slice() {
                    [ligne] => match ligne.as_slice() {
                        [Value::Int64(n)] => format!("un entier : {n}"),
                        [Value::Bool(b)] => format!("un booléen : {b}"),
                        [Value::String(s)] => format!("un texte de {} octets", s.len()),
                        _ => "une ligne".to_string(),
                    },
                    lignes => format!("{} lignes", lignes.len()),
                },
                Err(erreur) => format!("erreur : {erreur}"),
            },
        )
        .collect();
    drop(session);
    drop(db);
    rendus.join(" / ")
}

/// Ce que `corps` rend quand il est joué dans un processus à part, sur un fil de 2 Mio.
/// `None` dans ce processus-là, qui l'écrit pour son parent.
fn rendu_d_un_enfant(nom: &str, corps: impl FnOnce() -> String + Send + 'static) -> Option<String> {
    if std::env::var(ENFANT).is_ok_and(|forme| forme == nom) {
        let rendu = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(corps)
            .unwrap()
            .join()
            .expect("le fil s'est arrêté");
        println!("RENDU {rendu}");
        return None;
    }
    let sortie = std::process::Command::new(std::env::current_exe().unwrap())
        .args([nom, "--exact", "--nocapture", "--test-threads=1"])
        .env(ENFANT, nom)
        .output()
        .expect("lancer le processus enfant");
    let (lu, erreurs) = (
        String::from_utf8_lossy(&sortie.stdout),
        String::from_utf8_lossy(&sortie.stderr),
    );
    assert!(
        sortie.status.success(),
        "{nom} : le processus s'est arrêté ({}).\n{}",
        sortie.status,
        erreurs.lines().rev().take(6).collect::<Vec<_>>().join("\n")
    );
    // Le banc de test écrit le nom du test devant ce que le test écrit.
    let rendu = (lu.lines())
        .find_map(|ligne| Some(ligne.split_once("RENDU ")?.1))
        .unwrap_or_else(|| panic!("{nom} : rien de rendu.\n{lu}"));
    Some(rendu.to_string())
}

/// Joue la forme `nom`, et compare ce qu'elle rend à `attendu` : le début du rendu, [`PASSE`]
/// pour tout ce qui n'est pas une erreur, ou [`ECRIT`] pour une écriture, qui ne se rejoue pas
/// à l'identique.
fn verifier(
    nom: &str,
    langue: &'static str,
    attendu: &str,
    requete: impl FnOnce() -> String + Send + 'static,
) {
    let Some(rendu) = rendu_d_un_enfant(nom, move || jouer(langue, &requete())) else {
        return;
    };
    let (premier, second) = rendu.split_once(" / ").expect("deux passages");
    if attendu == PASSE || attendu == ECRIT {
        assert!(!premier.starts_with("erreur"), "{nom} : {premier}");
    } else {
        assert!(premier.starts_with(attendu), "{nom} : {premier}");
    }
    // Le plan relu du cache rend la même chose.
    if attendu != ECRIT {
        assert_eq!(premier, second, "{nom}");
    }
}

fn suite(n: usize, motif: &str, entre: &str) -> String {
    vec![motif; n].join(entre)
}

fn numerotes(n: usize, entre: &str, f: impl Fn(usize) -> String) -> String {
    (0..n).map(f).collect::<Vec<_>>().join(entre)
}

/// Une forme : son nom, le langage, le début de ce qu'elle rend, et la requête.
macro_rules! forme {
    ($(#[$attribut:meta])* $nom:ident, $langue:expr, $attendu:expr, $requete:expr) => {
        $(#[$attribut])*
        #[test]
        fn $nom() {
            verifier(stringify!($nom), $langue, $attendu, || $requete);
        }
    };
}

const N: usize = 3_000;
const UN: &str = "un entier : 1";
const VRAI: &str = "un booléen : true";
/// La forme rend quelque chose, qui n'est pas une erreur.
const PASSE: &str = "passe";
/// La forme écrit : elle passe, et son second passage ne rend pas la même chose.
const ECRIT: &str = "écrit";

// ----------------------------------------------------------------------------------------
// GQL : jouées sous les features par défaut.
// ----------------------------------------------------------------------------------------

forme!(
    gql_ou,
    "gql",
    UN,
    format!(
        "MATCH (n:N) WHERE {} RETURN count(n)",
        suite(N, "n.id = 1", " OR ")
    )
);
forme!(
    gql_ou_dix_mille,
    "gql",
    UN,
    format!(
        "MATCH (n:N) WHERE {} RETURN count(n)",
        suite(10_000, "n.id = 1", " OR ")
    )
);
// Par `execute_with_params`.
forme!(
    gql_ou_avec_un_parametre,
    "gql",
    UN,
    format!(
        "MATCH (n:N) WHERE {} RETURN count(n)",
        suite(N, "n.id = $un", " OR ")
    )
);
forme!(
    gql_et,
    "gql",
    UN,
    format!(
        "MATCH (n:N) WHERE {} RETURN count(n)",
        suite(N, "n.id = 1", " AND ")
    )
);
forme!(
    gql_xor,
    "gql",
    "un entier : 0",
    format!(
        "MATCH (n:N) WHERE {} RETURN count(n)",
        suite(N, "n.id = 1", " XOR ")
    )
);
forme!(
    gql_non,
    "gql",
    VRAI,
    format!("RETURN {} true", suite(N, "NOT", " "))
);
forme!(
    gql_plus,
    "gql",
    "un entier : 3000",
    format!("RETURN {}", suite(N, "1", " + "))
);
forme!(
    gql_plus_sans_blanc,
    "gql",
    "un entier : 3000",
    format!("RETURN {}", suite(N, "1", "+"))
);
forme!(
    gql_moins,
    "gql",
    "un entier : -2998",
    format!("RETURN {}", suite(N, "1", " - "))
);
forme!(
    gql_moins_sans_blanc,
    "gql",
    "un entier : -2998",
    format!("RETURN {}", suite(N, "1", "-"))
);
forme!(
    gql_fois,
    "gql",
    UN,
    format!("RETURN {}", suite(N, "1", " * "))
);
forme!(
    gql_divise,
    "gql",
    UN,
    format!("RETURN {}", suite(N, "1", " / "))
);
forme!(
    gql_modulo,
    "gql",
    "un entier : 0",
    format!("RETURN {}", suite(N, "7", " % "))
);
forme!(
    gql_concatene,
    "gql",
    "un texte de 3000 octets",
    format!("RETURN {}", suite(N, "'a'", " || "))
);
forme!(
    gql_moins_unaire,
    "gql",
    UN,
    format!("RETURN {} 1", suite(N, "-", " "))
);
forme!(
    gql_plus_unaire,
    "gql",
    UN,
    format!("RETURN {} 1", suite(N, "+", " "))
);
forme!(
    gql_etiquettes,
    "gql",
    "un entier : 2",
    format!("MATCH (n:N) WHERE n{} RETURN count(n)", suite(N, ":N", ""))
);
// La propriété d'une valeur n'existe pas : une erreur, plus un arrêt.
forme!(
    gql_proprietes,
    "gql",
    "erreur : ",
    format!("MATCH (n:N) RETURN n{}", suite(N, ".a", ""))
);
forme!(
    gql_unwind,
    "gql",
    UN,
    numerotes(1_000, " ", |i| format!("UNWIND [1] AS a{i}")) + " RETURN count(*)"
);
forme!(
    gql_for,
    "gql",
    UN,
    numerotes(1_000, " ", |i| format!("FOR a{i} IN [1]")) + " RETURN count(*)"
);
forme!(
    gql_next,
    "gql",
    UN,
    format!("RETURN 1 AS x {}", suite(1_000, "NEXT RETURN x", " "))
);
forme!(
    gql_match,
    "gql",
    UN,
    numerotes(600, " ", |i| format!("MATCH (a{i}:N {{id: 1}})")) + " RETURN count(*)"
);
forme!(
    gql_motifs,
    "gql",
    UN,
    format!(
        "MATCH {} RETURN count(*)",
        numerotes(600, ", ", |i| format!("(a{i}:N {{id: 1}})"))
    )
);
forme!(
    gql_set_et_remove,
    "gql",
    ECRIT,
    format!(
        "MATCH (n:N {{id: 1}}) {}",
        suite(600, "SET n.a = 1 REMOVE n.zz", " ")
    )
);
forme!(
    gql_insert_de_mille_paires,
    "gql",
    ECRIT,
    format!(
        "INSERT {}",
        numerotes(1_000, ", ", |i| format!(
            "(:A {{i: {i}}})-[:R]->(:B {{i: {i}}})"
        ))
    )
);
forme!(
    gql_cent_cinquante_sauts,
    "gql",
    "un entier : 0",
    format!(
        "MATCH (a:N {{id: 1}}){}(z) RETURN count(*)",
        suite(149, "-[:T]->()", "") + "-[:T]->"
    )
);
forme!(
    gql_cent_cinquante_sauts_sans_fleche,
    "gql",
    "un entier : 0",
    format!(
        "MATCH (a:N {{id: 1}}){}(z) RETURN count(*)",
        suite(149, "--()", "") + "--"
    )
);

// Ces formes ne débordaient pas : une liste, une carte, des arguments et des colonnes se lisent
// à plat. Elles sont là pour que l'estimation, qui les compte, ne les empêche pas de se jouer.
forme!(
    gql_liste_de_dix_mille_elements,
    "gql",
    "une ligne",
    format!("RETURN [{}]", suite(10_000, "1", ", "))
);
forme!(
    gql_trois_mille_colonnes,
    "gql",
    PASSE,
    format!("RETURN {}", numerotes(N, ", ", |i| format!("{i} AS c{i}")))
);
forme!(
    gql_texte_de_cent_mille_tirets,
    "gql",
    "un texte de 100000 octets",
    format!("RETURN '{}'", "-".repeat(100_000))
);

// ----------------------------------------------------------------------------------------
// Cypher.
// ----------------------------------------------------------------------------------------

/// La requête de l'issue : mille nœuds, puis mille relations entre eux.
#[cfg(feature = "cypher")]
fn mille_noeuds_et_mille_relations() -> String {
    format!(
        "CREATE {}, {} RETURN count(*)",
        numerotes(1_000, ", ", |i| format!("(n{i}:X {{i: {i}}})")),
        numerotes(1_000, ", ", |i| format!(
            "(n{i})-[:R]->(n{})",
            (i + 1) % 1_000
        ))
    )
}

forme!(
    #[cfg(feature = "cypher")]
    cypher_la_requete_de_l_issue,
    "cypher",
    ECRIT,
    mille_noeuds_et_mille_relations()
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_ou,
    "cypher",
    UN,
    format!(
        "MATCH (n:N) WHERE {} RETURN count(n)",
        suite(N, "n.id = 1", " OR ")
    )
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_ou_avec_un_parametre,
    "cypher",
    UN,
    format!(
        "MATCH (n:N) WHERE {} RETURN count(n)",
        suite(N, "n.id = $un", " OR ")
    )
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_trente_mille_plus,
    "cypher",
    "un entier : 30000",
    format!("RETURN {}", suite(30_000, "1", "+"))
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_puissance,
    "cypher",
    PASSE,
    format!("RETURN {}", suite(N, "1", " ^ "))
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_egal,
    "cypher",
    PASSE,
    format!("RETURN {}", suite(N, "1", " = "))
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_different,
    "cypher",
    PASSE,
    format!("RETURN {}", suite(N, "1", " <> "))
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_inferieur,
    "cypher",
    PASSE,
    format!("RETURN {}", suite(N, "1", " < "))
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_expression_reguliere,
    "cypher",
    PASSE,
    format!("RETURN {}", suite(N, "'a'", " =~ "))
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_in,
    "cypher",
    PASSE,
    format!("RETURN 1 IN {}", suite(N, "[1]", " IN "))
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_is_null,
    "cypher",
    "un booléen : false",
    format!("RETURN 1 {}", suite(N, "IS NULL", " "))
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_is_not_null,
    "cypher",
    VRAI,
    format!("RETURN 1 {}", suite(N, "IS NOT NULL", " "))
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_starts_with,
    "cypher",
    PASSE,
    format!("RETURN 'a' {}", suite(N, "STARTS WITH 'a'", " "))
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_ends_with,
    "cypher",
    PASSE,
    format!("RETURN 'a' {}", suite(N, "ENDS WITH 'a'", " "))
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_contains,
    "cypher",
    PASSE,
    format!("RETURN 'a' {}", suite(N, "CONTAINS 'a'", " "))
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_rangs,
    "cypher",
    PASSE,
    format!("WITH [1] AS l RETURN l{}", suite(N, "[0]", ""))
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_tranches,
    "cypher",
    PASSE,
    format!("WITH [1, 2] AS l RETURN l{}", suite(N, "[0..2]", ""))
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_etiquettes,
    "cypher",
    "un entier : 2",
    format!("MATCH (n:N) WHERE n{} RETURN count(n)", suite(N, ":N", ""))
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_etiquettes_du_motif,
    "cypher",
    "un entier : 2",
    format!("MATCH (n{}) RETURN count(n)", suite(N, ":N", ""))
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_mille_with,
    "cypher",
    "un entier : 1001",
    format!(
        "UNWIND [1] AS x0 {} RETURN x1000",
        numerotes(1_000, " ", |i| format!("WITH x{i} + 1 AS x{}", i + 1))
    )
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_match,
    "cypher",
    UN,
    numerotes(600, " ", |i| format!("MATCH (a{i}:N {{id: 1}})")) + " RETURN count(*)"
);
forme!(
    #[cfg(feature = "cypher")]
    cypher_cent_cinquante_sauts,
    "cypher",
    "un entier : 0",
    format!(
        "MATCH (a:N {{id: 1}}){}(z) RETURN count(*)",
        suite(149, "-[:T]->()", "") + "-[:T]->"
    )
);

// ----------------------------------------------------------------------------------------
// Gremlin, SPARQL, SQL/PGQ.
// ----------------------------------------------------------------------------------------

forme!(
    #[cfg(feature = "gremlin")]
    gremlin_trois_mille_etapes,
    "gremlin",
    "0 lignes",
    format!("g.V(){}", suite(N, ".out()", ""))
);
forme!(
    #[cfg(feature = "gremlin")]
    gremlin_trois_mille_filtres,
    "gremlin",
    PASSE,
    format!("g.V(){}", suite(N, ".has('a', 1)", ""))
);
forme!(
    #[cfg(all(feature = "sparql", feature = "rdf"))]
    sparql_ou,
    "sparql",
    "0 lignes",
    format!(
        "SELECT * WHERE {{ ?s ?p ?o FILTER({}) }}",
        suite(N, "?o = 1", " || ")
    )
);
forme!(
    #[cfg(all(feature = "sparql", feature = "rdf"))]
    sparql_et,
    "sparql",
    "0 lignes",
    format!(
        "SELECT * WHERE {{ ?s ?p ?o FILTER({}) }}",
        suite(N, "?o = 1", " && ")
    )
);
forme!(
    #[cfg(all(feature = "sparql", feature = "rdf"))]
    sparql_plus,
    "sparql",
    "un entier : 3000",
    format!("SELECT ({} AS ?x) WHERE {{}}", suite(N, "1", " + "))
);
forme!(
    #[cfg(all(feature = "sparql", feature = "rdf"))]
    sparql_fois,
    "sparql",
    UN,
    format!("SELECT ({} AS ?x) WHERE {{}}", suite(N, "1", " * "))
);
forme!(
    #[cfg(feature = "sql-pgq")]
    sql_ou,
    "sql-pgq",
    UN,
    format!(
        "SELECT * FROM GRAPH_TABLE (MATCH (n:N) COLUMNS (n.id AS id)) AS t WHERE {}",
        suite(N, "t.id = 1", " OR ")
    )
);
forme!(
    #[cfg(feature = "sql-pgq")]
    sql_non,
    "sql-pgq",
    UN,
    format!(
        "SELECT * FROM GRAPH_TABLE (MATCH (n:N) COLUMNS (n.id AS id)) AS t WHERE {} t.id = 1",
        suite(N, "NOT", " ")
    )
);

// ----------------------------------------------------------------------------------------
// Le cache de plans, et une requête ordinaire.
// ----------------------------------------------------------------------------------------

/// Un plan profond gardé en cache se libère par récursion, lui aussi : quand le cache est vidé,
/// et quand une requête courte l'en fait sortir, sur la pile de cette requête-là. Un plan de
/// 30 000 niveaux se libère encore sur 2 Mio ; à 60 000, il lui faut une pile à sa mesure.
#[test]
fn un_plan_profond_sort_du_cache_sans_deborder() {
    let fait = rendu_d_un_enfant("un_plan_profond_sort_du_cache_sans_deborder", || {
        let db = ObrainDB::new_in_memory();
        let session = db.session();
        let profonde = format!("RETURN {}", suite(60_000, "1", "+"));
        session.execute(&profonde).unwrap();
        db.clear_plan_cache();
        // Le cache garde mille plans : le plus ancien sort à la mille et unième requête.
        session.execute(&profonde).unwrap();
        for i in 0..1_100 {
            session.execute(&format!("RETURN {i}")).unwrap();
        }
        "fait".to_string()
    });
    assert!(fait.is_none_or(|rendu| rendu == "fait"));
}

#[test]
fn une_requete_ordinaire_ne_change_pas() {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    session.execute(BASE).unwrap();
    let un = |lignes: Vec<Vec<Value>>| match lignes.as_slice() {
        [ligne] => ligne[0].clone(),
        autre => panic!("{autre:?}"),
    };
    assert_eq!(
        un(session.execute("MATCH (n:N) RETURN count(n)").unwrap().rows),
        Value::Int64(2)
    );
    let parametres = std::collections::HashMap::from([("id".to_string(), Value::Int64(2))]);
    let rendu = session
        .execute_with_params("MATCH (n:N) WHERE n.id = $id RETURN n.a", parametres)
        .unwrap();
    assert_eq!(un(rendu.rows), Value::Int64(2));
    // Une requête longue sans chaîne : la même, avec 600 blancs.
    let longue = format!("MATCH (n:N){}RETURN count(n)", " ".repeat(600));
    assert_eq!(un(session.execute(&longue).unwrap().rows), Value::Int64(2));
}
