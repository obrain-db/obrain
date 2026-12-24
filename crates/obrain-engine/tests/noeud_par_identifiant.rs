//! Un identifiant désigne un nœud ; il ne dit ni son étiquette, ni ce que demande le reste du
//! `WHERE`.
//!
//! `MATCH (n:File) WHERE id(n) = 4` rendait le nœud 4, quelle que soit son étiquette, et un
//! `DELETE` l'aurait supprimé. `WHERE id(n) < 1000 AND n.age > 30` rendait tous les nœuds de
//! l'intervalle, sans lire l'âge. Aucune erreur dans les deux cas.
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// `a1`, `a2` et `a3` sont des `A`, `b1` et `b2` des `B` ; `k` vaut 1 ou 2.
fn base() -> (ObrainDB, Vec<i64>) {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute_cypher(
            "CREATE (:A {nom: 'a1', k: 1}), (:B {nom: 'b1', k: 1}), (:A {nom: 'a2', k: 2}), \
             (:B {nom: 'b2', k: 2}), (:A {nom: 'a3', k: 1})",
        )
        .unwrap();
    let mut ids = Vec::new();
    for nom in ["a1", "b1", "a2", "b2", "a3"] {
        let requete = format!("MATCH (n {{nom: '{nom}'}}) RETURN id(n)");
        let rendu = db.session().execute_cypher(&requete).unwrap();
        let Value::Int64(id) = rendu.rows[0][0] else {
            panic!("{rendu:?}")
        };
        ids.push(id);
    }
    (db, ids)
}

/// La même, créée sans requête : aucune date de naissance n'est alors tenue, et la visibilité se
/// lit par un autre chemin.
fn base_sans_transaction() -> (ObrainDB, Vec<i64>) {
    let db = ObrainDB::new_in_memory();
    let session = db.session();
    let creer = |(nom, label, k): (&str, &str, i64)| {
        let proprietes = [("nom", Value::from(nom)), ("k", Value::Int64(k))];
        session.create_node_with_props(&[label], proprietes).0 as i64
    };
    let noeuds = [
        ("a1", "A", 1),
        ("b1", "B", 1),
        ("a2", "A", 2),
        ("b2", "B", 2),
        ("a3", "A", 1),
    ];
    let ids = noeuds.map(creer).to_vec();
    drop(session);
    (db, ids)
}

fn noms(db: &ObrainDB, requete: &str) -> String {
    let rendu = db.session().execute_cypher(requete);
    let rendu = rendu.unwrap_or_else(|e| panic!("{requete}\n{e}"));
    let mut noms: Vec<String> = (rendu.rows.iter())
        .map(|ligne| match &ligne[0] {
            Value::String(nom) => nom.to_string(),
            autre => format!("{autre:?}"),
        })
        .collect();
    noms.sort();
    noms.join(" ")
}

#[test]
fn l_etiquette_et_le_reste_du_where_se_verifient() {
    let (db, ids) = base_sans_transaction();
    verifier_chaque_forme(&db, &ids);
    let (db, ids) = base();
    verifier_chaque_forme(&db, &ids);
    // Une transaction ouverte ailleurs n'y change rien.
    let mut autre = db.session();
    autre.begin_transaction().unwrap();
    autre
        .execute_cypher("CREATE (:A {nom: 'en cours'})")
        .unwrap();
    verifier_chaque_forme(&db, &ids);
}

fn verifier_chaque_forme(db: &ObrainDB, ids: &[i64]) {
    let [a1, b1, a2, b2, a3] = ids[..] else {
        unreachable!()
    };
    assert_eq!([b1, a2, b2, a3], [a1 + 1, a1 + 2, a1 + 3, a1 + 4]);
    let fin = a3 + 1;
    let au_dela = (1_i64 << 32) + a1;
    for (motif, conditions, attendus) in [
        // Un identifiant.
        ("(n:A)", format!("id(n) = {a1}"), "a1"),
        ("(n:B)", format!("id(n) = {a1}"), ""),
        ("(n:Inconnue)", format!("id(n) = {a1}"), ""),
        ("(n)", format!("id(n) = {a1} AND n.k = 2"), ""),
        ("(n)", format!("{a1} = id(n) AND n.k = 1"), "a1"),
        ("(n)", format!("id(n) = {a1} AND id(n) = {b1}"), ""),
        ("(n)", format!("id(n) = {a1} AND id(n) = {a1}"), "a1"),
        ("(n)", format!("id(n) = {a1} AND id(n) IN [{b1}, {a2}]"), ""),
        // Une liste, où il se répète.
        ("(n)", format!("id(n) IN [{a1}, {b1}, {a1}]"), "a1 b1"),
        ("(n:B)", format!("id(n) IN [{a1}, {b1}, {a1}]"), "b1"),
        ("(n)", format!("id(n) IN [{a1}, {b2}] AND n.k = 2"), "b2"),
        (
            "(n)",
            format!("id(n) IN [{a1}, {b1}] AND id(n) IN [{b1}, {a2}]"),
            "b1",
        ),
        // Un intervalle.
        ("(n:B)", format!("id(n) >= {a1} AND id(n) < {fin}"), "b1 b2"),
        ("(n)", format!("id(n) < {fin} AND n.k = 2"), "a2 b2"),
        ("(n:A)", format!("n.k > 1 AND id(n) <= {a3}"), "a2"),
        (
            "(n)",
            format!("id(n) < {fin} AND (n.nom = 'a1' OR n:B)"),
            "a1 b1 b2",
        ),
        // De plusieurs bornes, la plus étroite.
        (
            "(n)",
            format!("id(n) > {b1} AND id(n) > {a1} AND id(n) < {fin}"),
            "a2 a3 b2",
        ),
        (
            "(n)",
            format!("id(n) < {a2} AND id(n) < {fin} AND {a1} <= id(n)"),
            "a1 b1",
        ),
        // Écrites à gauche.
        ("(n)", format!("{a1} < id(n) AND {a2} > id(n)"), "b1"),
        ("(n)", format!("{a1} < id(n) AND {a2} >= id(n)"), "a2 b1"),
        // La base réserve les identifiants par blocs : celui que personne n'a pris n'est pas un
        // nœud sans propriété.
        ("(n)", format!("id(n) = {fin}"), ""),
        ("(n)", format!("id(n) IN [{}, {b1}, {fin}]", fin + 40), "b1"),
        (
            "(n)",
            format!("id(n) >= {b2} AND id(n) < {}", fin + 2000),
            "a3 b2",
        ),
        // Au-delà de ce qu'elle a réservé, ses 32 bits de poids faible n'en désignent pas un autre.
        ("(n)", format!("id(n) = {au_dela}"), ""),
        ("(n)", format!("id(n) IN [{au_dela}, {b1}]"), "b1"),
        (
            "(n)",
            format!("id(n) >= {au_dela} AND id(n) < {}", au_dela + 5),
            "",
        ),
        ("(n)", format!("id(n) >= -5 AND id(n) < {a2}"), "a1 b1"),
        (
            "(n)",
            format!("id(n) <= {} AND id(n) >= {}", i64::MAX, i64::MAX),
            "",
        ),
        ("(n)", format!("id(n) > {} AND id(n) < {fin}", i64::MAX), ""),
    ] {
        let requete = format!("MATCH {motif} WHERE {conditions} RETURN n.nom");
        assert_eq!(noms(db, &requete), attendus, "{requete}");
    }
    // Donné par la ligne d'avant, il suit les mêmes règles.
    for (motif, attendus) in [("(n)", "a1 b1 b1"), ("(n:B)", "b1 b1"), ("(n {k: 2})", "")] {
        let requete = format!(
            "UNWIND [{a1}, {b1}, {b1}.0, {fin}, {au_dela}, {b1}.5, -1, null, 'x'] AS i \
             MATCH {motif} WHERE id(n) = i RETURN n.nom"
        );
        assert_eq!(noms(db, &requete), attendus, "{requete}");
    }
    let requete = format!(
        "UNWIND [[{b1}, {a1}, {b1}, {fin}, {au_dela}], [], null, [{b2}]] AS i \
         MATCH (n:B) WHERE id(n) IN i RETURN n.nom"
    );
    assert_eq!(noms(db, &requete), "b1 b2", "{requete}");
}

/// Une liste de valeurs rend les mêmes nœuds, que l'index sache toutes les chercher ou non.
#[test]
fn une_liste_de_valeurs_se_lit_dans_l_index_ou_sur_chaque_noeud() {
    let (db, _) = base();
    for avec_index in [false, true] {
        if avec_index {
            db.create_property_index("k");
            db.create_property_index("nom");
        }
        for (conditions, attendus) in [
            ("n.k IN [1.0]", "a1 a3 b1"),
            ("n.k IN [2.0, 5, 2]", "a2 b2"),
            ("n.k IN [1.5, 2]", "a2 b2"),
            ("n.k IN [[1], 2]", "a2 b2"),
            ("n.k IN [null, 2]", "a2 b2"),
            ("n.k IN ['1', true]", ""),
            ("n.k IN []", ""),
            ("n.nom IN ['a1', 'a1', 'b2']", "a1 b2"),
            ("n.nom IN ['a1', 'b2'] AND n.k = 2", "b2"),
            ("n.nom IN ['a1', 'b2'] AND n:A", "a1"),
        ] {
            let requete = format!("MATCH (n) WHERE {conditions} RETURN n.nom");
            assert_eq!(noms(&db, &requete), attendus, "{avec_index} {requete}");
        }
    }
}

#[test]
fn une_ecriture_ne_touche_pas_un_noeud_d_une_autre_etiquette() {
    let (db, ids) = base();
    let tous = "MATCH (n) RETURN n.nom";
    for requete in [
        format!("MATCH (n:B) WHERE id(n) = {} DETACH DELETE n", ids[0]),
        format!(
            "MATCH (n:B) WHERE id(n) IN [{}] SET n.nom = 'perdu'",
            ids[2]
        ),
        format!(
            "MATCH (n) WHERE id(n) <= {} AND n.k = 3 DETACH DELETE n",
            ids[4]
        ),
    ] {
        db.session().execute_cypher(&requete).unwrap();
        assert_eq!(noms(&db, tous), "a1 a2 a3 b1 b2", "{requete}");
    }
}

/// Ce qu'une transaction ouverte a créé n'est pas encore là pour les autres, même désigné par
/// son identifiant ; ce qu'elle a supprimé n'y est plus pour elle.
#[test]
fn un_identifiant_ne_traverse_pas_une_transaction_ouverte() {
    let (db, ids) = base();
    let mut ecrivain = db.session();
    ecrivain.begin_transaction().unwrap();
    ecrivain
        .execute_cypher("CREATE (:A {nom: 'en cours'})")
        .unwrap();
    let rendu = ecrivain
        .execute_cypher("MATCH (n {nom: 'en cours'}) RETURN id(n)")
        .unwrap();
    let Value::Int64(id) = rendu.rows[0][0] else {
        panic!("{rendu:?}")
    };
    let par_identifiant = format!("MATCH (n:A) WHERE id(n) = {id} RETURN n.nom");
    assert_eq!(noms(&db, &par_identifiant), "");
    assert_eq!(
        ecrivain
            .execute_cypher(&par_identifiant)
            .unwrap()
            .rows
            .len(),
        1
    );
    let efface = format!("MATCH (n:A) WHERE id(n) = {} DELETE n", ids[0]);
    ecrivain.execute_cypher(&efface).unwrap();
    let par_identifiant = format!("MATCH (n:A) WHERE id(n) = {} RETURN n.nom", ids[0]);
    assert_eq!(
        ecrivain
            .execute_cypher(&par_identifiant)
            .unwrap()
            .rows
            .len(),
        0
    );
    ecrivain.commit().unwrap();
    assert_eq!(noms(&db, "MATCH (n:A) RETURN n.nom"), "a2 a3 en cours");
}
