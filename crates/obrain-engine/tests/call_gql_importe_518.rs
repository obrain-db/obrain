//! `CALL { WITH a … }` en GQL applique TOUTES les clauses de son sous-plan
//! (obrain-db/obrain#518).
//!
//! Avec un `WITH` d'import, le traducteur GQL réécrivait à la main un sous-ensemble
//! de la requête : `MATCH`, `WHERE`, `WITH` et le `RETURN` nu. `ORDER BY`, `SKIP` et
//! `LIMIT` du `RETURN`, `UNWIND`, `SET`, `CREATE`, `DELETE`, `MERGE`, `FOREACH` étaient
//! perdus, le plus souvent SANS erreur.
//!
//! Chaque cas part d'une base neuve (deux `:A`, cinq `:B`, cinq relations) ; on relit
//! ensuite TOUT le graphe, par des requêtes sans sous-requête, y compris après un
//! refus.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher --test call_gql_importe_518
//! ```
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const GQL: &[&str] = &["gql"];
/// Lectures : le traducteur Cypher doit rendre la même chose.
const DEUX: &[&str] = &["gql", "cypher"];

/// `a1` voit `b1 b2 b3`, `a2` voit `c1 c2`.
fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (a1:A {k: 'a1'}), (a2:A {k: 'a2'}), \
                    (a1)-[:R]->(:B {k: 'b1'}), (a1)-[:R]->(:B {k: 'b2'}), \
                    (a1)-[:R]->(:B {k: 'b3'}), \
                    (a2)-[:R]->(:B {k: 'c1'}), (a2)-[:R]->(:B {k: 'c2'})",
        )
        .unwrap();
    db
}

fn texte(v: &Value) -> String {
    match v {
        Value::String(s) => s.to_string(),
        Value::Int64(i) => i.to_string(),
        Value::Null => "NULL".into(),
        autre => format!("{autre:?}"),
    }
}

fn lignes(db: &ObrainDB, langage: &str, requete: &str) -> Result<Vec<Vec<String>>, String> {
    db.session()
        .execute_language(requete, langage, None)
        .map(|r| {
            r.rows
                .iter()
                .map(|l| l.iter().map(texte).collect())
                .collect()
        })
        .map_err(|e| e.to_string())
}

/// Tout le graphe, relu sans sous-requête.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Etat {
    a: Vec<String>,
    /// `k` ou `k=t` quand la marque `t` est posée.
    b: Vec<String>,
    y: Vec<String>,
    r: Vec<String>,
}

fn col(db: &ObrainDB, requete: &str) -> Vec<String> {
    let mut v: Vec<String> = db
        .session()
        .execute_cypher(requete)
        .unwrap()
        .rows
        .iter()
        .map(|l| l.iter().map(texte).collect::<Vec<_>>().join(">"))
        .collect();
    v.sort();
    v
}

fn relire(db: &ObrainDB) -> Etat {
    let mut b: Vec<String> = db
        .session()
        .execute_cypher("MATCH (n:B) RETURN n.k, n.t")
        .unwrap()
        .rows
        .iter()
        .map(|l| match &l[1] {
            Value::Null => texte(&l[0]),
            t => format!("{}={}", texte(&l[0]), texte(t)),
        })
        .collect();
    b.sort();
    Etat {
        a: col(db, "MATCH (n:A) RETURN n.k"),
        b,
        y: col(db, "MATCH (n:Y) RETURN n.i"),
        r: col(db, "MATCH (a)-[:R]->(b) RETURN a.k, b.k"),
    }
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| (*x).to_string()).collect()
}

/// Le graphe de départ, moins ce qu'on retire, plus ce qu'on marque.
fn attendu(marques: &[&str], b_retires: &[&str], y: &[&str], r_retirees: &[&str]) -> Etat {
    let b = ["b1", "b2", "b3", "c1", "c2"]
        .iter()
        .filter(|k| !b_retires.contains(k))
        .map(|k| {
            if marques.contains(k) {
                format!("{k}=1")
            } else {
                (*k).to_string()
            }
        })
        .collect();
    let r = ["a1>b1", "a1>b2", "a1>b3", "a2>c1", "a2>c2"]
        .iter()
        .filter(|x| !r_retirees.contains(x))
        .map(|x| (*x).to_string())
        .collect();
    Etat {
        a: s(&["a1", "a2"]),
        b,
        y: s(y),
        r,
    }
}

fn intact() -> Etat {
    attendu(&[], &[], &[], &[])
}

/// Requête de lecture : mêmes lignes dans chaque langage, graphe intact.
fn lire(langages: &[&str], requete: &str, attendues: &[&[&str]]) {
    for langage in langages {
        let db = base();
        let obtenu =
            lignes(&db, langage, requete).unwrap_or_else(|e| panic!("[{langage}] {requete}\n{e}"));
        let attendu: Vec<Vec<String>> = attendues.iter().map(|l| s(l)).collect();
        assert_eq!(obtenu, attendu, "[{langage}] {requete}");
        assert_eq!(relire(&db), intact(), "[{langage}] {requete} a écrit");
    }
}

/// Requête d'écriture : lignes rendues ET graphe relu en entier.
fn ecrire(requete: &str, attendues: &[&[&str]], etat: &Etat) {
    let db = base();
    let obtenu = lignes(&db, "gql", requete).unwrap_or_else(|e| panic!("[gql] {requete}\n{e}"));
    let attendu: Vec<Vec<String>> = attendues.iter().map(|l| s(l)).collect();
    assert_eq!(obtenu, attendu, "[gql] {requete}");
    assert_eq!(&relire(&db), etat, "[gql] {requete}");
}

/// Refus : une erreur qui nomme `raison`, et le graphe est intact.
fn refuse(requete: &str, raison: &str) {
    let db = base();
    let Err(erreur) = lignes(&db, "gql", requete) else {
        panic!("acceptée : {requete}\n{:?}", relire(&db));
    };
    assert!(erreur.contains(raison), "{requete}\n{erreur}");
    assert_eq!(relire(&db), intact(), "{requete}");
}

const UN: &str = "MATCH (a:A {k: 'a1'}) CALL { WITH a MATCH (a)-[:R]->(m)";
const TOUS: &str = "MATCH (a:A) CALL { WITH a MATCH (a)-[:R]->(m)";

#[test]
fn order_by_skip_et_limit_du_sous_plan_s_appliquent() {
    // Le cas du ticket : trois lignes rendues au lieu d'une.
    lire(
        DEUX,
        &format!("{UN} RETURN m.k AS k ORDER BY k DESC LIMIT 1 }} RETURN k"),
        &[&["b3"]],
    );
    lire(
        DEUX,
        &format!("{UN} RETURN m.k AS k ORDER BY k SKIP 1 LIMIT 1 }} RETURN k"),
        &[&["b2"]],
    );
    lire(
        DEUX,
        &format!("{UN} RETURN m.k AS k ORDER BY k SKIP 1 }} RETURN k ORDER BY k"),
        &[&["b2"], &["b3"]],
    );
    // SKIP seul : 2 sur 3.
    lire(
        DEUX,
        &format!("{UN} RETURN m.k AS k SKIP 1 }} RETURN count(k)"),
        &[&["2"]],
    );
}

#[test]
fn le_sous_plan_est_rejoue_pour_chaque_ligne_externe() {
    lire(
        DEUX,
        &format!(
            "{TOUS} RETURN m.k AS k ORDER BY k DESC LIMIT 1 }} RETURN a.k AS ak, k ORDER BY ak"
        ),
        &[&["a1", "b3"], &["a2", "c2"]],
    );
    lire(
        DEUX,
        &format!(
            "{TOUS} RETURN m.k AS k ORDER BY k SKIP 1 }} RETURN a.k AS ak, count(k) AS c \
             ORDER BY ak"
        ),
        &[&["a1", "2"], &["a2", "1"]],
    );
    lire(
        DEUX,
        &format!(
            "{TOUS} WITH m WHERE m.k <> 'b1' RETURN m.k AS k ORDER BY k LIMIT 1 }} \
             RETURN a.k AS ak, k ORDER BY ak"
        ),
        &[&["a1", "b2"], &["a2", "c1"]],
    );
    lire(
        DEUX,
        &format!("{TOUS} WHERE m.k > 'b2' RETURN m.k AS k }} RETURN a.k AS ak, k ORDER BY ak, k"),
        &[&["a1", "b3"], &["a2", "c1"], &["a2", "c2"]],
    );
}

#[test]
fn unwind_et_retour_sans_import() {
    // « Undefined variable 'i' » en GQL avant la correction.
    lire(
        DEUX,
        "MATCH (a:A) CALL { WITH a UNWIND [1, 2] AS i RETURN i } \
         RETURN a.k AS ak, count(i) AS c ORDER BY ak",
        &[&["a1", "2"], &["a2", "2"]],
    );
    // Sans import : traduction inchangée.
    lire(
        DEUX,
        "CALL { MATCH (n:B) RETURN count(n) AS c } RETURN c",
        &[&["5"]],
    );
    lire(
        DEUX,
        "MATCH (a:A) CALL { MATCH (n:B) RETURN count(n) AS c } RETURN a.k AS ak, c ORDER BY ak",
        &[&["a1", "5"], &["a2", "5"]],
    );
    // `WITH *` importe tout.
    lire(
        DEUX,
        "MATCH (a:A) CALL { WITH * MATCH (a)-[:R]->(m) RETURN m.k AS k ORDER BY k LIMIT 1 } \
         RETURN a.k AS ak, k ORDER BY ak",
        &[&["a1", "b1"], &["a2", "c1"]],
    );
}

#[test]
fn portee_de_l_import_et_des_alias() {
    // Un nom réemployé dans le sous-plan désigne sa dernière liaison.
    lire(
        DEUX,
        &format!("{UN} WITH m AS a RETURN a.k AS k ORDER BY k }} RETURN k"),
        &[&["b1"], &["b2"], &["b3"]],
    );
    // Une variable externe non importée n'est pas visible.
    refuse(
        "MATCH (a:A), (z:A) CALL { WITH a SET a.t = 1 RETURN z.k AS k } RETURN k",
        "z",
    );
    // L'import ne se renomme pas, et ne calcule rien : refusé AVANT tout effet plutôt
    // que d'ignorer l'alias ou l'expression.
    refuse(
        "MATCH (a:A) CALL { WITH a AS x SET x.t = 1 RETURN 1 AS u } RETURN u",
        "import",
    );
    refuse(
        "MATCH (a:A) CALL { WITH a, a.k AS x SET a.t = 1 RETURN x } RETURN x",
        "import",
    );
    refuse(
        "MATCH (a:A) CALL { WITH DISTINCT a SET a.t = 1 RETURN 1 AS u } RETURN u",
        "import",
    );
    refuse(
        "MATCH (a:A) CALL { WITH a WHERE a.k = 'a1' SET a.t = 1 RETURN 1 AS u } RETURN u",
        "import",
    );
}

#[test]
fn les_ecritures_du_sous_plan_ont_lieu() {
    // SET : « rend le bon compte, n'écrit rien » avant la correction.
    ecrire(
        "MATCH (n:B {k: 'b1'}) CALL { WITH n SET n.t = 1 RETURN 1 AS u } RETURN count(u)",
        &[&["1"]],
        &attendu(&["b1"], &[], &[], &[]),
    );
    ecrire(
        "MATCH (n:B) CALL { WITH n SET n.t = 1 RETURN 1 AS u } RETURN count(u)",
        &[&["5"]],
        &attendu(&["b1", "b2", "b3", "c1", "c2"], &[], &[], &[]),
    );
    // CREATE : « Undefined variable 'y' » avant la correction.
    ecrire(
        "MATCH (a:A) CALL { WITH a CREATE (y:Y {i: 1}) RETURN y.i AS i } RETURN count(i)",
        &[&["2"]],
        &attendu(&[], &[], &["1", "1"], &[]),
    );
    // DELETE d'une relation : la relation, pas le nœud de même numéro.
    ecrire(
        "MATCH (a:A {k: 'a1'}) CALL { WITH a MATCH (a)-[r:R]->(m) DELETE r RETURN count(*) AS i } \
         RETURN i",
        &[&["3"]],
        &attendu(&[], &[], &[], &["a1>b1", "a1>b2", "a1>b3"]),
    );
    // DETACH DELETE d'un nœud.
    ecrire(
        "MATCH (a:A {k: 'a1'}) CALL { WITH a MATCH (a)-[:R]->(m) DETACH DELETE m \
         RETURN count(*) AS i } RETURN i",
        &[&["3"]],
        &attendu(&[], &["b1", "b2", "b3"], &[], &["a1>b1", "a1>b2", "a1>b3"]),
    );
    // FOREACH : une fois par ligne externe, deux éléments chacun.
    ecrire(
        "MATCH (a:A) CALL { WITH a FOREACH (x IN [1, 2] | CREATE (:Y {i: x})) RETURN 1 AS u } \
         RETURN count(u)",
        &[&["2"]],
        &attendu(&[], &[], &["1", "1", "2", "2"], &[]),
    );
    // MERGE : idempotent d'une ligne externe à l'autre.
    ecrire(
        "MATCH (a:A) CALL { WITH a MERGE (y:Y {i: 1}) RETURN y.i AS i } RETURN count(i)",
        &[&["2"]],
        &attendu(&[], &[], &["1"], &[]),
    );
}

#[test]
fn une_ecriture_va_au_bout_avant_le_tri_et_la_limite_du_sous_plan() {
    // L'écriture s'applique à TOUTES les lignes du MATCH ; seul le RETURN les borne.
    let tous = ["b1", "b2", "b3", "c1", "c2"];
    ecrire(
        &format!(
            "{TOUS} SET m.t = 1 RETURN m.k AS k ORDER BY k LIMIT 1 }} \
             RETURN a.k AS ak, k ORDER BY ak"
        ),
        &[&["a1", "b1"], &["a2", "c1"]],
        &attendu(&tous, &[], &[], &[]),
    );
    ecrire(
        &format!("{UN} SET m.t = 1 RETURN m.k AS k ORDER BY k DESC SKIP 1 }} RETURN k ORDER BY k"),
        &[&["b1"], &["b2"]],
        &attendu(&["b1", "b2", "b3"], &[], &[], &[]),
    );
}

/// La cible d'une écriture du sous-plan est prouvée comme ailleurs (#511) : une
/// relation importée n'est pas confondue avec le nœud de même numéro.
#[test]
fn une_relation_importee_vise_la_relation() {
    ecrire(
        "MATCH (:A {k: 'a1'})-[r:R]->(:B {k: 'b3'}) CALL { WITH r SET r.t = 1 RETURN 1 AS u } \
         RETURN count(u)",
        &[&["1"]],
        &attendu(&[], &[], &[], &[]),
    );
    let db = base();
    lignes(
        &db,
        "gql",
        "MATCH (:A {k: 'a1'})-[r:R]->(:B {k: 'b3'}) CALL { WITH r SET r.t = 1 RETURN 1 AS u } \
         RETURN count(u)",
    )
    .unwrap();
    assert_eq!(
        col(&db, "MATCH (a)-[r:R]->(b) WHERE r.t = 1 RETURN a.k, b.k"),
        s(&["a1>b3"])
    );
    assert_eq!(
        col(&db, "MATCH (n:B) WHERE n.t = 1 RETURN n.k"),
        Vec::<String>::new()
    );
}

#[test]
fn formes_voisines_du_sous_plan() {
    // Agrégat, OPTIONAL MATCH. (Un `CALL` imbriqué n'est lu par aucune des deux
    // grammaires : refus de syntaxe, avant tout effet, avec ou sans cette correction.)
    lire(
        DEUX,
        "MATCH (a:A) CALL { WITH a MATCH (a)-[:R]->(m) RETURN count(m) AS c } \
         RETURN a.k AS ak, c ORDER BY ak",
        &[&["a1", "3"], &["a2", "2"]],
    );
    lire(
        DEUX,
        "MATCH (a:A) CALL { WITH a OPTIONAL MATCH (a)-[:R]->(m {k: 'zz'}) RETURN count(m) AS c } \
         RETURN a.k AS ak, c ORDER BY ak",
        &[&["a1", "0"], &["a2", "0"]],
    );
    // Un `WITH` qui n'est pas la première clause projette : il n'importe rien.
    lire(
        DEUX,
        "MATCH (a:A) CALL { MATCH (n:B) WITH n ORDER BY n.k DESC LIMIT 1 RETURN n.k AS k } \
         RETURN a.k AS ak, k ORDER BY ak",
        &[&["a1", "c2"], &["a2", "c2"]],
    );
    // Deux `WITH` d'import successifs : le premier importe, le second projette.
    lire(
        DEUX,
        "MATCH (a:A) CALL { WITH a WITH a.k AS ak RETURN ak } RETURN a.k AS x, ak ORDER BY x",
        &[&["a1", "a1"], &["a2", "a2"]],
    );
    // Écriture suivie d'un LIMIT sans tri : tout le lot est écrit.
    ecrire(
        &format!("{UN} SET m.t = 1 RETURN m.k AS k LIMIT 1 }} RETURN count(k)"),
        &[&["1"]],
        &attendu(&["b1", "b2", "b3"], &[], &[], &[]),
    );
}

#[test]
fn le_cypher_ne_change_pas() {
    for requete in [
        "MATCH (a:A {k: 'a1'}) CALL { WITH a MATCH (a)-[:R]->(m) RETURN m.k AS k ORDER BY k DESC \
         LIMIT 1 } RETURN k",
        "MATCH (a:A) CALL { WITH a MATCH (a)-[:R]->(m) RETURN count(m) AS c } \
         RETURN a.k AS ak, c ORDER BY ak",
    ] {
        let db = base();
        let obtenu = lignes(&db, "cypher", requete).unwrap();
        assert!(!obtenu.is_empty(), "{requete}");
    }
    let _ = GQL;
}

// ---------------------------------------------------------------------------
// Au-delà d'un lot (2048 lignes) : l'écriture du sous-plan va au bout, quelles que
// soient la limite interne, la limite externe ou l'absence de ligne externe.
// ---------------------------------------------------------------------------

/// Voisins par nœud `:A` : plus que la taille d'un lot (2048).
const VOISINS: i64 = 2100;

/// Deux `:A`, chacun relié à `VOISINS` `:B` par une `:R` ; `k` = `ak-i`.
fn grande_base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let s = db.session();
    s.execute_cypher("CREATE (:A {k: 'a1'}), (:A {k: 'a2'})")
        .unwrap();
    s.execute_cypher(&format!(
        "MATCH (a:A) UNWIND range(1, {VOISINS}) AS i \
         CREATE (a)-[:R {{k: a.k + '-' + toString(i)}}]->(:B {{k: a.k + '-' + toString(i)}})"
    ))
    .unwrap();
    db
}

/// Un entier rendu par une lecture Cypher à une cellule.
fn compte(db: &ObrainDB, requete: &str) -> i64 {
    match &db.session().execute_cypher(requete).unwrap().rows[0][0] {
        Value::Int64(i) => *i,
        autre => panic!("{requete} : {autre:?}"),
    }
}

/// Relecture complète de la grande base : `(nœuds :A, nœuds :B, relations, :B marqués
/// t=1, :B portant un autre t, relations marquées t=1, relations portant un autre t,
/// k des :B distincts, k des relations distincts)`.
fn relire_grande(db: &ObrainDB) -> [i64; 9] {
    [
        compte(db, "MATCH (n:A) RETURN count(n)"),
        compte(db, "MATCH (n:B) RETURN count(n)"),
        compte(db, "MATCH ()-[r:R]->() RETURN count(r)"),
        compte(db, "MATCH (n:B) WHERE n.t = 1 RETURN count(n)"),
        compte(
            db,
            "MATCH (n:B) WHERE n.t IS NOT NULL AND n.t <> 1 RETURN count(n)",
        ),
        compte(db, "MATCH ()-[r:R]->() WHERE r.t = 1 RETURN count(r)"),
        compte(
            db,
            "MATCH ()-[r:R]->() WHERE r.t IS NOT NULL AND r.t <> 1 RETURN count(r)",
        ),
        compte(db, "MATCH (n:B) RETURN count(DISTINCT n.k)"),
        compte(db, "MATCH ()-[r:R]->() RETURN count(DISTINCT r.k)"),
    ]
}

const TOTAL: i64 = 2 * VOISINS;

/// Rien d'écrit.
const GRANDE_INTACTE: [i64; 9] = [2, TOTAL, TOTAL, 0, 0, 0, 0, TOTAL, TOTAL];
/// Tous les `:B` marqués, aucune relation.
const B_MARQUES: [i64; 9] = [2, TOTAL, TOTAL, TOTAL, 0, 0, 0, TOTAL, TOTAL];
/// Toutes les relations marquées, aucun `:B`.
const R_MARQUEES: [i64; 9] = [2, TOTAL, TOTAL, 0, 0, TOTAL, 0, TOTAL, TOTAL];

/// Exécute en GQL sur une grande base neuve : lignes rendues, puis graphe relu.
fn grande(requete: &str, lignes_attendues: &[&[&str]], etat: [i64; 9]) {
    let db = grande_base();
    assert_eq!(
        relire_grande(&db),
        GRANDE_INTACTE,
        "la base de départ est fausse"
    );
    let obtenu = lignes(&db, "gql", requete).unwrap_or_else(|e| panic!("[gql] {requete}\n{e}"));
    let attendu: Vec<Vec<String>> = lignes_attendues.iter().map(|l| s(l)).collect();
    assert_eq!(obtenu, attendu, "[gql] {requete}");
    assert_eq!(relire_grande(&db), etat, "[gql] {requete}");
}

const GRANDE_ECRIT: &str =
    "MATCH (a:A) CALL { WITH a MATCH (a)-[:R]->(m) SET m.t = 1 RETURN m.k AS k";

#[test]
fn limite_interne_apres_ecriture_sur_plus_d_un_lot() {
    // LIMIT 1 sans tri : une ligne par ligne externe, mais les 4200 `:B` sont marqués.
    grande(
        &format!("{GRANDE_ECRIT} LIMIT 1 }} RETURN count(k) AS c"),
        &[&["2"]],
        B_MARQUES,
    );
    // LIMIT 0 : aucune ligne rendue, les écritures ont quand même eu lieu.
    grande(
        &format!("{GRANDE_ECRIT} LIMIT 0 }} RETURN count(k) AS c"),
        &[&["0"]],
        B_MARQUES,
    );
    // Les valeurs rendues sont bien celles de la ligne externe.
    grande(
        &format!("{GRANDE_ECRIT} LIMIT 1 }} RETURN a.k AS ak, substring(k, 0, 2) AS p ORDER BY ak"),
        &[&["a1", "a1"], &["a2", "a2"]],
        B_MARQUES,
    );
    // SKIP au-delà du premier lot : 2100 - 2049 = 51 lignes par ligne externe.
    grande(
        &format!("{GRANDE_ECRIT} SKIP 2049 }} RETURN count(k) AS c"),
        &[&["102"]],
        B_MARQUES,
    );
}

#[test]
fn limite_externe_seule_apres_ecriture_du_sous_plan() {
    // La limite externe ne coupe pas l'écriture : le sous-plan a rejoué pour les deux
    // lignes externes sur ses 4200 voisins.
    // Sans tri, la ligne rendue n'est pas définie : on exige UNE ligne de la bonne forme.
    let db = grande_base();
    let obtenu = lignes(&db, "gql", &format!("{GRANDE_ECRIT} }} RETURN k LIMIT 1")).unwrap();
    assert_eq!(obtenu.len(), 1, "{obtenu:?}");
    let k = &obtenu[0][0];
    assert!(k.starts_with("a1-") || k.starts_with("a2-"), "{k}");
    assert_eq!(relire_grande(&db), B_MARQUES);
    grande(
        &format!("{GRANDE_ECRIT} }} RETURN k LIMIT 0"),
        &[],
        B_MARQUES,
    );
}

#[test]
fn pas_de_ligne_externe_pas_d_ecriture() {
    // Aucun `:A` ne correspond : le sous-plan ne s'exécute jamais.
    grande(
        "MATCH (a:A {k: 'absent'}) CALL { WITH a MATCH (a)-[:R]->(m) SET m.t = 1 \
         RETURN m.k AS k LIMIT 1 } RETURN k",
        &[],
        GRANDE_INTACTE,
    );
    // Une seule ligne externe : seuls ses voisins sont marqués.
    let db = grande_base();
    let obtenu = lignes(
        &db,
        "gql",
        "MATCH (a:A {k: 'a2'}) CALL { WITH a MATCH (a)-[:R]->(m) SET m.t = 1 \
         RETURN m.k AS k LIMIT 1 } RETURN count(k)",
    )
    .unwrap();
    assert_eq!(obtenu, vec![s(&["1"])]);
    assert_eq!(
        relire_grande(&db),
        [2, TOTAL, TOTAL, VOISINS, 0, 0, 0, TOTAL, TOTAL]
    );
    assert_eq!(
        compte(
            &db,
            "MATCH (a:A {k:'a1'})-[:R]->(n:B) WHERE n.t = 1 RETURN count(n)"
        ),
        0,
        "les voisins de a1 ne devaient pas être écrits"
    );
}

#[test]
fn une_relation_importee_ecrit_sur_la_relation_au_dela_d_un_lot() {
    // On importe la RELATION ; ses identifiants recouvrent ceux des nœuds. Seules les
    // relations doivent porter la marque.
    let total = TOTAL.to_string();
    grande(
        "MATCH ()-[r:R]->() CALL { WITH r SET r.t = 1 RETURN r.k AS k LIMIT 1 } \
         RETURN count(k) AS c",
        &[&[total.as_str()]],
        R_MARQUEES,
    );
    // Même chose avec une limite interne nulle.
    grande(
        "MATCH ()-[r:R]->() CALL { WITH r SET r.t = 1 RETURN r.k AS k LIMIT 0 } \
         RETURN count(k) AS c",
        &[&["0"]],
        R_MARQUEES,
    );
    // Absence de ligne externe : aucune relation écrite.
    grande(
        "MATCH ()-[r:R {k: 'absent'}]->() CALL { WITH r SET r.t = 1 RETURN r.k AS k } \
         RETURN k",
        &[],
        GRANDE_INTACTE,
    );
}
