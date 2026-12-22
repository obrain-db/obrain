//! Un identifiant garde sa NATURE (nœud ou arête) à travers chaque opérateur qui
//! recopie des lignes (obrain-db/obrain#507).
//!
//! Un identifiant n'est qu'un entier, et nœuds et arêtes numérotent chacun depuis
//! zéro. Un opérateur qui recopie une colonne d'arêtes comme des entiers laisse la
//! lecture de propriété suivante se tromper d'entité : elle rend la propriété du
//! NŒUD de même numéro, sans erreur. Et l'inverse : une propriété absente d'un nœud
//! rend celle de l'ARÊTE de même numéro.
//!
//! Le contrat testé, opérateur par opérateur, avec un schéma de sortie déclaré `Any`
//! partout — ce que déclare le planificateur :
//!
//! - la colonne d'arêtes ressort en arêtes, celle de nœuds en nœuds ;
//! - les valeurs et les NULL sont inchangés, y compris quand les PREMIÈRES lignes
//!   sont NULL (un `OPTIONAL MATCH` sans correspondance) ;
//! - une colonne scalaire ne prend jamais la nature d'un identifiant.

use std::sync::Arc;

use obrain_common::types::{EdgeId, LogicalType, NodeId, Value};
use obrain_core::execution::operators::{
    AggregateExpr, ApplyOperator, DistinctOperator, HashAggregateOperator, HashJoinOperator,
    JoinType, LimitOperator, LimitSkipOperator, NestedLoopJoinOperator, Operator, OperatorResult,
    ParameterScanOperator, ParameterState, ProjectExpr, ProjectOperator, SkipOperator, SortKey,
    SortOperator, UnwindOperator,
};
use obrain_core::execution::{DataChunk, NatureId, SelectionVector, ValueVector};

/// Rend les lots donnés, puis recommence après `reset`.
struct Lots {
    lots: Vec<DataChunk>,
    position: usize,
}

impl Operator for Lots {
    fn next(&mut self) -> OperatorResult {
        let lot = self.lots.get(self.position).cloned();
        self.position += 1;
        Ok(lot)
    }

    fn reset(&mut self) {
        self.position = 0;
    }

    fn name(&self) -> &'static str {
        "Lots"
    }
}

fn source(lots: Vec<DataChunk>) -> Box<dyn Operator> {
    Box::new(Lots { lots, position: 0 })
}

/// Un lot `[nœud, arête, scalaire]`. Les trois colonnes portent les MÊMES entiers :
/// seule leur nature les distingue. `None` : la ligne est NULL côté identifiants.
fn lot(lignes: &[Option<u64>]) -> DataChunk {
    let mut noeuds = ValueVector::with_type(LogicalType::Node);
    let mut aretes = ValueVector::with_type(LogicalType::Edge);
    let mut scalaires = ValueVector::with_type(LogicalType::Any);
    for (rang, ligne) in lignes.iter().enumerate() {
        match ligne {
            Some(id) => {
                noeuds.push_node_id(NodeId::new(*id));
                aretes.push_edge_id(EdgeId::new(*id));
                scalaires.push_value(Value::Int64(*id as i64));
            }
            None => {
                noeuds.push_value(Value::Null);
                aretes.push_value(Value::Null);
                scalaires.push_value(Value::Int64(-1 - rang as i64));
            }
        }
    }
    DataChunk::new(vec![noeuds, aretes, scalaires])
}

/// Deux lots dont les premières lignes sont NULL, et un lot tout NULL en tête.
fn entree() -> Vec<DataChunk> {
    vec![
        lot(&[None, None]),
        lot(&[None, Some(3), Some(1)]),
        lot(&[Some(2), None]),
    ]
}

const ANY3: [LogicalType; 3] = [LogicalType::Any, LogicalType::Any, LogicalType::Any];

fn tout(mut op: impl Operator) -> Vec<DataChunk> {
    let mut lots = Vec::new();
    while let Some(lot) = op.next().unwrap() {
        lots.push(lot);
    }
    lots
}

/// Vérifie les colonnes `[nœud, arête, scalaire]` qui commencent à `depart`, dans
/// chaque lot de sortie, et rend les identifiants d'arête non nuls, triés.
#[track_caller]
fn verifier(lots: &[DataChunk], depart: usize) -> Vec<u64> {
    let mut vus = Vec::new();
    for lot in lots {
        let noeuds = lot.column(depart).unwrap();
        let aretes = lot.column(depart + 1).unwrap();
        let scalaires = lot.column(depart + 2).unwrap();
        for ligne in lot.selected_indices() {
            // Les trois colonnes sont alignées : mêmes lignes, mêmes entiers.
            match aretes.get_value(ligne).unwrap() {
                Value::Null => assert_eq!(noeuds.get_value(ligne), Some(Value::Null)),
                Value::Int64(id) => {
                    assert_eq!(aretes.get_edge_id(ligne), Some(EdgeId::new(id as u64)));
                    assert_eq!(
                        aretes.get_node_id(ligne),
                        None,
                        "une arête ne doit pas se lire comme un nœud"
                    );
                    assert_eq!(noeuds.get_node_id(ligne), Some(NodeId::new(id as u64)));
                    assert_eq!(
                        noeuds.get_edge_id(ligne),
                        None,
                        "un nœud ne doit pas se lire comme une arête"
                    );
                    vus.push(id as u64);
                }
                autre => panic!("identifiant attendu, obtenu {autre:?}"),
            }
        }
        let porte = |colonne: &ValueVector| {
            lot.selected_indices()
                .any(|l| !matches!(colonne.get_value(l), Some(Value::Null) | None))
        };
        if porte(aretes) {
            assert_eq!(aretes.nature(), Some(NatureId::Arete));
            assert_eq!(noeuds.nature(), Some(NatureId::Noeud));
        }
        assert_eq!(scalaires.nature(), None, "un scalaire n'a pas de nature");
    }
    vus.sort_unstable();
    vus
}

fn lignes(lots: &[DataChunk]) -> usize {
    lots.iter().map(DataChunk::row_count).sum()
}

#[test]
fn tri() {
    let sortie = tout(SortOperator::new(
        source(entree()),
        vec![SortKey::ascending(2)],
        ANY3.to_vec(),
    ));
    assert_eq!(verifier(&sortie, 0), vec![1, 2, 3]);
    assert_eq!(lignes(&sortie), 7);
    // Les lignes NULL viennent en tête (scalaires négatifs) : la colonne prend sa
    // nature à la première ligne non nulle, pas à la première ligne.
    assert_eq!(
        sortie[0].column(1).unwrap().get_value(0),
        Some(Value::Null),
        "montage : la première ligne triée doit être NULL"
    );
}

#[test]
fn distinct() {
    let sortie = tout(DistinctOperator::new(source(entree()), ANY3.to_vec()));
    assert_eq!(verifier(&sortie, 0), vec![1, 2, 3]);
}

#[test]
fn limite_et_saut() {
    let limite = tout(LimitOperator::new(source(entree()), 4, ANY3.to_vec()));
    assert_eq!(verifier(&limite, 0), vec![3]);
    assert_eq!(lignes(&limite), 4);
    let saut = tout(SkipOperator::new(source(entree()), 3, ANY3.to_vec()));
    assert_eq!(verifier(&saut, 0), vec![1, 2, 3]);
    assert_eq!(lignes(&saut), 4);
    let les_deux = tout(LimitSkipOperator::new(
        source(entree()),
        3,
        2,
        ANY3.to_vec(),
    ));
    assert_eq!(verifier(&les_deux, 0), vec![1, 3]);
    assert_eq!(lignes(&les_deux), 2);
}

#[test]
fn projection_de_colonnes() {
    // Recopiées, et permutées puis remises en place.
    let permutee = ProjectOperator::new(
        source(entree()),
        vec![
            ProjectExpr::Column(2),
            ProjectExpr::Column(0),
            ProjectExpr::Column(1),
        ],
        ANY3.to_vec(),
    );
    let sortie = tout(ProjectOperator::new(
        Box::new(permutee),
        vec![
            ProjectExpr::Column(1),
            ProjectExpr::Column(2),
            ProjectExpr::Column(0),
        ],
        ANY3.to_vec(),
    ));
    assert_eq!(verifier(&sortie, 0), vec![1, 2, 3]);
}

/// Le type DÉCLARÉ suit un nom de variable, et un nom peut resservir : la donnée
/// l'emporte. Ici le schéma se trompe exprès (nœud ↔ arête).
#[test]
fn la_nature_vient_de_la_donnee_pas_du_type_declare() {
    let sortie = tout(ProjectOperator::new(
        source(entree()),
        (0..3).map(ProjectExpr::Column).collect(),
        vec![LogicalType::Edge, LogicalType::Node, LogicalType::Any],
    ));
    assert_eq!(verifier(&sortie, 0), vec![1, 2, 3]);
}

#[test]
fn deroulement_de_liste() {
    // `[nœud, arête, scalaire, liste]` : UNWIND recopie les trois premières.
    let mut lots = entree();
    for l in &mut lots {
        let mut listes = ValueVector::with_type(LogicalType::Any);
        for _ in 0..l.row_count() {
            listes.push_value(Value::List(vec![Value::Int64(1), Value::Int64(2)].into()));
        }
        let mut colonnes = l.columns().to_vec();
        colonnes.push(listes);
        *l = DataChunk::new(colonnes);
    }
    let sortie = tout(UnwindOperator::new(
        source(lots),
        3,
        "i".into(),
        vec![LogicalType::Any; 5],
        false,
        false,
    ));
    assert_eq!(verifier(&sortie, 0), vec![1, 1, 2, 2, 3, 3]);
}

#[test]
fn jointure_par_hachage_de_tous_types() {
    // Clé : la colonne scalaire. La droite ne contient que les lignes 1 et 3, plus
    // une ligne 9 sans vis-à-vis.
    let droite = || vec![lot(&[Some(1), Some(9), Some(3)])];
    let joindre = |genre: JoinType, largeur: usize| {
        tout(HashJoinOperator::new(
            source(entree()),
            source(droite()),
            vec![2],
            vec![2],
            genre,
            vec![LogicalType::Any; largeur],
        ))
    };
    let interne = joindre(JoinType::Inner, 6);
    assert_eq!(verifier(&interne, 0), vec![1, 3]);
    assert_eq!(verifier(&interne, 3), vec![1, 3]);

    let gauche = joindre(JoinType::Left, 6);
    assert_eq!(verifier(&gauche, 0), vec![1, 2, 3]);
    assert_eq!(lignes(&gauche), 7);

    // La ligne construite sans vis-à-vis (9) sort avec une gauche NULL.
    let droite_seule = joindre(JoinType::Right, 6);
    let cote_construit: Vec<u64> = droite_seule
        .iter()
        .flat_map(|l| {
            let c = l.column(4).unwrap();
            assert_eq!(c.nature(), Some(NatureId::Arete));
            l.selected_indices()
                .filter_map(|i| c.get_edge_id(i))
                .map(|e| e.as_u64())
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(cote_construit.len(), 3);
    assert!(cote_construit.contains(&9));

    assert_eq!(verifier(&joindre(JoinType::Semi, 3), 0), vec![1, 3]);
    assert_eq!(verifier(&joindre(JoinType::Anti, 3), 0), vec![2]);
}

#[test]
fn jointure_par_boucles() {
    let croisee = tout(NestedLoopJoinOperator::new(
        source(entree()),
        source(vec![lot(&[None, Some(5)])]),
        None,
        JoinType::Cross,
        vec![LogicalType::Any; 6],
    ));
    assert_eq!(verifier(&croisee, 0), vec![1, 1, 2, 2, 3, 3]);
    assert_eq!(verifier(&croisee, 3), vec![5; 7]);
    // Externe gauche, droite vide : la gauche sort seule, complétée de NULL.
    let externe = tout(NestedLoopJoinOperator::new(
        source(entree()),
        source(Vec::new()),
        None,
        JoinType::Left,
        vec![LogicalType::Any; 6],
    ));
    assert_eq!(verifier(&externe, 0), vec![1, 2, 3]);
}

#[test]
fn cles_de_groupe() {
    // Chaque ligne en double : un groupe par ligne distincte.
    let mut lots = entree();
    lots.extend(entree());
    let sortie = tout(HashAggregateOperator::new(
        source(lots),
        vec![0, 1, 2],
        vec![AggregateExpr::count_star()],
        vec![LogicalType::Any; 4],
    ));
    assert_eq!(verifier(&sortie, 0), vec![1, 2, 3]);
    for l in &sortie {
        for i in l.selected_indices() {
            // Les identifiants 1, 2, 3 sont vus deux fois chacun ; les lignes NULL
            // se partagent deux scalaires (-1 et -2), quatre fois chacun.
            let attendu = if l.column(1).unwrap().is_null(i) {
                4
            } else {
                2
            };
            assert_eq!(
                l.column(3).unwrap().get_value(i),
                Some(Value::Int64(attendu))
            );
        }
    }
}

/// Une colonne d'un seul identifiant, dans la nature que dit la colonne.
fn seul(nature: Option<NatureId>, id: u64) -> DataChunk {
    let mut colonne = ValueVector::with_type(LogicalType::Any);
    match nature {
        Some(NatureId::Noeud) => colonne.push_node_id(NodeId::new(id)),
        Some(NatureId::Arete) => colonne.push_edge_id(EdgeId::new(id)),
        None => colonne.push_value(Value::Int64(id as i64)),
    }
    DataChunk::new(vec![colonne])
}

/// Les groupes d'une colonne, dans l'ordre : identifiant, nature, nombre de lignes.
fn groupes(lots: Vec<DataChunk>) -> Vec<(i64, Option<NatureId>, i64)> {
    let entier = |lot: &DataChunk, colonne: usize, ligne: usize| match lot
        .column(colonne)
        .and_then(|c| c.get_value(ligne))
    {
        Some(Value::Int64(i)) => i,
        autre => panic!("entier attendu, obtenu {autre:?}"),
    };
    tout(HashAggregateOperator::new(
        source(lots),
        vec![0],
        vec![AggregateExpr::count_star()],
        vec![LogicalType::Any; 2],
    ))
    .iter()
    .flat_map(|lot| {
        let nature = lot.column(0).unwrap().nature();
        lot.selected_indices()
            .map(|l| (entier(lot, 0, l), nature, entier(lot, 1, l)))
            .collect::<Vec<_>>()
    })
    .collect()
}

const NOEUD: Option<NatureId> = Some(NatureId::Noeud);
const ARETE: Option<NatureId> = Some(NatureId::Arete);

/// Une même arête lue dans une colonne typée et dans une colonne générique reste UN
/// groupe, et il ressort en arête, quel que soit l'ordre des lots.
#[test]
fn un_identifiant_type_ou_non_reste_un_seul_groupe() {
    for lots in [
        vec![seul(ARETE, 3), seul(None, 3)],
        vec![seul(None, 3), seul(ARETE, 3)],
    ] {
        assert_eq!(groupes(lots), [(3, ARETE, 2)]);
    }
}

/// Un nœud et une arête de même numéro sont deux groupes, et chacun ressort dans sa
/// nature : une colonne ne porte pas les deux, le lot se coupe donc entre eux.
#[test]
fn un_noeud_et_une_arete_de_meme_numero_sont_deux_groupes() {
    for (un, autre) in [(NOEUD, ARETE), (ARETE, NOEUD)] {
        let lots = vec![
            seul(un, 3),
            seul(autre, 3),
            seul(un, 3),
            seul(un, 4),
            seul(autre, 3),
        ];
        assert_eq!(
            groupes(lots),
            [(3, un, 2), (3, autre, 2), (4, un, 1)],
            "{un:?} d'abord"
        );
    }
    // Le lot générique rejoint le premier ; le suivant dit alors que c'est un nœud.
    assert_eq!(
        groupes(vec![seul(None, 3), seul(NOEUD, 3), seul(ARETE, 3)]),
        [(3, NOEUD, 2), (3, ARETE, 1)]
    );
    // Les NULL n'ont pas de nature : ils ne coupent rien.
    let mut nul = ValueVector::with_type(LogicalType::Any);
    nul.push_value(Value::Null);
    let lots = vec![seul(ARETE, 3), DataChunk::new(vec![nul]), seul(ARETE, 4)];
    let sortie = tout(HashAggregateOperator::new(
        source(lots),
        vec![0],
        vec![AggregateExpr::count_star()],
        vec![LogicalType::Any; 2],
    ));
    assert_eq!(sortie.len(), 1);
    assert_eq!(sortie[0].column(0).unwrap().nature(), ARETE);
    assert_eq!(lignes(&sortie), 3);
}

/// `DISTINCT` compare comme un groupe : un nœud n'est pas le doublon d'une arête.
#[test]
fn distinct_ne_confond_pas_un_noeud_et_une_arete() {
    let distincts = |natures: &[Option<NatureId>]| -> Vec<Option<NatureId>> {
        tout(DistinctOperator::new(
            source(natures.iter().map(|n| seul(*n, 3)).collect()),
            vec![LogicalType::Any],
        ))
        .iter()
        .map(|lot| lot.column(0).unwrap().nature())
        .collect()
    };
    assert_eq!(
        distincts(&[NOEUD, ARETE, NOEUD, ARETE]),
        [NOEUD, ARETE],
        "un nœud et une arête"
    );
    assert_eq!(distincts(&[ARETE, None, ARETE]), [ARETE]);
    assert_eq!(distincts(&[None, ARETE, None]), [None]);
    assert_eq!(
        distincts(&[None, NOEUD, ARETE]),
        [None, ARETE],
        "le lot générique est un nœud : l'arête n'est pas son doublon"
    );
}

#[test]
fn application_correlee_simple_optionnelle_et_exists() {
    let etat = || {
        Arc::new(ParameterState::new(vec![
            "n".into(),
            "r".into(),
            "s".into(),
        ]))
    };
    // La ligne externe est importée telle quelle par le sous-plan.
    let applique = {
        let etat = etat();
        let interne = Box::new(ParameterScanOperator::new(Arc::clone(&etat)));
        tout(ApplyOperator::new_correlated(
            source(entree()),
            interne,
            etat,
            vec![0, 1, 2],
        ))
    };
    assert_eq!(verifier(&applique, 0), vec![1, 2, 3]);
    assert_eq!(verifier(&applique, 3), vec![1, 2, 3], "côté importé");
    assert_eq!(lignes(&applique), 7);

    // Optionnelle, sous-plan toujours vide : la ligne externe reste, le reste est
    // NULL sur la largeur annoncée.
    let optionnelle = tout(
        ApplyOperator::new_correlated(source(entree()), source(Vec::new()), etat(), vec![0])
            .with_optional(2),
    );
    assert_eq!(verifier(&optionnelle, 0), vec![1, 2, 3]);
    for l in &optionnelle {
        assert_eq!(l.column_count(), 5);
        for i in l.selected_indices() {
            assert_eq!(l.column(3).unwrap().get_value(i), Some(Value::Null));
            assert_eq!(l.column(4).unwrap().get_value(i), Some(Value::Null));
        }
    }

    // EXISTS : la ligne externe seule, gardée si le sous-plan rend une ligne.
    let exists = tout(
        ApplyOperator::new(source(entree()), source(vec![lot(&[Some(8)])])).with_exists_mode(true),
    );
    assert_eq!(verifier(&exists, 0), vec![1, 2, 3]);
    assert!(exists.iter().all(|l| l.column_count() == 3));
    let aucun = tout(
        ApplyOperator::new(source(entree()), source(vec![lot(&[Some(8)])])).with_exists_mode(false),
    );
    assert_eq!(lignes(&aucun), 0);
}

/// Un paramètre absent de la ligne externe est NULL, pas un décalage de colonnes.
#[test]
fn un_parametre_sans_colonne_est_null() {
    let etat = Arc::new(ParameterState::new(vec!["r".into(), "absent".into()]));
    etat.set_row(&lot(&[Some(4)]), 0, &[1, 99]);
    let mut lecture = ParameterScanOperator::new(Arc::clone(&etat));
    let rendu = lecture.next().unwrap().unwrap();
    assert_eq!(
        rendu.column(0).unwrap().get_edge_id(0),
        Some(EdgeId::new(4))
    );
    assert_eq!(rendu.column(1).unwrap().get_value(0), Some(Value::Null));
    etat.clear();
    lecture.reset();
    assert!(lecture.next().unwrap().is_none());
}

/// Deux branches internes de largeurs différentes : aucune colonne n'est perdue, les
/// lignes déjà rendues sont complétées par des NULL.
#[test]
fn application_a_branches_de_largeurs_differentes() {
    let etroite = DataChunk::new(vec![lot(&[Some(6)]).column(0).unwrap().clone()]);
    let sortie = tout(ApplyOperator::new(
        source(vec![lot(&[Some(1)])]),
        source(vec![etroite, lot(&[Some(7)])]),
    ));
    assert_eq!(sortie.len(), 1);
    assert_eq!(sortie[0].column_count(), 6);
    let arete = sortie[0].column(4).unwrap();
    assert_eq!(arete.get_value(0), Some(Value::Null));
    assert_eq!(arete.get_edge_id(1), Some(EdgeId::new(7)));
}

#[test]
fn lots_aplatis_filtres_decoupes_et_reunis() {
    let selection = |rangs: &[u16]| {
        let mut s = SelectionVector::with_capacity(rangs.len());
        for r in rangs {
            s.push(usize::from(*r));
        }
        s
    };
    let depart = lot(&[None, Some(3), Some(1), Some(2)]);

    let mut aplati = depart.clone();
    aplati.set_selection(selection(&[0, 2, 3]));
    aplati.flatten();
    assert_eq!(verifier(std::slice::from_ref(&aplati), 0), vec![1, 2]);
    assert_eq!(aplati.row_count(), 3);

    let filtre = depart.filter(&selection(&[0, 1]));
    assert_eq!(verifier(std::slice::from_ref(&filtre), 0), vec![3]);

    let tranche = depart.slice(0, 3);
    assert_eq!(verifier(std::slice::from_ref(&tranche), 0), vec![1, 3]);

    let reunis = DataChunk::concat(&entree());
    assert_eq!(verifier(std::slice::from_ref(&reunis), 0), vec![1, 2, 3]);
    assert_eq!(reunis.row_count(), 7);
}
