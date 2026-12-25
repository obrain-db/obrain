//! Garde du produit cartésien : les deux preuves que #488 laissait à faire
//! (obrain-db/obrain#482) — le témoin M1 du chemin générique et la frontière
//! indexée M2.
//!
//! Rappel de la forme : `MATCH (a:L {k: x}), (b:L {k: y})` se planifie
//! `Filter(b) → NodeScan(b, input = Filter(a) → NodeScan(a))`. Trois chemins
//! servent le filtre de `b` :
//!
//! - **indexé** : la liste exacte des candidats vient de l'index ;
//! - **label-first** : sans index, tant que le label tient sous le plafond de
//!   matérialisation (`OBRAIN_PLAN_MATERIALISATION_MAX`, 1 024 par défaut), la
//!   liste exacte vient du label filtré ;
//! - **générique** : au-delà, le label est lu et filtré à l'exécution, une fois ;
//!   chaque ligne de gauche se croise avec ce qui en reste. Le garde les compte
//!   alors, avant la première ligne rendue.
//!
//! `garde_produit_predicat_482.rs` couvre les deux premiers, sur 60 nœuds.
//! Ce fichier couvre le troisième (M1) et la frontière exacte (M2).
//!
//! Les tests règlent `OBRAIN_MAX_PRODUIT`, lu à chaque planification : un
//! verrou les sérialise.
//!
//! ```bash
//! cargo test -p obrain-engine --features cypher --test garde_produit_frontiere_482
//! ```

#![cfg(feature = "cypher")]

use std::sync::Mutex;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// Sérialise les tests : le plafond est une variable d'environnement.
static PLAFOND: Mutex<()> = Mutex::new(());

#[allow(unsafe_code)]
fn regler_le_plafond(paires: u64) {
    // SAFETY : écrit sous le verrou `PLAFOND`, que chaque test de ce binaire
    // tient pendant toute sa durée ; aucun autre fil ne lit ni n'écrit
    // l'environnement pendant ce temps.
    unsafe { std::env::set_var("OBRAIN_MAX_PRODUIT", paires.to_string()) };
}

fn compter(db: &ObrainDB, requete: &str) -> Result<Value, String> {
    db.session()
        .execute_cypher(requete)
        .map(|r| r.rows[0][0].clone())
        .map_err(|e| e.to_string())
}

/// M2 — la frontière, sur des cardinalités EXACTES servies par l'index :
/// 50 lignes à gauche, 60 à droite, donc 3 000 paires.
///
/// - plafond 3 000 : le produit ÉGAL au plafond est accepté, résultat exact ;
/// - plafond 2 999 : le même produit, plafond + 1, est refusé, et le message
///   porte les deux comptes exacts.
#[test]
fn m2_un_produit_egal_au_plafond_passe_et_le_suivant_est_refuse() {
    let _verrou = PLAFOND.lock().unwrap_or_else(|e| e.into_inner());
    let db = ObrainDB::new_in_memory();
    db.create_property_index("groupe");
    db.session()
        .execute_cypher(
            "UNWIND range(1, 110) AS i \
             CREATE (:Piece {groupe: CASE WHEN i <= 50 THEN 'g' ELSE 'd' END})",
        )
        .unwrap();
    let requete = "MATCH (a:Piece {groupe: 'g'}), (b:Piece {groupe: 'd'}) RETURN count(*)";

    regler_le_plafond(3_000);
    assert_eq!(
        compter(&db, requete),
        Ok(Value::Int64(3_000)),
        "50 × 60 = 3 000 paires pour un plafond de 3 000 : accepté"
    );

    regler_le_plafond(2_999);
    let refus = compter(&db, requete).expect_err("3 000 paires pour un plafond de 2 999");
    assert!(refus.contains("refus"), "{refus}");
    assert!(
        refus.contains("50 × 60 = 3000") && refus.contains("plafond 2999"),
        "le refus doit porter les comptes exacts et le plafond : {refus}"
    );

    // Le garde ne dépend que du produit : une ligne de moins à droite repasse.
    db.session()
        .execute_cypher("MATCH (b:Piece {groupe: 'd'}) WITH b LIMIT 1 DELETE b")
        .unwrap();
    assert_eq!(
        compter(&db, requete),
        Ok(Value::Int64(2_950)),
        "50 × 59 = 2 950 paires pour un plafond de 2 999 : accepté"
    );
}

/// M1 — le chemin générique : 3 100 nœuds `:Gros`, sans index. Le label dépasse le plafond de
/// matérialisation, donc aucune liste de candidats n'est bâtie à la planification.
fn gros(index: Option<&str>) -> ObrainDB {
    let db = ObrainDB::new_in_memory();
    if let Some(propriete) = index {
        db.create_property_index(propriete);
    }
    db.session()
        .execute_cypher("UNWIND range(1, 3100) AS i CREATE (:Gros {cle: i, reste: i % 1550})")
        .unwrap();
    db
}

/// Un prédicat sélectif borne le produit, index ou non : les deux clés sont uniques, la requête
/// rend une ligne. Sans index, elle était refusée sur le compte du label, `1 × 3100`.
#[test]
fn m1_sur_le_chemin_generique_le_predicat_borne_le_produit() {
    let _verrou = PLAFOND.lock().unwrap_or_else(|e| e.into_inner());
    regler_le_plafond(3_000);
    let requete = "MATCH (a:Gros {cle: 7}), (b:Gros {cle: 9}) RETURN count(*)";
    for index in [None, Some("cle")] {
        assert_eq!(compter(&gros(index), requete), Ok(Value::Int64(1)));
    }
}

/// Le chemin générique refuse toujours un vrai produit : 3 100 nœuds à gauche, lus au compteur,
/// et à droite les deux que le filtre garde, comptés à l'exécution. Une base par requête : la
/// deuxième demande d'une propriété en bâtit l'index.
#[test]
fn m1_sur_le_chemin_generique_un_vrai_produit_reste_refuse() {
    let _verrou = PLAFOND.lock().unwrap_or_else(|e| e.into_inner());
    let requete = "MATCH (a:Gros), (b:Gros {reste: 0}) RETURN count(*)";

    regler_le_plafond(6_200);
    assert_eq!(compter(&gros(None), requete), Ok(Value::Int64(6_200)));

    regler_le_plafond(6_199);
    let refus = compter(&gros(None), requete).expect_err("6 200 paires pour un plafond de 6 199");
    assert!(
        refus.contains("refusé : au moins 3100 × 2 = 6200 paires (plafond 6199)"),
        "{refus}"
    );
}

/// Seul ce qui ne lit que le nœud le filtre avant le produit. Le reste compare deux nœuds, ou peut
/// échouer : il attend les paires, et la condition qui le précède.
#[test]
fn m1_le_reste_du_filtre_attend_les_paires() {
    let _verrou = PLAFOND.lock().unwrap_or_else(|e| e.into_inner());
    regler_le_plafond(10_000);
    let db = gros(None);
    for (condition, attendu) in [
        ("b.reste = 0 AND b.cle > a.cle", 1),
        ("b.reste = 0 AND b.cle > a.cle AND a.reste = 450", 1),
        ("b.reste = 7 AND b.cle > a.cle", 0),
        // `b.cle - 5` s'annule, mais aucun `a` ne va jusque-là.
        ("a.cle < 0 AND 10 / (b.cle - 5) > 1", 0),
    ] {
        let requete =
            format!("MATCH (a:Gros {{cle: 2000}}), (b:Gros) WHERE {condition} RETURN count(*)");
        assert_eq!(
            compter(&db, &requete),
            Ok(Value::Int64(attendu)),
            "{condition}"
        );
    }
}
