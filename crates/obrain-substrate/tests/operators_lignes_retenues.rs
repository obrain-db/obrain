//! Un filtre ne recopie pas son lot : il y attache une SÉLECTION. Un opérateur qui
//! lit une entrée doit donc rendre, sur un lot filtré, exactement ce qu'il rend sur
//! le même lot recopié sans les lignes écartées (obrain#515).
//!
//! Après une sélection, `row_count()` compte les lignes RETENUES, mais les colonnes
//! gardent toutes les lignes : une boucle `for ligne in 0..chunk.row_count()` lit les
//! premières lignes du lot, retenues ou non, sans aucune erreur. `UNWIND`, la
//! jointure leapfrog, le score cognitif, l'expansion factorisée et la jointure
//! externe droite étaient dans ce cas.
//!
//! Chaque opérateur est joué deux fois, sur deux stores identiques : une fois sur le
//! lot filtré, une fois sur sa copie compacte. Les lignes rendues ET le store doivent
//! être égaux.

use std::collections::HashMap;
use std::sync::Arc;

use obrain_common::types::{EdgeId, LogicalType, NodeId, PropertyKey, TransactionId, Value};
use obrain_core::execution::operators::{
    ActivationMap, AddLabelOperator, AggregateExpr, AggregateFunction, ApplyOperator,
    BinaryFilterOp, BoostMode, CibleDeSonde, CognitiveBoostOperator, CreateEdgeOperator,
    CreateExternalEdgeOperator, CreateNodeOperator, DeleteEdgeOperator, DeleteNodeOperator,
    DistinctOperator, EntityKind, EqualityCondition, ExceptOperator, ExpandOperator, ExpandStep,
    ExpressionPredicate, FactorizedExpandOperator, FilterExpression, FilterOperator,
    HashAggregateOperator, HashJoinOperator, HorizontalAggregateOperator, IndexSeekJoinOperator,
    IntersectOperator, JoinType, LazyFactorizedChainOperator, LeapfrogJoinOperator, LimitOperator,
    LimitSkipOperator, MapCollectOperator, MergeConfig, MergeOperator, MergeRelationshipConfig,
    MergeRelationshipOperator, NestedLoopJoinOperator, Operator, OperatorResult, OtherwiseOperator,
    ProjectExpr, ProjectOperator, PropertySource, RemoveLabelOperator, SetPropertyOperator,
    ShortestPathOperator, SimpleAggregateOperator, SkipOperator, SortKey, SortOperator,
    UnionOperator, UnwindOperator, VariableLengthExpandOperator,
};
use obrain_core::execution::{DataChunk, SelectionVector, ValueVector};
use obrain_core::graph::Direction;
use obrain_core::graph::traits::{GraphStore, GraphStoreMut};
use obrain_substrate::SubstrateStore;

// ── Le banc ─────────────────────────────────────────────────────

/// Lignes gardées par le filtre. Avec trois lignes retenues sur cinq, un opérateur
/// qui lit les trois PREMIÈRES lit 0, 1 et 2 : deux fausses, et deux oubliées.
const RETENUES: [usize; 3] = [1, 3, 4];

/// Colonnes du lot.
const NOEUD: usize = 0;
const CIBLE: usize = 1;
const ARETE: usize = 2;
const SCALAIRE: usize = 3;
const LISTE: usize = 4;
const LISTE_ARETES: usize = 5;
const LARGEUR: usize = 6;

/// `(ni:N {v: 10·i})-[:R {w: i}]->(ti:T {rang: i})`, `i` de 0 à 4.
struct Banc {
    store: Arc<dyn GraphStoreMut>,
    noeuds: Vec<NodeId>,
    cibles: Vec<NodeId>,
    aretes: Vec<EdgeId>,
}

impl Banc {
    fn nouveau() -> Self {
        let store: Arc<dyn GraphStoreMut> = Arc::new(SubstrateStore::open_tempfile().unwrap());
        let creer = |etiquette: &str, cle: &str, pas: i64| -> Vec<NodeId> {
            (0..5)
                .map(|i| {
                    let id = store.create_node(&[etiquette]);
                    store.set_node_property(id, cle, Value::Int64(i * pas));
                    id
                })
                .collect()
        };
        let noeuds = creer("N", "v", 10);
        let cibles = creer("T", "rang", 1);
        let aretes = noeuds
            .iter()
            .zip(&cibles)
            .enumerate()
            .map(|(i, (&n, &t))| {
                let id = store.create_edge(n, t, "R");
                store.set_edge_property(id, "w", Value::Int64(i as i64));
                id
            })
            .collect();
        Self {
            store,
            noeuds,
            cibles,
            aretes,
        }
    }

    fn lecture(&self) -> Arc<dyn GraphStore> {
        Arc::clone(&self.store) as Arc<dyn GraphStore>
    }

    /// Le lot des lignes demandées, toutes colonnes.
    fn lot(&self, lignes: &[usize]) -> DataChunk {
        let mut colonnes = [
            ValueVector::with_type(LogicalType::Node),
            ValueVector::with_type(LogicalType::Node),
            ValueVector::with_type(LogicalType::Edge),
            ValueVector::with_type(LogicalType::Any),
            ValueVector::with_type(LogicalType::Any),
            ValueVector::with_type(LogicalType::Any),
        ];
        for &i in lignes {
            let v = i as i64;
            colonnes[NOEUD].push_node_id(self.noeuds[i]);
            colonnes[CIBLE].push_node_id(self.cibles[i]);
            colonnes[ARETE].push_edge_id(self.aretes[i]);
            colonnes[SCALAIRE].push_value(Value::Int64(v * 10));
            colonnes[LISTE].push_value(Value::List(
                vec![Value::Int64(v), Value::Int64(v + 100)].into(),
            ));
            colonnes[LISTE_ARETES].push_value(Value::List(
                vec![Value::Int64(self.aretes[i].as_u64() as i64)].into(),
            ));
        }
        DataChunk::new(colonnes.to_vec())
    }

    /// L'entrée de l'opérateur : cinq lignes dont trois retenues, puis un lot dont
    /// aucune ne l'est. Ou, à l'identique, les trois lignes seules.
    fn entree(&self, filtree: bool) -> Box<dyn Operator> {
        if !filtree {
            return source(vec![self.lot(&RETENUES)]);
        }
        let mut premier = self.lot(&[0, 1, 2, 3, 4]);
        premier.set_selection(SelectionVector::from_predicate(5, |i| {
            RETENUES.contains(&i)
        }));
        let mut second = self.lot(&[0, 2]);
        second.set_selection(SelectionVector::new_empty());
        source(vec![premier, second])
    }

    /// Un second flux, plein : les lignes 0, 1 et 3. La ligne 0 n'a de vis-à-vis que
    /// parmi les lignes écartées.
    fn autre(&self) -> Box<dyn Operator> {
        source(vec![self.lot(&[0, 1, 3])])
    }

    /// Tout le contenu du store, dans un ordre fixe.
    fn contenu(&self) -> Vec<String> {
        let proprietes = |p: Vec<(PropertyKey, Value)>| {
            let mut p: Vec<String> = p
                .into_iter()
                .map(|(cle, v)| format!("{}={v:?}", cle.as_str()))
                .collect();
            p.sort();
            p.join(",")
        };
        let mut sortie = Vec::new();
        for id in self.store.node_ids() {
            let noeud = self.store.get_node(id).unwrap();
            let mut etiquettes: Vec<_> = noeud.labels.iter().map(ToString::to_string).collect();
            etiquettes.sort();
            sortie.push(format!(
                "({id:?}:{} {})",
                etiquettes.join(":"),
                proprietes(noeud.properties.into_iter().collect())
            ));
            for (voisin, arete) in self.store.edges_from(id, Direction::Outgoing) {
                let a = self.store.get_edge(arete).unwrap();
                sortie.push(format!(
                    "({id:?})-[{arete:?}:{} {}]->({voisin:?})",
                    a.edge_type,
                    proprietes(a.properties.into_iter().collect())
                ));
            }
            for externe in self.store.external_edges_from(id) {
                sortie.push(format!("({id:?})=>{externe:?}"));
            }
        }
        sortie.sort();
        sortie
    }
}

struct Source {
    lots: Vec<DataChunk>,
    position: usize,
}

impl Operator for Source {
    fn next(&mut self) -> OperatorResult {
        let lot = self.lots.get(self.position).cloned();
        self.position += 1;
        Ok(lot)
    }

    fn reset(&mut self) {
        self.position = 0;
    }

    fn name(&self) -> &'static str {
        "Source"
    }
}

fn source(lots: Vec<DataChunk>) -> Box<dyn Operator> {
    Box::new(Source { lots, position: 0 })
}

fn schema(largeur: usize) -> Vec<LogicalType> {
    vec![LogicalType::Any; largeur]
}

/// Schéma d'une entrée suivie de `en_plus` colonnes libres.
fn schema_entree(en_plus: &[LogicalType]) -> Vec<LogicalType> {
    let mut types = vec![
        LogicalType::Node,
        LogicalType::Node,
        LogicalType::Edge,
        LogicalType::Any,
        LogicalType::Any,
        LogicalType::Any,
    ];
    types.extend_from_slice(en_plus);
    types
}

type Construire<'a> = &'a dyn Fn(&Banc, Box<dyn Operator>) -> Box<dyn Operator>;

/// Les lignes rendues par l'opérateur et l'état du store après lui.
fn jouer(filtree: bool, construire: Construire) -> (Vec<Vec<Value>>, Vec<String>) {
    let banc = Banc::nouveau();
    let mut operateur = construire(&banc, banc.entree(filtree));
    let mut lignes = Vec::new();
    while let Some(lot) = operateur.next().unwrap() {
        for ligne in lot.selected_indices() {
            lignes.push(
                lot.columns()
                    .iter()
                    .map(|c| c.get_value(ligne).unwrap_or(Value::Null))
                    .collect(),
            );
        }
    }
    drop(operateur);
    (lignes, banc.contenu())
}

/// L'opérateur rend la même chose sur le lot filtré et sur sa copie compacte, et le
/// témoin rend des lignes. L'ordre compte.
#[track_caller]
fn egal(nom: &str, construire: Construire) {
    comparer(nom, true, construire);
}

/// Comme [`egal`], pour un opérateur sans ordre de sortie (table de hachage).
#[track_caller]
fn egal_sans_ordre(nom: &str, construire: Construire) {
    comparer(nom, false, construire);
}

#[track_caller]
fn comparer(nom: &str, ordonne: bool, construire: Construire) {
    let (mut attendues, store_attendu) = jouer(false, construire);
    let (mut lignes, store) = jouer(true, construire);
    if !ordonne {
        attendues.sort_by_key(|l| format!("{l:?}"));
        lignes.sort_by_key(|l| format!("{l:?}"));
    }
    assert!(!attendues.is_empty(), "{nom} : le témoin ne rend rien");
    assert_eq!(lignes, attendues, "{nom} : lignes rendues");
    assert_eq!(store, store_attendu, "{nom} : contenu du store");
}

/// `colonne <op> valeur`, sur la colonne scalaire.
fn predicat(banc: &Banc, op: BinaryFilterOp, valeur: i64) -> ExpressionPredicate {
    ExpressionPredicate::new(
        FilterExpression::Binary {
            left: Box::new(FilterExpression::Variable("v".into())),
            op,
            right: Box::new(FilterExpression::Literal(Value::Int64(valeur))),
        },
        HashMap::from([("v".to_string(), SCALAIRE)]),
        banc.lecture(),
    )
}

// ── Les opérateurs sans store ───────────────────────────────────

#[test]
fn filtre_projection_et_pagination() {
    egal("Filter", &|banc, entree| {
        Box::new(FilterOperator::new(
            entree,
            Box::new(predicat(banc, BinaryFilterOp::Ge, 30)),
        ))
    });
    egal("Project", &|banc, entree| {
        Box::new(ProjectOperator::with_store(
            entree,
            vec![
                ProjectExpr::Column(SCALAIRE),
                ProjectExpr::Constant(Value::Int64(1)),
                ProjectExpr::PropertyAccess {
                    column: NOEUD,
                    property: "v".into(),
                },
                ProjectExpr::PropertyAccess {
                    column: ARETE,
                    property: "w".into(),
                },
                ProjectExpr::Expression {
                    expr: FilterExpression::Variable("l".into()),
                    variable_columns: HashMap::from([("l".to_string(), LISTE)]),
                },
            ],
            schema(5),
            banc.lecture(),
        ))
    });
    egal("Limit", &|_, entree| {
        Box::new(LimitOperator::new(entree, 2, schema_entree(&[])))
    });
    egal("Skip", &|_, entree| {
        Box::new(SkipOperator::new(entree, 1, schema_entree(&[])))
    });
    egal("LimitSkip", &|_, entree| {
        Box::new(LimitSkipOperator::new(entree, 1, 1, schema_entree(&[])))
    });
}

#[test]
fn tri_dedoublonnage_et_agregats() {
    egal("Sort", &|_, entree| {
        Box::new(SortOperator::new(
            entree,
            vec![SortKey::descending(SCALAIRE)],
            schema_entree(&[]),
        ))
    });
    egal("Sort borné", &|_, entree| {
        Box::new(
            SortOperator::new(
                entree,
                vec![SortKey::descending(SCALAIRE)],
                schema_entree(&[]),
            )
            .with_limit(2),
        )
    });
    egal("Distinct", &|_, entree| {
        Box::new(DistinctOperator::new(entree, schema_entree(&[])))
    });
    let agregats = || {
        vec![
            AggregateExpr::count_star(),
            AggregateExpr::sum(SCALAIRE),
            AggregateExpr::collect(NOEUD),
        ]
    };
    egal_sans_ordre("HashAggregate", &|_, entree| {
        Box::new(HashAggregateOperator::new(
            entree,
            vec![SCALAIRE],
            agregats(),
            schema(4),
        ))
    });
    egal("SimpleAggregate", &|_, entree| {
        Box::new(SimpleAggregateOperator::new(entree, agregats(), schema(3)))
    });
    egal("MapCollect", &|_, entree| {
        // Une clé de map est une chaîne.
        let cles = ProjectOperator::new(
            entree,
            vec![
                ProjectExpr::Constant(Value::String("k".into())),
                ProjectExpr::Column(SCALAIRE),
            ],
            schema(2),
        );
        Box::new(MapCollectOperator::new(Box::new(cles), 0, 1))
    });
    egal("HorizontalAggregate", &|banc, entree| {
        Box::new(HorizontalAggregateOperator::new(
            entree,
            LISTE_ARETES,
            EntityKind::Edge,
            AggregateFunction::Sum,
            "w".into(),
            banc.lecture(),
            LARGEUR,
        ))
    });
}

#[test]
fn deroulement_de_liste() {
    egal("Unwind", &|_, entree| {
        Box::new(UnwindOperator::new(
            entree,
            LISTE,
            "x".into(),
            schema_entree(&[LogicalType::Any, LogicalType::Int64, LogicalType::Int64]),
            true,
            true,
        ))
    });
}

#[test]
fn score_cognitif() {
    egal("CognitiveBoost", &|banc, entree| {
        let activations: ActivationMap = banc
            .noeuds
            .iter()
            .enumerate()
            .map(|(i, n)| (n.as_u64(), i as f64))
            .collect();
        Box::new(CognitiveBoostOperator::new(
            entree,
            activations,
            NOEUD,
            Some(SCALAIRE),
            BoostMode::Additive,
        ))
    });
}

/// Toutes les jointures, le lot filtré étant tour à tour chacun des deux côtés.
#[test]
fn jointures() {
    let types = [
        JoinType::Inner,
        JoinType::Left,
        JoinType::Right,
        JoinType::Full,
        JoinType::Semi,
        JoinType::Anti,
    ];
    for genre in types {
        let largeur = match genre {
            JoinType::Semi | JoinType::Anti => LARGEUR,
            _ => 2 * LARGEUR,
        };
        egal_sans_ordre(&format!("HashJoin {genre:?}, sonde filtrée"), &|b, e| {
            Box::new(HashJoinOperator::new(
                e,
                b.autre(),
                vec![SCALAIRE],
                vec![SCALAIRE],
                genre,
                schema(largeur),
            ))
        });
        egal_sans_ordre(&format!("HashJoin {genre:?}, table filtrée"), &|b, e| {
            Box::new(HashJoinOperator::new(
                b.autre(),
                e,
                vec![SCALAIRE],
                vec![SCALAIRE],
                genre,
                schema(largeur),
            ))
        });
    }
    for genre in [
        JoinType::Inner,
        JoinType::Left,
        JoinType::Semi,
        JoinType::Anti,
    ] {
        let largeur = match genre {
            JoinType::Semi | JoinType::Anti => LARGEUR,
            _ => 2 * LARGEUR,
        };
        let condition = || Some(Box::new(EqualityCondition::new(SCALAIRE, SCALAIRE)) as Box<_>);
        egal_sans_ordre(
            &format!("NestedLoop {genre:?}, gauche filtrée"),
            &|b, e| {
                Box::new(NestedLoopJoinOperator::new(
                    e,
                    b.autre(),
                    condition(),
                    genre,
                    schema(largeur),
                ))
            },
        );
        egal_sans_ordre(
            &format!("NestedLoop {genre:?}, droite filtrée"),
            &|b, e| {
                Box::new(NestedLoopJoinOperator::new(
                    b.autre(),
                    e,
                    condition(),
                    genre,
                    schema(largeur),
                ))
            },
        );
    }
    let correspondance: Vec<(usize, usize)> = (0..2)
        .flat_map(|entree| (0..LARGEUR).map(move |c| (entree, c)))
        .collect();
    egal_sans_ordre("Leapfrog, première entrée filtrée", &|b, e| {
        Box::new(LeapfrogJoinOperator::new(
            vec![e, b.autre()],
            vec![vec![NOEUD], vec![NOEUD]],
            schema(2 * LARGEUR),
            correspondance.clone(),
        ))
    });
    // Clé dans une colonne `Any` : ses lignes sortaient de la jointure.
    egal_sans_ordre("Leapfrog, seconde entrée filtrée", &|b, e| {
        Box::new(LeapfrogJoinOperator::new(
            vec![b.autre(), e],
            vec![vec![SCALAIRE], vec![SCALAIRE]],
            schema(2 * LARGEUR),
            correspondance.clone(),
        ))
    });
    egal("Apply, externe filtré", &|b, e| {
        Box::new(ApplyOperator::new(e, b.autre()))
    });
    egal("Apply, interne filtré", &|b, e| {
        Box::new(ApplyOperator::new(b.autre(), e))
    });
}

#[test]
fn operations_ensemblistes() {
    egal("Union", &|b, e| {
        Box::new(UnionOperator::new(vec![e, b.autre()], schema(LARGEUR)))
    });
    for tout in [false, true] {
        egal_sans_ordre(&format!("Except (all: {tout}), gauche"), &|b, e| {
            Box::new(ExceptOperator::new(e, b.autre(), tout, schema(LARGEUR)))
        });
        egal_sans_ordre(&format!("Except (all: {tout}), droite"), &|b, e| {
            Box::new(ExceptOperator::new(b.autre(), e, tout, schema(LARGEUR)))
        });
        egal_sans_ordre(&format!("Intersect (all: {tout})"), &|b, e| {
            Box::new(IntersectOperator::new(e, b.autre(), tout, schema(LARGEUR)))
        });
    }
    egal("Otherwise", &|b, e| {
        Box::new(OtherwiseOperator::new(e, b.autre()))
    });
}

// ── Les opérateurs qui lisent le graphe ─────────────────────────

#[test]
fn expansions_et_chemins() {
    egal("Expand", &|b, e| {
        Box::new(ExpandOperator::new(
            b.lecture(),
            e,
            NOEUD,
            Direction::Outgoing,
            vec!["R".into()],
        ))
    });
    egal("VariableLengthExpand", &|b, e| {
        Box::new(
            VariableLengthExpandOperator::new(
                b.lecture(),
                e,
                NOEUD,
                Direction::Outgoing,
                vec!["R".into()],
                1,
                2,
            )
            .with_path_length_output(),
        )
    });
    egal("ShortestPath", &|b, e| {
        Box::new(ShortestPathOperator::new(
            b.lecture(),
            e,
            NOEUD,
            CIBLE,
            vec!["R".into()],
            Direction::Outgoing,
        ))
    });
    egal("FactorizedExpand", &|b, e| {
        Box::new(FactorizedExpandOperator::new(
            b.lecture(),
            e,
            NOEUD,
            Direction::Outgoing,
            vec!["R".into()],
        ))
    });
    egal("LazyFactorizedChain", &|b, e| {
        Box::new(LazyFactorizedChainOperator::new(
            b.lecture(),
            e,
            vec![ExpandStep {
                source_column: NOEUD,
                direction: Direction::Outgoing,
                edge_types: vec!["R".into()],
            }],
        ))
    });
    egal("IndexSeekJoin", &|b, e| {
        Box::new(IndexSeekJoinOperator::new(
            e,
            ExpressionPredicate::new(
                FilterExpression::Variable("v".into()),
                HashMap::from([("v".to_string(), SCALAIRE)]),
                b.lecture(),
            ),
            CibleDeSonde::Propriete("v".into()),
            Some("N".into()),
            b.lecture(),
            b.store.current_epoch(),
            None::<TransactionId>,
            schema_entree(&[LogicalType::Node]),
        ))
    });
}

// ── Les écritures ───────────────────────────────────────────────

/// `SET`, étiquettes, suppressions, créations : seules les lignes retenues écrivent.
#[test]
fn ecritures() {
    let valeur = || vec![("ecrit".to_string(), PropertySource::Column(SCALAIRE))];
    egal("SetProperty (nœud)", &|b, e| {
        Box::new(SetPropertyOperator::new_for_node(
            Arc::clone(&b.store),
            e,
            NOEUD,
            valeur(),
            schema_entree(&[]),
        ))
    });
    egal("SetProperty (arête)", &|b, e| {
        Box::new(SetPropertyOperator::new_for_edge(
            Arc::clone(&b.store),
            e,
            ARETE,
            valeur(),
            schema_entree(&[]),
        ))
    });
    egal("AddLabel", &|b, e| {
        Box::new(AddLabelOperator::new(
            Arc::clone(&b.store),
            e,
            NOEUD,
            vec!["Vu".into()],
            schema_entree(&[]),
        ))
    });
    egal("RemoveLabel", &|b, e| {
        Box::new(RemoveLabelOperator::new(
            Arc::clone(&b.store),
            e,
            NOEUD,
            vec!["N".into()],
            schema_entree(&[]),
        ))
    });
    egal("DeleteNode", &|b, e| {
        Box::new(DeleteNodeOperator::new(
            Arc::clone(&b.store),
            e,
            NOEUD,
            schema_entree(&[]),
            true,
        ))
    });
    egal("DeleteEdge", &|b, e| {
        Box::new(DeleteEdgeOperator::new(
            Arc::clone(&b.store),
            e,
            ARETE,
            schema_entree(&[]),
        ))
    });
    egal("CreateNode", &|b, e| {
        Box::new(CreateNodeOperator::new(
            Arc::clone(&b.store),
            Some(e),
            vec!["Neuf".into()],
            valeur(),
            schema_entree(&[LogicalType::Node]),
            LARGEUR,
        ))
    });
    egal("CreateEdge", &|b, e| {
        Box::new(
            CreateEdgeOperator::new(
                Arc::clone(&b.store),
                e,
                CIBLE,
                NOEUD,
                "RETOUR".into(),
                schema_entree(&[LogicalType::Edge]),
            )
            .with_properties(valeur())
            .with_output_column(LARGEUR),
        )
    });
    egal("CreateExternalEdge", &|b, e| {
        Box::new(CreateExternalEdgeOperator::new(
            Arc::clone(&b.store),
            e,
            NOEUD,
            "n".into(),
            "VERS".into(),
            None,
            "ailleurs".into(),
            "cle".into(),
            false,
            schema_entree(&[]),
        ))
    });
}

#[test]
fn fusions() {
    let vu = || {
        vec![(
            "vu".to_string(),
            PropertySource::Constant(Value::Bool(true)),
        )]
    };
    let cree = || {
        vec![(
            "cree".to_string(),
            PropertySource::Constant(Value::Bool(true)),
        )]
    };
    // Les nœuds existent : MERGE les retrouve par leur valeur.
    egal("Merge", &|b, e| {
        Box::new(MergeOperator::new(
            Arc::clone(&b.store),
            Some(e),
            MergeConfig {
                variable: "m".into(),
                labels: vec!["N".into()],
                match_properties: vec![("v".into(), PropertySource::Column(SCALAIRE))],
                on_create_properties: cree(),
                on_match_properties: vu(),
                output_schema: schema_entree(&[LogicalType::Node]),
                output_column: LARGEUR,
                bound_variable_column: None,
            },
        ))
    });
    // Aucune arête ne va des cibles aux nœuds : MERGE les crée.
    egal("MergeRelationship", &|b, e| {
        Box::new(MergeRelationshipOperator::new(
            Arc::clone(&b.store),
            e,
            MergeRelationshipConfig {
                source_column: CIBLE,
                target_column: NOEUD,
                source_variable: "t".into(),
                target_variable: "n".into(),
                edge_type: "RETOUR".into(),
                undirected: false,
                match_properties: Vec::new(),
                on_create_properties: cree(),
                on_match_properties: vu(),
                output_schema: schema_entree(&[LogicalType::Edge]),
                edge_output_column: LARGEUR,
            },
        ))
    });
}
