//! Ce qu'une sous-requête rend à la requête qui la porte.
//!
//! - Un nœud ou une relation rendus par `CALL { … RETURN x }` restent un nœud et une relation
//!   pour la clause qui suit (obrain#582). Ils devenaient la carte de leurs propriétés : le
//!   `MATCH` suivant échouait, `OPTIONAL MATCH` ne trouvait rien, `type(r)` valait NULL.
//! - Une compréhension de motif garde un élément par motif trouvé, NULL compris (obrain#583).
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// `(a:A {id: 1})` relié par `R` à deux `B`, d'identifiants 2 et 3.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    jouer(
        &db,
        "CREATE (a:A {id: 1})-[:R {w: 5}]->(:B {id: 2}), (a)-[:R {w: 6}]->(:B {id: 3})",
    );
    db
}

fn jouer(db: &ObrainDB, requete: &str) -> Vec<Vec<Value>> {
    let rendu = db.session().execute_cypher(requete);
    rendu.unwrap_or_else(|e| panic!("{requete}\n{e}")).rows
}

fn entiers(lignes: &[&[i64]]) -> Vec<Vec<Value>> {
    let ligne = |ligne: &&[i64]| ligne.iter().copied().map(Value::Int64).collect();
    lignes.iter().map(ligne).collect()
}

/// Les `B` et leur `A`, par identifiant.
const VOISINS: &[&[i64]] = &[&[2, 1], &[3, 1]];

#[test]
fn un_noeud_rendu_par_call_sert_au_match_suivant() {
    let db = base();
    let suites = [
        "MATCH (x)<-[:R]-(y) RETURN x.id, y.id ORDER BY x.id",
        "MATCH (y)-[:R]->(x) RETURN x.id, y.id ORDER BY x.id",
        "OPTIONAL MATCH (x)<-[:R]-(y) RETURN x.id, y.id ORDER BY x.id",
        "WITH x MATCH (x)<-[:R]-(y) RETURN x.id, y.id ORDER BY x.id",
        "MATCH (x)<-[:R]-(y) RETURN x.id, y.id",
    ];
    let appels = [
        // Corrélée, puis jouée une fois, seule.
        "MATCH (a:A) CALL { WITH a MATCH (a)-[:R]->(x) RETURN x }",
        "CALL { MATCH (x:B) RETURN x }",
        "CALL { MATCH (z:B) RETURN z AS x }",
        "MATCH (a:A) CALL { WITH a MATCH (a)-[:R]->(x) RETURN DISTINCT x }",
        "CALL { MATCH (x:B) RETURN DISTINCT x }",
        "CALL { MATCH (x:B {id: 2}) RETURN x UNION MATCH (x:B {id: 3}) RETURN x }",
        "CALL { MATCH (x:B) RETURN x ORDER BY x.id DESC LIMIT 2 }",
        "CALL { MATCH (x:B) RETURN x ORDER BY x.id SKIP 0 }",
    ];
    for appel in appels {
        for suite in suites {
            let requete = format!("{appel} {suite}");
            let mut lignes = jouer(&db, &requete);
            lignes.sort_by_key(|ligne| format!("{ligne:?}"));
            assert_eq!(lignes, entiers(VOISINS), "{requete}");
        }
        // Un agrégat seul, sans `RETURN` au-dessus de lui, lit ces nœuds lui aussi.
        let compte = format!("{appel} MATCH (x)<-[:R]-(y) RETURN count(y)");
        assert_eq!(jouer(&db, &compte), entiers(&[&[2]]), "{compte}");
    }
    // Le tri d'une sous-requête s'applique avant que la suite ne la lise.
    let dernier = "CALL { MATCH (x:B) RETURN x ORDER BY x.id DESC LIMIT 1 } \
                   MATCH (x)<-[:R]-(y) RETURN x.id, y.id";
    assert_eq!(jouer(&db, dernier), entiers(&[&[3, 1]]));
}

#[test]
fn une_relation_rendue_par_call_reste_une_relation() {
    let db = base();
    let rendue = "CALL { MATCH (:A)-[r:R]->() RETURN r }";
    let types = jouer(&db, &format!("{rendue} RETURN type(r), r.w ORDER BY r.w"));
    let attendu = |w| vec![Value::from("R"), Value::Int64(w)];
    assert_eq!(types, [attendu(5), attendu(6)]);
    let bouts = format!("{rendue} MATCH (s)-[r]->(t) RETURN s.id, t.id ORDER BY t.id");
    assert_eq!(jouer(&db, &bouts), entiers(&[&[1, 2], &[1, 3]]));
    // Une liste de nœuds, un chemin et des valeurs passent comme avant.
    let liste = "CALL { MATCH (x:B) RETURN collect(x) AS xs } \
                 UNWIND xs AS x MATCH (x)<-[:R]-(y) RETURN x.id, y.id ORDER BY x.id";
    assert_eq!(jouer(&db, liste), entiers(VOISINS));
    let chemin = "CALL { MATCH p = (:A)-[:R]->(:B {id: 2}) RETURN p } RETURN length(p)";
    assert_eq!(jouer(&db, chemin), entiers(&[&[1]]));
    let valeurs = "CALL { MATCH (x:B) RETURN x.id AS i, [x.id] AS l, {k: x.id} AS m } \
                   RETURN i, l[0], m.k ORDER BY i";
    assert_eq!(jouer(&db, valeurs), entiers(&[&[2, 2, 2], &[3, 3, 3]]));
}

#[test]
fn une_ecriture_lit_le_noeud_rendu_par_call() {
    let db = base();
    let ecrits = jouer(&db, "CALL { MATCH (x:B) RETURN x } SET x.t = 1 RETURN x.t");
    assert_eq!(ecrits, entiers(&[&[1], &[1]]));
    jouer(&db, "CALL { MATCH (x:B {id: 2}) RETURN x } SET x.u = 7");
    jouer(&db, "CALL { MATCH (x:B {id: 3}) RETURN x } SET x:Vu");
    let lus = jouer(&db, "MATCH (x:B) RETURN x.id, x.t, x.u, x:Vu ORDER BY x.id");
    let (un, sept, nul) = (Value::Int64(1), Value::Int64(7), Value::Null);
    let attendu = [
        vec![Value::Int64(2), un.clone(), sept, Value::Bool(false)],
        vec![Value::Int64(3), un, nul, Value::Bool(true)],
    ];
    assert_eq!(lus, attendu);
    // Une relation rendue se supprime, et le nœud au bout aussi.
    let retirer = "MATCH (a:A) CALL { WITH a MATCH (a)-[r:R]->(x {id: 3}) RETURN r, x } \
                   DELETE r, x RETURN count(*)";
    assert_eq!(jouer(&db, retirer), entiers(&[&[1]]));
    let restent = jouer(&db, "MATCH (:A)-[r:R]->(x) RETURN count(r), max(x.id)");
    assert_eq!(restent, entiers(&[&[1, 2]]));
}

/// Le résultat de la requête, lui, rend toujours un nœud avec ses propriétés.
#[test]
fn le_resultat_de_la_requete_rend_ses_noeuds_entiers() {
    let db = base();
    let identifiant = |valeur: &Value| match valeur {
        Value::Map(carte) => carte.get(&"id".into()).cloned(),
        autre => panic!("{autre:?} n'est pas un nœud rendu"),
    };
    let requetes = [
        "MATCH (x:B {id: 2}) RETURN x",
        "CALL { MATCH (x:B {id: 2}) RETURN x } RETURN x",
        "MATCH (a:A) CALL { WITH a MATCH (a)-[:R]->(x {id: 2}) RETURN x } RETURN x",
        "CALL { MATCH (x:B {id: 2}) RETURN x } RETURN x ORDER BY x.id LIMIT 1",
        "MATCH (x:B {id: 2}) RETURN x UNION MATCH (x:B {id: 2}) RETURN x",
        "MATCH (x:B {id: 2}) RETURN DISTINCT x ORDER BY x.id",
    ];
    for requete in requetes {
        let lignes = jouer(&db, requete);
        let rendus: Vec<_> = lignes.iter().map(|ligne| identifiant(&ligne[0])).collect();
        assert_eq!(rendus, [Some(Value::Int64(2))], "{requete}");
    }
    let fonctions = "CALL { MATCH (x:B {id: 2}) RETURN x } RETURN labels(x), id(x) = id(x)";
    let etiquettes = Value::List(vec![Value::from("B")].into());
    assert_eq!(jouer(&db, fonctions), [[etiquettes, Value::Bool(true)]]);
}

/// GQL passe par le même planificateur.
#[test]
fn en_gql_aussi() {
    let db = base();
    let requete = "CALL { MATCH (x:B) RETURN x } MATCH (y)-[:R]->(x) \
                   RETURN x.id, y.id ORDER BY x.id";
    assert_eq!(
        db.session().execute(requete).unwrap().rows,
        entiers(VOISINS)
    );
    let liste = "MATCH (a:A) RETURN [(a)-[:R]->(b) | b.absente] AS l";
    let nuls = Value::List(vec![Value::Null, Value::Null].into());
    assert_eq!(db.session().execute(liste).unwrap().rows, [[nuls]]);
}

#[test]
fn une_comprehension_de_motif_garde_ses_elements_nuls() {
    let db = ObrainDB::new_in_memory();
    jouer(
        &db,
        "CREATE (a:A {id: 1})-[:R {w: 1}]->(:B {id: 2}), (a)-[:R]->(:B), (:A {id: 9})",
    );
    let triee = |requete: &str| {
        let mut lignes = jouer(&db, requete);
        for ligne in &mut lignes {
            if let Some(Value::List(liste)) = ligne.last() {
                let mut elements = liste.to_vec();
                elements.sort_by_key(|element| format!("{element:?}"));
                *ligne.last_mut().unwrap() = Value::List(elements.into());
            }
        }
        lignes
    };
    let liste = |elements: &[Value]| Value::List(elements.to_vec().into());
    let (deux, nul) = (Value::Int64(2), Value::Null);
    // Le nœud sans `id` compte : deux motifs trouvés, deux éléments.
    let deux_elements = liste(&[deux.clone(), nul.clone()]);
    let par_noeud = triee("MATCH (a:A) RETURN a.id, [(a)-[:R]->(b) | b.id] ORDER BY a.id");
    assert_eq!(
        par_noeud,
        [
            vec![Value::Int64(1), deux_elements],
            vec![Value::Int64(9), liste(&[])]
        ]
    );
    for (requete, attendu) in [
        ("MATCH (a:A {id: 1}) RETURN size([(a)-[:R]->(b) | b.id])", 2),
        ("MATCH (a:A {id: 1}) RETURN size([(a)-[:R]->(b) | b])", 2),
        ("MATCH (a:A {id: 1}) RETURN size([(a)-[r:R]->() | r.w])", 2),
        // Le filtre de la compréhension, lui, écarte ce qu'il doit.
        (
            "MATCH (a:A {id: 1}) RETURN size([(a)-[:R]->(b) WHERE b.id IS NOT NULL | b.id])",
            1,
        ),
        ("MATCH (a:A {id: 9}) RETURN size([(a)-[:R]->(b) | b.id])", 0),
        // La condition qui compte les voisins ne perd plus le nœud.
        (
            "MATCH (a:A) WHERE size([(a)-[:R]->(b) | b.id]) = 2 RETURN a.id",
            1,
        ),
    ] {
        assert_eq!(jouer(&db, requete), entiers(&[&[attendu]]), "{requete}");
    }
    // Les nœuds d'une compréhension restent des nœuds.
    let voisins = "MATCH (a:A {id: 1}) WITH [(a)-[:R]->(b) | b] AS bs UNWIND bs AS b \
                   MATCH (b)<-[:R]-(c) RETURN count(c)";
    assert_eq!(jouer(&db, voisins), entiers(&[&[2]]));
    let poids = triee("MATCH (a:A {id: 1}) RETURN [(a)-[r:R]->() | r.w]");
    assert_eq!(poids, [[liste(&[Value::Int64(1), nul])]]);
}
