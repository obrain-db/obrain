//! #500 — deux écrivains, la même clé, la même milliseconde.
//!
//! Une écriture qui recouvre une clé doit porter une estampille supérieure à
//! celle qu'elle remplace ; sinon les lecteurs, qui tranchent par estampille,
//! continuent de rendre l'ancienne valeur.
//!
//! Ce fichier reproduit le défaut SANS aucun seam : pas d'horloge forcée, pas
//! d'entrée injectée, seulement l'API publique. Deux poignées en écriture
//! partagée ont chacune leur horloge hybride. L'écrivain A réécrit la clé
//! plusieurs dizaines de fois : dans une même milliseconde son compteur
//! logique monte. L'écrivain B écrit ensuite la clé une fois. S'il tombe dans
//! la milliseconde de A, son compteur logique est plus bas : avant #500 son
//! écriture, acquittée, restait masquée.
//!
//! Le tour qui tombe dans la même milliseconde n'est pas garanti ; soixante
//! tours le rendent presque certain. Mesuré sur `fc29796c` : rouge.
//!
//! ```bash
//! cargo test -p obrain-substrate --test ecriture_recouvre_500
//! ```

use obrain_common::types::{PropertyKey, Value};
use obrain_core::graph::{GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;

const TOURS: i64 = 60;
const RAFALE: i64 = 40;

#[test]
fn le_second_ecrivain_est_relu_meme_dans_la_meme_milliseconde() {
    let td = tempfile::tempdir().expect("tempdir");
    let chemin = td.path().join("kb");
    let id = {
        let s = SubstrateStore::create(&chemin).expect("create");
        let id = s.create_node(&["N"]);
        s.set_node_property(id, "x", Value::Int64(-1));
        s.flush().expect("flush");
        id
    };
    let a = SubstrateStore::open_shared_write(&chemin).expect("écrivain A");
    let b = SubstrateStore::open_shared_write(&chemin).expect("écrivain B");
    let cle = PropertyKey::new("x");

    let mut masquees = Vec::new();
    for tour in 0..TOURS {
        for i in 0..RAFALE {
            a.set_node_property(id, "x", Value::Int64(i));
        }
        let attendue = Value::Int64(1_000_000 + tour);
        b.set_node_property(id, "x", attendue.clone());
        let lectures = [
            ("B, ponctuelle", b.get_node_property(id, &cle)),
            ("A, ponctuelle", a.get_node_property(id, &cle)),
            (
                "B, nœud hydraté",
                b.get_node(id).and_then(|n| n.get_property("x").cloned()),
            ),
        ];
        for (qui, lue) in lectures {
            if lue.as_ref() != Some(&attendue) {
                masquees.push(format!("tour {tour}, {qui} : lu {lue:?}"));
            }
        }
    }
    assert!(
        masquees.is_empty(),
        "{} lectures sur {} ne rendent pas l'écriture acquittée de B :\n{}",
        masquees.len(),
        TOURS * 3,
        masquees.join("\n")
    );
}
