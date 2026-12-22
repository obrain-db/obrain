//! Une écriture vise l'entité que la requête désigne, ou échoue (obrain-db/obrain#511).
//!
//! Dans une liste, une carte ou le résultat d'une expression, un nœud et une arête ne
//! sont que des entiers, et les deux séries se recouvrent. `UNWIND collect(r) AS q
//! DETACH DELETE q` supprimait les NŒUDS de mêmes identifiants que les relations, sans
//! erreur.
//!
//! Chaque requête part d'une base neuve : quatre nœuds `a b c d`, trois relations
//! `(a)-[:R {c: 1 | 2 | 3}]->(b | c | d)`, donc des nœuds et des arêtes de mêmes
//! numéros. On relit ensuite TOUT le graphe, par des requêtes sans liste ni
//! expression : une écriture partie au mauvais endroit se voit d'un côté comme de
//! l'autre.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher --test ecritures_bonne_entite_511
//! ```
#![cfg(feature = "cypher")]

use obrain_common::types::{PropertyKey, Value};
use obrain_engine::ObrainDB;

const DEUX: &[&str] = &["cypher", "gql"];
/// Formes que la grammaire GQL du moteur ne lit pas : `FOREACH` y passe, pas les tranches.
const CYPHER: &[&str] = &["cypher"];

/// Tout ce que porte le graphe : les nœuds par `k`, les arêtes par `c`, et ceux qui
/// portent la marque `t`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Etat {
    noeuds: Vec<String>,
    aretes: Vec<i64>,
    noeuds_marques: Vec<String>,
    aretes_marquees: Vec<i64>,
}

fn etat(noeuds: &str, aretes: &[i64], noeuds_marques: &str, aretes_marquees: &[i64]) -> Etat {
    let mots = |s: &str| s.split_whitespace().map(str::to_string).collect();
    Etat {
        noeuds: mots(noeuds),
        aretes: aretes.to_vec(),
        noeuds_marques: mots(noeuds_marques),
        aretes_marquees: aretes_marquees.to_vec(),
    }
}

fn intact() -> Etat {
    etat("a b c d", &[1, 2, 3], "", &[])
}

fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (a:X {k: 'a', x: 2})-[:R {c: 1}]->(:X {k: 'b', x: 3}), \
                    (a)-[:R {c: 2}]->(:X {k: 'c', x: 9}), \
                    (a)-[:R {c: 3}]->(:X {k: 'd'})",
        )
        .unwrap();
    // Sans recouvrement, le test ne prouverait rien.
    let communs = &db
        .session()
        .execute_cypher("MATCH ()-[r:R]->() MATCH (x:X) WHERE id(x) = id(r) RETURN count(*)")
        .unwrap()
        .rows[0][0]
        .clone();
    assert_eq!(communs, &Value::Int64(3), "montage");
    db
}

fn relire(db: &ObrainDB) -> Etat {
    let colonne = |q: &str| -> Vec<Value> {
        db.session()
            .execute_cypher(q)
            .unwrap()
            .rows
            .into_iter()
            .map(|mut l| l.remove(0))
            .collect()
    };
    let textes = |q: &str| -> Vec<String> {
        let mut v: Vec<String> = colonne(q)
            .into_iter()
            .map(|v| match v {
                Value::String(s) => s.to_string(),
                autre => panic!("{autre:?}"),
            })
            .collect();
        v.sort();
        v
    };
    let entiers = |q: &str| -> Vec<i64> {
        let mut v: Vec<i64> = colonne(q)
            .into_iter()
            .map(|v| match v {
                Value::Int64(i) => i,
                autre => panic!("{autre:?}"),
            })
            .collect();
        v.sort_unstable();
        v
    };
    Etat {
        noeuds: textes("MATCH (n:X) RETURN n.k"),
        aretes: entiers("MATCH ()-[r:R]->() RETURN r.c"),
        noeuds_marques: textes("MATCH (n:X) WHERE n.t = 1 RETURN n.k"),
        aretes_marquees: entiers("MATCH ()-[r:R]->() WHERE r.t = 1 RETURN r.c"),
    }
}

fn verifier(langages: &[&str], requete: &str, attendu: &Etat) {
    for langage in langages {
        let db = base();
        db.session()
            .execute_language(requete, langage, None)
            .unwrap_or_else(|e| panic!("[{langage}] {requete}\n{e}"));
        assert_eq!(&relire(&db), attendu, "[{langage}] {requete}");
    }
}

/// `… rs` : les trois relations, dans l'ordre de `c`.
const LISTE: &str = "MATCH (:X)-[r:R]->(:X) WITH r ORDER BY r.c WITH collect(r) AS rs";

#[test]
fn supprimer_une_relation_sortie_d_une_liste() {
    let sans = |aretes: &[i64]| etat("a b c d", aretes, "", &[]);
    for detach in ["", "DETACH "] {
        for (langages, forme, attendu) in [
            (DEUX, "UNWIND rs AS q {D}DELETE q", sans(&[])),
            (DEUX, "UNWIND rs AS r {D}DELETE r", sans(&[])),
            (DEUX, "UNWIND tail(rs) AS q {D}DELETE q", sans(&[1])),
            (DEUX, "WITH head(rs) AS q {D}DELETE q", sans(&[2, 3])),
            (DEUX, "WITH last(rs) AS q {D}DELETE q", sans(&[1, 2])),
            (DEUX, "FOREACH (q IN rs | {D}DELETE q)", sans(&[])),
            (CYPHER, "UNWIND rs[1..] AS q {D}DELETE q", sans(&[1])),
            (CYPHER, "UNWIND rs[0..1] AS q {D}DELETE q", sans(&[2, 3])),
            (CYPHER, "WITH rs[1] AS q {D}DELETE q", sans(&[1, 3])),
            (
                CYPHER,
                "WITH rs[0..2] AS deux UNWIND deux AS q {D}DELETE q",
                sans(&[3]),
            ),
            (CYPHER, "FOREACH (q IN rs[1..] | {D}DELETE q)", sans(&[1])),
            (
                CYPHER,
                "UNWIND [y IN rs WHERE y.c > 1] AS q {D}DELETE q",
                sans(&[1]),
            ),
        ] {
            let requete = format!("{LISTE} {}", forme.replace("{D}", detach));
            verifier(langages, &requete, &attendu);
        }
        verifier(
            DEUX,
            &format!(
                "MATCH p = (:X {{k: 'a'}})-[:R]->(:X {{k: 'b'}}) \
                 UNWIND relationships(p) AS q {detach}DELETE q"
            ),
            &sans(&[2, 3]),
        );
        verifier(
            DEUX,
            &format!(
                "MATCH p = (:X {{k: 'a'}})-[:R]->(:X {{k: 'b'}}) \
                 WITH relationships(p) AS rs UNWIND rs AS q {detach}DELETE q"
            ),
            &sans(&[2, 3]),
        );
    }
}

#[test]
fn supprimer_un_noeud_sorti_d_une_liste() {
    let reste = etat("a b", &[1], "", &[]);
    for requete in [
        "MATCH (n:X) WHERE n.k > 'b' WITH collect(n) AS ns UNWIND ns AS n DETACH DELETE n",
        "MATCH (n:X) WHERE n.k > 'b' WITH collect(n) AS ns FOREACH (n IN ns | DETACH DELETE n)",
    ] {
        verifier(DEUX, requete, &reste);
    }
    verifier(
        DEUX,
        "MATCH p = (:X {k: 'a'})-[:R]->(:X {k: 'b'}) UNWIND nodes(p) AS n DETACH DELETE n",
        &etat("c d", &[], "", &[]),
    );
}

/// `SET` d'une propriété, d'une carte ajoutée, d'une carte qui remplace ; `REMOVE`.
#[test]
fn ecrire_sur_une_relation_sortie_d_une_liste_ou_d_une_expression() {
    let un = "MATCH (a:X)-[r:R]->(b:X)";
    let marquees = |aretes: &[i64]| etat("a b c d", &[1, 2, 3], "", aretes);
    let toutes = marquees(&[1, 2, 3]);
    for (langages, prefixe, forme, attendu) in [
        (DEUX, LISTE, "UNWIND rs AS q SET q.t = 1", &toutes),
        (DEUX, LISTE, "UNWIND rs AS q SET q += {t: 1}", &toutes),
        (DEUX, LISTE, "FOREACH (q IN rs | SET q.t = 1)", &toutes),
        (DEUX, un, "UNWIND [r] AS q SET q.t = 1", &toutes),
        (DEUX, un, "WITH coalesce(r, null) AS q SET q.t = 1", &toutes),
        (
            DEUX,
            un,
            "WITH CASE WHEN r.c > 0 THEN r ELSE null END AS q SET q.t = 1",
            &toutes,
        ),
        // Regroupement par une clé calculée, et valeur choisie par un agrégat.
        (
            DEUX,
            un,
            "WITH coalesce(r, null) AS q, count(*) AS n SET q.t = n",
            &toutes,
        ),
        (DEUX, un, "WITH a, max(r) AS q SET q.t = 1", &marquees(&[3])),
        // Une relation rangée dans une carte, puis dans une liste de cartes.
        (
            DEUX,
            un,
            "WITH {e: r} AS m WITH m.e AS q SET q.t = 1",
            &toutes,
        ),
        (
            DEUX,
            un,
            "WITH collect({e: r, k: b.k}) AS l UNWIND l AS m WITH m.e AS q, m.k AS k \
             SET q.t = 1",
            &toutes,
        ),
        // Une liste de listes.
        (
            DEUX,
            un,
            "WITH collect([r]) AS ll UNWIND ll AS l UNWIND l AS q SET q.t = 1",
            &toutes,
        ),
        // À travers un sous-plan corrélé, sous le même nom ou réemployé dedans.
        (
            CYPHER,
            LISTE,
            "UNWIND rs AS q CALL { WITH q SET q.t = 1 RETURN 1 AS u } RETURN u",
            &toutes,
        ),
        (
            CYPHER,
            LISTE,
            "UNWIND rs AS q CALL { WITH * SET q.t = 1 RETURN 1 AS u } RETURN u",
            &toutes,
        ),
        (
            DEUX,
            un,
            "CALL { WITH b MATCH (b)-[:R*0..1]->(y) WITH y AS r RETURN count(r) AS n } \
             SET r.t = 1",
            &toutes,
        ),
    ] {
        verifier(langages, &format!("{prefixe} {forme}"), attendu);
    }

    // REMOVE, et la carte qui remplace tout : les relations perdent `c`, les nœuds
    // gardent `x`.
    for (forme, marquees) in [("REMOVE q.c, q.x", 0), ("SET q = {t: 1}", 3)] {
        for langage in DEUX {
            let db = base();
            db.session()
                .execute_language(&format!("{LISTE} UNWIND rs AS q {forme}"), langage, None)
                .unwrap();
            for (requete, attendu) in [
                (
                    "MATCH ()-[r:R]->() WHERE r.c IS NOT NULL RETURN count(r)",
                    0,
                ),
                ("MATCH ()-[r:R]->() WHERE r.t = 1 RETURN count(r)", marquees),
                ("MATCH (n:X) WHERE n.x IS NOT NULL RETURN count(n)", 3),
                ("MATCH (n:X) WHERE n.t = 1 RETURN count(n)", 0),
            ] {
                assert_eq!(
                    db.session().execute_cypher(requete).unwrap().rows[0][0],
                    Value::Int64(attendu),
                    "[{langage}] {forme} : {requete}"
                );
            }
        }
    }
}

#[test]
fn ecrire_sur_un_noeud_sorti_d_une_liste_ou_d_une_expression() {
    let marques = |noeuds: &str| etat("a b c d", &[1, 2, 3], noeuds, &[]);
    for (langages, requete, attendu) in [
        (
            DEUX,
            "MATCH (n:X) WITH collect(n) AS ns UNWIND ns AS q SET q.t = 1",
            marques("a b c d"),
        ),
        // La liste passe par un autre nom.
        (
            DEUX,
            "MATCH (n:X) WITH collect(n) AS ns WITH ns AS m UNWIND m AS q SET q.t = 1",
            marques("a b c d"),
        ),
        (
            DEUX,
            "MATCH p = (:X {k: 'a'})-[:R]->(:X {k: 'b'}) UNWIND nodes(p) AS q SET q.t = 1",
            marques("a b"),
        ),
        (
            DEUX,
            "MATCH ()-[r:R {c: 2}]->() WITH endNode(r) AS q SET q.t = 1",
            marques("c"),
        ),
        (
            DEUX,
            "MATCH (a:X {k: 'a'})-[:R]->(b:X {k: 'd'}) UNWIND [a, b] AS q SET q.t = 1",
            marques("a d"),
        ),
        (
            CYPHER,
            "MATCH (n:X) WITH collect(n) AS ns UNWIND [y IN ns WHERE y.k <> 'a'] AS q \
             SET q.t = 1",
            marques("b c d"),
        ),
    ] {
        verifier(langages, requete, &attendu);
    }
}

/// Une clé calculée ne dit pas quel champ elle prend, mais ils sont tous des relations :
/// c'en est une. L'écriture partait sur les nœuds de mêmes numéros.
#[test]
fn une_cle_calculee_dans_une_carte() {
    let sans = etat("a b c d", &[], "", &[]);
    let marquees = etat("a b c d", &[1, 2, 3], "", &[1, 2, 3]);
    let carte = "MATCH (a:X)-[r:R]->(:X) WITH {a: r} AS m, a.k AS cle";
    for (requete, attendu) in [
        (
            format!("{carte} WITH m[cle] AS q DETACH DELETE q"),
            sans.clone(),
        ),
        (format!("{carte} WITH m[cle] AS q DELETE q"), sans.clone()),
        (
            format!("{carte} WITH m[cle] AS q SET q.t = 1"),
            marquees.clone(),
        ),
        // Une clé absente vaut NULL ; les autres restent des relations.
        (
            "MATCH (:X)-[r:R]->(b:X) WITH {b: r, d: r} AS m, b.k AS cle WITH m[cle] AS q \
             WHERE q IS NOT NULL SET q.t = 1"
                .into(),
            etat("a b c d", &[1, 2, 3], "", &[1, 3]),
        ),
        (
            "MATCH (a:X)-[r:R]->(:X) WITH {a: {b: r}} AS m, a.k AS cle WITH m[cle]['b'] AS q \
             SET q.t = 1"
                .into(),
            marquees.clone(),
        ),
        (
            "MATCH (:X)-[r:R]->(:X) WITH {a: r} AS m WITH m, keys(m) AS cles UNWIND cles AS cle \
             WITH m[cle] AS q SET q.t = 1"
                .into(),
            marquees.clone(),
        ),
        // Une relation mise dans une liste par une fonction.
        (
            "MATCH (:X)-[r:R]->(:X) WITH toList(r) AS l UNWIND l AS q SET q.t = 1".into(),
            marquees.clone(),
        ),
        (
            "MATCH (:X)-[r:R]->(:X) WITH toList(r) AS l UNWIND l AS q DELETE q".into(),
            sans.clone(),
        ),
    ] {
        verifier(DEUX, &requete, &attendu);
    }
    // `.*` ajoute les propriétés du nœud, sans toucher à la clé écrite après lui.
    verifier(
        CYPHER,
        "MATCH (a:X)-[r:R]->(:X) WITH a {.*, lien: r} AS m WITH m.lien AS q SET q.t = 1",
        &marquees,
    );
}

/// Un nom réemployé désigne ce que son DERNIER lieur lui donne.
#[test]
fn un_nom_reemploye_ou_echange_designe_sa_derniere_entite() {
    let rb = "MATCH (:X)-[r:R {c: 1}]->(b:X)";
    for (requete, attendu) in [
        (
            format!("{rb} WITH r AS b, b AS r SET b.t = 1"),
            etat("a b c d", &[1, 2, 3], "", &[1]),
        ),
        (
            format!("{rb} WITH r AS b, b AS r SET r.t = 1"),
            etat("a b c d", &[1, 2, 3], "b", &[]),
        ),
        (
            format!("{rb} WITH r AS b, b AS r DELETE b"),
            etat("a b c d", &[2, 3], "", &[]),
        ),
        (
            "MATCH ()-[r:R]->() WITH count(r) AS n MATCH (r:X {k: 'c'}) SET r.t = 1".into(),
            etat("a b c d", &[1, 2, 3], "c", &[]),
        ),
        (
            "MATCH (r:X) WITH count(r) AS n MATCH ()-[r:R {c: 1}]->() DELETE r".into(),
            etat("a b c d", &[2, 3], "", &[]),
        ),
    ] {
        verifier(DEUX, &requete, &attendu);
    }
}

/// Ce qui n'est pas une entité ne s'écrit pas : l'entier désignerait par hasard un nœud.
/// Le graphe reste intact.
#[test]
fn ce_qui_n_est_pas_une_entite_est_refuse() {
    let un = "MATCH (a:X)-[r:R]->(b:X)";
    for (requete, raison) in [
        (
            "MATCH (n:X {k: 'a'}) WITH n.x AS c DETACH DELETE c".to_string(),
            "« c » est une valeur",
        ),
        (
            "MATCH (n:X {k: 'a'}) WITH n.x AS c SET c.t = 1".into(),
            "« c » est une valeur",
        ),
        (
            "MATCH (n:X {k: 'a'}) WITH n.x AS c REMOVE c.x".into(),
            "« c » est une valeur",
        ),
        (
            "MATCH (n:X) WITH count(n) AS c DETACH DELETE c".into(),
            "« c » est une valeur",
        ),
        (
            "UNWIND [2] AS c DETACH DELETE c".into(),
            "« c » est une valeur",
        ),
        (
            format!("{un} WITH id(r) AS c DELETE c"),
            "« c » est une valeur",
        ),
        (
            format!("{un} WITH collect(r) AS rs SET rs.t = 1"),
            "« rs » est une liste",
        ),
        (
            format!("{un} WITH {{e: r}} AS m SET m.t = 1"),
            "« m » est une carte",
        ),
        // Un nœud et une relation dans la même liste : rien ne les distingue plus.
        (
            format!("{un} UNWIND [b, r] AS q DETACH DELETE q"),
            "« q » peut désigner un nœud, une relation ou autre chose",
        ),
        (
            format!("{un} WITH CASE WHEN r.c = 1 THEN r ELSE b END AS q SET q.t = 1"),
            "« q » peut désigner un nœud, une relation ou autre chose",
        ),
        // Une clé calculée peut donner l'un ou l'autre.
        (
            format!("{un} WITH {{a: r, b: b}} AS m, a.k AS cle WITH m[cle] AS q SET q.t = 1"),
            "« q » peut désigner un nœud, une relation ou autre chose",
        ),
        (
            format!("{un} WITH {{a: r, b: b}} AS m, a.k AS cle WITH m[cle] AS q DETACH DELETE q"),
            "« q » peut désigner un nœud, une relation ou autre chose",
        ),
        // Le résultat d'un calcul, quel que soit son nom.
        (
            format!("{un} WITH sign(r.c) AS c SET c.t = 1"),
            "« c » est une valeur",
        ),
        (
            "MATCH (n:X {k: 'a'}), (m:X {k: 'b'}) WITH n[m.k] AS c DETACH DELETE c".into(),
            "« c » est une valeur",
        ),
        (
            "MATCH p = (:X {k: 'a'})-[:R]->(:X {k: 'b'}) DETACH DELETE p".into(),
            "« p » est un chemin",
        ),
        // Une relation n'a ni étiquette ni relation à elle.
        (format!("{un} SET r:Y"), "« r » est une relation"),
        (format!("{un} REMOVE r:X"), "« r » est une relation"),
        (
            format!("{un} WITH collect(r) AS rs UNWIND rs AS q SET q:Y"),
            "« q » est une relation",
        ),
        (
            format!("{un} CREATE (b)-[:S]->(r)"),
            "« r » est une relation",
        ),
        (
            format!("{un} WITH b, r AS q MERGE (q)-[:S]->(b)"),
            "« q » est une relation",
        ),
        (
            "MATCH (n:X) WITH n, n.x AS c CREATE (n)-[:S]->(c)".into(),
            "« c » est une valeur",
        ),
    ] {
        for langage in DEUX {
            let db = base();
            let Err(erreur) = db.session().execute_language(&requete, langage, None) else {
                panic!("[{langage}] acceptée : {requete}");
            };
            assert!(
                erreur.to_string().contains(raison),
                "[{langage}] {requete}\n{erreur}"
            );
            assert_eq!(relire(&db), intact(), "[{langage}] {requete}");
            let y = db
                .session()
                .execute_cypher("MATCH (n:Y) RETURN count(n)")
                .unwrap()
                .rows[0][0]
                .clone();
            assert_eq!(y, Value::Int64(0), "[{langage}] {requete}");
        }
    }
}

/// `UNWIND` déroule la liste demandée, quelle que soit l'expression : il prenait la
/// première colonne de l'entrée pour une tranche, un `CASE`, une compréhension ou une
/// concaténation.
#[test]
fn unwind_evalue_toute_expression() {
    for (langages, requete, attendu) in [
        (
            DEUX,
            "MATCH (n:X) WITH collect(n) AS ns UNWIND ns + ns AS q RETURN count(*)",
            8,
        ),
        (
            DEUX,
            "MATCH (n:X) UNWIND CASE WHEN n.k = 'a' THEN [1, 2] ELSE [] END AS i RETURN count(*)",
            2,
        ),
        (
            DEUX,
            "MATCH (n:X) UNWIND CASE WHEN n.k < 'c' THEN [n.k] ELSE ['x', 'y'] END AS i \
             RETURN count(*)",
            6,
        ),
        (
            DEUX,
            "MATCH (n:X {k: 'a'}) WITH [1, 2, 3] AS l UNWIND [y IN l WHERE y > 1] AS i \
             RETURN count(*)",
            2,
        ),
        (
            CYPHER,
            "WITH [1, 2, 3] AS l UNWIND l[1..] AS i RETURN sum(i)",
            5,
        ),
        (
            CYPHER,
            "WITH [[1, 2], [3, 4, 5]] AS l UNWIND l[1] AS i RETURN sum(i)",
            12,
        ),
        // Sans clause avant lui.
        (DEUX, "UNWIND [1, 2] + [3] AS i RETURN sum(i)", 6),
        (DEUX, "UNWIND range(1, 4) AS i RETURN sum(i)", 10),
    ] {
        for langage in langages {
            let obtenu = base()
                .session()
                .execute_language(requete, langage, None)
                .unwrap_or_else(|e| panic!("[{langage}] {requete}\n{e}"))
                .rows;
            assert_eq!(
                obtenu,
                vec![vec![Value::Int64(attendu)]],
                "[{langage}] {requete}"
            );
        }
    }
    // L'écriture conditionnelle usuelle de Cypher.
    verifier(
        DEUX,
        "MATCH (n:X) FOREACH (x IN CASE WHEN n.k = 'a' THEN [1] ELSE [] END | SET n.t = 1)",
        &etat("a b c d", &[1, 2, 3], "a", &[]),
    );
}

/// Un nom qui désigne une entité la rend au `RETURN`, plus son identifiant brut.
#[test]
fn return_rend_l_entite_que_le_nom_designe() {
    let a = |v: &Value, cle: &str| match v {
        Value::Map(m) => m.get(&PropertyKey::new(cle)).cloned(),
        autre => panic!("une entité attendue, obtenu {autre:?}"),
    };
    let un = "MATCH p = (n:X {k: 'a'})-[r:R]->(b:X {k: 'c'})";
    for langage in DEUX {
        for (forme, arete) in [
            ("WITH collect(r) AS rs UNWIND rs AS q RETURN q", true),
            ("WITH collect(r) AS rs WITH head(rs) AS q RETURN q", true),
            ("UNWIND relationships(p) AS q RETURN q", true),
            ("WITH coalesce(r, null) AS q RETURN q, 1 AS un", true),
            ("WITH r AS b, b AS r RETURN b", true),
            ("WITH r AS b, b AS r RETURN r", false),
            ("WITH collect(b) AS bs UNWIND bs AS q RETURN q", false),
            ("UNWIND [b] AS q RETURN q, q.k AS k", false),
            ("CALL { WITH b RETURN b AS q } RETURN q", false),
            ("CALL { WITH r RETURN r AS q } RETURN q", true),
        ] {
            let requete = format!("{un} {forme}");
            let ligne = base()
                .session()
                .execute_language(&requete, langage, None)
                .unwrap_or_else(|e| panic!("[{langage}] {requete}\n{e}"))
                .rows
                .remove(0);
            let (cle, valeur) = if arete {
                ("c", Value::Int64(2))
            } else {
                ("k", Value::String("c".into()))
            };
            assert_eq!(a(&ligne[0], cle), Some(valeur), "[{langage}] {requete}");
            assert_eq!(
                a(&ligne[0], "_type").is_some(),
                arete,
                "[{langage}] {requete}"
            );
        }
    }
}
