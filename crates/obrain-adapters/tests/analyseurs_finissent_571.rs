//! Chaque analyseur finit, quoi qu'on lui donne (obrain#571).
//!
//! `OPTIONAL { … } .` faisait boucler celui de SPARQL, qui remplissait la mémoire jusqu'à ce que
//! le système tue le processus. Ici, des requêtes de chaque langage sont abîmées une à une :
//! coupées, privées d'un jeton, avec un jeton en double, en trop, ou à la place d'un autre.
#![cfg(all(
    feature = "gql",
    feature = "cypher",
    feature = "sparql",
    feature = "gremlin",
    feature = "graphql",
    feature = "sql-pgq"
))]

use std::collections::BTreeSet;
use std::io::Write;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use obrain_adapters::query::{cypher, gql, graphql, gremlin, sparql, sql_pgq};

/// Une analyse prend quelques microsecondes. Après tant de regards sans que rien n'avance, un
/// toutes les 20 ms, elle boucle.
const PATIENCE: u32 = 75;

const SIGNES: &[&str] = &[
    ";", ".", ",", "|", "{", "}", "(", ")", "[", "]", "$", "@", "#", "\\", "`", "'", "\"", "é",
    "-", "--", "->", "<-", "..", "*", "+", "?", "!", "&", "%", "^", "~", "=", "<", ">", ":", "/",
    "\0", "\n", "\u{a0}",
];

/// Les jetons d'une requête, à peu près : les mots, les chaînes, et chaque autre caractère.
fn jetons(requete: &str) -> Vec<String> {
    let mut jetons = vec![String::new()];
    let mut chaine: Option<char> = None;
    for c in requete.chars() {
        let de_mot = c.is_alphanumeric() || c == '_';
        let dernier = jetons.last_mut().expect("jamais vide");
        let suite = chaine.is_some()
            || (de_mot && dernier.ends_with(|d: char| d.is_alphanumeric() || d == '_'));
        if suite {
            dernier.push(c);
        } else {
            jetons.push(c.to_string());
        }
        chaine = match chaine {
            Some(fin) if fin == c => None,
            None if c == '\'' || c == '"' => Some(c),
            autre => autre,
        };
    }
    jetons.remove(0);
    jetons
}

fn abimer(requete: &str, mots: &BTreeSet<String>, mut essayer: impl FnMut(String)) {
    let jetons = jetons(requete);
    for i in 0..jetons.len() {
        let (avant, apres) = (jetons[..i].concat(), jetons[i + 1..].concat());
        let jeton = &jetons[i];
        essayer(avant.clone());
        essayer(format!("{avant}{apres}"));
        essayer(format!("{avant}{jeton} {jeton}{apres}"));
        for mot in mots {
            essayer(format!("{avant} {mot} {jeton}{apres}"));
            essayer(format!("{avant} {mot} {apres}"));
        }
    }
}

fn finit(analyser: fn(&str) -> bool, requetes: &'static [&'static str]) {
    fn prendre<T>(verrou: &Mutex<T>) -> MutexGuard<'_, T> {
        verrou.lock().expect("aucun fil ne panique en le tenant")
    }

    let mots: BTreeSet<String> = (requetes.iter())
        .flat_map(|requete| jetons(requete))
        .filter(|jeton| !jeton.trim().is_empty())
        .chain(SIGNES.iter().map(ToString::to_string))
        .collect();
    // Le nombre de requêtes jouées, et celle qui se joue.
    let etat = Arc::new(Mutex::new((0_u64, String::new())));
    let ecrit = Arc::clone(&etat);
    let ouvrier = std::thread::spawn(move || {
        let jouer = |requete: &str| {
            let mut etat = prendre(&ecrit);
            etat.0 += 1;
            requete.clone_into(&mut etat.1);
            drop(etat);
            analyser(requete)
        };
        for requete in requetes {
            assert!(jouer(requete), "la requête intacte est refusée : {requete}");
            abimer(requete, &mots, |abimee| {
                jouer(&abimee);
            });
        }
    });

    let (mut vues, mut immobile) = (0, 0);
    while !ouvrier.is_finished() {
        std::thread::sleep(Duration::from_millis(20));
        let (jouees, requete) = &*prendre(&etat);
        immobile = if *jouees == vues { immobile + 1 } else { 0 };
        vues = *jouees;
        if immobile > PATIENCE {
            // L'analyseur ne rend pas la main, et peut remplir la mémoire : tout arrêter. Le
            // message passe à côté de la capture des tests, qui se perdrait avec le processus.
            let _ = writeln!(std::io::stderr(), "l'analyse ne finit pas : {requete}");
            std::process::abort();
        }
    }
    ouvrier.join().expect("aucune analyse ne panique");
    assert!(prendre(&etat).0 > 5_000);
}

#[test]
fn gql_finit() {
    finit(
        |requete| gql::parse(requete).is_ok(),
        &[
            "MATCH (a:P {n: 1})-[r:R|S*1..3]->(b) WHERE a.x > 1 AND NOT b.y IN [1, 2] \
             RETURN DISTINCT a.x AS x, count(*) ORDER BY x DESC SKIP 1 LIMIT 2",
            "MATCH ANY SHORTEST (a)-[:R*]->(b), (c)<-[e]-(d WHERE d.x = 1) \
             OPTIONAL MATCH (a)~[:S]~(z) RETURN a, b",
            "INSERT (:P {n: 'a', l: [1, 2], m: {k: 1.5}})-[:R {w: 1}]->(b IS Q & S)",
            "MATCH (a) SET a.x = 1, a.y = 2 REMOVE a.z, a:P RETURN a",
            "MATCH (a) DETACH DELETE a",
            "MERGE (a:P {n: 1}) ON CREATE SET a.x = 1 ON MATCH SET a.y = $p RETURN a",
            "MATCH (a) WHERE EXISTS { MATCH (a)-->(b) WHERE b.x = a.x } OR COUNT { (a)--() } > 2 \
             RETURN CASE WHEN a.x = 1 THEN 'u' ELSE 'v' END",
            "UNWIND [1, 2] AS x RETURN [y IN range(1, x) WHERE y > 1 | y * 2] AS l",
            "MATCH (a) CALL { WITH a MATCH (a)-->(b) RETURN count(b) AS n } RETURN a, n \
             UNION ALL MATCH (z) RETURN z, 1",
            "CREATE INDEX i FOR (n:P) ON (n.x)",
            "CREATE NODE TYPE P (x STRING NOT NULL, y INT64)",
            "MATCH (a) LET z = a.x RETURN z",
            "MATCH ((a)-[:R]->(b)){1,3} RETURN reduce(s = 0, x IN [1] | s + x)",
            "MATCH (a) FOREACH (x IN [1] | SET a.x = x) \
             RETURN VALUE { MATCH (b) RETURN count(b) }",
        ],
    );
}

#[test]
fn cypher_finit() {
    finit(
        |requete| cypher::parse(requete).is_ok(),
        &[
            "MATCH (a:P {n: 1})-[r:R|S*1..3]->(b) WHERE a.x > 1 AND NOT b.y IN [1, 2] \
             RETURN DISTINCT a.x AS x, count(*) ORDER BY x DESC SKIP 1 LIMIT 2",
            "MATCH p = shortestPath((a)-[:R*..5]-(b)) WHERE length(p) > 1 \
             RETURN nodes(p), [x IN nodes(p) WHERE x.y | x.z]",
            "CREATE (a:P:Q {n: 'a', l: [1, 2], m: {k: 1}})<-[:R {w: 1.5}]-(b)",
            "MATCH (a) SET a.x = 1, a += {y: 2}, a:Q REMOVE a.z, a:P DETACH DELETE a",
            "MERGE (a:P {n: 1}) ON CREATE SET a.x = 1 ON MATCH SET a.y = $p \
             RETURN a {.x, .*, z: 1}",
            "MATCH (a) WHERE EXISTS { MATCH (a)-->(b) WHERE b.x = a.x } OR COUNT { (a)--() } > 2 \
             RETURN CASE a.x WHEN 1 THEN 'u' ELSE 'v' END",
            "UNWIND [1, 2] AS x RETURN [(a)-->(b) | b.x] AS l, any(y IN [1] WHERE y > 1)",
            "MATCH (a) CALL { WITH a MATCH (a)-->(b) RETURN count(b) AS n } RETURN a, n \
             UNION ALL MATCH (z) RETURN z, 1",
            "CREATE CONSTRAINT c FOR (n:P) REQUIRE n.x IS UNIQUE",
            "CALL obrain.pagerank({d: 0.8}) YIELD node_id AS n, score RETURN n",
            "LOAD CSV WITH HEADERS FROM 'f.csv' AS l FIELDTERMINATOR ';' RETURN l",
            "MATCH (a) FOREACH (x IN [1] | SET a.x = x CREATE (:P)) \
             RETURN a.x[1..2], a.l[0], -a.x ^ 2 % 3",
            "MATCH (a) WHERE a.n STARTS WITH 'x' OR a.n =~ 'y.*' OR a.n IS NOT NULL XOR a:P \
             RETURN date({year: 2020}).year",
        ],
    );
}

#[test]
fn sparql_finit() {
    finit(
        |requete| sparql::parse(requete).is_ok(),
        &[
            "PREFIX f: <http://f/> SELECT DISTINCT ?x (COUNT(?y) AS ?c) \
             WHERE { ?x f:a ?y ; f:b 1, \"z\"@fr . OPTIONAL { ?x f:c ?z } . \
             FILTER(?y > 1 && BOUND(?z)) } \
             GROUP BY ?x HAVING(COUNT(?y) > 1) ORDER BY DESC(?x) LIMIT 3 OFFSET 1",
            "SELECT * WHERE { { ?x <p> ?y } UNION { ?x <q>/<r>* ?y } . \
             MINUS { ?x ^<s>|!(<t>|^<u>) ?y } BIND(STR(?x) AS ?s) VALUES ?x { <a> UNDEF } }",
            "SELECT ?x WHERE { GRAPH ?g { ?x a <C> } { SELECT ?x WHERE { ?x <p> [ <q> 1 ] } } \
             VALUES (?a ?b) { (1 2) (3 UNDEF) } }",
            "ASK { ?x <p> (1 2) }",
            "DESCRIBE <a>",
            "CONSTRUCT { ?x <p> ?y } WHERE { ?x <q> ?y }",
            "INSERT DATA { <a> <p> 1 . GRAPH <g> { <a> <p> <b> } }",
            "DELETE { ?x <p> ?y } INSERT { ?x <q> ?y } \
             WHERE { ?x <p> ?y FILTER NOT EXISTS { ?x <r> ?z } }",
            "COPY <a> TO <b>",
            "SELECT ?x FROM <g> FROM NAMED <h> WHERE { SERVICE <s> { ?x <p>+ ?y } \
             FILTER(?x IN (1, 2) || REGEX(?y, \"a\", \"i\")) }",
        ],
    );
}

#[test]
fn gremlin_finit() {
    finit(
        |requete| gremlin::parse(requete).is_ok(),
        &[
            "g.V().hasLabel('P').has('x', gt(1)).out('R').values('n').dedup().limit(3)",
            "g.V().or(has('x', 1), out('R')).as('a').in('S').select('a').by('n')",
            "g.V().group().by('t').by(count()).order().by('x', desc)",
            "g.E().where(inV().has('x', within(1, 2, 3))).drop()",
            "g.addV('P').property('x', 1)",
            "g.V('1').union(out(), in()).path().range(0, 5)",
        ],
    );
}

#[test]
fn graphql_finit() {
    finit(
        |requete| graphql::parse(requete).is_ok(),
        &[
            "query Q($n: Int = 1) { p(x: $n, y: [1, 2], z: {a: \"b\"}) @include(if: true) \
             { id ...F ... on P { n } } } fragment F on P { n }",
            "mutation { createP(n: \"a\") { id } }",
            "{ p(x: \"\"\"\n  un\n    deux\n\n  trois\"\"\") { n r { n } } }",
        ],
    );
}

#[test]
fn sql_pgq_finit() {
    finit(
        |requete| sql_pgq::parse(requete).is_ok(),
        &[
            "SELECT * FROM GRAPH_TABLE (MATCH (a:P)-[r:R*1..3]->(b) \
             COLUMNS (a.n AS n, b.x AS x)) ORDER BY n DESC LIMIT 3 OFFSET 1",
            "CREATE PROPERTY GRAPH g NODE TABLES (P (id BIGINT PRIMARY KEY, n VARCHAR(10))) \
             EDGE TABLES (R (s BIGINT REFERENCES P(id), t BIGINT REFERENCES P(id)))",
        ],
    );
}
