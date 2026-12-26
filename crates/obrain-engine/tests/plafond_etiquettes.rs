//! Une base porte plus de 64 étiquettes de nœud (#594). Les 64 premières ont un bit de
//! l'enregistrement ; les autres, au plus 1 365 par nœud, sont désignées par un ensemble. Ce qui
//! dépasse est refusé avant d'écrire : une requête ne tue plus le processus.

use obrain_common::types::Value;
use obrain_engine::{ObrainDB, Session};

/// Les types de sommets d'une ontologie réelle : ils ne tenaient pas dans une base.
const SOMMETS: &[&str] = &[
    "DATA",
    "VALUE",
    "UNIT",
    "VARIABLE",
    "PROPERTY",
    "ENTITY",
    "AGENT",
    "OBJECT",
    "LOCATION",
    "CONCEPT",
    "CATEGORY",
    "DEFINITION",
    "SYMBOL",
    "REPRESENTATION",
    "PROPOSITION",
    "CLAIM",
    "FACT",
    "AXIOM",
    "ASSUMPTION",
    "HYPOTHESIS",
    "CONJECTURE",
    "QUESTION",
    "ANSWER",
    "ARGUMENT",
    "PROOF",
    "COUNTEREXAMPLE",
    "OBSERVATION",
    "EVIDENCE",
    "SOURCE",
    "DOCUMENT",
    "DATASET",
    "MEASUREMENT",
    "EXPERIMENT",
    "EVENT",
    "STATE",
    "PROCESS",
    "ACTION",
    "TRANSITION",
    "TIME_POINT",
    "TIME_INTERVAL",
    "GOAL",
    "SUBGOAL",
    "CONSTRAINT",
    "DECISION",
    "OPTION",
    "RISK",
    "COST",
    "BENEFIT",
    "MODEL",
    "THEORY",
    "RULE",
    "ALGORITHM",
    "FUNCTION",
    "OPERATOR",
    "SPACE",
    "DISTRIBUTION",
    "METRIC",
    "TOOL",
    "CAPABILITY",
    "TASK",
    "ERROR",
    "RESULT",
    "MEMORY",
    "TRACE",
    "SUMMARY",
    "VERSION",
    "CONTEXT",
    "CLUSTER",
    "PATH",
    "ATTRACTOR",
    "BOUNDARY",
    "UNKNOWN",
];

fn entier(s: &Session, requete: &str) -> i64 {
    let rendu = s.execute(requete);
    let rendu = rendu.unwrap_or_else(|e| panic!("{requete} : {e}"));
    rendu.rows[0][0].as_int64().unwrap()
}

fn jouer(s: &Session, requete: &str) {
    s.execute(requete)
        .unwrap_or_else(|e| panic!("{requete} : {e}"));
}

/// Un nœud de chaque type, relié au suivant ; les derniers types n'ont pas de bit.
fn peupler(db: &ObrainDB) {
    let s = db.session();
    for (i, sommet) in SOMMETS.iter().enumerate() {
        jouer(&s, &format!("INSERT (:`{sommet}` {{i: {i}}})"));
    }
    for i in 1..SOMMETS.len() {
        let j = i - 1;
        jouer(
            &s,
            &format!("MATCH (a {{i: {j}}}), (b {{i: {i}}}) INSERT (a)-[:SUIVI]->(b)"),
        );
    }
}

fn verifier(db: &ObrainDB, quand: &str) {
    assert!(SOMMETS.len() > 64);
    let s = db.session();
    for (i, sommet) in SOMMETS.iter().enumerate() {
        let trouve = format!("MATCH (n:`{sommet}`) RETURN n.i");
        assert_eq!(entier(&s, &trouve), i as i64, "{quand} : {sommet}");
        let compte = format!("MATCH (n:`{sommet}`) RETURN count(n)");
        assert_eq!(entier(&s, &compte), 1, "{quand} : {sommet}");
        if i > 0 {
            let avant = SOMMETS[i - 1];
            let relie = format!("MATCH (:`{avant}`)-[r:SUIVI]->(:`{sommet}`) RETURN count(r)");
            assert_eq!(entier(&s, &relie), 1, "{quand} : {avant} puis {sommet}");
        }
    }
    let par_type = "MATCH (n) RETURN labels(n) AS l, count(*) AS c";
    assert_eq!(s.execute(par_type).unwrap().rows.len(), SOMMETS.len());
    let mut comptes: Vec<String> = db.label_counts().into_iter().map(|(l, _)| l).collect();
    comptes.sort_unstable();
    let mut attendus: Vec<String> = SOMMETS.iter().map(|s| (*s).to_string()).collect();
    attendus.sort_unstable();
    assert_eq!(comptes, attendus, "{quand}");
}

#[test]
fn soixante_douze_types_de_sommets() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("base");
    {
        let db = ObrainDB::open_substrate(&chemin).unwrap();
        peupler(&db);
        verifier(&db, "vivante");
        db.close().unwrap();
    }
    verifier(&ObrainDB::open_substrate(&chemin).unwrap(), "rouverte");
    verifier(&ObrainDB::open_read_only(&chemin).unwrap(), "en lecture");
}

#[test]
fn une_etiquette_sans_bit_se_pose_se_retire_et_s_annule() {
    let db = ObrainDB::new_in_memory();
    peupler(&db);
    let mut s = db.session();
    let compte = |s: &Session, e: &str| entier(s, &format!("MATCH (n:{e}) RETURN count(n)"));
    jouer(&s, "MATCH (n) WHERE n.i < 10 SET n:Marque:UNKNOWN");
    assert_eq!((compte(&s, "Marque"), compte(&s, "UNKNOWN")), (10, 11));
    jouer(&s, "MATCH (n:Marque) WHERE n.i < 4 REMOVE n:Marque");
    assert_eq!((compte(&s, "Marque"), compte(&s, "UNKNOWN")), (6, 11));
    let requete = "MATCH (n {i: 5}) RETURN labels(n)";
    let etiquettes = s.execute(requete).unwrap().rows[0][0].clone();
    let attendues: Vec<Value> = ["ENTITY", "UNKNOWN", "Marque"].map(Value::from).into();
    assert_eq!(etiquettes, Value::List(attendues.into()));

    s.begin_transaction().unwrap();
    jouer(&s, "MATCH (n:Marque) REMOVE n:Marque");
    jouer(&s, "MATCH (n {i: 40}) SET n:Marque:Autre");
    jouer(&s, "INSERT (:Marque:BOUNDARY {i: 1000})");
    assert_eq!((compte(&s, "Marque"), compte(&s, "BOUNDARY")), (2, 2));
    assert_eq!(compte(&db.session(), "Marque"), 6, "rien n'est validé");
    s.rollback().unwrap();
    assert_eq!((compte(&s, "Marque"), compte(&s, "BOUNDARY")), (6, 1));
    assert_eq!(compte(&s, "Autre"), 0);
    assert_eq!(s.execute(requete).unwrap().rows[0][0], etiquettes);

    jouer(&s, "MATCH (n:Marque) DETACH DELETE n");
    assert_eq!((compte(&s, "Marque"), compte(&s, "UNKNOWN")), (0, 5));
}

/// Une base dont les 64 bits sont pris.
fn base_pleine() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    for i in 0..64 {
        jouer(&session, &format!("INSERT (:L{i})"));
    }
    db
}

/// Une étiquette sans bit de plus qu'un nœud n'en porte.
fn une_de_trop() -> String {
    let noms: Vec<String> = (0..1_366).map(|i| format!(":Neuf{i}")).collect();
    noms.concat()
}

/// La requête est refusée, le processus reste, et la base n'a pas bougé.
#[track_caller]
fn refuser<T>(db: &ObrainDB, jouee: Result<T, impl ToString>) {
    let message = jouee.err().expect("1 366 étiquettes sans bit").to_string();
    assert!(
        message.contains("1365") && message.contains("64"),
        "{message}"
    );
    assert_eq!(db.label_counts().len(), 64);
    let s = db.session();
    assert_eq!(entier(&s, "MATCH (n) RETURN count(n)"), 64);
    assert_eq!(entier(&s, "MATCH (n:L0) RETURN count(n)"), 1);
}

#[test]
fn un_noeud_n_a_pas_plus_de_1_365_etiquettes_sans_bit() {
    let neuves = une_de_trop();
    for requete in [
        format!("INSERT ({neuves})"),
        format!("INSERT (:L3{neuves})"),
        format!("MERGE (n{neuves})"),
        format!("MATCH (n:L0) SET n{neuves}"),
    ] {
        let db = base_pleine();
        refuser(&db, db.session().execute(&requete));
    }
}

#[test]
fn le_plafond_compte_les_etiquettes_deja_portees() {
    let db = base_pleine();
    let s = db.session();
    let suite = |nom: &str, n: usize| {
        let noms: Vec<String> = (0..n).map(|i| format!(":{nom}{i}")).collect();
        noms.concat()
    };
    let (portees, voulues) = (suite("Portee", 700), suite("Voulue", 666));
    jouer(&s, &format!("MATCH (n:L0) SET n{portees}"));
    let erreur = s.execute(&format!("MATCH (n:L0) SET n{voulues}"));
    let message = erreur.expect_err("700 + 666").to_string();
    assert!(message.contains("1365"), "{message}");
    assert_eq!(entier(&s, "MATCH (n:Voulue0) RETURN count(n)"), 0);
    // Une étiquette déjà portée, ou qui a un bit, ne compte pas.
    let une_de_moins = voulues.rsplit_once(':').unwrap().0;
    jouer(&s, &format!("MATCH (n:L0) SET n:L1:Portee3{une_de_moins}"));
    assert_eq!(entier(&s, "MATCH (n:Voulue0) RETURN count(n)"), 1);
    assert_eq!(entier(&s, "MATCH (n:L1) RETURN count(n)"), 2);
}

#[test]
fn set_sans_cible_ne_demande_rien() {
    let db = base_pleine();
    let s = db.session();
    let neuves = une_de_trop();
    let avant = db.label_counts();
    jouer(&s, &format!("MATCH (n:Absent) SET n{neuves}"));
    jouer(
        &s,
        &format!("MATCH (a:L0) OPTIONAL MATCH (a)-->(b) SET b{neuves}"),
    );
    assert_eq!(db.label_counts(), avant);
}

#[cfg(feature = "cypher")]
#[test]
fn cypher_merge_controle_seulement_la_branche_executee() {
    let db = base_pleine();
    let s = db.session();
    let neuves = une_de_trop();
    s.execute_cypher(&format!("MERGE (n:L0) ON CREATE SET n{neuves}"))
        .unwrap();
    refuser(
        &db,
        s.execute_cypher(&format!("MERGE (n:L0) ON MATCH SET n{neuves}")),
    );
}

/// Ce qui se déclare sur une étiquette vaut aussi pour une étiquette sans bit.
#[test]
fn une_contrainte_et_un_index_sur_une_etiquette_sans_bit() {
    let db = base_pleine();
    let s = db.session();
    jouer(
        &s,
        "CREATE CONSTRAINT une_cle FOR (p:Personne) REQUIRE p.cle IS UNIQUE",
    );
    db.create_property_index("cle");
    for i in 0..50 {
        jouer(&s, &format!("INSERT (:Personne:L{i} {{cle: {i}}})"));
    }
    assert!(s.execute("INSERT (:Personne {cle: 7})").is_err());
    jouer(&s, "INSERT (:Autre {cle: 7})");
    assert!(s.execute("MATCH (n:Autre) SET n:Personne").is_err());
    let lu = "MATCH (p:Personne {cle: 7}) RETURN count(p)";
    assert_eq!(entier(&s, lu), 1);
    assert_eq!(entier(&s, "MATCH (n:Personne:L7) RETURN n.cle"), 7);
}
