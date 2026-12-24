//! Un motif ne reprend comme nœud, ou comme relation, que ce qui en est un (obrain#568).
//!
//! `UNWIND $cles AS x MATCH (x)-->(y)` partait des nœuds dont ces clés sont par hasard les
//! identifiants : l'entier 1 y passait pour le nœud n° 1, sans erreur. Dans un `MATCH`, les
//! traducteurs refusent déjà une valeur écrite dans la requête. Ce module refuse toute valeur
//! que le plan prouve en être une ([`super::genres`]), et dans tout motif : `OPTIONAL MATCH`,
//! `EXISTS { … }`, `COUNT { … }`, le corps d'un `CALL { … }`.
//!
//! La vérification se fait sur le plan logique, avant tout effet : elle ne dépend pas du chemin
//! que le planificateur choisit ensuite (semi-jointure, degré, chaîne factorisée).

use std::collections::HashSet;

use obrain_common::utils::error::{Error, QueryError, QueryErrorKind, Result};

use super::genres::{Genre, Noms, noms_visibles};
use crate::query::plan::{BinaryOp, LogicalExpression as Ex, LogicalOperator as Lo};

/// Les noms que `op` reprend dans un motif, et ce qu'ils doivent y désigner.
pub(super) fn repris_par(op: &Lo) -> Vec<(&str, Genre)> {
    match op {
        Lo::NodeScan(scan) => vec![(&scan.variable, Genre::Noeud)],
        Lo::EdgeScan(scan) => vec![(&scan.variable, Genre::Arete)],
        Lo::Expand(saut) => {
            let mut noms: Vec<(&str, Genre)> = vec![
                (&saut.from_variable, Genre::Noeud),
                (&saut.to_variable, Genre::Noeud),
            ];
            // Sur plusieurs sauts, c'est une liste, que le motif ne reprend pas.
            if saut.min_hops == 1 && saut.max_hops == Some(1) {
                noms.extend(saut.edge_variable.iter().map(|nom| (&**nom, Genre::Arete)));
            }
            noms
        }
        Lo::ShortestPath(chemin) => vec![
            (&chemin.source_var, Genre::Noeud),
            (&chemin.target_var, Genre::Noeud),
        ],
        Lo::Filter(filtre) => (bout_deja_lie(&filtre.predicate).into_iter())
            .map(|nom| (nom, Genre::Noeud))
            .collect(),
        _ => Vec::new(),
    }
}

/// La variable sur laquelle un motif retombe : `(y)-->(x)`, où `x` est déjà lié, arrive sur un
/// nœud `_anon_1`, que ce filtre compare à `x`.
fn bout_deja_lie(predicat: &Ex) -> Option<&str> {
    let Ex::Binary {
        left,
        op: BinaryOp::Eq,
        right,
    } = predicat
    else {
        return None;
    };
    match (&**left, &**right) {
        (Ex::Variable(arrivee), Ex::Variable(lie)) if arrivee.starts_with("_anon_") => Some(lie),
        _ => None,
    }
}

/// Les sous-plans d'une expression, où qu'ils y soient.
pub(super) fn sous_plans(e: &Ex) -> Vec<&Lo> {
    match e {
        Ex::ExistsSubquery(plan) | Ex::CountSubquery(plan) | Ex::ValueSubquery(plan) => vec![plan],
        Ex::PatternComprehension { subplan, .. } => vec![subplan],
        _ => (e.sur_la_ligne().into_iter())
            .flat_map(sous_plans)
            .collect(),
    }
}

/// Vérifie les motifs de `racine`. `suspects` : les noms qu'un motif reprend et qui sont peut-être
/// autre chose. Presque aucune requête n'en a, et la vérification est alors gratuite.
///
/// # Errors
///
/// Un motif reprend une valeur, une liste, ou l'autre sorte d'entité.
pub(super) fn verifier(racine: &Lo, suspects: &HashSet<String>) -> Result<()> {
    if suspects.is_empty() {
        return Ok(());
    }
    visiter(racine, suspects, &Noms::new(), &Noms::new())
}

/// `importes` : ce que désignent les noms qu'un `ParameterScan` fait entrer. `joints` : ceux de
/// l'autre côté d'une jointure, qu'un motif désigne en les nommant.
fn visiter(op: &Lo, suspects: &HashSet<String>, importes: &Noms, joints: &Noms) -> Result<()> {
    let mut repris = repris_par(op);
    repris.retain(|(nom, _)| suspects.contains(*nom));
    let sous_plans: Vec<&Lo> = (op.expressions().into_iter())
        .flat_map(sous_plans)
        .collect();
    if !repris.is_empty() || !sous_plans.is_empty() {
        let mut visibles = joints.clone();
        for entree in op.children() {
            visibles.extend(noms_visibles(entree, importes));
        }
        for (nom, attendu) in repris {
            exiger(nom, &attendu, visibles.get(nom))?;
        }
        for sous_plan in sous_plans {
            visiter(sous_plan, suspects, &visibles, &visibles)?;
        }
    }
    let (gauche, droite, jointure) = match op {
        Lo::Join(j) => (&j.left, &j.right, true),
        Lo::LeftJoin(j) => (&j.left, &j.right, true),
        Lo::AntiJoin(j) => (&j.left, &j.right, true),
        // Le corps d'un `CALL` ne voit que ce qu'il importe : ses autres noms sont à lui.
        Lo::Apply(a) => (&a.input, &a.subplan, false),
        _ => {
            return (op.children().into_iter())
                .try_for_each(|entree| visiter(entree, suspects, importes, joints));
        }
    };
    visiter(gauche, suspects, importes, joints)?;
    let ligne = noms_visibles(gauche, importes);
    let mut repris_a_droite = Noms::new();
    if jointure {
        repris_a_droite.clone_from(joints);
        repris_a_droite.extend(ligne.clone());
    }
    visiter(droite, suspects, &ligne, &repris_a_droite)
}

/// Une erreur de type si `nom`, déjà lié à `genre`, ne peut pas être ce que le motif attend. Ce
/// dont le plan ne sait rien passe.
fn exiger(nom: &str, attendu: &Genre, genre: Option<&Genre>) -> Result<()> {
    let quoi = match genre {
        None | Some(Genre::Nul | Genre::Inconnu | Genre::Melange) => return Ok(()),
        Some(genre) if genre == attendu => return Ok(()),
        Some(Genre::Noeud) => "un nœud",
        Some(Genre::Arete) => "une arête",
        Some(Genre::Liste(_)) => "une liste",
        Some(Genre::Chemin) => "un chemin",
        Some(Genre::Valeur | Genre::Carte(..)) => "une valeur (nombre, texte, liste, map…)",
    };
    let role = match attendu {
        Genre::Arete => "une arête",
        _ => "un nœud",
    };
    Err(Error::Query(QueryError::new(
        QueryErrorKind::Semantic,
        format!(
            "Type mismatch: la variable '{nom}' est déjà liée à {quoi}, le motif l'attend comme \
             {role}"
        ),
    )))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::query::plan::{AntiJoinOp, EdgeScanOp, JoinOp, JoinType, NodeScanOp, UnwindOp};
    use obrain_common::types::Value;

    #[test]
    fn seul_ce_que_le_plan_prouve_est_refuse() {
        let liste = Genre::Liste(Box::new(Genre::Noeud));
        let carte = Genre::Carte(BTreeMap::new(), Box::new(Genre::Nul));
        for (attendu, genre, quoi) in [
            (Genre::Noeud, None, None),
            (Genre::Noeud, Some(Genre::Noeud), None),
            (Genre::Arete, Some(Genre::Arete), None),
            (Genre::Noeud, Some(Genre::Nul), None),
            (Genre::Noeud, Some(Genre::Inconnu), None),
            (Genre::Noeud, Some(Genre::Melange), None),
            (
                Genre::Noeud,
                Some(Genre::Arete),
                Some("une arête, le motif l'attend comme un nœud"),
            ),
            (
                Genre::Arete,
                Some(Genre::Noeud),
                Some("un nœud, le motif l'attend comme une arête"),
            ),
            (Genre::Noeud, Some(liste), Some("une liste, ")),
            (Genre::Noeud, Some(Genre::Chemin), Some("un chemin, ")),
            (
                Genre::Noeud,
                Some(Genre::Valeur),
                Some("une valeur (nombre"),
            ),
            (Genre::Noeud, Some(carte), Some("une valeur (nombre")),
        ] {
            let rendu = exiger("x", &attendu, genre.as_ref()).map_err(|e| e.to_string());
            match (rendu, quoi) {
                (Ok(()), None) => {}
                (Err(e), Some(quoi)) => assert!(
                    e.contains(&format!("'x' est déjà liée à {quoi}")),
                    "{genre:?} : {e}"
                ),
                (rendu, _) => panic!("{attendu:?}, {genre:?} : {rendu:?}"),
            }
        }
    }

    /// Les deux côtés d'une jointure, quelle que soit la sorte de jointure.
    #[test]
    fn une_jointure_ne_melange_pas_une_valeur_et_un_noeud() {
        let valeurs = |nom: &str| {
            Box::new(Lo::Unwind(UnwindOp {
                expression: Ex::List(vec![Ex::Literal(Value::Int64(1))]),
                variable: nom.into(),
                ordinality_var: None,
                offset_var: None,
                input: Box::new(Lo::Empty),
            }))
        };
        let noeud = || {
            Box::new(Lo::NodeScan(NodeScanOp {
                variable: "x".into(),
                label: None,
                input: None,
                pushdown_hint: None,
            }))
        };
        let relation = || {
            Box::new(Lo::EdgeScan(EdgeScanOp {
                variable: "x".into(),
                edge_types: Vec::new(),
                input: None,
            }))
        };
        let jointure = |left, right| {
            Lo::Join(JoinOp {
                left,
                right,
                join_type: JoinType::Inner,
                conditions: Vec::new(),
            })
        };
        let absente = |left, right| Lo::AntiJoin(AntiJoinOp { left, right });
        let suspects = HashSet::from(["x".to_string()]);
        for (plan, refuse) in [
            (jointure(valeurs("x"), noeud()), true),
            (jointure(valeurs("x"), relation()), true),
            (absente(valeurs("x"), noeud()), true),
            (jointure(noeud(), relation()), true),
            (jointure(valeurs("y"), noeud()), false),
            (jointure(noeud(), noeud()), false),
            (jointure(relation(), relation()), false),
        ] {
            assert_eq!(verifier(&plan, &suspects).is_err(), refuse, "{plan:?}");
            assert!(verifier(&plan, &HashSet::new()).is_ok());
        }
    }
}
