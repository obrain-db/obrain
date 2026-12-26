//! #594. Le contrôle porte sur les bits encore attribuables, y compris
//! quand la poignée ne connaît pas le nom de tous les bits déjà pris.
use obrain_core::graph::{GraphStore as _, GraphStoreMut as _};
use obrain_substrate::{DictSnapshot, SubstrateStore};

#[test]
fn le_lecteur_compte_aussi_les_bits_reserves_sans_nom() {
    use obrain_substrate::registres_partages::{Espace, RegistresPartages};
    let td = tempfile::tempdir().unwrap();
    SubstrateStore::create(td.path()).unwrap().close().unwrap();
    let table = RegistresPartages::ouvrir(td.path()).unwrap();
    table.relever_base(Espace::Labels, 64);
    drop(table);

    let s = SubstrateStore::open_read_only(td.path()).unwrap();
    assert!(s.all_labels().is_empty());
    assert_eq!(s.etiquettes_restantes(), 0);
    assert!(s.valider_etiquettes(&["Neuf"]).is_err());
}

#[test]
fn un_lot_trop_grand_ne_consomme_pas_les_64_noms_avant_dechouer() {
    let td = tempfile::tempdir().unwrap();
    let s = SubstrateStore::create(td.path()).unwrap();
    let noms: Vec<_> = (0..65).map(|i| format!("L{i}")).collect();
    let lot: Vec<_> = noms.iter().map(String::as_str).collect();
    let avant = s.writer().wal().offset();
    let erreur = s.bulk_import_labels_edges(&lot, &[]).unwrap_err();
    assert!(erreur.to_string().contains("64"), "{erreur}");
    assert_eq!(s.etiquettes_restantes(), 64);
    assert_eq!(s.writer().wal().offset(), avant);
    assert!(s.all_labels().is_empty());
    assert_eq!(s.node_count(), 0);

    let mut corrige = vec!["Autre"; 128];
    corrige.extend_from_slice(&lot[..63]);
    s.bulk_import_labels_edges(&corrige, &[]).unwrap();
    assert_eq!(s.etiquettes_restantes(), 0);
    s.checkpoint().unwrap();
    drop(s);
    let s = SubstrateStore::open_read_only(td.path()).unwrap();
    assert_eq!(s.node_count_by_label("Autre"), 128);
    assert_eq!(s.node_count_by_label("L62"), 1);
    assert_eq!(s.node_count(), corrige.len());
}

#[test]
fn un_trou_sous_le_bit_63_ne_libere_pas_de_place() {
    let td = tempfile::tempdir().unwrap();
    SubstrateStore::create(td.path()).unwrap().close().unwrap();
    let chemin = td.path().join("substrate.dict");
    let mut dict = DictSnapshot::load(&chemin).unwrap();
    dict.labels = vec![String::new(); 64];
    dict.labels[63] = "Dernier".to_owned();
    dict.persist(&chemin).unwrap();
    let s = SubstrateStore::open_read_only(td.path()).unwrap();
    assert_eq!(s.all_labels(), ["Dernier"]);
    assert_eq!(s.etiquettes_restantes(), 0);
    s.valider_etiquettes(&["Dernier"]).unwrap();
    assert!(s.valider_etiquettes(&["Neuf"]).is_err());
}

#[test]
fn la_derniere_place_prise_par_un_pair_peut_etre_reutilisee_avec_le_meme_nom() {
    let td = tempfile::tempdir().unwrap();
    {
        let s = SubstrateStore::create(td.path()).unwrap();
        for i in 0..63 {
            s.create_node(&[&format!("L{i}")]);
        }
        s.close().unwrap();
    }
    let a = SubstrateStore::open_shared_write(td.path()).unwrap();
    let b = SubstrateStore::open_shared_write(td.path()).unwrap();
    assert_eq!(a.etiquettes_restantes(), 1);
    b.create_node(&["Pair"]);
    assert_eq!(a.etiquettes_restantes(), 0);
    a.valider_etiquettes(&["L0", "Pair", "Pair"]).unwrap();
    assert!(a.valider_etiquettes(&["Neuf"]).is_err());
}

#[test]
fn un_nom_impossible_ne_reserve_pas_les_precedents() {
    let td = tempfile::tempdir().unwrap();
    let s = SubstrateStore::create(td.path()).unwrap();
    let trop_long = "é".repeat(2_049);
    for nom in ["", &trop_long] {
        assert!(s.bulk_import_labels_edges(&["Valide", nom], &[]).is_err());
        assert_eq!(s.etiquettes_restantes(), 64);
    }
    let limite = format!("{}ab", "é".repeat(2_047));
    s.bulk_import_labels_edges(&[&limite], &[]).unwrap();
    assert_eq!(s.node_count_by_label(&limite), 1);
}

#[test]
fn retirer_une_etiquette_ne_rend_pas_son_bit_a_l_import_suivant() {
    let td = tempfile::tempdir().unwrap();
    {
        let s = SubstrateStore::create(td.path()).unwrap();
        let id = s.create_node(&["Historique"]);
        assert!(s.remove_label(id, "Historique"));
        s.close().unwrap();
    }
    let s = SubstrateStore::open_read_only(td.path()).unwrap();
    assert_eq!(s.node_count_by_label("Historique"), 0);
    assert_eq!(s.all_labels(), ["Historique"]);
    assert_eq!(s.etiquettes_restantes(), 63);
    s.valider_etiquettes(&["Historique", "Historique", "Nouveau"])
        .unwrap();
    assert_eq!(s.etiquettes_restantes(), 63);
    assert_eq!(s.all_labels(), ["Historique"]);
}
