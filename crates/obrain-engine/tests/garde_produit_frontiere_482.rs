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
//! - **générique** : au-delà, aucune liste n'est matérialisée ; le scan du
//!   label est rejoué pour chaque ligne de gauche.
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

/// M1 — le témoin du chemin générique.
///
/// 3 100 nœuds `:Gros`, sans index : le label dépasse le plafond de
/// matérialisation, donc aucune liste de candidats n'est bâtie. Le garde ne
/// connaît alors de la droite que le compte du label, et de la gauche — un
/// filtre non matérialisé — rien : sa borne vaut 1.
///
/// Conséquence figée ici : la requête rendrait UNE ligne (les deux clés sont
/// uniques), mais sa borne basse, 1 × 3 100, dépasse un plafond de 3 000. Elle
/// est refusée sur le TRAVAIL du chemin générique (le label rejoué par ligne
/// de gauche), pas sur sa sortie. Le prédicat sélectif ne borne pas le produit
/// sur ce chemin.
///
/// Le même motif avec un index sur la clé est servi par le chemin indexé :
/// 1 × 1, accepté, résultat exact. Au plafond par défaut (10⁹) ce refus
/// demanderait un label de plus d'un milliard de nœuds.
#[test]
fn m1_sur_le_chemin_generique_le_garde_compte_le_label_pas_la_sortie() {
    let _verrou = PLAFOND.lock().unwrap_or_else(|e| e.into_inner());
    regler_le_plafond(3_000);
    let requete = "MATCH (a:Gros {cle: 7}), (b:Gros {cle: 9}) RETURN count(*)";
    let peupler = |db: &ObrainDB| {
        db.session()
            .execute_cypher("UNWIND range(1, 3100) AS i CREATE (:Gros {cle: i})")
            .unwrap();
    };

    let sans_index = ObrainDB::new_in_memory();
    peupler(&sans_index);
    let refus = compter(&sans_index, requete)
        .expect_err("chemin générique : 1 × 3 100 dépasse le plafond de 3 000");
    assert!(refus.contains("refus"), "{refus}");
    assert!(
        refus.contains("1 × 3100 = 3100"),
        "la gauche non matérialisée vaut 1, la droite est le label entier : {refus}"
    );

    // Sous le plafond, le même chemin générique sert la requête, résultat exact.
    regler_le_plafond(3_100);
    assert_eq!(
        compter(&sans_index, requete),
        Ok(Value::Int64(1)),
        "1 × 3 100 pour un plafond de 3 100 : accepté"
    );

    // Avec un index sur la clé, le chemin indexé compte 1 × 1.
    regler_le_plafond(3_000);
    let avec_index = ObrainDB::new_in_memory();
    avec_index.create_property_index("cle");
    peupler(&avec_index);
    assert_eq!(
        compter(&avec_index, requete),
        Ok(Value::Int64(1)),
        "chemin indexé : le prédicat borne le produit"
    );
}
