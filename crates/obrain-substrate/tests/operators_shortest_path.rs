//! Integration tests for `obrain_core::execution::operators::ShortestPathOperator`
//! against the substrate backend.
//!
//! ## Why this lives in obrain-substrate and not in obrain-core
//!
//! `obrain-core` (the crate hosting `ShortestPathOperator`) cannot take
//! `obrain-substrate` as a dev-dependency without introducing a dev-dep
//! cycle (`obrain-substrate → obrain-core` forward + `obrain-core[dev] →
//! obrain-substrate` back). Cargo's cycle handling produces two distinct
//! compilation units of `obrain-core`, so `Arc<SubstrateStore> as
//! Arc<dyn GraphStore>` fails trait-resolution even when `cargo check`
//! reports no errors on the lib target alone. Documented in gotcha
//! `598dda40-a186-4be3-97f3-c75053af4e6e` and decision
//! `0a84cf59-b7d7-4a60-9d62-aa00eec820a3`.
//!
//! The forward direction (`obrain-substrate` depending on `obrain-core`)
//! has no cycle, so moving the operator tests into an integration test
//! of `obrain-substrate` is the post-T17-cutover home for the LPG-era
//! fixtures. This is the same pattern already used by
//! `graph_store_parity.rs` in this crate.
//!
//! Run with:
//!
//! ```bash
//! cargo test -p obrain-substrate --test operators_shortest_path
//! ```

use obrain_common::types::{EdgeId, EpochId, LogicalType, NodeId, TransactionId, Value};
use obrain_common::utils::cancel::{self, CancelToken};
use obrain_core::execution::chunk::DataChunkBuilder;
use obrain_core::execution::operators::{
    Operator, OperatorError, OperatorResult, ShortestPathOperator,
};
use obrain_core::graph::traits::GraphStoreMut;
use obrain_core::graph::{Direction, GraphStore};
use obrain_substrate::SubstrateStore;
use std::sync::Arc;

/// Rend chaque liste de couples (source, cible) en un lot. `None` : un bout à NULL.
struct Couples {
    lots: Vec<Vec<(Option<NodeId>, Option<NodeId>)>>,
    rang: usize,
}

impl Operator for Couples {
    fn next(&mut self) -> OperatorResult {
        let Some(lot) = self.lots.get(self.rang) else {
            return Ok(None);
        };
        self.rang += 1;
        let schema = [LogicalType::Node, LogicalType::Node];
        let mut builder = DataChunkBuilder::with_capacity(&schema, lot.len());
        for (source, cible) in lot {
            for (colonne, noeud) in [source, cible].into_iter().enumerate() {
                let colonne = builder.column_mut(colonne).unwrap();
                match noeud {
                    Some(noeud) => colonne.push_node_id(*noeud),
                    None => colonne.push_value(Value::Null),
                }
            }
            builder.advance_row();
        }
        Ok(Some(builder.finish()))
    }

    fn reset(&mut self) {
        self.rang = 0;
    }

    fn name(&self) -> &'static str {
        "Couples"
    }
}

fn fresh_store() -> Arc<SubstrateStore> {
    Arc::new(SubstrateStore::open_tempfile().unwrap())
}

/// Ce que cherche un test : types, direction, longueurs, un chemin ou tous.
#[derive(Clone)]
struct Motif {
    types: Vec<String>,
    direction: Direction,
    longueurs: (u32, Option<u32>),
    tous: bool,
}

impl Motif {
    /// `(a)-[*]->(b)`, un seul chemin.
    fn sortant() -> Self {
        Self {
            types: Vec::new(),
            direction: Direction::Outgoing,
            longueurs: (1, None),
            tous: false,
        }
    }

    fn operateur(
        &self,
        store: &Arc<SubstrateStore>,
        lots: Vec<Vec<(Option<NodeId>, Option<NodeId>)>>,
    ) -> ShortestPathOperator {
        ShortestPathOperator::new(
            Arc::clone(store) as Arc<dyn GraphStore>,
            Box::new(Couples { lots, rang: 0 }),
            0,
            1,
            self.types.clone(),
            self.direction,
        )
        .with_all_paths(self.tous)
        .with_hops(self.longueurs.0, self.longueurs.1)
    }
}

type Ligne = (NodeId, NodeId, Vec<NodeId>, Vec<EdgeId>);

/// Les lignes que rend `op`, jusqu'au bout. Les quatre colonnes du chemin se confirment.
fn lignes(op: &mut ShortestPathOperator) -> Vec<Ligne> {
    let entiers = |valeur: &Value| -> Vec<u64> {
        let Value::List(liste) = valeur else {
            panic!("pas une liste : {valeur:?}");
        };
        (liste.iter())
            .map(|v| u64::try_from(v.as_int64().unwrap()).unwrap())
            .collect()
    };
    let mut lignes = Vec::new();
    while let Some(lot) = op.next().unwrap() {
        assert_eq!(lot.column_count(), 6);
        assert!(lot.row_count() > 0, "un lot vide");
        for ligne in lot.selected_indices() {
            let noeud = |c: usize| lot.column(c).unwrap().get_node_id(ligne).unwrap();
            let valeur = |c: usize| lot.column(c).unwrap().get_value(ligne).unwrap();
            let noeuds: Vec<NodeId> = entiers(&valeur(3)).into_iter().map(NodeId).collect();
            let aretes: Vec<EdgeId> = entiers(&valeur(4)).into_iter().map(EdgeId).collect();
            assert_eq!(valeur(2), Value::Int64(aretes.len() as i64));
            assert_eq!(noeuds.len(), aretes.len() + 1);
            let (Value::List(nodes), Value::List(edges)) = (valeur(3), valeur(4)) else {
                unreachable!()
            };
            assert_eq!(valeur(5), Value::Path { nodes, edges });
            lignes.push((noeud(0), noeud(1), noeuds, aretes));
        }
    }
    lignes
}

fn un_lot(couples: &[(NodeId, NodeId)]) -> Vec<Vec<(Option<NodeId>, Option<NodeId>)>> {
    vec![(couples.iter()).map(|&(s, c)| (Some(s), Some(c))).collect()]
}

/// `n` nœuds, chacun relié au suivant.
fn chaine(store: &SubstrateStore, n: usize) -> (Vec<NodeId>, Vec<EdgeId>) {
    let noeuds: Vec<NodeId> = (0..n).map(|_| store.create_node(&["Node"])).collect();
    let aretes = (noeuds.windows(2))
        .map(|w| store.create_edge(w[0], w[1], "NEXT"))
        .collect();
    (noeuds, aretes)
}

/// Un chemin ne passe que par les nœuds que voit la requête : ceux de son époque, et ceux que
/// sa transaction a créés.
#[test]
fn un_chemin_ne_passe_que_par_les_noeuds_que_voit_la_requete() {
    let longueur = |relais: (EpochId, TransactionId),
                    vue: (EpochId, Option<TransactionId>),
                    lecture_seule: bool| {
        let store = fresh_store();
        let ne = |(epoque, tx)| store.create_node_versioned(&["Node"], epoque, tx);
        let ancien = (EpochId::new(1), TransactionId::SYSTEM);
        let [source, a, b, cible] = [(); 4].map(|()| ne(ancien));
        let relais = ne(relais);
        for (de, vers) in [
            (source, a),
            (a, b),
            (b, cible),
            (source, relais),
            (relais, cible),
        ] {
            store.create_edge(de, vers, "NEXT");
        }
        let mut op = (Motif::sortant().operateur(&store, un_lot(&[(source, cible)])))
            .with_transaction_context(vue.0, vue.1)
            .with_read_only(lecture_seule);
        lignes(&mut op)[0].3.len()
    };
    let [epoque_3, epoque_5] = [3, 5].map(EpochId::new);
    let [tx, autre_tx] = [42, 43].map(TransactionId::new);

    let ne_a_5 = (epoque_5, TransactionId::SYSTEM);
    assert_eq!(longueur(ne_a_5, (epoque_3, None), false), 3);
    assert_eq!(longueur(ne_a_5, (epoque_5, None), false), 2);

    let en_attente = (epoque_3, tx);
    assert_eq!(longueur(en_attente, (epoque_3, Some(tx)), false), 2);
    assert_eq!(longueur(en_attente, (epoque_3, Some(autre_tx)), false), 3);
    // Une requête en lecture seule n'a rien écrit : son époque suffit.
    assert_eq!(longueur(en_attente, (epoque_3, Some(tx)), true), 3);
}

#[test]
fn un_chemin_porte_ses_noeuds_et_ses_relations() {
    let store = fresh_store();
    let (noeuds, aretes) = chaine(&store, 10);
    let mut op = Motif::sortant().operateur(&store, un_lot(&[(noeuds[0], noeuds[9])]));
    assert_eq!(op.name(), "ShortestPath");
    let attendu = vec![(noeuds[0], noeuds[9], noeuds, aretes)];
    assert_eq!(lignes(&mut op), attendu);
    // Épuisé, puis rejoué.
    assert!(op.next().unwrap().is_none());
    op.reset();
    assert_eq!(lignes(&mut op), attendu);
}

#[test]
fn une_ligne_sans_chemin_ne_ressort_pas() {
    let store = fresh_store();
    let (noeuds, _) = chaine(&store, 3);
    let isole = store.create_node(&["Node"]);
    let [a, b, c] = noeuds[..] else {
        unreachable!()
    };
    let lots = vec![
        // Un lot entier sans chemin n'arrête pas la suite.
        vec![(Some(a), Some(isole)), (Some(c), Some(a))],
        vec![
            (Some(a), Some(b)),
            (Some(isole), Some(b)),
            (None, Some(b)),
            (Some(b), None),
            (Some(b), Some(c)),
        ],
    ];
    for tous in [false, true] {
        let motif = Motif {
            tous,
            ..Motif::sortant()
        };
        let rendues: Vec<_> = (lignes(&mut motif.operateur(&store, lots.clone())).into_iter())
            .map(|(source, cible, ..)| (source, cible))
            .collect();
        assert_eq!(rendues, [(a, b), (b, c)]);
        assert!(motif.operateur(&store, vec![]).next().unwrap().is_none());
    }
}

#[test]
fn les_longueurs_du_motif_bornent_le_chemin() {
    let store = fresh_store();
    let (noeuds, _) = chaine(&store, 10);
    let trouve = |de: usize, vers: usize, longueurs: (u32, Option<u32>)| {
        let motif = Motif {
            longueurs,
            ..Motif::sortant()
        };
        let mut op = motif.operateur(&store, un_lot(&[(noeuds[de], noeuds[vers])]));
        (lignes(&mut op).first()).map(|(_, _, noeuds, _)| noeuds.len() - 1)
    };
    for longueur in 1..=9 {
        assert_eq!(
            trouve(0, longueur, (1, Some(longueur as u32))),
            Some(longueur)
        );
        assert_eq!(trouve(0, longueur, (1, Some(longueur as u32 - 1))), None);
        assert_eq!(trouve(0, longueur, (0, None)), Some(longueur));
    }
    // D'un nœud à lui-même : le chemin vide, si le motif accepte zéro relation.
    assert_eq!(trouve(4, 4, (0, Some(3))), Some(0));
    assert_eq!(trouve(4, 4, (1, None)), None);
}

#[test]
fn le_type_et_la_direction_bornent_la_recherche() {
    let store = fresh_store();
    let [a, b, c] = [(); 3].map(|()| store.create_node(&["Node"]));
    store.create_edge(a, b, "KNOWS");
    store.create_edge(b, c, "LIKES");
    let longueur = |types: &[&str], direction, (de, vers)| {
        let motif = Motif {
            types: types.iter().map(ToString::to_string).collect(),
            direction,
            ..Motif::sortant()
        };
        let mut op = motif.operateur(&store, un_lot(&[(de, vers)]));
        (lignes(&mut op).first()).map(|(_, _, _, aretes)| aretes.len())
    };
    assert_eq!(longueur(&["KNOWS"], Direction::Outgoing, (a, b)), Some(1));
    assert_eq!(longueur(&["KNOWS"], Direction::Outgoing, (a, c)), None);
    assert_eq!(
        longueur(&["knows", "LIKES"], Direction::Outgoing, (a, c)),
        Some(2)
    );
    assert_eq!(longueur(&[], Direction::Outgoing, (c, a)), None);
    assert_eq!(longueur(&[], Direction::Incoming, (c, a)), Some(2));
    assert_eq!(longueur(&[], Direction::Both, (c, a)), Some(2));
}

#[test]
fn une_recherche_annulee_s_arrete() {
    let store = fresh_store();
    let (noeuds, _) = chaine(&store, 2);
    let mut op = Motif::sortant().operateur(&store, un_lot(&[(noeuds[0], noeuds[1])]));
    let jeton = CancelToken::new();
    jeton.cancel();
    let rendu = cancel::scope_en_vigueur(&jeton, || op.next());
    assert!(matches!(rendu, Err(OperatorError::Cancelled)));
}

/// Un générateur de nombres tirés au sort, toujours les mêmes.
struct Tirage(u64);

impl Tirage {
    fn sous(&mut self, borne: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        ((self.0 >> 33) as usize) % borne
    }
}

/// Tous les plus courts chemins, cherchés sans astuce : les marches d'une relation de plus à
/// chaque tour, jusqu'au premier tour où l'une d'elles atteint la cible.
fn plus_courts_sans_astuce(
    aretes: &[(NodeId, NodeId, &str, EdgeId)],
    motif: &Motif,
    source: NodeId,
    cible: NodeId,
) -> Vec<Vec<EdgeId>> {
    let mut marches = vec![(source, Vec::new())];
    for _ in 0..motif.longueurs.1.unwrap_or(6) {
        let mut suivantes = Vec::new();
        for (noeud, chemin) in &marches {
            for &(de, vers, type_, arete) in aretes {
                if !motif.types.is_empty() && !motif.types.iter().any(|t| t == type_) {
                    continue;
                }
                let mut bouts = Vec::new();
                if motif.direction != Direction::Incoming && de == *noeud {
                    bouts.push(vers);
                }
                // Une boucle n'est qu'une relation, dans les deux sens.
                if motif.direction != Direction::Outgoing && vers == *noeud && bouts != [de] {
                    bouts.push(de);
                }
                for bout in bouts {
                    let mut chemin: Vec<EdgeId> = chemin.clone();
                    chemin.push(arete);
                    suivantes.push((bout, chemin));
                }
            }
        }
        let trouves: Vec<Vec<EdgeId>> = (suivantes.iter())
            .filter(|(bout, _)| *bout == cible)
            .map(|(_, chemin)| chemin.clone())
            .collect();
        if !trouves.is_empty() {
            return trouves;
        }
        marches = suivantes;
    }
    Vec::new()
}

/// Un graphe tiré au sort, avec des relations parallèles et des boucles : pour chaque couple
/// de nœuds, l'opérateur rend un des chemins trouvés sans astuce, ou tous.
#[test]
fn les_memes_chemins_qu_une_recherche_sans_astuce() {
    let mut tirage = Tirage(20_261_222);
    let mut chemins_vus = 0;
    for _ in 0..16 {
        let store = fresh_store();
        let n = 5 + tirage.sous(4);
        let noeuds: Vec<NodeId> = (0..n).map(|_| store.create_node(&["Node"])).collect();
        let aretes: Vec<_> = (0..n + tirage.sous(5))
            .map(|_| {
                let (de, vers) = (noeuds[tirage.sous(n)], noeuds[tirage.sous(n)]);
                let type_ = ["R", "S"][tirage.sous(2)];
                (de, vers, type_, store.create_edge(de, vers, type_))
            })
            .collect();
        let couples: Vec<(NodeId, NodeId)> = (noeuds.iter())
            .flat_map(|&a| noeuds.iter().map(move |&b| (a, b)))
            .filter(|(a, b)| a != b)
            .collect();
        for direction in [Direction::Outgoing, Direction::Incoming, Direction::Both] {
            for types in [vec![], vec!["R".to_string()]] {
                for max in [Some(1), Some(2), Some(3), Some(6)] {
                    let motif = Motif {
                        types: types.clone(),
                        direction,
                        longueurs: (1, max),
                        tous: false,
                    };
                    let tous = Motif {
                        tous: true,
                        ..motif.clone()
                    };
                    let un_seul = lignes(&mut motif.operateur(&store, un_lot(&couples)));
                    let rendus = lignes(&mut tous.operateur(&store, un_lot(&couples)));
                    for &(source, cible) in &couples {
                        let mut attendus = plus_courts_sans_astuce(&aretes, &motif, source, cible);
                        attendus.sort();
                        chemins_vus += attendus.len();
                        let de_ce_couple = |lignes: &[Ligne]| {
                            let mut chemins: Vec<Vec<EdgeId>> = (lignes.iter())
                                .filter(|ligne| (ligne.0, ligne.1) == (source, cible))
                                .map(|ligne| ligne.3.clone())
                                .collect();
                            chemins.sort();
                            chemins
                        };
                        assert_eq!(de_ce_couple(&rendus), attendus);
                        let un = de_ce_couple(&un_seul);
                        assert_eq!(un.len(), usize::from(!attendus.is_empty()));
                        assert!(un.iter().all(|chemin| attendus.contains(chemin)));
                    }
                }
            }
        }
    }
    assert!(chemins_vus > 5_000, "trop peu de chemins : {chemins_vus}");
}
