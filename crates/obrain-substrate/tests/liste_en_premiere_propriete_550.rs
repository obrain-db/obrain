//! La première propriété d'une entité survit à la réouverture, quelle que soit sa taille
//! (obrain#550).
//!
//! Une chaîne de propriétés commence dans un emplacement de 512 octets. Une liste de 59 à 125
//! entiers n'y tient pas : l'écriture était refusée, la valeur restait en mémoire, et
//! disparaissait à la réouverture.

use std::sync::Arc;

use obrain_common::types::{PropertyKey, Value};
use obrain_core::graph::traits::{GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;

/// Des listes de toutes tailles, courtes, moyennes et longues, d'entiers, de flottants et de
/// textes.
fn listes() -> impl Iterator<Item = Value> {
    let element = |genre: usize, i: i64| match genre {
        0 => Value::Int64(i),
        1 => Value::Float64(i as f64 / 7.0),
        _ => Value::String(format!("mot {i}").into()),
    };
    (1..=600).flat_map(move |taille| {
        (0..3).map(move |genre| {
            let elements: Arc<[Value]> = (0..taille).map(|i| element(genre, i)).collect();
            Value::List(elements)
        })
    })
}

#[test]
fn une_liste_en_premiere_propriete_survit_a_la_reouverture() {
    let dossier = tempfile::tempdir().unwrap();
    let base = dossier.path().join("base");
    let store = SubstrateStore::create(&base).unwrap();
    let ancre = store.create_node(&["Ancre"]);
    let ecrites: Vec<_> = listes()
        .map(|liste| {
            let noeud = store.create_node(&["T"]);
            store.set_node_property(noeud, "liste", liste.clone());
            // Une seconde propriété se chaîne derrière la première.
            store.set_node_property(noeud, "suite", Value::Int64(7));
            let relation = store.create_edge(ancre, noeud, "R");
            store.set_edge_property(relation, "liste", liste.clone());
            (noeud, relation, liste)
        })
        .collect();
    store.flush().unwrap();
    drop(store);

    let store = SubstrateStore::open(&base).unwrap();
    let [liste, suite] = ["liste", "suite"].map(PropertyKey::new);
    for (noeud, relation, attendue) in &ecrites {
        let Value::List(elements) = attendue else {
            unreachable!()
        };
        let n = elements.len();
        let lue = store.get_node_property(*noeud, &liste);
        assert_eq!(lue.as_ref(), Some(attendue), "nœud, {n} éléments");
        let lue = store.get_edge_property(*relation, &liste);
        assert_eq!(lue.as_ref(), Some(attendue), "relation, {n} éléments");
        let lue = store.get_node_property(*noeud, &suite);
        assert_eq!(lue, Some(Value::Int64(7)), "la suite, {n} éléments");
    }
}
