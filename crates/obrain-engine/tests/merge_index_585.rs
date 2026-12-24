//! `MERGE` d'un nœud demande l'index de sa propriété, comme le fait `MATCH` (obrain#585).
//!
//! Aucune durée : on compte les nœuds que `MERGE` regarde pour trouver son porteur. Sans index,
//! chaque ligne relit toute l'étiquette, et un import regarde le carré de ses lignes.
#![cfg(feature = "cypher")]

use obrain_common::types::Value;
use obrain_core::execution::operators::candidats_de_merge;
use obrain_engine::ObrainDB;

fn jouer(db: &ObrainDB, requete: &str) -> Vec<Vec<Value>> {
    let rendu = db.session().execute_cypher(requete);
    rendu.unwrap_or_else(|e| panic!("{requete}\n{e}")).rows
}

fn entier(db: &ObrainDB, requete: &str) -> i64 {
    match jouer(db, requete).as_slice() {
        [ligne] => match ligne.as_slice() {
            [Value::Int64(entier)] => *entier,
            autre => panic!("{requete}\n{autre:?}"),
        },
        autre => panic!("{requete}\n{autre:?}"),
    }
}

/// Ce que `requete` fait regarder à `MERGE`.
fn regardes(db: &ObrainDB, requete: &str) -> u64 {
    let avant = candidats_de_merge();
    jouer(db, requete);
    candidats_de_merge() - avant
}

/// Deux `MERGE` sur `propriete` : le magasin bâtit un index à la deuxième demande.
fn demander_l_index(db: &ObrainDB, label: &str, propriete: &str) {
    for valeur in [-1, -2] {
        jouer(db, &format!("MERGE (:{label} {{{propriete}: {valeur}}})"));
    }
    jouer(
        db,
        &format!("MATCH (n:{label}) WHERE n.{propriete} < 0 DELETE n"),
    );
}

#[test]
fn un_import_ne_relit_pas_l_etiquette_a_chaque_ligne() {
    let db = ObrainDB::new_in_memory();
    let importer = "UNWIND range(1, 400) AS i MERGE (:K {id: i})";
    // Sans index : 0 + 1 + … + 399 nœuds, soit 79 800.
    // Avec lui : chaque nœud créé se retrouve une fois, pour départager deux écrivains.
    assert_eq!(regardes(&db, importer), 400);
    assert_eq!(entier(&db, "MATCH (k:K) RETURN count(k)"), 400);
    assert!(db.has_property_index("id"));
    // Rejoué, chaque ligne retrouve son nœud : un candidat par ligne, et rien de créé.
    assert_eq!(regardes(&db, importer), 400);
    assert_eq!(entier(&db, "MATCH (k:K) RETURN count(k)"), 400);
    assert_eq!(entier(&db, "MATCH (k:K) RETURN count(DISTINCT k.id)"), 400);
}

#[test]
fn une_valeur_repetee_dans_la_requete_ne_cree_qu_un_noeud() {
    let db = ObrainDB::new_in_memory();
    jouer(
        &db,
        "UNWIND [1, 1, 2, 2, 1, 3, 3, 3] AS i MERGE (:D {id: i})",
    );
    assert_eq!(entier(&db, "MATCH (d:D) RETURN count(d)"), 3);
    // L'index bâti en cours de requête voit les nœuds qu'elle vient de créer.
    assert!(db.has_property_index("id"));
    let rendu = jouer(
        &db,
        "UNWIND [3, 4, 4, 1] AS i MERGE (d:D {id: i}) \
         ON CREATE SET d.neuf = true ON MATCH SET d.vu = true \
         RETURN i, d.neuf, d.vu",
    );
    let (oui, nul) = (Value::Bool(true), Value::Null);
    let attendu = [
        [Value::Int64(3), nul.clone(), oui.clone()],
        // `RETURN` lit après toutes les écritures : la ligne qui a créé le nœud le voit relu.
        [Value::Int64(4), oui.clone(), oui.clone()],
        [Value::Int64(4), oui.clone(), oui.clone()],
        [Value::Int64(1), nul, oui],
    ];
    assert_eq!(rendu, attendu);
    assert_eq!(entier(&db, "MATCH (d:D) RETURN count(d)"), 4);
}

/// Entre deux propriétés, le magasin prend celle qui désigne le moins de nœuds.
#[test]
fn deux_proprietes_se_cherchent_par_la_plus_selective() {
    let db = ObrainDB::new_in_memory();
    let importer = "UNWIND range(1, 90) AS i MERGE (:F {projet: i % 3, chemin: i})";
    jouer(&db, importer);
    assert_eq!(entier(&db, "MATCH (f:F) RETURN count(f)"), 90);
    // `projet` désigne trente nœuds par valeur, `chemin` un seul.
    let relus = regardes(&db, importer);
    assert_eq!(relus, 90, "un candidat par ligne, par `chemin`");
    assert_eq!(entier(&db, "MATCH (f:F) RETURN count(f)"), 90);
    // Une valeur neuve d'une seule des deux propriétés est un autre nœud.
    jouer(&db, "MERGE (:F {projet: 0, chemin: 1})");
    jouer(&db, "MERGE (:F {projet: 9, chemin: 3})");
    assert_eq!(entier(&db, "MATCH (f:F) RETURN count(f)"), 92);
}

/// La recherche par index rend les mêmes porteurs que la relecture de l'étiquette.
#[test]
fn l_index_trouve_ce_que_la_relecture_trouvait() {
    let db = ObrainDB::new_in_memory();
    demander_l_index(&db, "E", "id");
    assert!(db.has_property_index("id"));
    // Un entier et le flottant de même valeur sont la même valeur.
    jouer(&db, "CREATE (:E {id: 5.0})");
    jouer(&db, "UNWIND [5, 5] AS i MERGE (:E {id: i})");
    assert_eq!(entier(&db, "MATCH (e:E) RETURN count(e)"), 1);
    // La recherche est bornée à l'étiquette : le même identifiant ailleurs ne compte pas.
    jouer(&db, "CREATE (:X {id: 7})");
    jouer(&db, "MERGE (:E {id: 7})");
    assert_eq!(entier(&db, "MATCH (e:E {id: 7}) RETURN count(e)"), 1);
    assert_eq!(entier(&db, "MATCH (n {id: 7}) RETURN count(n)"), 2);
    // Toutes les étiquettes du motif comptent, pas seulement la première.
    jouer(&db, "MERGE (:E:G {id: 7})");
    assert_eq!(entier(&db, "MATCH (e:E {id: 7}) RETURN count(e)"), 2);
    jouer(&db, "MERGE (:E:G {id: 7})");
    assert_eq!(entier(&db, "MATCH (e:E:G) RETURN count(e)"), 1);
    // Un nœud supprimé, ou dont la valeur a changé, n'est plus un porteur.
    jouer(&db, "MATCH (e:E {id: 5}) DELETE e");
    jouer(&db, "MERGE (:E {id: 5})");
    assert_eq!(entier(&db, "MATCH (e:E {id: 5}) RETURN count(e)"), 1);
    jouer(&db, "MATCH (e:E {id: 5}) SET e.id = 50");
    jouer(&db, "MERGE (:E {id: 5})");
    jouer(&db, "MERGE (:E {id: 50})");
    assert_eq!(
        entier(&db, "MATCH (e:E) WHERE e.id IN [5, 50] RETURN count(e)"),
        2
    );
}

/// Une valeur qu'aucun index ne sait chercher se cherche encore dans l'étiquette.
#[test]
fn une_valeur_sans_index_se_cherche_dans_l_etiquette() {
    let db = ObrainDB::new_in_memory();
    demander_l_index(&db, "L", "v");
    for valeur in ["[1, 2]", "1.5", "'texte'", "true", "date('2026-12-24')"] {
        for _ in 0..2 {
            jouer(&db, &format!("MERGE (:L {{v: {valeur}}})"));
        }
    }
    assert_eq!(entier(&db, "MATCH (l:L) RETURN count(l)"), 5);
    // Avec une propriété indexée à côté d'elle, aussi.
    for _ in 0..2 {
        jouer(&db, "UNWIND range(1, 4) AS i MERGE (:L {v: [i], id: i})");
    }
    assert_eq!(entier(&db, "MATCH (l:L) RETURN count(l)"), 9);
}

/// Sans étiquette, rien ne borne la recherche : un index déjà bâti, ou tous les nœuds.
#[test]
fn sans_etiquette_la_recherche_ne_change_pas() {
    let db = ObrainDB::new_in_memory();
    jouer(&db, "CREATE (:A {cle: 1}), (:B {cle: 2})");
    assert_eq!(regardes(&db, "MERGE ({cle: 1})"), 2);
    // Un nœud créé se cherche deux fois : avant, puis après, pour départager deux écrivains.
    assert_eq!(regardes(&db, "MERGE ({cle: 3})"), 2 + 3);
    assert_eq!(entier(&db, "MATCH (n) RETURN count(n)"), 3);
    // L'index une fois bâti par des lectures, `MERGE` s'en sert.
    for _ in 0..2 {
        jouer(&db, "MATCH (n:A {cle: 1}) RETURN n.cle");
    }
    assert!(db.has_property_index("cle"));
    assert_eq!(regardes(&db, "MERGE ({cle: 2})"), 1);
    assert_eq!(entier(&db, "MATCH (n) RETURN count(n)"), 3);
    // Une étiquette sans propriété se relit : c'est tout ce que le motif demande.
    assert_eq!(regardes(&db, "MERGE (:A)"), 1);
}

/// Une transaction annulée ne laisse pas son nœud dans l'index.
#[test]
fn un_noeud_annule_n_est_pas_un_porteur() {
    let db = ObrainDB::new_in_memory();
    demander_l_index(&db, "T", "id");
    let mut session = db.session();
    session.begin_transaction().unwrap();
    session.execute_cypher("MERGE (:T {id: 1})").unwrap();
    session.execute_cypher("MERGE (:T {id: 1})").unwrap();
    let dedans = session.execute_cypher("MATCH (t:T) RETURN count(t)");
    assert_eq!(dedans.unwrap().rows, [[Value::Int64(1)]]);
    session.rollback().unwrap();
    assert_eq!(entier(&db, "MATCH (t:T) RETURN count(t)"), 0);
    jouer(&db, "MERGE (:T {id: 1})");
    assert_eq!(entier(&db, "MATCH (t:T) RETURN count(t)"), 1);
}
