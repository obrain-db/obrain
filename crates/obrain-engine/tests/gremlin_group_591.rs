//! Gremlin #591. `group()` rend une seule carte, même pour une entrée vide.
#![cfg(feature = "gremlin")]

use obrain_common::types::{PropertyKey, Value};
use obrain_engine::ObrainDB;
use std::collections::BTreeMap;

fn base() -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute("CREATE (:P {g: 'a', v: 1}), (:P {g: 'a', v: 2}), (:P {g: 'b', v: 3})")
        .unwrap();
    db
}

fn carte(db: &ObrainDB, requete: &str) -> BTreeMap<PropertyKey, Value> {
    let resultat = db
        .session()
        .execute_language(requete, "gremlin", None)
        .unwrap_or_else(|e| panic!("{requete} : {e}"));
    assert_eq!(resultat.rows.len(), 1, "{requete}");
    assert_eq!(resultat.rows[0].len(), 1, "{requete}");
    resultat.rows[0][0]
        .as_map()
        .unwrap_or_else(|| panic!("{requete} : carte attendue"))
        .clone()
}

#[test]
fn group_repartit_les_sommets_par_cle() {
    let db = base();
    let groupes = carte(&db, "g.V().hasLabel('P').group().by('g')");
    assert_eq!(groupes.len(), 2);
    for (cle, taille) in [("a", 2), ("b", 1)] {
        let liste = groupes[&PropertyKey::from(cle)].as_list().unwrap();
        assert_eq!(liste.len(), taille);
        let sommets = db
            .session()
            .execute_gremlin(&format!("g.V().hasLabel('P').has('g', '{cle}')"))
            .unwrap();
        assert_eq!(sommets.rows.len(), taille);
        for ligne in sommets.rows {
            assert!(liste.contains(&ligne[0]));
        }
    }
}

#[test]
fn group_avec_count_et_group_count_donnent_les_memes_effectifs() {
    let db = base();
    let attendus = BTreeMap::from([
        (PropertyKey::from("a"), Value::Int64(2)),
        (PropertyKey::from("b"), Value::Int64(1)),
    ]);
    for requete in [
        "g.V().hasLabel('P').group().by('g').by(count())",
        "g.V().hasLabel('P').groupCount().by('g')",
    ] {
        assert_eq!(carte(&db, requete), attendus, "{requete}");
    }
}

#[test]
fn la_projection_de_valeur_conserve_les_doublons_et_ignore_les_cles_absentes() {
    let db = base();
    db.session()
        .execute("CREATE (:P {v: 0}), (:P {g: 'a', v: 2})")
        .unwrap();
    let attendus = BTreeMap::from([
        (PropertyKey::from("a"), Value::from(vec![1_i64, 2, 2])),
        (PropertyKey::from("b"), Value::from(vec![3_i64])),
    ]);
    for requete in [
        "g.V().order().by('v').group().by('g').by('v')",
        "g.V().order().by('v').group().by(values('g')).by(values('v'))",
    ] {
        assert_eq!(carte(&db, requete), attendus, "{requete}");
    }
}

#[test]
fn une_entree_vide_donne_une_carte_vide() {
    let db = base();
    for requete in [
        "g.V().hasLabel('Absent').group().by('g')",
        "g.V().hasLabel('Absent').group().by('g').by(count())",
    ] {
        assert_eq!(carte(&db, requete), BTreeMap::new(), "{requete}");
    }
}

#[test]
fn un_modulateur_non_pris_en_charge_est_signale() {
    let db = base();
    for requete in [
        "g.V().group().by('g').by(count()).by('v')",
        "g.V().group().by('g').by(values('v', 'g'))",
        "g.V().group().by('g', desc)",
    ] {
        assert!(db.session().execute_gremlin(requete).is_err(), "{requete}");
    }
}

#[test]
fn deux_cles_distinctes_ne_doivent_pas_s_ecraser_dans_la_carte() {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute("CREATE (:P {g: 1}), (:P {g: '1'})")
        .unwrap();
    for requete in ["g.V().group().by('g')", "g.V().groupCount().by('g')"] {
        let Err(erreur) = db.session().execute_gremlin(requete) else {
            panic!("{requete} : deux groupes distincts sous la même clé");
        };
        assert!(
            erreur.to_string().contains("Distinct group keys"),
            "{requete} : {erreur}"
        );
    }
}

#[test]
fn une_valeur_est_sa_propre_cle_et_fold_collecte_le_groupe() {
    let db = base();
    let attendus = BTreeMap::from([
        (
            PropertyKey::from("a"),
            Value::from(vec![Value::from("a"), Value::from("a")]),
        ),
        (PropertyKey::from("b"), Value::from(vec![Value::from("b")])),
    ]);
    for requete in [
        "g.V().values('g').group()",
        "g.V().values('g').group().by().by(fold())",
    ] {
        assert_eq!(carte(&db, requete), attendus, "{requete}");
    }
    assert_eq!(
        carte(&db, "g.V().group().by(T.label).by(count())"),
        BTreeMap::from([(PropertyKey::from("P"), Value::Int64(3))])
    );
    assert!(
        db.session()
            .execute_gremlin("g.V().union(group(), out())")
            .is_err()
    );
}

/// Le groupe rend des éléments, pas leurs identifiants : relations comprises, et là même où un
/// nœud et une relation portent le même identifiant.
#[test]
fn group_rend_les_elements_et_non_leurs_identifiants() {
    let db = ObrainDB::new_in_memory();
    db.session()
        .execute("CREATE (:P {g: 'a'})-[:R {w: 1}]->(:P {g: 'b'})")
        .unwrap();
    let seul = |requete: &str, cle: &str| {
        let groupes = carte(&db, requete);
        let liste = groupes[&PropertyKey::from(cle)].as_list().unwrap();
        assert_eq!(liste.len(), 1, "{requete}");
        liste[0].clone()
    };
    let sommet = seul("g.V().group().by('g')", "a");
    let sommet = sommet.as_map().expect("un sommet, pas un entier");
    assert_eq!(sommet[&PropertyKey::from("g")], Value::from("a"));
    let arete = seul("g.E().group().by('w')", "1");
    let arete = arete.as_map().expect("une relation, pas un entier");
    assert_eq!(arete[&PropertyKey::from("w")], Value::Int64(1));
    assert_eq!(arete[&PropertyKey::from("_type")], Value::from("R"));
}
