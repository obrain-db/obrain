//! L'index d'égalité qui manque, et le choix entre deux clés d'un même nœud
//! (obrain-db/obrain#189, rejeu des requêtes de Project Orchestrator sur sa base : 3,9 M de
//! nœuds).
//!
//! * `MATCH (a:Alert {id: $id})` balaie quelques milliers de nœuds en 30 ms. La deuxième
//!   demande bâtissait l'index de `id` : une lecture de toute la base, 20 à 40 s, dans la
//!   requête.
//! * `EXISTS { MATCH (f:File {project_id: $p}) WHERE f.path = x.file_path }` relisait tous les
//!   fichiers du projet pour chaque `x`, alors que `path` en désigne un.
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_core::execution::operators::{noeuds_balayes, noeuds_enumeres};
use obrain_engine::ObrainDB;

/// Combien de nœuds une requête lit par un balayage ou par une liste, et ses lignes triées.
fn jouer(db: &ObrainDB, requete: &str) -> (Vec<String>, u64) {
    let avant = noeuds_balayes() + noeuds_enumeres();
    let r = (db.session().execute_cypher(requete)).unwrap_or_else(|e| panic!("{requete}\n{e}"));
    let lus = noeuds_balayes() + noeuds_enumeres() - avant;
    let mut lignes: Vec<String> = r.rows.iter().map(|l| format!("{l:?}")).collect();
    lignes.sort();
    (lignes, lus)
}

const FICHIERS: usize = 300;
const FONCTIONS: usize = 4;

/// Un projet de `FICHIERS` fichiers, et les fonctions de chacun, dont une sur deux n'a pas de
/// projet.
fn projet(indexes: &[&str]) -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    for propriete in indexes {
        db.create_property_index(propriete);
    }
    for f in 0..FICHIERS {
        let chemin = Value::from(format!("/src/f{f}.rs"));
        let projet = Value::from(if f % 3 == 0 { "P1" } else { "P0" });
        db.create_node_with_props(
            &["File"],
            [("path", chemin.clone()), ("project_id", projet)],
        );
        for k in 0..FONCTIONS {
            let mut proprietes = vec![
                ("file_path", chemin.clone()),
                ("rang", Value::from(k as i64)),
            ];
            if k % 2 == 0 {
                proprietes.push(("project_id", Value::from("P0")));
            }
            db.create_node_with_props(&["Function"], proprietes);
        }
    }
    db
}

#[test]
fn une_cle_de_la_ligne_passe_avant_une_valeur_ecrite_qui_designe_tout_le_projet() {
    let db = projet(&["project_id", "path"]);
    for (requete, attendu) in [
        // Les deux tiers des fichiers sont de P0.
        (
            "MATCH (x:Function) WHERE EXISTS { MATCH (f:File {project_id: 'P0'}) \
             WHERE x.file_path = f.path } RETURN count(x)",
            FICHIERS / 3 * 2 * FONCTIONS,
        ),
        // Les fonctions de P0, et celles d'un fichier de P0.
        (
            "MATCH (x:Function) WHERE x.project_id = 'P0' OR EXISTS { MATCH (f:File \
             {project_id: 'P0'}) WHERE x.file_path = f.path } RETURN count(x)",
            FICHIERS * FONCTIONS / 2 + FICHIERS / 3 * 2 * FONCTIONS / 2,
        ),
        (
            "MATCH (x:Function) MATCH (f:File {project_id: 'P0', path: x.file_path}) \
             RETURN count(x)",
            FICHIERS / 3 * 2 * FONCTIONS,
        ),
        (
            "MATCH (x:Function) MATCH (f:File) WHERE f.project_id = x.project_id \
             AND f.path = x.file_path RETURN count(x)",
            FICHIERS / 3 * 2 * FONCTIONS / 2,
        ),
    ] {
        let (lignes, lus) = jouer(&db, requete);
        assert_eq!(
            lignes,
            [format!("{:?}", [Value::from(attendu as i64)])],
            "{requete}"
        );
        // Les fonctions, une fois ; pas les deux cents fichiers du projet pour chacune.
        let fonctions = (FICHIERS * FONCTIONS) as u64;
        assert!(
            lus <= 3 * fonctions,
            "{lus} nœuds lus pour {fonctions} fonctions : {requete}"
        );
    }
}

/// Une base trop grande pour qu'on la relise sans que cela se remarque.
fn grande_base(indexes: &[&str]) -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    for propriete in indexes {
        db.create_property_index(propriete);
    }
    for i in 0..60_000i64 {
        db.create_node_with_props(&["Function"], [("rang", Value::from(i))]);
    }
    db
}

/// Bâtir un index lit toute la base : à faire quand on en a relu autant, et pas à la deuxième
/// recherche dans une petite étiquette.
#[test]
fn une_petite_etiquette_se_balaie_sans_indexer_toute_la_base() {
    let db = grande_base(&[]);
    for a in 0..15_000 {
        db.create_node_with_props(&["Alert"], [("id", Value::from(format!("a{a}")))]);
    }
    // Quinze mille alertes sur soixante-quinze mille nœuds : dix recherches en relisent deux
    // fois autant.
    let requete = "MATCH (a:Alert {id: 'a7'}) RETURN a.id";
    for fois in 1..10 {
        assert_eq!(jouer(&db, requete).0.len(), 1);
        assert!(!db.has_property_index("id"), "bâti à la recherche {fois}");
    }
    for _ in 0..2 {
        assert_eq!(jouer(&db, requete).0.len(), 1);
    }
    db.attendre_preparation_index();
    assert!(db.has_property_index("id"));
}

/// Une clé que la ligne donne, et qui n'a pas d'index : l'étiquette se lit une fois, pas une fois
/// par ligne, et l'on n'indexe pas soixante mille nœuds pour en chercher cent.
#[test]
fn une_cle_correlee_sans_index_ne_lit_l_etiquette_qu_une_fois() {
    let db = grande_base(&[]);
    for a in 0..100i64 {
        db.create_node_with_props(&["Alert"], [("id", Value::from(a))]);
    }
    for (requete, attendu, autour) in [
        (
            "UNWIND range(1, 1500) AS x MATCH (a:Alert {id: x}) RETURN count(a)",
            99,
            0,
        ),
        (
            "MATCH (x:Function) WHERE EXISTS { MATCH (a:Alert) WHERE a.id = x.rang } \
             RETURN count(x)",
            100,
            60_000,
        ),
        (
            "MATCH (x:Function) MATCH (a:Alert) WHERE a.id = x.rang AND a.id < 7 RETURN count(x)",
            7,
            60_000,
        ),
    ] {
        for _ in 0..3 {
            let (lignes, lus) = jouer(&db, requete);
            assert_eq!(
                lignes,
                [format!("{:?}", [Value::from(attendu as i64)])],
                "{requete}"
            );
            assert_eq!(lus, autour + 100, "{requete}");
        }
    }
    assert!(
        !db.has_property_index("id"),
        "bâti pour une étiquette de cent nœuds"
    );
}

/// Une clé indexée que tout un projet partage ne dispense pas de l'autre, qui n'a pas d'index :
/// `project_id` seul relisait les deux mille fichiers pour chaque fonction.
#[test]
fn une_cle_indexee_mais_commune_se_complete_par_l_autre() {
    let db = grande_base(&["project_id"]);
    for f in 0..2_000i64 {
        let projet = ("project_id", Value::from("P0"));
        db.create_node_with_props(&["File"], [projet.clone(), ("numero", Value::from(f))]);
        db.create_node_with_props(&["Appel"], [projet, ("vers", Value::from(f / 2))]);
    }
    let requete = "MATCH (x:Appel) MATCH (f:File {project_id: x.project_id, numero: x.vers}) \
                   RETURN count(f), count(DISTINCT f)";
    let (lignes, lus) = jouer(&db, requete);
    assert_eq!(
        lignes,
        [format!(
            "{:?}",
            [Value::from(2_000i64), Value::from(1_000i64)]
        )]
    );
    assert_eq!(lus, 4_000, "les appels, puis les fichiers, chacun une fois");
    assert!(!db.has_property_index("numero"));
}

/// `{project_id: $p, status: $s}` part de l'index tenu, et n'en bâtit pas un autre pour les
/// quelques nœuds du projet.
#[test]
fn une_egalite_deja_indexee_dispense_d_indexer_l_autre() {
    let db = grande_base(&["project_id"]);
    for p in 0..20 {
        let statut = Value::from(if p % 4 == 0 { "draft" } else { "done" });
        let proprietes = [("project_id", Value::from("petit")), ("status", statut)];
        db.create_node_with_props(&["Plan"], proprietes);
    }
    let requete = "MATCH (p) WHERE p.project_id = 'petit' AND p.status = 'draft' RETURN p.status";
    for fois in 0..20 {
        assert_eq!(jouer(&db, requete).0.len(), 5);
        assert!(
            !db.has_property_index("status"),
            "bâti à la recherche {fois}, pour 20 nœuds"
        );
    }
}

/// Une sonde sur plusieurs clés garde les mêmes lignes qu'un balayage, quelles que soient les
/// valeurs : absentes, nulles, entières ou flottantes, trop longues pour un index.
#[test]
fn plusieurs_cles_rendent_les_memes_lignes_que_sans_index() {
    let longue = "x".repeat(400);
    let valeurs = [
        Some(Value::from(1i64)),
        Some(Value::from(1.0)),
        Some(Value::from(1.5)),
        Some(Value::from("1")),
        Some(Value::from(true)),
        Some(Value::from(longue.as_str())),
        Some(Value::Null),
        None,
    ];
    let base = |indexes: &[&str]| {
        let db = ObrainDB::new_in_memory();
        for propriete in indexes {
            db.create_property_index(propriete);
        }
        let mut n = 0i64;
        for a in &valeurs {
            for b in &valeurs {
                for etiquette in ["A", "B", "B"] {
                    let mut proprietes = vec![("n", Value::from(n))];
                    proprietes.extend(a.iter().map(|a| ("u", a.clone())));
                    proprietes.extend(b.iter().map(|b| ("v", b.clone())));
                    db.create_node_with_props(&[etiquette], proprietes);
                    n += 1;
                }
            }
        }
        db
    };
    let sans = base(&[]);
    let requetes = [
        "MATCH (a:A) MATCH (b:B) WHERE b.u = a.u AND b.v = a.v RETURN a.n, b.n",
        "MATCH (a:A) MATCH (b:B {u: a.u, v: 1}) RETURN a.n, b.n",
        "MATCH (a:A) MATCH (b:B {v: 1.5, u: a.v}) RETURN a.n, b.n",
        "MATCH (a:A) MATCH (b:B {u: 1}) WHERE b.v = a.v AND b.n > a.n RETURN a.n, b.n",
        "MATCH (a:A) WHERE EXISTS { MATCH (b:B {u: 1}) WHERE b.v = a.v } RETURN a.n",
        "MATCH (a:A) WHERE NOT EXISTS { MATCH (b:B {u: 1}) WHERE b.v = a.v AND b.u = a.u } \
         RETURN a.n",
        "UNWIND [1, 1.5, '1', null] AS x MATCH (b:B {u: x, v: 1}) RETURN x, b.n",
        "UNWIND range(1, 3) AS x MATCH (b:B {u: x, v: x}) RETURN x, b.n",
    ];
    for indexes in [&["u"][..], &["v"], &["u", "v"]] {
        let avec = base(indexes);
        for requete in requetes {
            let (attendu, _) = jouer(&sans, requete);
            assert!(!attendu.is_empty(), "{requete}");
            for _ in 0..3 {
                assert_eq!(jouer(&avec, requete).0, attendu, "{indexes:?} {requete}");
            }
        }
    }
}

/// Une requête qui écrit, ou une transaction qui a écrit, lit la même chose sans index qu'avec :
/// ce que la table a rangé ne survit pas à une écriture.
#[test]
fn une_ecriture_se_voit_sans_index_comme_avec() {
    let requetes = [
        "UNWIND range(1, 3) AS i CREATE (:B {k: i}) WITH i MATCH (b:B {k: i}) RETURN i, count(b)",
        "UNWIND [1, 1, 2] AS i MATCH (b:B {k: i}) SET b.k = i + 10 RETURN i, b.n",
        "MATCH (a:A) MATCH (b:B {k: a.k}) SET b.k = a.k + 1 RETURN a.n, b.n",
        "UNWIND [1, 2, 3] AS i CALL { WITH i MATCH (b:B {k: i}) SET b.k = i + 1 \
         RETURN count(b) AS c } RETURN i, c",
        "UNWIND [1, 2, 3] AS i MATCH (a:A {k: i}) OPTIONAL MATCH (b:B) WHERE b.k = a.k \
         DELETE b RETURN i, count(b)",
        "UNWIND [7, 7] AS i MERGE (b:B {k: i}) WITH i MATCH (c:B {k: i}) RETURN i, count(c)",
    ];
    let base = |indexee: bool| {
        let db = ObrainDB::new_in_memory();
        if indexee {
            db.create_property_index("k");
        }
        for n in 0..12i64 {
            let etiquette = if n % 3 == 0 { "A" } else { "B" };
            let proprietes = [("k", Value::from(n % 4)), ("n", Value::from(n))];
            db.create_node_with_props(&[etiquette], proprietes);
        }
        db
    };
    for requete in requetes {
        let (avec, sans) = (base(true), base(false));
        let etat = "MATCH (b) RETURN b.n, b.k";
        assert_eq!(
            jouer(&sans, requete).0,
            jouer(&avec, requete).0,
            "{requete}"
        );
        assert_eq!(jouer(&sans, etat).0, jouer(&avec, etat).0, "{requete}");
        // Et après d'autres écritures de la même transaction.
        let resultats = [base(true), base(false)].map(|db| {
            let mut session = db.session();
            session.begin_transaction().unwrap();
            session
                .execute_cypher("CREATE (:B {k: 1, n: 100}), (:B {k: 2, n: 101})")
                .unwrap();
            session
                .execute_cypher("MATCH (b:B {n: 1}) SET b.k = 2")
                .unwrap();
            let lignes = session.execute_cypher(requete).unwrap().rows;
            session.rollback().unwrap();
            let mut lignes: Vec<String> = lignes.iter().map(|l| format!("{l:?}")).collect();
            lignes.sort();
            (lignes, jouer(&db, etat).0)
        });
        assert_eq!(
            resultats[0], resultats[1],
            "dans une transaction : {requete}"
        );
    }
}

/// Une clé qui ne s'évalue pas refuse la requête, s'il y a un nœud à lui comparer. Avec un index, elle ne trouvait rien, sans le dire.
#[test]
fn une_cle_en_faute_refuse_la_requete() {
    for indexes in [&[][..], &["k"], &["k", "n"]] {
        let db = ObrainDB::new_in_memory();
        for propriete in indexes {
            db.create_property_index(propriete);
        }
        for n in 0..3i64 {
            db.create_node_with_props(&["A"], [("n", Value::from(n)), ("z", Value::from(n % 2))]);
            db.create_node_with_props(&["B"], [("n", Value::from(n)), ("k", Value::from(10))]);
        }
        let refusee = |requete: &str| db.session().execute_cypher(requete).is_err();
        for _ in 0..3 {
            for requete in [
                "MATCH (a:A) MATCH (b:B) WHERE b.k = 10 / a.z RETURN count(b)",
                "MATCH (a:A) MATCH (b:B {k: 10 / a.z, n: a.n}) RETURN count(b)",
                "MATCH (a:A) MATCH (b:B {n: a.n, k: 10 / a.z}) RETURN count(b)",
                "MATCH (a:A) WHERE EXISTS { MATCH (b:B) WHERE b.k = 10 / a.z } RETURN count(a)",
            ] {
                assert!(refusee(requete), "{indexes:?} {requete}");
            }
            for (requete, attendu) in [
                // Aucun nœud ne reste à comparer.
                (
                    "MATCH (a:A) MATCH (b:Absente) WHERE b.k = 10 / a.z RETURN count(b)",
                    0i64,
                ),
                // Aucune ligne n'est en faute.
                (
                    "MATCH (a:A {z: 1}) MATCH (b:B) WHERE b.k = 10 / a.z RETURN count(b)",
                    3,
                ),
                (
                    "MATCH (a:A) MATCH (b:B) WHERE b.k = a.absente RETURN count(b)",
                    0,
                ),
            ] {
                let attendu = [format!("{:?}", [Value::from(attendu)])];
                assert_eq!(jouer(&db, requete).0, attendu, "{indexes:?} {requete}");
            }
        }
    }
}
