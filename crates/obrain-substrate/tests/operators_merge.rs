//! Integration tests for `obrain_core::execution::operators::MergeOperator`
//! against the substrate backend.
//!
//! ## Why this lives in obrain-substrate and not in obrain-core
//!
//! Relocated as part of T17 Step 3 W2/Class-2 follow-up (decision
//! `b1dfe229`). `obrain-core` cannot take `obrain-substrate` as a
//! dev-dependency without creating two distinct compilation units of
//! `obrain-core` (gotcha `598dda40`). The forward direction
//! (`obrain-substrate → obrain-core`) has no cycle, so moving operator
//! tests into an integration test of `obrain-substrate` is the
//! post-T17-cutover home for the LPG-era fixtures.
//!
//! Run with:
//!
//! ```bash
//! cargo test -p obrain-substrate --test operators_merge
//! ```

use obrain_common::types::{LogicalType, PropertyKey, Value};
use obrain_core::execution::operators::{MergeConfig, MergeOperator, Operator, PropertySource};
use obrain_core::graph::traits::GraphStoreMut;
use obrain_substrate::SubstrateStore;
use std::sync::Arc;

fn const_props(props: Vec<(&str, Value)>) -> Vec<(String, PropertySource)> {
    props
        .into_iter()
        .map(|(k, v)| (k.to_string(), PropertySource::Constant(v)))
        .collect()
}

#[test]
fn test_merge_creates_new_node() {
    let store: Arc<dyn GraphStoreMut> = Arc::new(SubstrateStore::open_tempfile().unwrap());

    // MERGE should create a new node since none exists
    let mut merge = MergeOperator::new(
        Arc::clone(&store),
        None,
        MergeConfig {
            variable: "n".to_string(),
            labels: vec!["Person".to_string()],
            match_properties: const_props(vec![("name", Value::String("Alix".into()))]),
            on_create_properties: vec![],
            on_match_properties: vec![],
            output_schema: vec![LogicalType::Node],
            output_column: 0,
            bound_variable_column: None,
        },
    );

    let result = merge.next().unwrap();
    assert!(result.is_some());

    // Verify node was created
    let nodes = store.nodes_by_label("Person");
    assert_eq!(nodes.len(), 1);

    let node = store.get_node(nodes[0]).unwrap();
    assert!(node.has_label("Person"));
    assert_eq!(
        node.properties.get(&PropertyKey::new("name")),
        Some(&Value::String("Alix".into()))
    );
}

#[test]
fn test_merge_matches_existing_node() {
    let store: Arc<dyn GraphStoreMut> = Arc::new(SubstrateStore::open_tempfile().unwrap());

    // Create an existing node
    store.create_node_with_props(
        &["Person"],
        &[(PropertyKey::new("name"), Value::String("Gus".into()))],
    );

    // MERGE should find the existing node
    let mut merge = MergeOperator::new(
        Arc::clone(&store),
        None,
        MergeConfig {
            variable: "n".to_string(),
            labels: vec!["Person".to_string()],
            match_properties: const_props(vec![("name", Value::String("Gus".into()))]),
            on_create_properties: vec![],
            on_match_properties: vec![],
            output_schema: vec![LogicalType::Node],
            output_column: 0,
            bound_variable_column: None,
        },
    );

    let result = merge.next().unwrap();
    assert!(result.is_some());

    // Verify only one node exists (no new node created)
    let nodes = store.nodes_by_label("Person");
    assert_eq!(nodes.len(), 1);
}

#[test]
fn test_merge_with_on_create() {
    let store: Arc<dyn GraphStoreMut> = Arc::new(SubstrateStore::open_tempfile().unwrap());

    // MERGE with ON CREATE SET
    let mut merge = MergeOperator::new(
        Arc::clone(&store),
        None,
        MergeConfig {
            variable: "n".to_string(),
            labels: vec!["Person".to_string()],
            match_properties: const_props(vec![("name", Value::String("Vincent".into()))]),
            on_create_properties: const_props(vec![("created", Value::Bool(true))]),
            on_match_properties: vec![],
            output_schema: vec![LogicalType::Node],
            output_column: 0,
            bound_variable_column: None,
        },
    );

    let _ = merge.next().unwrap();

    // Verify node has both match properties and on_create properties
    let nodes = store.nodes_by_label("Person");
    let node = store.get_node(nodes[0]).unwrap();
    assert_eq!(
        node.properties.get(&PropertyKey::new("name")),
        Some(&Value::String("Vincent".into()))
    );
    assert_eq!(
        node.properties.get(&PropertyKey::new("created")),
        Some(&Value::Bool(true))
    );
}

#[test]
fn test_merge_with_on_match() {
    let store: Arc<dyn GraphStoreMut> = Arc::new(SubstrateStore::open_tempfile().unwrap());

    // Create an existing node
    let node_id = store.create_node_with_props(
        &["Person"],
        &[(PropertyKey::new("name"), Value::String("Jules".into()))],
    );

    // MERGE with ON MATCH SET
    let mut merge = MergeOperator::new(
        Arc::clone(&store),
        None,
        MergeConfig {
            variable: "n".to_string(),
            labels: vec!["Person".to_string()],
            match_properties: const_props(vec![("name", Value::String("Jules".into()))]),
            on_create_properties: vec![],
            on_match_properties: const_props(vec![("updated", Value::Bool(true))]),
            output_schema: vec![LogicalType::Node],
            output_column: 0,
            bound_variable_column: None,
        },
    );

    let _ = merge.next().unwrap();

    // Verify node has the on_match property added
    let node = store.get_node(node_id).unwrap();
    assert_eq!(
        node.properties.get(&PropertyKey::new("updated")),
        Some(&Value::Bool(true))
    );
}

/// T17b (2026-08-05) : avec un index de propriété enregistré sur la clé de
/// match, MERGE matche le nœud existant via l'index (candidats 0/1) au lieu
/// du scan de label — même résultat, pas de doublon, et un second MERGE sur
/// une valeur absente crée bien un nouveau nœud.
#[test]
fn t17b_merge_uses_property_index_and_stays_correct() {
    let store: Arc<dyn GraphStoreMut> = Arc::new(SubstrateStore::open_tempfile().unwrap());
    store.create_property_index("id");
    assert!(store.has_property_index("id"));

    let existing = store.create_node_with_props(
        &["Rec"],
        &[(PropertyKey::new("id"), Value::String("pa_1".into()))],
    );

    let merge_for = |value: &str| {
        MergeOperator::new(
            Arc::clone(&store),
            None,
            MergeConfig {
                variable: "n".to_string(),
                labels: vec!["Rec".to_string()],
                match_properties: const_props(vec![("id", Value::String(value.into()))]),
                on_create_properties: vec![],
                on_match_properties: vec![],
                output_schema: vec![LogicalType::Node],
                output_column: 0,
                bound_variable_column: None,
            },
        )
    };

    // Match d'un existant : pas de création.
    let mut m1 = merge_for("pa_1");
    let _ = m1.next().unwrap();
    assert_eq!(store.nodes_by_label("Rec").len(), 1);

    // Valeur absente : création d'un nouveau nœud, indexé à son tour.
    let mut m2 = merge_for("pa_2");
    let _ = m2.next().unwrap();
    let recs = store.nodes_by_label("Rec");
    assert_eq!(recs.len(), 2);
    assert!(recs.contains(&existing));

    // Rejouer le MERGE sur pa_2 ne duplique pas (l'index a bien vu la
    // création faite PAR le MergeOperator lui-même).
    let mut m3 = merge_for("pa_2");
    let _ = m3.next().unwrap();
    assert_eq!(store.nodes_by_label("Rec").len(), 2);
}

// ---------------------------------------------------------------------------
// #452 — MERGE sous transaction : écriture versionnée, déclaration au traqueur
// de conflits, et relation. Les opérateurs sont pilotés directement sur un
// `SubstrateStore` réel : aucun double du store, seul le traqueur est un
// témoin qui ENREGISTRE ce qu'on lui déclare.
// ---------------------------------------------------------------------------

use obrain_common::types::{EdgeId, NodeId, TransactionId};
use obrain_core::execution::chunk::{DataChunk, DataChunkBuilder};
use obrain_core::execution::operators::{
    MergeRelationshipConfig, MergeRelationshipOperator, OperatorError, OperatorResult,
    SharedWriteTracker, WriteTracker,
};
use obrain_core::graph::Direction;
use std::sync::Mutex;

/// Traqueur témoin : garde, dans l'ordre, chaque écriture déclarée.
#[derive(Default)]
struct TraqueurTemoin {
    noeuds: Mutex<Vec<(TransactionId, NodeId)>>,
    aretes: Mutex<Vec<(TransactionId, EdgeId)>>,
    refuser: bool,
}

impl WriteTracker for TraqueurTemoin {
    fn record_node_write(&self, tx: TransactionId, id: NodeId) -> Result<(), OperatorError> {
        if self.refuser {
            return Err(OperatorError::WriteConflict(format!("noeud {id:?}")));
        }
        self.noeuds.lock().unwrap().push((tx, id));
        Ok(())
    }

    fn record_edge_write(&self, tx: TransactionId, id: EdgeId) -> Result<(), OperatorError> {
        if self.refuser {
            return Err(OperatorError::WriteConflict(format!("arête {id:?}")));
        }
        self.aretes.lock().unwrap().push((tx, id));
        Ok(())
    }
}

/// Entrée à une seule ligne `(source, cible)` pour `MergeRelationshipOperator`.
/// `reset` la rend rejouable : un même opérateur peut donc être rejoué.
struct UneLigne {
    src: NodeId,
    dst: NodeId,
    servi: bool,
}

impl Operator for UneLigne {
    fn next(&mut self) -> OperatorResult {
        if self.servi {
            return Ok(None);
        }
        self.servi = true;
        let mut builder =
            DataChunkBuilder::with_capacity(&[LogicalType::Node, LogicalType::Node], 1);
        builder.column_mut(0).unwrap().push_node_id(self.src);
        builder.column_mut(1).unwrap().push_node_id(self.dst);
        builder.advance_row();
        Ok(Some(builder.finish()))
    }

    fn reset(&mut self) {
        self.servi = false;
    }

    fn name(&self) -> &'static str {
        "UneLigne"
    }
}

fn config_noeud(on_match: Vec<(&str, Value)>, match_props: Vec<(&str, Value)>) -> MergeConfig {
    MergeConfig {
        variable: "n".to_string(),
        labels: vec!["Person".to_string()],
        match_properties: const_props(match_props),
        on_create_properties: vec![],
        on_match_properties: const_props(on_match),
        output_schema: vec![LogicalType::Node],
        output_column: 0,
        bound_variable_column: None,
    }
}

fn noeud_de(chunk: &DataChunk) -> NodeId {
    chunk
        .column(0)
        .and_then(|c| c.get_node_id(0))
        .expect("la colonne 0 porte le nœud fusionné")
}

fn config_arete(
    on_create: Vec<(&str, Value)>,
    on_match: Vec<(&str, Value)>,
) -> MergeRelationshipConfig {
    MergeRelationshipConfig {
        source_column: 0,
        target_column: 1,
        source_variable: "a".to_string(),
        target_variable: "b".to_string(),
        edge_type: "KNOWS".to_string(),
        undirected: false,
        match_properties: const_props(vec![("depuis", Value::Int64(2020))]),
        on_create_properties: const_props(on_create),
        on_match_properties: const_props(on_match),
        output_schema: vec![LogicalType::Node, LogicalType::Node, LogicalType::Edge],
        edge_output_column: 2,
    }
}

fn arete_de(chunk: &DataChunk) -> EdgeId {
    chunk
        .column(2)
        .and_then(|c| c.get_edge_id(0))
        .expect("la colonne 2 porte l'arête fusionnée")
}

/// Création d'un nœud SOUS transaction : écriture versionnée (le store la
/// connaît sous cette transaction) ET déclaration au traqueur, une seule fois,
/// avec l'identifiant réellement rendu par l'opérateur.
#[test]
fn merge_noeud_sous_transaction_cree_et_declare_l_ecriture() {
    let store: Arc<dyn GraphStoreMut> = Arc::new(SubstrateStore::open_tempfile().unwrap());
    let traqueur = Arc::new(TraqueurTemoin::default());
    let tx = TransactionId::new(41);

    let mut merge = MergeOperator::new(
        Arc::clone(&store),
        None,
        config_noeud(vec![], vec![("name", Value::String("Vincent".into()))]),
    )
    .with_transaction_context(store.current_epoch(), Some(tx))
    .with_write_tracker(Arc::clone(&traqueur) as SharedWriteTracker);

    let chunk = merge.next().unwrap().expect("un chunk");
    let cree = noeud_de(&chunk);

    assert_eq!(
        *traqueur.noeuds.lock().unwrap(),
        vec![(tx, cree)],
        "exactement une déclaration, pour le nœud créé, sous la bonne transaction"
    );
    assert!(
        traqueur.aretes.lock().unwrap().is_empty(),
        "aucune arête déclarée par un MERGE de nœud"
    );
    let noeud = store.get_node(cree).expect("le nœud créé est lisible");
    assert!(noeud.has_label("Person"));
    assert_eq!(
        noeud.properties.get(&PropertyKey::new("name")),
        Some(&Value::String("Vincent".into()))
    );
}

/// Un traqueur qui refuse (conflit écriture-écriture) fait ÉCHOUER le MERGE :
/// le conflit n'est jamais avalé.
#[test]
fn merge_noeud_propage_le_refus_du_traqueur() {
    let store: Arc<dyn GraphStoreMut> = Arc::new(SubstrateStore::open_tempfile().unwrap());
    let traqueur = Arc::new(TraqueurTemoin {
        refuser: true,
        ..TraqueurTemoin::default()
    });

    let mut merge = MergeOperator::new(
        Arc::clone(&store),
        None,
        config_noeud(vec![], vec![("name", Value::String("Georges".into()))]),
    )
    .with_transaction_context(store.current_epoch(), Some(TransactionId::new(42)))
    .with_write_tracker(traqueur as SharedWriteTracker);

    match merge.next() {
        Err(OperatorError::WriteConflict(_)) => {}
        autre => panic!("le refus du traqueur doit remonter en WriteConflict : {autre:?}"),
    }
}

/// Sur un nœud EXISTANT, sous transaction : le porteur est rendu (pas de
/// doublon), `ON MATCH` s'applique, et l'écriture n'est déclarée au traqueur
/// QUE s'il y a quelque chose à écrire.
#[test]
fn merge_noeud_existant_sous_transaction_ne_declare_que_ce_qui_ecrit() {
    let store: Arc<dyn GraphStoreMut> = Arc::new(SubstrateStore::open_tempfile().unwrap());
    let existant = store.create_node_with_props(
        &["Person"],
        &[(PropertyKey::new("name"), Value::String("Mia".into()))],
    );
    let traqueur = Arc::new(TraqueurTemoin::default());
    let tx = TransactionId::new(43);
    let motif = || vec![("name", Value::String("Mia".into()))];

    // 1. ON MATCH vide : le porteur est rendu, rien à déclarer.
    let mut sans_ecriture =
        MergeOperator::new(Arc::clone(&store), None, config_noeud(vec![], motif()))
            .with_transaction_context(store.current_epoch(), Some(tx))
            .with_write_tracker(Arc::clone(&traqueur) as SharedWriteTracker);
    let chunk = sans_ecriture.next().unwrap().expect("un chunk");
    assert_eq!(noeud_de(&chunk), existant, "le porteur existant est rendu");
    assert!(
        traqueur.noeuds.lock().unwrap().is_empty(),
        "ON MATCH vide : aucune écriture à déclarer"
    );

    // 2. ON MATCH non vide : l'écriture est déclarée, pour ce nœud.
    let mut avec_ecriture = MergeOperator::new(
        Arc::clone(&store),
        None,
        config_noeud(vec![("vu", Value::Bool(true))], motif()),
    )
    .with_transaction_context(store.current_epoch(), Some(tx))
    .with_write_tracker(Arc::clone(&traqueur) as SharedWriteTracker);
    let chunk = avec_ecriture.next().unwrap().expect("un chunk");
    assert_eq!(noeud_de(&chunk), existant);
    assert_eq!(*traqueur.noeuds.lock().unwrap(), vec![(tx, existant)]);
    assert_eq!(
        store.nodes_by_label("Person").len(),
        1,
        "aucun doublon créé par le MERGE sous transaction"
    );
}

/// MERGE de relation HORS transaction : création non versionnée, puis, au
/// second passage, l'arête existante est rendue (pas de doublon).
#[test]
fn merge_relation_hors_transaction_cree_puis_retrouve() {
    let store: Arc<dyn GraphStoreMut> = Arc::new(SubstrateStore::open_tempfile().unwrap());
    let a = store.create_node(&["Person"]);
    let b = store.create_node(&["Person"]);

    let mut merge = MergeRelationshipOperator::new(
        Arc::clone(&store),
        Box::new(UneLigne {
            src: a,
            dst: b,
            servi: false,
        }),
        config_arete(vec![("poids", Value::Int64(7))], vec![]),
    );

    let premiere = arete_de(&merge.next().unwrap().expect("un chunk"));
    let sortantes = store.edges_from(a, Direction::Outgoing);
    assert_eq!(sortantes, vec![(b, premiere)], "une arête a → b");
    let arete = store.get_edge(premiere).expect("arête lisible");
    assert_eq!(arete.edge_type.as_str(), "KNOWS");
    assert_eq!(arete.get_property("depuis"), Some(&Value::Int64(2020)));
    assert_eq!(arete.get_property("poids"), Some(&Value::Int64(7)));

    merge.reset();
    let seconde = arete_de(&merge.next().unwrap().expect("un chunk"));
    assert_eq!(seconde, premiere, "même motif : la même arête");
    assert_eq!(
        store.edges_from(a, Direction::Outgoing).len(),
        1,
        "aucun doublon d'arête"
    );
}

/// MERGE de relation SOUS transaction : l'arête est créée versionnée et
/// déclarée ; la reprendre dans la MÊME transaction applique `ON MATCH` et la
/// déclare de nouveau ; la reprendre depuis une AUTRE transaction est un
/// conflit d'écriture, jamais une modification silencieuse.
#[test]
fn merge_relation_sous_transaction_declare_et_refuse_une_autre_transaction() {
    let store: Arc<dyn GraphStoreMut> = Arc::new(SubstrateStore::open_tempfile().unwrap());
    let a = store.create_node(&["Person"]);
    let b = store.create_node(&["Person"]);
    let traqueur = Arc::new(TraqueurTemoin::default());
    let tx = TransactionId::new(44);

    let mut creation = MergeRelationshipOperator::new(
        Arc::clone(&store),
        Box::new(UneLigne {
            src: a,
            dst: b,
            servi: false,
        }),
        config_arete(
            vec![("poids", Value::Int64(7))],
            vec![("vu", Value::Bool(true))],
        ),
    )
    .with_transaction_context(store.current_epoch(), Some(tx))
    .with_write_tracker(Arc::clone(&traqueur) as SharedWriteTracker);

    let cree = arete_de(&creation.next().unwrap().expect("un chunk"));
    assert_eq!(
        *traqueur.aretes.lock().unwrap(),
        vec![(tx, cree)],
        "la création est déclarée une fois, pour l'arête rendue"
    );
    assert!(traqueur.noeuds.lock().unwrap().is_empty());

    // Même transaction, même motif : ON MATCH s'applique, déclaration de plus.
    creation.reset();
    let reprise = arete_de(&creation.next().unwrap().expect("un chunk"));
    assert_eq!(reprise, cree, "la même arête, pas de doublon");
    assert_eq!(
        *traqueur.aretes.lock().unwrap(),
        vec![(tx, cree), (tx, cree)],
        "ON MATCH non vide : une seconde déclaration"
    );

    // Une AUTRE transaction ne peut pas reprendre l'arête de la première.
    let mut intrus = MergeRelationshipOperator::new(
        Arc::clone(&store),
        Box::new(UneLigne {
            src: a,
            dst: b,
            servi: false,
        }),
        config_arete(vec![], vec![("vu", Value::Bool(false))]),
    )
    .with_transaction_context(store.current_epoch(), Some(TransactionId::new(45)))
    .with_write_tracker(Arc::clone(&traqueur) as SharedWriteTracker);
    match intrus.next() {
        Err(OperatorError::WriteConflict(_)) => {}
        autre => panic!("une autre transaction doit se heurter à un WriteConflict : {autre:?}"),
    }
    assert_eq!(
        traqueur.aretes.lock().unwrap().len(),
        2,
        "le refus n'a rien déclaré de plus"
    );
}

/// Une transaction SANS traqueur de conflits (le cas d'un opérateur construit
/// hors planificateur, ou d'un appelant qui ne déclare pas ses écritures) :
/// la création reste versionnée et le résultat est le même, il n'y a
/// simplement personne à qui déclarer l'écriture.
#[test]
fn merge_sous_transaction_sans_traqueur_cree_le_noeud_et_la_relation() {
    let store: Arc<dyn GraphStoreMut> = Arc::new(SubstrateStore::open_tempfile().unwrap());
    let tx = TransactionId::new(46);

    let mut noeud = MergeOperator::new(
        Arc::clone(&store),
        None,
        config_noeud(vec![], vec![("name", Value::String("Lou".into()))]),
    )
    .with_transaction_context(store.current_epoch(), Some(tx));
    let cree = noeud_de(&noeud.next().unwrap().expect("un chunk"));
    let lu = store
        .get_node(cree)
        .expect("le nœud créé sans traqueur est lisible");
    assert!(lu.has_label("Person"));
    assert_eq!(
        lu.properties.get(&PropertyKey::new("name")),
        Some(&Value::String("Lou".into()))
    );

    let autre = store.create_node(&["Person"]);
    let mut relation = MergeRelationshipOperator::new(
        Arc::clone(&store),
        Box::new(UneLigne {
            src: cree,
            dst: autre,
            servi: false,
        }),
        config_arete(vec![("poids", Value::Int64(3))], vec![]),
    )
    .with_transaction_context(store.current_epoch(), Some(tx));
    let arete = arete_de(&relation.next().unwrap().expect("un chunk"));
    assert_eq!(
        store.edges_from(cree, Direction::Outgoing),
        vec![(autre, arete)],
        "une seule arête, celle rendue par l'opérateur"
    );
}
