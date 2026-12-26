//! Le graphe, les écritures et les lectures que comparent les tests d'isolation (obrain#532,
//! obrain#648).
#![allow(dead_code)]

use obrain_common::types::Value;
use obrain_engine::{ObrainDB, Session};

/// Prend les 64 étiquettes qui ont un bit : les suivantes passent par un ensemble (obrain#594).
pub fn prendre_les_bits(db: &ObrainDB) {
    let bits: Vec<String> = (0..64).map(|i| format!("Bit{i}")).collect();
    let s = db.session();
    s.execute_cypher(&format!("CREATE (n:{})", bits.join(":")))
        .unwrap();
    s.execute_cypher("MATCH (n:Bit0) DELETE n").unwrap();
}

/// Un petit graphe où chaque écriture ci-dessous change au moins une lecture.
pub fn remplir(db: &ObrainDB) {
    let s = db.session();
    s.execute_cypher(
        "CREATE (a:N {k: 1, v: 0, nom: 'un'})-[:R {p: 1}]->(b:N {k: 2, v: 10, nom: 'deux'}), \
         (b)-[:R {p: 2}]->(c:N:M {k: 3, v: 20, nom: 'trois'}), (a)-[:S]->(c), \
         (d:Seul {k: 4, v: 30, nom: 'quatre'}), (:Boucle {k: 7, v: 1})-[:R {p: 1}]->(:N {k: 8}), \
         (e:Boucle {k: 9})-[:R {p: 4}]->(e)",
    )
    .unwrap();
}

/// Des lectures de toutes les formes : parcours, filtres, raccourcis de comptage, agrégats,
/// tris, sous-requêtes, chemins.
pub const LECTURES: &[&str] = &[
    "MATCH (n) RETURN count(n)",
    "MATCH (n) RETURN count(*)",
    "MATCH (n:N) RETURN count(n)",
    "MATCH (n:M) RETURN count(n)",
    "MATCH ()-[r]->() RETURN count(r)",
    "MATCH ()-[r:R]->() RETURN count(r)",
    "MATCH ()-[r]->() RETURN type(r) AS t, count(*) AS c ORDER BY t",
    "MATCH (n) RETURN labels(n) AS l, count(*) AS c ORDER BY l",
    "MATCH (n) RETURN DISTINCT labels(n) AS l ORDER BY l",
    "MATCH (n) RETURN n.k AS k, n.v AS v, n.nom AS nom, n.neuf AS neuf ORDER BY k",
    "MATCH (n) RETURN properties(n) AS p, n.k AS k ORDER BY k",
    "MATCH (n) RETURN keys(n) AS p, n.k AS k ORDER BY k",
    "MATCH (n:N) RETURN n.k AS k, labels(n) AS l ORDER BY k",
    "MATCH (n:M) RETURN n.k AS k ORDER BY k",
    "MATCH (n:N {k: 1}) RETURN n.v",
    "MATCH (n:N) WHERE n.v = 5 RETURN n.k",
    "MATCH (n:N) WHERE n.v = 0 RETURN n.k",
    "MATCH (n) WHERE n.v = 0 RETURN n.k",
    "MATCH (n) WHERE n.v > 4 AND n.v < 25 RETURN n.k AS k ORDER BY k",
    "MATCH (n:N) WHERE n.v IN [0, 5, 10] RETURN n.k AS k ORDER BY k",
    "MATCH (n:N) WHERE n.nom CONTAINS 'u' RETURN n.k AS k ORDER BY k",
    "MATCH (n) WHERE n.nom STARTS WITH 'un' RETURN n.k",
    "MATCH (n) WHERE n.neuf IS NOT NULL RETURN n.k",
    "MATCH (n:N) RETURN min(n.v), max(n.v), sum(n.v), avg(n.v), count(n.v)",
    "MATCH (n) RETURN max(n.v), min(n.v)",
    "MATCH (n) RETURN n.k ORDER BY n.v DESC LIMIT 2",
    "MATCH (n:N) RETURN n.k ORDER BY n.v LIMIT 1",
    "MATCH (n) RETURN count(DISTINCT n.v)",
    "MATCH (a)-[r:R]->(b) RETURN a.k AS a, r.p AS p, b.k AS b ORDER BY a, b",
    "MATCH (a)<-[r]-(b) RETURN a.k AS a, type(r) AS t, b.k AS b ORDER BY a, b, t",
    "MATCH (a:N {k: 1})-[]-(b) RETURN b.k AS b ORDER BY b",
    "MATCH (a:N {k: 1})-[*1..3]->(b) RETURN b.k AS b ORDER BY b",
    "MATCH p = shortestPath((a:N {k: 1})-[:R*]->(b:N {k: 3})) RETURN length(p)",
    "MATCH (n) RETURN n.k AS k, count { (n)-->() } AS o, count { (n)<--() } AS i ORDER BY k",
    "MATCH (n:N) RETURN n.k AS k, count { (n)-[:R]->() } AS o ORDER BY k",
    "MATCH (n:N) WHERE (n)-[:R]->(:M) RETURN n.k",
    "MATCH (n) WHERE NOT (n)--() RETURN n.k AS k ORDER BY k",
    "MATCH (n) OPTIONAL MATCH (n)-[:S]->(m) RETURN n.k AS k, m.k AS m ORDER BY k",
    "MATCH (n:N) RETURN n.k AS k, size([(n)-[:R]->(m) | m.v]) AS t ORDER BY k",
    "MATCH ()-[r:R]->() WHERE r.p = 1 RETURN count(r)",
    "MATCH ()-[r:R]->() RETURN sum(r.p)",
    "MATCH (n:Boucle)-[r]-() RETURN n.k AS k, count(r) AS c ORDER BY k",
    "MATCH (n:Seul)-[r]-() RETURN count(r)",
];

/// Des écritures de chaque genre, seules ou mêlées.
pub const ECRITURES: &[&[&str]] = &[
    &["CREATE (:N {k: 5, v: 5, nom: 'cinq'})"],
    &["CREATE (:M {k: 5, v: 1})-[:R {p: 9}]->(:N {k: 6, v: 99})"],
    &["MATCH (a:N {k: 3}), (b:N {k: 1}) CREATE (a)-[:R {p: 7}]->(b)"],
    &["MATCH (a:Seul), (b:N {k: 1}) CREATE (a)-[:S]->(b)"],
    &["MATCH (n:N {k: 1}) SET n.v = 5"],
    &["MATCH (n:N {k: 1}) SET n.v = 50, n.nom = 'autre', n.neuf = true"],
    &["MATCH (n:N {k: 1}) REMOVE n.v"],
    &["MATCH (n:N {k: 1}) SET n = {k: 1}"],
    &["MATCH (n) SET n.v = 7"],
    &["MATCH ()-[r:R]->() SET r.p = 40"],
    &["MATCH ()-[r:R {p: 1}]->() REMOVE r.p"],
    &["MATCH (n:N {k: 1}) SET n:M"],
    &["MATCH (n:M) REMOVE n:M"],
    &["MATCH (n:N) SET n:M:Neuf"],
    &["MATCH (n:Seul) DELETE n"],
    &["MATCH ()-[r:R {p: 1}]->() DELETE r"],
    &["MATCH ()-[r]->() DELETE r"],
    &["MATCH (n:N {k: 2}) DETACH DELETE n"],
    &["MATCH (n) DETACH DELETE n"],
    &[
        "MATCH (n:N {k: 1}) SET n.v = 5, n:M",
        "MATCH (n:N {k: 1}) DETACH DELETE n",
        "CREATE (:N {k: 1, v: 1000})",
    ],
    &[
        "MATCH (n:N {k: 3}) SET n.v = 5",
        "MATCH (a:N {k: 3})<-[r]-() DELETE r",
        "MATCH (a:N {k: 3}), (b:Seul) CREATE (b)-[:R {p: 3}]->(a)",
        "MATCH (n:Seul) SET n.k = 44 REMOVE n:Seul",
    ],
];

/// N'écrit sur rien de ce que les [`ECRITURES`] touchent : pas de conflit.
pub const VOISINE: &[&str] = &[
    "CREATE (:N:M {k: 90, v: 5, nom: 'voisin'})-[:R {p: 1}]->(:Seul {k: 91, v: 0})",
    "MATCH (n:N {k: 90}) SET n.v = 6",
    "CREATE (:Boucle {k: 92})",
    "MATCH (n:Boucle {k: 92}) DELETE n",
];

pub fn lire(s: &Session) -> Vec<Vec<Vec<Value>>> {
    LECTURES
        .iter()
        .map(|q| {
            s.execute_cypher(q)
                .unwrap_or_else(|e| panic!("{q} : {e}"))
                .rows
        })
        .collect()
}

pub fn egales(contexte: &str, obtenu: &[Vec<Vec<Value>>], attendu: &[Vec<Vec<Value>>]) {
    for (q, (o, a)) in LECTURES.iter().zip(obtenu.iter().zip(attendu)) {
        assert_eq!(o, a, "{contexte}\n{q}");
    }
}
