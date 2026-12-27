//! Un texte de plus de 256 octets a sa propre colonne. L'index de sous-chaînes le connaît comme
//! les autres, qu'il soit là quand l'index se bâtit ou écrit ensuite.

use obrain_common::types::{NodeId, PropertyKey, Value};
use obrain_core::graph::{GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;

#[test]
fn un_texte_long_se_trouve_comme_un_autre() {
    let td = tempfile::tempdir().unwrap();
    let s = SubstrateStore::create(td.path().join("b")).unwrap();
    let long = |fin: &str| format!("{}{fin}", "mot ".repeat(80));
    let ecrire_long = |id: u64, fin: &str| {
        s.set_node_property(NodeId(id), "nom", Value::String(long(fin).into()));
    };
    let creer = |nom: String| {
        let n = s.create_node(&["N"]);
        s.set_node_property(n, "nom", Value::String(nom.into()));
    };
    let trouves = || {
        let noeuds = s.find_nodes_by_property_contains("nom", "xyz");
        noeuds.map(|noeuds| noeuds.len())
    };
    (0..3000).for_each(|i| creer(format!("banal {i}")));
    ecrire_long(1, "xyz");
    for _ in 0..20 {
        trouves();
    }
    assert_eq!(trouves(), Some(1), "là avant l'index");
    ecrire_long(2, "xyz");
    assert_eq!(trouves(), Some(2), "écrit ensuite");
    ecrire_long(1, "fini");
    assert_eq!(trouves(), Some(1), "réécrit");
    creer(long("xyz"));
    assert_eq!(trouves(), Some(2), "sur un nœud neuf");
    let nom = (PropertyKey::new("nom"), Value::String(long("xyz").into()));
    s.create_node_with_props(&["N"], &[nom]);
    assert_eq!(trouves(), Some(3), "avec le nœud");
}
