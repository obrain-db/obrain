//! obrain#738 : graph types, schémas et liens d'un graphe à son type reviennent à la réouverture.

use obrain_engine::ObrainDB;

fn dire(db: &ObrainDB, requete: &str) -> String {
    match db.execute(requete) {
        Ok(r) => format!("{:?}", r.rows),
        Err(e) => panic!("{requete} : {e}"),
    }
}

#[test]
fn ce_que_le_schema_declare_revient() {
    let dossier = tempfile::tempdir().unwrap();
    let base = dossier.path().join("base");
    let etat = |db: &ObrainDB| {
        let mut vu: Vec<String> = [
            "SHOW NODE TYPES",
            "SHOW EDGE TYPES",
            "SHOW GRAPH TYPES",
            "SHOW SCHEMAS",
            "SHOW GRAPHS",
        ]
        .map(|q| dire(db, q))
        .into();
        // Un graphe sans type en montre un ouvert, ou celui que ses types suggèrent.
        for graphe in ["typed", "copie", "libre"] {
            dire(db, &format!("CREATE GRAPH TYPE lu LIKE {graphe}"));
            vu.push(format!("{graphe} {}", dire(db, "SHOW GRAPH TYPE lu")));
            dire(db, "DROP GRAPH TYPE lu");
        }
        vu
    };
    let db = ObrainDB::open(&base).unwrap();
    for ordre in [
        "CREATE GRAPH TYPE social (NODE TYPE Personne (nom STRING NOT NULL), EDGE TYPE CONNAIT ())",
        "ALTER GRAPH TYPE social ADD NODE TYPE Societe",
        "CREATE GRAPH TYPE ephemere (NODE TYPE Rien ())",
        "DROP GRAPH TYPE ephemere",
        "CREATE SCHEMA garde",
        "CREATE SCHEMA jete",
        "DROP SCHEMA jete",
        "CREATE GRAPH typed TYPED social",
        "CREATE GRAPH copie LIKE typed",
        "CREATE GRAPH libre TYPED social",
        "DROP GRAPH libre",
        // Le même nom, sans type : le lien du graphe supprimé ne lui revient pas.
        "CREATE GRAPH libre",
    ] {
        dire(&db, ordre);
    }
    let avant = etat(&db);
    let tout = avant.join("\n");
    println!("{tout}");
    for (mot, present) in [
        ("social", true),
        ("ephemere", false),
        ("jete", false),
        ("garde", true),
    ] {
        assert_eq!(tout.contains(mot), present, "{mot} dans {tout}");
    }
    db.close().unwrap();
    let db = ObrainDB::open(&base).unwrap();
    assert_eq!(etat(&db), avant);
    db.close().unwrap();
}
