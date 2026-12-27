//! Une base se recopie avec sa zone de propriétés au plus serré, sans perdre une valeur et sans
//! toucher à la source (obrain-db/obrain#181).

use std::collections::BTreeMap;
use std::path::Path;

use obrain_common::types::{EdgeId, NodeId, PropertyKey, Value};
use obrain_core::graph::traits::{GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;
use obrain_substrate::retassage::retasser;

const NOEUDS: u32 = 3_000;

/// Six propriétés courtes ; de temps en temps une quantité qui déborde une unité, puis une page.
fn proprietes(i: u32) -> Vec<(String, Value)> {
    let mut p = vec![
        ("id".to_string(), Value::from(format!("evenement-{i}"))),
        ("rang".to_string(), Value::Int64(i64::from(i))),
        ("poids".to_string(), Value::Float64(f64::from(i) / 7.0)),
        ("actif".to_string(), Value::Bool(i.is_multiple_of(2))),
        ("genre".to_string(), Value::from("message")),
        (
            "liste".to_string(),
            Value::List(vec![Value::Int64(1), Value::Null].into()),
        ),
    ];
    let de_plus = match i % 500 {
        7 => 40,
        8 => 400,
        _ => 0,
    };
    p.extend((0..de_plus).map(|k| (format!("cle_{k}"), Value::Int64(k))));
    match i % 100 {
        1 => p.push(("texte".to_string(), Value::from("x".repeat(3_000)))),
        2 => p.push(("vecteur".to_string(), Value::Vector(vec![0.5; 16].into()))),
        3 => p.push(("nan".to_string(), Value::Float64(f64::NAN))),
        4 => p.push((
            "nombres".to_string(),
            Value::List((0..60).map(Value::Int64).collect()),
        )),
        _ => {}
    }
    p
}

/// Écrire comme les versions d'avant : une page par nœud. Chaque essai passe ici d'abord, et la
/// variable ne change plus ensuite.
#[allow(unsafe_code)]
fn une_page_par_chaine() {
    static POSEE: std::sync::Once = std::sync::Once::new();
    // SAFETY : posée une fois, avant qu'aucun fil d'essai n'ouvre une base.
    POSEE.call_once(|| unsafe { std::env::set_var("OBRAIN_PROPS_SLOTS_512", "0") });
}

/// Une base remplie en lot, puis modifiée une écriture à la fois.
fn remplir(chemin: &Path) {
    une_page_par_chaine();
    let s = SubstrateStore::create(chemin).unwrap();
    let etiquettes = vec!["Evenement"; NOEUDS as usize];
    let relations: Vec<(u32, u32, &str)> = (1..NOEUDS).map(|i| (i, i + 1, "SUIT")).collect();
    s.bulk_import_labels_edges(&etiquettes, &relations).unwrap();
    let toutes: Vec<Vec<(String, Value)>> = (0..NOEUDS).map(proprietes).collect();
    let refs: Vec<Vec<(&str, Value)>> = (toutes.iter())
        .map(|l| l.iter().map(|(k, v)| (k.as_str(), v.clone())).collect())
        .collect();
    s.bulk_import_node_props(1, &refs).unwrap();
    s.create_property_index("id");
    for i in 1..200u64 {
        s.set_node_property(NodeId(i), "rang", Value::Int64(-1));
        s.set_edge_property(EdgeId(i), "force", Value::Float64(0.5));
        s.set_edge_property(EdgeId(i), "note", Value::from(format!("n{i}")));
    }
    for i in 50..80u64 {
        s.remove_node_property(NodeId(i), "genre");
        s.remove_edge_property(EdgeId(i), "note");
        s.delete_node(NodeId(i + 1_000));
        s.delete_edge(EdgeId(i + 500));
    }
}

type Vue = BTreeMap<u64, String>;

fn vue(s: &SubstrateStore) -> (Vue, Vue) {
    let ecrire = |p: &obrain_common::types::PropertyMap| {
        let p: BTreeMap<_, _> = p
            .iter()
            .map(|(k, v)| (k.to_string(), format!("{v:?}")))
            .collect();
        format!("{p:?}")
    };
    let noeuds = (1..u64::from(s.slot_high_water()))
        .filter_map(|i| Some((i, GraphStore::get_node(s, NodeId(i))?)))
        .map(|(i, n)| (i, format!("{:?} {}", n.labels, ecrire(&n.properties))));
    let relations = (1..s.edge_slot_high_water())
        .filter_map(|i| Some((i, GraphStore::get_edge(s, EdgeId(i))?)))
        .map(|(i, r)| {
            (
                i,
                format!(
                    "{:?} {}",
                    (r.src, r.dst, &r.edge_type),
                    ecrire(&r.properties)
                ),
            )
        });
    (noeuds.collect(), relations.collect())
}

/// Le nom, la taille et le contenu de chaque fichier.
fn empreinte(base: &Path) -> BTreeMap<String, Vec<u8>> {
    let fichiers = std::fs::read_dir(base).unwrap().map(Result::unwrap);
    fichiers
        .map(|f| {
            (
                f.file_name().to_string_lossy().into_owned(),
                std::fs::read(f.path()).unwrap(),
            )
        })
        .collect()
}

#[test]
fn la_copie_dit_la_meme_chose_et_pese_moins() {
    let dossier = tempfile::tempdir().unwrap();
    let [source, copie] = ["base", "copie"].map(|n| dossier.path().join(n));
    remplir(&source);
    let avant = empreinte(&source);
    let bilan = retasser(&source, &copie).unwrap();
    assert!(empreinte(&source) == avant, "la source a changé");
    assert!(!dossier.path().join("copie.partiel").exists());

    let (longue, courte) = bilan.octets;
    assert_eq!(bilan.noeuds, u64::from(NOEUDS) - 30);
    assert_eq!(bilan.relations, 199);
    let sur_disque = std::fs::metadata(copie.join("substrate.props.v2"))
        .unwrap()
        .len();
    assert!(
        courte * 5 < longue && sur_disque * 4 < longue,
        "{bilan:?}, {sur_disque}"
    );

    let (s, c) = (
        SubstrateStore::open(&source).unwrap(),
        SubstrateStore::open(&copie).unwrap(),
    );
    assert!(vue(&s) == vue(&c), "les deux bases diffèrent");
    assert_eq!(vue(&c).0.len(), NOEUDS as usize - 30);
}

/// La copie est une base comme une autre : elle s'écrit, se cherche, se ferme et se rouvre.
#[test]
fn la_copie_s_ecrit_et_se_rouvre() {
    let dossier = tempfile::tempdir().unwrap();
    let [source, copie] = ["base", "copie"].map(|n| dossier.path().join(n));
    remplir(&source);
    retasser(&source, &copie).unwrap();
    let id = |i: u32| Value::from(format!("evenement-{i}"));
    let neuf = {
        let c = SubstrateStore::open(&copie).unwrap();
        assert_eq!(c.find_nodes_by_property("id", &id(41)), [NodeId(42)]);
        for i in 0..2_000u64 {
            c.set_node_property(
                NodeId(i % 40 + 1),
                &format!("neuve_{}", i % 60),
                Value::Int64(i as i64),
            );
        }
        let neuf = c.create_node(&["Evenement"]);
        c.set_node_property(neuf, "id", Value::from("neuf"));
        c.flush().unwrap();
        neuf
    };
    let c = SubstrateStore::open(&copie).unwrap();
    assert_eq!(
        neuf,
        NodeId(u64::from(NOEUDS) + 1),
        "les numéros ne resservent pas"
    );
    assert_eq!(c.find_nodes_by_property("id", &Value::from("neuf")), [neuf]);
    for i in 0..40u64 {
        let lue = |k: &str| c.get_node_property(NodeId(i + 1), &PropertyKey::new(k));
        assert_eq!(lue("id"), Some(id(i as u32)));
        assert_eq!(
            lue(&format!("neuve_{}", (i + 1_960) % 60)),
            Some(Value::Int64(i as i64 + 1_960))
        );
    }
}

#[test]
fn elle_refuse_d_ecraser_et_de_copier_une_base_ouverte() {
    let dossier = tempfile::tempdir().unwrap();
    let [source, copie] = ["base", "copie"].map(|n| dossier.path().join(n));
    remplir(&source);
    {
        let _ouverte = SubstrateStore::open(&source).unwrap();
        assert!(retasser(&source, &copie).is_err(), "base ouverte");
    }
    retasser(&source, &copie).unwrap();
    assert!(retasser(&source, &copie).is_err(), "destination présente");
    assert!(retasser(&dossier.path().join("rien"), &dossier.path().join("autre")).is_err());
    assert!(!dossier.path().join("autre").exists());
}

#[test]
fn une_base_sans_relation_ou_vide_se_recopie() {
    une_page_par_chaine();
    let dossier = tempfile::tempdir().unwrap();
    for (nom, noeuds) in [("vide", 0), ("seule", 1)] {
        let source = dossier.path().join(nom);
        let copie = dossier.path().join(format!("{nom}-copie"));
        {
            let s = SubstrateStore::create(&source).unwrap();
            for _ in 0..noeuds {
                let n = s.create_node(&["A"]);
                s.set_node_property(n, "nom", Value::from("un"));
            }
            s.flush().unwrap();
        }
        let bilan = retasser(&source, &copie).unwrap();
        assert_eq!((bilan.noeuds, bilan.relations), (noeuds, 0));
        let c = SubstrateStore::open(&copie).unwrap();
        assert_eq!(vue(&c), vue(&SubstrateStore::open(&source).unwrap()));
    }
}
