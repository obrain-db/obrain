//! Une session ne lit pas ce qu'une autre transaction n'a pas validé, et lit ses propres
//! écritures (obrain#532).
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::{ObrainDB, Session};

/// Un petit graphe où chaque écriture ci-dessous change au moins une lecture.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let s = db.session();
    s.execute_cypher(
        "CREATE (a:N {k: 1, v: 0, nom: 'un'})-[:R {p: 1}]->(b:N {k: 2, v: 10, nom: 'deux'}), \
         (b)-[:R {p: 2}]->(c:N:M {k: 3, v: 20, nom: 'trois'}), (a)-[:S]->(c), \
         (d:Seul {k: 4, v: 30, nom: 'quatre'}), (:Boucle {k: 7, v: 1})-[:R {p: 1}]->(:N {k: 8}), \
         (e:Boucle {k: 9})-[:R {p: 4}]->(e)",
    )
    .unwrap();
    db
}

/// Des lectures de toutes les formes : parcours, filtres, raccourcis de comptage, agrégats,
/// tris, sous-requêtes, chemins.
const LECTURES: &[&str] = &[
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
const ECRITURES: &[&[&str]] = &[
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
const VOISINE: &[&str] = &[
    "CREATE (:N:M {k: 90, v: 5, nom: 'voisin'})-[:R {p: 1}]->(:Seul {k: 91, v: 0})",
    "MATCH (n:N {k: 90}) SET n.v = 6",
    "CREATE (:Boucle {k: 92})",
    "MATCH (n:Boucle {k: 92}) DELETE n",
];

fn lire(s: &Session) -> Vec<Vec<Vec<Value>>> {
    LECTURES
        .iter()
        .map(|q| {
            s.execute_cypher(q)
                .unwrap_or_else(|e| panic!("{q} : {e}"))
                .rows
        })
        .collect()
}

fn egales(contexte: &str, obtenu: &[Vec<Vec<Value>>], attendu: &[Vec<Vec<Value>>]) {
    for (q, (o, a)) in LECTURES.iter().zip(obtenu.iter().zip(attendu)) {
        assert_eq!(o, a, "{contexte}\n{q}");
    }
}

/// Chaque écriture, laissée en attente : les autres sessions lisent la base d'avant, celle qui
/// écrit lit la sienne ; puis `ROLLBACK` ou `COMMIT`.
fn matrice(preparer: impl Fn(&ObrainDB)) {
    for ecriture in ECRITURES {
        for (valider, voisine) in [(false, false), (true, false), (false, true), (true, true)] {
            let db = base();
            preparer(&db);
            // Ce que la même écriture, validée d'emblée, donne à lire.
            let temoin = base();
            preparer(&temoin);
            for q in *ecriture {
                temoin.session().execute_cypher(q).unwrap();
            }
            // Lu sur une autre base : ici, la PREMIÈRE lecture — celle qui bâtit les index —
            // se fait pendant que l'écriture est en attente.
            let intacte = base();
            preparer(&intacte);
            let (avant, apres) = (lire(&intacte.session()), lire(&temoin.session()));

            let mut plus_ancienne = db.session();
            plus_ancienne.begin_transaction().unwrap();
            // Une troisième transaction, ouverte de bout en bout, écrit un peu de tout.
            let mut autre = db.session();
            if voisine {
                autre.begin_transaction().unwrap();
                for q in VOISINE {
                    autre.execute_cypher(q).unwrap();
                }
            }
            let mut ecrivain = db.session();
            ecrivain.begin_transaction().unwrap();
            for q in *ecriture {
                ecrivain.execute_cypher(q).unwrap();
            }
            let mut plus_recente = db.session();
            plus_recente.begin_transaction().unwrap();
            let c = |qui: &str| format!("{ecriture:?} en attente (voisine : {voisine}), {qui}");
            egales(&c("celle qui écrit"), &lire(&ecrivain), &apres);
            egales(&c("sans transaction"), &lire(&db.session()), &avant);
            egales(&c("ouverte avant"), &lire(&plus_ancienne), &avant);
            egales(&c("ouverte après"), &lire(&plus_recente), &avant);

            if valider {
                ecrivain.commit().unwrap();
                egales(&c("puis validée"), &lire(&db.session()), &apres);
            } else {
                ecrivain.rollback().unwrap();
                egales(&c("puis annulée"), &lire(&db.session()), &avant);
            }
            if voisine {
                autre.rollback().unwrap();
                let attendu = if valider { &apres } else { &avant };
                egales(&c("la voisine annulée"), &lire(&db.session()), attendu);
            }
        }
    }
}

#[test]
fn matrice_sans_index() {
    matrice(|_| {});
}

#[test]
fn matrice_avec_index() {
    matrice(|db| {
        for cle in ["k", "v", "nom"] {
            db.create_property_index(cle);
        }
    });
}

/// Une écriture HORS transaction est validée à l'instant, même sur une propriété qu'une
/// transaction ouverte a changée.
#[test]
fn une_ecriture_directe_se_lit_par_dessus_une_attente() {
    let db = ObrainDB::new_in_memory();
    let id = db.create_node(&["N"]);
    db.set_node_property(id, "v", Value::Int64(0));
    let mut ecrivain = db.session();
    ecrivain.begin_transaction().unwrap();
    ecrivain.execute_cypher("MATCH (n:N) SET n.v = 5").unwrap();
    db.set_node_property(id, "v", Value::Int64(9));
    let lu = db
        .session()
        .execute_cypher("MATCH (n:N) RETURN n.v")
        .unwrap();
    assert_eq!(lu.rows, [[Value::Int64(9)]]);
}

/// Des transactions s'ouvrent, écrivent et s'annulent pendant que d'autres sessions lisent :
/// rien de ce qui n'est jamais validé ne se lit, même un instant.
#[test]
fn sous_charge_rien_d_annule_ne_se_lit() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let db = ObrainDB::new_in_memory();
    db.create_property_index("v");
    db.session()
        .execute_cypher(
            "UNWIND range(1, 200) AS i CREATE (:N {k: i, v: 1})-[:R {p: 1}]->(:N {k: -i, v: 1})",
        )
        .unwrap();
    let fini = AtomicBool::new(false);
    /// Arrête les écrivains aussi quand une assertion échoue : `scope` les attend.
    struct Fin<'a>(&'a AtomicBool);
    impl Drop for Fin<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    std::thread::scope(|scope| {
        let _fin = Fin(&fini);
        for fil in 0..2 {
            let (db, fini) = (&db, &fini);
            scope.spawn(move || {
                let mut s = db.session();
                let mut i = 0;
                while !fini.load(Ordering::Relaxed) {
                    i += 1;
                    let k = 1 + fil * 100 + i % 100;
                    s.begin_transaction().unwrap();
                    for q in [
                        format!("MATCH (n:N {{k: {k}}}) SET n.v = 666, n:Sale"),
                        format!("CREATE (:Sale:N {{k: {k}, v: 666}})"),
                        format!("MATCH (n:N {{k: {k}}})-[r:R]->() SET r.p = 666 DELETE r"),
                        format!("MATCH (n:N {{k: -{k}}}) DETACH DELETE n"),
                    ] {
                        s.execute_cypher(&q).unwrap();
                    }
                    s.rollback().unwrap();
                }
            });
        }
        let s = db.session();
        let entier = |q: &str| s.execute_cypher(q).unwrap().rows[0][0].as_int64().unwrap();
        for _ in 0..300 {
            for (q, attendu) in [
                ("MATCH (n:N) RETURN count(n)", 400),
                ("MATCH (n) RETURN count(n)", 400),
                ("MATCH (n:Sale) RETURN count(n)", 0),
                ("MATCH (n:N {v: 666}) RETURN count(n)", 0),
                ("MATCH (n:N) RETURN sum(n.v)", 400),
                ("MATCH ()-[r]->() RETURN count(r)", 200),
                ("MATCH (:N)-[r:R]->(:N) RETURN sum(r.p)", 200),
                (
                    "MATCH (n:N) WHERE n.k > 0 RETURN sum(count { (n)-[:R]->() })",
                    200,
                ),
            ] {
                assert_eq!(entier(q), attendu, "{q}");
            }
        }
    });
}
