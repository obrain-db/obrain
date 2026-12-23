//! Ce que deviennent les variables d'un plan RDF, d'un opérateur à l'autre.
//!
//! En SPARQL, une variable peut n'avoir aucune valeur dans une solution : ce qu'un `OPTIONAL` n'a
//! pas trouvé, ce qu'une branche d'un `UNION` ne lie pas. Deux solutions s'accordent si aucune
//! variable n'a deux valeurs différentes, et une variable sans valeur s'accorde avec toutes
//! (SPARQL 1.1, section 18.3). Savoir lesquelles en ont toujours une dit si une jointure par
//! hachage suffit.

use std::collections::{HashMap, HashSet};

use obrain_common::types::Value;

use super::plan::{
    BindOp, FilterOp, LogicalExpression as Ex, LogicalOperator as Lo, TripleComponent,
};
use crate::query::planner::common::expression_to_string;

/// Le début du nom d'une variable que la requête n'écrit pas, ou qu'elle ne voit pas d'ici.
pub(crate) const CACHEE: &str = "_:";

/// Les variables que lie `op`, dans l'ordre où la requête les rencontre.
pub(crate) fn liees(op: &Lo) -> Vec<String> {
    let mut noms = Vec::new();
    lier(op, &mut noms);
    noms
}

fn lier(op: &Lo, noms: &mut Vec<String>) {
    let ajouter = |noms: &mut Vec<String>, nom: &str| {
        if !noms.iter().any(|connu| connu == nom) {
            noms.push(nom.to_string());
        }
    };
    match op {
        Lo::TripleScan(_) | Lo::PathScan(_) => {
            op.children().into_iter().for_each(|e| lier(e, noms));
            for nom in composants(op).into_iter().filter_map(variable) {
                ajouter(noms, nom);
            }
        }
        Lo::Bind(bind) => {
            lier(&bind.input, noms);
            ajouter(noms, &bind.variable);
        }
        Lo::Project(projet) => {
            if projet.pass_through_input {
                lier(&projet.input, noms);
            }
            for colonne in &projet.projections {
                let nom = (colonne.alias.clone())
                    .unwrap_or_else(|| expression_to_string(&colonne.expression));
                ajouter(noms, &nom);
            }
        }
        Lo::Aggregate(agregat) => {
            for cle in &agregat.group_by {
                ajouter(noms, &expression_to_string(cle));
            }
            for nom in agregat.aggregates.iter().filter_map(|a| a.alias.as_ref()) {
                ajouter(noms, nom);
            }
        }
        // Une solution de `MINUS` ne porte que ce que liait la gauche.
        Lo::AntiJoin(jointure) => lier(&jointure.left, noms),
        _ => op.children().into_iter().for_each(|e| lier(e, noms)),
    }
}

/// Les variables qui ont une valeur dans toute solution d'`op`.
pub(crate) fn certaines(op: &Lo) -> HashSet<String> {
    let des_entrees = || op.children().into_iter().flat_map(certaines).collect();
    match op {
        Lo::TripleScan(_) | Lo::PathScan(_) => {
            let mut noms: HashSet<String> = des_entrees();
            noms.extend(composants(op).into_iter().filter_map(variable).cloned());
            noms
        }
        Lo::Join(_) | Lo::MultiWayJoin(_) => des_entrees(),
        Lo::LeftJoin(jointure) => certaines(&jointure.left),
        Lo::AntiJoin(jointure) => certaines(&jointure.left),
        Lo::Union(union) => {
            let mut branches = union.inputs.iter().map(certaines);
            let mut noms = branches.next().unwrap_or_default();
            for branche in branches {
                noms.retain(|nom| branche.contains(nom));
            }
            noms
        }
        Lo::Bind(bind) => {
            let mut noms = certaines(&bind.input);
            if est_certaine(&bind.expression, &noms) {
                noms.insert(bind.variable.clone());
            }
            noms
        }
        Lo::Project(projet) => {
            let connues = certaines(&projet.input);
            let mut noms: HashSet<String> = (projet.projections.iter())
                .filter(|colonne| est_certaine(&colonne.expression, &connues))
                .map(|colonne| {
                    (colonne.alias.clone())
                        .unwrap_or_else(|| expression_to_string(&colonne.expression))
                })
                .collect();
            if projet.pass_through_input {
                noms.extend(connues);
            }
            noms
        }
        Lo::Aggregate(agregat) => {
            let connues = certaines(&agregat.input);
            (agregat.group_by.iter())
                .filter(|cle| est_certaine(cle, &connues))
                .map(expression_to_string)
                .collect()
        }
        Lo::Filter(_) | Lo::Sort(_) | Lo::Limit(_) | Lo::Skip(_) | Lo::Distinct(_) => des_entrees(),
        _ => HashSet::new(),
    }
}

/// Le calcul de `e` donne-t-il toujours une valeur ?
fn est_certaine(e: &Ex, connues: &HashSet<String>) -> bool {
    match e {
        Ex::Literal(valeur) => *valeur != Value::Null,
        Ex::Variable(nom) => connues.contains(nom),
        _ => false,
    }
}

/// Les composants du triplet, ou du chemin, que lit `op`.
fn composants(op: &Lo) -> Vec<&TripleComponent> {
    match op {
        Lo::TripleScan(scan) => [&scan.subject, &scan.predicate, &scan.object]
            .into_iter()
            .chain(&scan.graph)
            .collect(),
        Lo::PathScan(scan) => [&scan.subject, &scan.object]
            .into_iter()
            .chain(&scan.graph)
            .collect(),
        _ => Vec::new(),
    }
}

fn variable(composant: &TripleComponent) -> Option<&String> {
    match composant {
        TripleComponent::Variable(nom) => Some(nom),
        TripleComponent::Iri(_) | TripleComponent::Literal(_) => None,
    }
}

/// Les variables que lit `e`. D'un `EXISTS { … }`, toutes celles de son motif : chacune peut
/// venir de la ligne.
pub(crate) fn lues(e: &Ex) -> HashSet<String> {
    let mut noms: HashSet<String> = e.noms_lus().into_iter().collect();
    for plan in sous_requetes(e) {
        noms.extend(citees(plan));
    }
    noms
}

/// Toutes les variables qu'`op` lie ou lit.
fn citees(op: &Lo) -> HashSet<String> {
    let mut noms: HashSet<String> = liees(op).into_iter().collect();
    noms.extend(op.expressions().into_iter().flat_map(lues));
    noms.extend(op.children().into_iter().flat_map(citees));
    noms
}

/// Les motifs des `EXISTS { … }` d'`e`.
fn sous_requetes(e: &Ex) -> Vec<&Lo> {
    match e {
        Ex::ExistsSubquery(plan) => vec![plan],
        _ => (e.sur_la_ligne().into_iter())
            .flat_map(sous_requetes)
            .collect(),
    }
}

/// Le motif d'un `EXISTS { … }` lit-il une variable de `dehors` là où il ne la lie pas ? Une
/// jointure ne suffit alors pas : le motif se joue pour chaque ligne, où elle prend sa valeur.
pub(crate) fn lit_dehors(motif: &Lo, dehors: &[String]) -> bool {
    let vient_du_dehors = |noms: HashSet<String>, connues: &HashSet<String>| {
        (noms.iter()).any(|nom| dehors.contains(nom) && !connues.contains(nom))
    };
    let ici = match motif {
        Lo::LeftJoin(jointure) => {
            let gauche = certaines(&jointure.left);
            let droite = certaines(&jointure.right);
            let condition = jointure.condition.as_ref().map(lues).unwrap_or_default();
            let connues = gauche.union(&droite).cloned().collect();
            vient_du_dehors(liees(&jointure.right).into_iter().collect(), &gauche)
                || vient_du_dehors(condition, &connues)
        }
        Lo::AntiJoin(jointure) => vient_du_dehors(
            liees(&jointure.right).into_iter().collect(),
            &certaines(&jointure.left),
        ),
        _ => {
            let lues = motif.expressions().into_iter().flat_map(lues).collect();
            let connues = (motif.children().into_iter())
                .flat_map(certaines)
                .collect::<HashSet<_>>();
            vient_du_dehors(lues, &connues)
        }
    };
    ici || (motif.children().into_iter()).any(|enfant| lit_dehors(enfant, dehors))
}

/// Donne à chaque variable d'`op` que porte `valeurs` sa valeur, partout où elle est écrite.
///
/// Une colonne qui la portait ne la porte plus : elle est dans la ligne d'où vient `valeurs`.
pub(crate) fn fixer(op: &mut Lo, valeurs: &HashMap<String, Value>) {
    let fixer_un = |composant: &mut TripleComponent| {
        if let Some(valeur) = variable(composant).and_then(|nom| valeurs.get(nom)) {
            *composant = TripleComponent::Literal(valeur.clone());
        }
    };
    let dedans = |op: &mut Lo| fixer(op, valeurs);
    let expression = |e: &mut Ex| fixer_une_expression(e, valeurs);
    match op {
        Lo::TripleScan(scan) => {
            [&mut scan.subject, &mut scan.predicate, &mut scan.object]
                .into_iter()
                .chain(&mut scan.graph)
                .for_each(fixer_un);
            scan.input.iter_mut().for_each(|e| dedans(e));
        }
        Lo::PathScan(scan) => {
            [&mut scan.subject, &mut scan.object]
                .into_iter()
                .chain(&mut scan.graph)
                .for_each(fixer_un);
            scan.input.iter_mut().for_each(|e| dedans(e));
        }
        Lo::Filter(filtre) => {
            expression(&mut filtre.predicate);
            dedans(&mut filtre.input);
        }
        Lo::Bind(bind) => {
            expression(&mut bind.expression);
            dedans(&mut bind.input);
            // Le calcul doit donner la valeur que la variable a déjà.
            if let Some(valeur) = valeurs.get(&bind.variable) {
                let memes = vec![
                    Ex::Variable(bind.variable.clone()),
                    Ex::Literal(valeur.clone()),
                ];
                *op = Lo::Filter(FilterOp {
                    predicate: Ex::FunctionCall {
                        name: "SAMETERM".to_string(),
                        args: memes,
                        distinct: false,
                    },
                    input: Box::new(std::mem::replace(op, Lo::Empty)),
                    pushdown_hint: None,
                });
            }
        }
        Lo::Project(projet) => {
            for colonne in &mut projet.projections {
                let nom = expression_to_string(&colonne.expression);
                colonne.alias.get_or_insert(nom);
                expression(&mut colonne.expression);
            }
            dedans(&mut projet.input);
        }
        Lo::Aggregate(agregat) => {
            (agregat.aggregates.iter_mut())
                .flat_map(|a| a.expression.iter_mut().chain(&mut a.expression2))
                .chain(&mut agregat.having)
                .for_each(expression);
            dedans(&mut agregat.input);
            // Une clé de groupe reste une colonne.
            for cle in &agregat.group_by {
                if let Ex::Variable(nom) = cle
                    && let Some(valeur) = valeurs.get(nom)
                {
                    let input = std::mem::replace(&mut agregat.input, Box::new(Lo::Empty));
                    *agregat.input = Lo::Bind(BindOp {
                        expression: Ex::Literal(valeur.clone()),
                        variable: nom.clone(),
                        input,
                    });
                }
            }
        }
        Lo::Join(jointure) => {
            dedans(&mut jointure.left);
            dedans(&mut jointure.right);
        }
        Lo::MultiWayJoin(jointure) => jointure.inputs.iter_mut().for_each(dedans),
        Lo::LeftJoin(jointure) => {
            dedans(&mut jointure.left);
            dedans(&mut jointure.right);
            jointure.condition.iter_mut().for_each(expression);
        }
        Lo::AntiJoin(jointure) => {
            dedans(&mut jointure.left);
            dedans(&mut jointure.right);
        }
        Lo::Union(union) => union.inputs.iter_mut().for_each(dedans),
        Lo::Sort(tri) => {
            tri.keys
                .iter_mut()
                .for_each(|cle| expression(&mut cle.expression));
            dedans(&mut tri.input);
        }
        Lo::Limit(limite) => dedans(&mut limite.input),
        Lo::Skip(saut) => dedans(&mut saut.input),
        Lo::Distinct(distinct) => dedans(&mut distinct.input),
        _ => {}
    }
}

fn fixer_une_expression(e: &mut Ex, valeurs: &HashMap<String, Value>) {
    match e {
        Ex::Variable(nom) => {
            if let Some(valeur) = valeurs.get(nom) {
                *e = Ex::Literal(valeur.clone());
            }
        }
        Ex::ExistsSubquery(plan) => fixer(plan, valeurs),
        _ => (e.sur_la_ligne_mut().into_iter()).for_each(|e| fixer_une_expression(e, valeurs)),
    }
}

/// Les conjoints d'`e` : `a && b && c` en a trois.
pub(crate) fn conjoints(e: &Ex) -> Vec<&Ex> {
    match e {
        Ex::Binary {
            left,
            op: super::plan::BinaryOp::And,
            right,
        } => {
            let mut tous = conjoints(left);
            tous.extend(conjoints(right));
            tous
        }
        _ => vec![e],
    }
}
