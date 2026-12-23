//! `OPTIONAL MATCH` corrélé : partir de la variable déjà liée (obrain#189).
//!
//! ## Le défaut mesuré
//!
//! `MATCH (f:Function {name: 'fn0_0'}) OPTIONAL MATCH (caller:Function)-[:CALLS]->(f)`
//! se planifiait `LeftJoin(gauche, droite)` où la droite est le motif planifié
//! SEUL : `NodeScan(caller:Function) → Expand(caller → f)`, soit toutes les
//! fonctions et toutes leurs arêtes `CALLS`, jointes après coup sur `f`. Coût du
//! graphe, pas du voisinage — mesuré 10 → 45 → 225 ms à 2 000, 8 000 et 32 000
//! fichiers pour un résultat constant de 5 lignes, quand le même motif sans
//! `OPTIONAL` coûte 0,1 ms (`examples/mesure_optional_lie.rs`).
//!
//! ## Ce que fait ce module
//!
//! Il réécrit le côté droit en sous-plan CORRÉLÉ : la variable liée arrive par
//! un `ParameterScan` (une ligne par ligne de gauche) et le motif s'étend depuis
//! elle. L'exécution est un `Apply` optionnel : une ligne de gauche sans
//! correspondance sort complétée de NULL, comme la jointure externe.
//!
//! Deux formes sont réécrites, toutes deux sur une colonne vertébrale
//! `Expand`/`Filter` posée sur un unique `NodeScan` :
//!
//! - **ancrée au départ** : la variable du `NodeScan` est liée à gauche. Le
//!   scan devient le `ParameterScan`, le reste du motif ne bouge pas ;
//! - **ancrée à l'arrivée** : seul le dernier nœud d'un chemin de sauts simples
//!   est lié. Le chemin est RETOURNÉ : on part de l'arrivée, chaque saut change
//!   de sens, et chaque filtre du motif se pose dès que ses variables sont liées.
//!
//! Toute autre variable de nœud déjà liée est RENOMMÉE dans le sous-plan puis
//! ramenée à la valeur de gauche par une égalité d'identifiants : c'est la clé
//! de jointure, vérifiée ligne à ligne au lieu d'être hachée.
//!
//! ## Quand il s'abstient
//!
//! Partir de la variable liée n'est pas toujours le petit côté. Deux cas
//! mesurés gardent la jointure par hachage :
//!
//! - le départ du motif porte sa propre ancre sélective (`(g {name: 'x'})…(p)`
//!   avec `p` lié) : la jointure part déjà de `g`, et retourner le chemin ferait
//!   parcourir tout le voisinage de `p` — 107 ms contre 0,09 ms à 32 000
//!   fichiers ;
//! - la gauche n'a pas d'ancre (`MATCH (n:L) OPTIONAL MATCH (n)-->(m)`) :
//!   rejouer le sous-plan coûte par LIGNE de gauche, quand la jointure balaie
//!   une fois puis sonde. À 96 000 lignes de gauche, 427 ms contre 322 ms
//!   (minima de cinq tours) ; sur une gauche plus large que le scan évité,
//!   l'écart grandit avec elle. Le planificateur ne prend donc le plan corrélé
//!   que si la gauche part d'un scan fixé par une égalité
//!   ([`gauche_ancree`]) : une gauche de taille inconnue garde le plan
//!   d'aujourd'hui.
//!
//! Toute forme non couverte rend un REFUS nommé et la jointure externe par
//! hachage reste en place : perdre l'accélération est permis, changer la
//! réponse ne l'est pas. `OBRAIN_DEBUG_OPTIONNEL=1` imprime le refus ;
//! `OBRAIN_OPTIONAL_CORRELE=0` coupe la réécriture.

use std::collections::HashSet;

use obrain_common::types::Value;

use crate::query::plan::{
    BinaryOp, ExpandDirection, ExpandOp, FilterOp, LogicalExpression, LogicalOperator,
    ParameterScanOp,
};

/// Le côté optionnel réécrit en sous-plan corrélé.
#[derive(Debug)]
pub(super) struct OptionnelCorrele {
    /// Sous-plan dont la feuille est un `ParameterScan` des variables importées.
    pub(super) sous_plan: LogicalOperator,
    /// Variables de gauche importées, dans l'ordre des colonnes du
    /// `ParameterScan` : l'ancre d'abord, puis les autres variables liées.
    pub(super) importees: Vec<String>,
    /// Noms frais donnés aux variables liées autres que l'ancre : colonnes de
    /// travail du sous-plan, à retirer de la sortie.
    pub(super) renommees: Vec<String>,
    /// Vrai si le chemin a été retourné : au moins un saut est alors parcouru
    /// dans le sens opposé à celui du motif écrit.
    pub(super) retourne: bool,
    /// Label du `NodeScan` que la réécriture remplace : avec lui, le
    /// planificateur connaît le nombre de lignes que la jointure par hachage
    /// aurait balayées.
    pub(super) label_du_scan: Option<String>,
}

/// Un étage de la colonne vertébrale du motif, au-dessus de son `NodeScan`.
enum Etage<'a> {
    Saut(&'a ExpandOp),
    Filtre(&'a FilterOp),
}

/// `hasLabel(variable, label)`, le filtre équivalent au label d'un scan.
fn a_le_label(variable: &str, label: &str) -> LogicalExpression {
    LogicalExpression::FunctionCall {
        name: "hasLabel".into(),
        args: vec![
            LogicalExpression::Variable(variable.to_string()),
            LogicalExpression::Literal(Value::from(label)),
        ],
        distinct: false,
    }
}

/// `id(fraiche) = id(liee)` : l'égalité d'identifiants qui tient lieu de clé de
/// jointure. Voir `reecrire_exists_correle` pour la raison de préférer `id(..)`
/// à l'égalité de variables.
fn meme_noeud(fraiche: &str, liee: &str) -> LogicalExpression {
    let id = |nom: &str| LogicalExpression::FunctionCall {
        name: "id".to_string(),
        args: vec![LogicalExpression::Variable(nom.to_string())],
        distinct: false,
    };
    LogicalExpression::Binary {
        left: Box::new(id(fraiche)),
        op: BinaryOp::Eq,
        right: Box::new(id(liee)),
    }
}

fn filtrer(predicate: LogicalExpression, input: LogicalOperator) -> LogicalOperator {
    LogicalOperator::Filter(FilterOp {
        predicate,
        input: Box::new(input),
        pushdown_hint: None,
    })
}

/// Nom frais d'une variable liée autre que l'ancre, consigné dans `renommees`.
///
/// Le nom ne doit être celui d'aucune variable de l'utilisateur : `pris` réunit les
/// colonnes de gauche, ce que le motif produit, les alias de chemin et leurs
/// colonnes cachées. Le premier suffixe libre est retenu, et réservé.
fn frais(nom: &str, renommees: &mut Vec<String>, pris: &mut HashSet<String>) -> String {
    let mut k = renommees.len() + 1;
    let candidat = loop {
        let c = format!("{nom}__opt{k}");
        if !pris.contains(&c) {
            break c;
        }
        k += 1;
    };
    pris.insert(candidat.clone());
    renommees.push(candidat.clone());
    candidat
}

/// Les conjoints d'un prédicat (`a AND b AND c` → `[a, b, c]`).
fn conjoints<'a>(predicat: &'a LogicalExpression, sortie: &mut Vec<&'a LogicalExpression>) {
    if let LogicalExpression::Binary {
        left,
        op: BinaryOp::And,
        right,
    } = predicat
    {
        conjoints(left, sortie);
        conjoints(right, sortie);
    } else {
        sortie.push(predicat);
    }
}

/// Une expression sans variable : littéral, paramètre, ou liste des deux.
fn constante(expression: &LogicalExpression) -> bool {
    match expression {
        LogicalExpression::Literal(_) | LogicalExpression::Parameter(_) => true,
        LogicalExpression::List(elements) => elements.iter().all(constante),
        _ => false,
    }
}

/// Le prédicat fixe-t-il `variable` par une égalité à une constante — sur une
/// de ses propriétés (`g.name = 'x'`, `g.name IN [..]`) ou sur son identifiant ?
/// C'est la forme dont la jointure par hachage sait partir (index de
/// propriété, seek d'identifiant). Un `STARTS WITH`, un `IS NOT NULL` ou une
/// comparaison n'en sont pas : ils laissent balayer tout le label.
fn ancre_selective(predicat: &LogicalExpression, variable: &str) -> bool {
    let de_la_variable = |e: &LogicalExpression| match e {
        LogicalExpression::Property { variable: v, .. } | LogicalExpression::Id(v) => v == variable,
        LogicalExpression::FunctionCall { name, args, .. } => {
            name.eq_ignore_ascii_case("id")
                && matches!(args.as_slice(), [LogicalExpression::Variable(v)] if v == variable)
        }
        _ => false,
    };
    let mut parties = Vec::new();
    conjoints(predicat, &mut parties);
    parties.into_iter().any(|partie| match partie {
        LogicalExpression::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        } => {
            (de_la_variable(left) && constante(right)) || (de_la_variable(right) && constante(left))
        }
        LogicalExpression::Binary {
            left,
            op: BinaryOp::In,
            right,
        } => de_la_variable(left) && constante(right),
        _ => false,
    })
}

/// La gauche part-elle d'un point d'ancrage : un scan fixé par une égalité
/// ([`ancre_selective`]), que le reste du plan ne fait qu'étendre ?
///
/// C'est la forme des requêtes applicatives (`MATCH (f {name: $x}) … OPTIONAL
/// MATCH …`) : peu de lignes à gauche, donc peu de rejeux. Tout ce qui ne la
/// montre pas — un label balayé en entier, un produit de scans, un `UNWIND`,
/// un opérateur non listé — rend `false` : la taille de la gauche est alors
/// inconnue, et la jointure par hachage reste le choix prudent.
pub(super) fn gauche_ancree(op: &LogicalOperator) -> bool {
    match op {
        LogicalOperator::Filter(f) => {
            // Les filtres empilés sur un même scan se lisent ensemble.
            let mut predicats = vec![&f.predicate];
            let mut dessous = f.input.as_ref();
            while let LogicalOperator::Filter(g) = dessous {
                predicats.push(&g.predicate);
                dessous = g.input.as_ref();
            }
            match dessous {
                LogicalOperator::NodeScan(scan) if scan.input.is_none() => {
                    predicats.iter().any(|p| ancre_selective(p, &scan.variable))
                }
                autre => gauche_ancree(autre),
            }
        }
        LogicalOperator::Expand(e) => gauche_ancree(&e.input),
        // Le côté optionnel n'ajoute ni ne retire de ligne de gauche.
        LogicalOperator::LeftJoin(j) => gauche_ancree(&j.left),
        LogicalOperator::Apply(a) => gauche_ancree(&a.input),
        LogicalOperator::Join(j) => gauche_ancree(&j.left) && gauche_ancree(&j.right),
        LogicalOperator::Project(p) => gauche_ancree(&p.input),
        LogicalOperator::Sort(s) => gauche_ancree(&s.input),
        LogicalOperator::Distinct(d) => gauche_ancree(&d.input),
        LogicalOperator::Limit(l) => gauche_ancree(&l.input),
        LogicalOperator::Skip(k) => gauche_ancree(&k.input),
        // Un agrégat sans clé de groupe rend une ligne.
        LogicalOperator::Aggregate(a) => a.group_by.is_empty() || gauche_ancree(&a.input),
        LogicalOperator::ParameterScan(_) => true,
        _ => false,
    }
}

fn sens_inverse(direction: ExpandDirection) -> ExpandDirection {
    match direction {
        ExpandDirection::Outgoing => ExpandDirection::Incoming,
        ExpandDirection::Incoming => ExpandDirection::Outgoing,
        ExpandDirection::Both => ExpandDirection::Both,
    }
}

impl super::Planner {
    /// Réécrit le côté droit d'une jointure externe en sous-plan corrélé sur
    /// les variables de nœud déjà liées à gauche.
    ///
    /// `colonnes_gauche` : colonnes produites par le côté gauche ;
    /// `scalaires` : celles qui ne portent pas un identifiant (alias de `WITH`,
    /// agrégats). `Err` porte la raison du refus.
    pub(super) fn reancrer_optionnel(
        droite: &LogicalOperator,
        colonnes_gauche: &[String],
        scalaires: &HashSet<String>,
    ) -> std::result::Result<OptionnelCorrele, &'static str> {
        // ── Passe 1 : descendre la colonne vertébrale, du sommet vers le scan.
        let mut pile: Vec<Etage<'_>> = Vec::new();
        let mut courant = droite;
        let scan = loop {
            match courant {
                LogicalOperator::Expand(e) => {
                    pile.push(Etage::Saut(e));
                    courant = &e.input;
                }
                LogicalOperator::Filter(f) => {
                    pile.push(Etage::Filtre(f));
                    courant = &f.input;
                }
                LogicalOperator::NodeScan(scan) => break scan,
                _ => return Err("côté optionnel hors colonne Expand/Filter/NodeScan"),
            }
        };
        if scan.input.is_some() {
            return Err("scan de départ avec entrée propre");
        }
        if scan.pushdown_hint.is_some() {
            return Err("scan de départ borné par un hint");
        }

        // ── Passe 2 : ce que le motif produit, de bas en haut.
        let gauche: HashSet<&str> = colonnes_gauche.iter().map(String::as_str).collect();
        let depart = scan.variable.clone();
        let mut noeuds: Vec<String> = vec![depart.clone()];
        let mut produites: HashSet<String> = HashSet::from([depart.clone()]);
        let mut sauts: Vec<&ExpandOp> = Vec::new();
        for etage in pile.iter().rev() {
            match *etage {
                Etage::Saut(e) => {
                    if !noeuds.contains(&e.from_variable) {
                        return Err("saut qui ne part pas d'un nœud du motif");
                    }
                    if !produites.insert(e.to_variable.clone()) {
                        return Err("nœud répété dans le motif");
                    }
                    if let Some(arete) = &e.edge_variable {
                        if gauche.contains(arete.as_str()) {
                            return Err("arête déjà liée à gauche");
                        }
                        if !produites.insert(arete.clone()) {
                            return Err("arête répétée dans le motif");
                        }
                    }
                    if e.path_alias
                        .as_ref()
                        .is_some_and(|alias| gauche.contains(alias.as_str()))
                    {
                        return Err("chemin déjà lié à gauche");
                    }
                    noeuds.push(e.to_variable.clone());
                    sauts.push(e);
                }
                Etage::Filtre(f) => {
                    // Un filtre ne lit que ce que le motif a déjà produit. Une
                    // sous-requête ou une compréhension pose un témoin
                    // impossible (`collect_expression_variables`) : refus.
                    let mut lues = HashSet::new();
                    Self::collect_expression_variables(&f.predicate, &mut lues);
                    if lues.iter().any(|v| !produites.contains(v)) {
                        return Err("filtre à sous-requête ou à variable étrangère au motif");
                    }
                }
            }
        }

        // ── Les variables de nœud déjà liées à gauche.
        let liees: Vec<String> = noeuds
            .iter()
            .filter(|v| gauche.contains(v.as_str()))
            .cloned()
            .collect();
        if liees.is_empty() {
            return Err("aucune variable de nœud liée à gauche");
        }
        if liees.iter().any(|v| scalaires.contains(v)) {
            return Err("variable liée portée par une colonne scalaire");
        }
        let arrivee = noeuds.last().cloned().unwrap_or_else(|| depart.clone());
        let ancree_au_depart = liees.contains(&depart);
        if !ancree_au_depart && !liees.contains(&arrivee) {
            return Err("variable liée au milieu du motif seulement");
        }

        let mut renommees: Vec<String> = Vec::new();
        // Noms réservés : tout ce qu'un nom frais ne doit pas recouvrir.
        let mut pris: HashSet<String> = gauche.iter().map(|v| (*v).to_owned()).collect();
        pris.extend(produites.iter().cloned());
        for e in &sauts {
            if let Some(alias) = &e.path_alias {
                for prefixe in ["", "_path_length_", "_path_nodes_", "_path_edges_"] {
                    pris.insert(format!("{prefixe}{alias}"));
                }
            }
        }

        if ancree_au_depart {
            // ── Ancrée au départ : le scan devient le ParameterScan.
            let mut importees = vec![depart.clone()];
            importees.extend(liees.iter().filter(|v| **v != depart).cloned());
            let mut plan = LogicalOperator::ParameterScan(ParameterScanOp {
                columns: importees.clone(),
            });
            if let Some(label) = &scan.label {
                plan = filtrer(a_le_label(&depart, label), plan);
            }
            for etage in pile.iter().rev() {
                match *etage {
                    Etage::Saut(e) => {
                        let lie = liees.contains(&e.to_variable);
                        let cible = if lie {
                            frais(&e.to_variable, &mut renommees, &mut pris)
                        } else {
                            e.to_variable.clone()
                        };
                        plan = LogicalOperator::Expand(ExpandOp {
                            from_variable: e.from_variable.clone(),
                            to_variable: cible.clone(),
                            edge_variable: e.edge_variable.clone(),
                            direction: e.direction,
                            edge_types: e.edge_types.clone(),
                            min_hops: e.min_hops,
                            max_hops: e.max_hops,
                            input: Box::new(plan),
                            path_alias: e.path_alias.clone(),
                            path_mode: e.path_mode,
                        });
                        if lie {
                            plan = filtrer(meme_noeud(&cible, &e.to_variable), plan);
                        }
                    }
                    Etage::Filtre(f) => {
                        plan = filtrer(f.predicate.clone(), plan);
                    }
                }
            }
            return Ok(OptionnelCorrele {
                sous_plan: plan,
                importees,
                renommees,
                retourne: false,
                label_du_scan: scan.label.clone(),
            });
        }

        // ── Ancrée à l'arrivée : le chemin est retourné. Il doit être un
        // CHEMIN (chaque saut repart de l'arrivée du précédent) de sauts
        // simples : une longueur variable ou un chemin nommé ordonne ses
        // arêtes depuis le départ, ce que le retournement inverserait.
        let mut precedent = &depart;
        for e in &sauts {
            if &e.from_variable != precedent {
                return Err("motif en arbre : le retournement demande un chemin");
            }
            if e.min_hops != 1 || e.max_hops != Some(1) || e.path_alias.is_some() {
                return Err("saut de longueur variable ou chemin nommé à retourner");
            }
            precedent = &e.to_variable;
        }
        // Le départ a sa propre ancre sélective : la jointure par hachage part
        // déjà de lui. Retourner le chemin ferait parcourir tout le voisinage de
        // l'arrivée pour ne filtrer le départ qu'à la fin.
        let filtres: Vec<&FilterOp> = pile
            .iter()
            .rev()
            .filter_map(|etage| match *etage {
                Etage::Filtre(f) => Some(f),
                Etage::Saut(_) => None,
            })
            .collect();
        if filtres
            .iter()
            .any(|f| ancre_selective(&f.predicate, &depart))
        {
            return Err("départ du motif fixé par une égalité : la jointure part déjà de lui");
        }
        let mut importees = vec![arrivee.clone()];
        importees.extend(liees.iter().filter(|v| **v != arrivee).cloned());
        let mut plan = LogicalOperator::ParameterScan(ParameterScanOp {
            columns: importees.clone(),
        });
        // Chaque filtre du motif se pose dès que toutes ses variables sont
        // liées, dans l'ordre d'origine : un nœud intermédiaire écarté n'est pas
        // étendu plus loin.
        let mut disponibles: HashSet<String> = importees.iter().cloned().collect();
        let mut poses = vec![false; filtres.len()];
        let mut poser_les_filtres_lies =
            |plan: LogicalOperator, disponibles: &HashSet<String>| -> LogicalOperator {
                let mut plan = plan;
                for (rang, f) in filtres.iter().enumerate() {
                    if poses[rang] {
                        continue;
                    }
                    let mut lues = HashSet::new();
                    Self::collect_expression_variables(&f.predicate, &mut lues);
                    if lues.iter().all(|v| disponibles.contains(v)) {
                        plan = filtrer(f.predicate.clone(), plan);
                        poses[rang] = true;
                    }
                }
                plan
            };
        plan = poser_les_filtres_lies(plan, &disponibles);
        for e in sauts.iter().rev() {
            // Motif écrit : `from → to`. Retourné : on part de `to`, lié ou
            // déjà atteint, et on rejoint `from` par le sens opposé.
            let lie = liees.contains(&e.from_variable);
            let cible = if lie {
                frais(&e.from_variable, &mut renommees, &mut pris)
            } else {
                e.from_variable.clone()
            };
            plan = LogicalOperator::Expand(ExpandOp {
                from_variable: e.to_variable.clone(),
                to_variable: cible.clone(),
                edge_variable: e.edge_variable.clone(),
                direction: sens_inverse(e.direction),
                edge_types: e.edge_types.clone(),
                min_hops: 1,
                max_hops: Some(1),
                input: Box::new(plan),
                path_alias: None,
                path_mode: e.path_mode,
            });
            if lie {
                plan = filtrer(meme_noeud(&cible, &e.from_variable), plan);
            }
            disponibles.insert(e.from_variable.clone());
            if let Some(arete) = &e.edge_variable {
                disponibles.insert(arete.clone());
            }
            if e.from_variable == depart
                && let Some(label) = &scan.label
            {
                plan = filtrer(a_le_label(&depart, label), plan);
            }
            plan = poser_les_filtres_lies(plan, &disponibles);
        }
        Ok(OptionnelCorrele {
            sous_plan: plan,
            importees,
            renommees,
            retourne: true,
            label_du_scan: scan.label.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::plan::{NodeScanOp, PathMode};
    use crate::query::planner::lpg::Planner;

    fn scan(variable: &str, label: Option<&str>) -> LogicalOperator {
        LogicalOperator::NodeScan(NodeScanOp {
            variable: variable.into(),
            label: label.map(Into::into),
            input: None,
            pushdown_hint: None,
        })
    }

    fn saut(
        de: &str,
        vers: &str,
        arete: Option<&str>,
        direction: ExpandDirection,
        input: LogicalOperator,
    ) -> LogicalOperator {
        LogicalOperator::Expand(ExpandOp {
            from_variable: de.into(),
            to_variable: vers.into(),
            edge_variable: arete.map(Into::into),
            direction,
            edge_types: vec!["T".into()],
            min_hops: 1,
            max_hops: Some(1),
            input: Box::new(input),
            path_alias: None,
            path_mode: PathMode::Walk,
        })
    }

    fn filtre(variable: &str, input: LogicalOperator) -> LogicalOperator {
        filtrer(
            LogicalExpression::Property {
                variable: variable.into(),
                property: "p".into(),
            },
            input,
        )
    }

    /// Forme lisible d'un sous-plan, du sommet vers la feuille.
    fn forme(op: &LogicalOperator) -> String {
        match op {
            LogicalOperator::ParameterScan(p) => format!("Param[{}]", p.columns.join(",")),
            LogicalOperator::Expand(e) => {
                let fleche = match e.direction {
                    ExpandDirection::Outgoing => "->",
                    ExpandDirection::Incoming => "<-",
                    ExpandDirection::Both => "--",
                };
                format!(
                    "{}{fleche}{} > {}",
                    e.from_variable,
                    e.to_variable,
                    forme(&e.input)
                )
            }
            LogicalOperator::Filter(f) => {
                let mut lues = HashSet::new();
                Planner::collect_expression_variables(&f.predicate, &mut lues);
                let mut lues: Vec<_> = lues.into_iter().collect();
                lues.sort();
                let nom = match &f.predicate {
                    LogicalExpression::FunctionCall { name, .. } => name.as_str(),
                    LogicalExpression::Binary { .. } => "meme",
                    _ => "F",
                };
                format!("{nom}({}) > {}", lues.join(","), forme(&f.input))
            }
            autre => format!("{autre:?}"),
        }
    }

    fn reancrer(
        droite: &LogicalOperator,
        gauche: &[&str],
    ) -> std::result::Result<OptionnelCorrele, &'static str> {
        let colonnes: Vec<String> = gauche.iter().map(|c| (*c).to_string()).collect();
        Planner::reancrer_optionnel(droite, &colonnes, &HashSet::new())
    }

    #[test]
    fn ancree_au_depart_le_scan_devient_le_parametre() {
        // OPTIONAL MATCH (f)<-[:T]-(c:L) avec f lié : NodeScan(f) → Expand(f<-c) → hasLabel.
        let droite = filtre(
            "c",
            saut(
                "f",
                "c",
                Some("r"),
                ExpandDirection::Incoming,
                scan("f", None),
            ),
        );
        let c = reancrer(&droite, &["f", "autre"]).unwrap();
        assert_eq!(forme(&c.sous_plan), "F(c) > f<-c > Param[f]");
        assert_eq!(c.importees, vec!["f"]);
        assert_eq!(c.renommees, Vec::<String>::new());
        assert!(!c.retourne);
    }

    #[test]
    fn ancree_au_depart_le_label_du_scan_devient_un_filtre() {
        let droite = saut(
            "f",
            "c",
            None,
            ExpandDirection::Outgoing,
            scan("f", Some("L")),
        );
        let c = reancrer(&droite, &["f"]).unwrap();
        assert_eq!(forme(&c.sous_plan), "f->c > hasLabel(f) > Param[f]");
    }

    #[test]
    fn ancree_a_l_arrivee_le_saut_est_retourne() {
        // OPTIONAL MATCH (c:L)-[:T]->(f) avec f lié : NodeScan(c:L) → Expand(c->f).
        let droite = saut(
            "c",
            "f",
            Some("r"),
            ExpandDirection::Outgoing,
            scan("c", Some("L")),
        );
        let c = reancrer(&droite, &["f"]).unwrap();
        assert_eq!(forme(&c.sous_plan), "hasLabel(c) > f<-c > Param[f]");
        assert_eq!(c.importees, vec!["f"]);
        assert!(c.retourne);
        let LogicalOperator::Filter(haut) = &c.sous_plan else {
            panic!("filtre de label attendu au sommet");
        };
        let LogicalOperator::Expand(e) = haut.input.as_ref() else {
            panic!("saut attendu sous le filtre");
        };
        assert_eq!(
            e.edge_variable.as_deref(),
            Some("r"),
            "l'arête garde son nom"
        );
        assert_eq!(e.edge_types, vec!["T".to_string()]);
    }

    #[test]
    fn chemin_de_deux_sauts_retourne_avec_ses_filtres_au_dessus() {
        // (a)-[:T]->(b)<-[:T]-(c), filtres sur a puis sur b, c lié.
        let droite = saut(
            "b",
            "c",
            None,
            ExpandDirection::Incoming,
            filtre(
                "b",
                saut(
                    "a",
                    "b",
                    None,
                    ExpandDirection::Outgoing,
                    filtre("a", scan("a", None)),
                ),
            ),
        );
        let c = reancrer(&droite, &["c"]).unwrap();
        // Le filtre sur `b` se pose dès que `b` est lié, avant le second saut.
        assert_eq!(forme(&c.sous_plan), "F(a) > b<-a > F(b) > c->b > Param[c]");
    }

    #[test]
    fn un_depart_fixe_par_une_egalite_n_est_pas_retourne() {
        let egal = |gauche: LogicalExpression, op: BinaryOp, droite: LogicalExpression| {
            LogicalExpression::Binary {
                left: Box::new(gauche),
                op,
                right: Box::new(droite),
            }
        };
        let prop = |variable: &str| LogicalExpression::Property {
            variable: variable.into(),
            property: "name".into(),
        };
        let un = || LogicalExpression::Literal(Value::Int64(1));
        let motif = |predicat: LogicalExpression| {
            saut(
                "g",
                "p",
                None,
                ExpandDirection::Incoming,
                filtrer(predicat, scan("g", Some("L"))),
            )
        };
        let refus = "départ du motif fixé par une égalité : la jointure part déjà de lui";
        // `g.name = 1`, `1 = g.name`, `g.name IN [1]`, `id(g) = 1`, et l'égalité
        // au milieu d'une conjonction : la jointure sait partir de `g`.
        for predicat in [
            egal(prop("g"), BinaryOp::Eq, un()),
            egal(un(), BinaryOp::Eq, prop("g")),
            egal(prop("g"), BinaryOp::In, LogicalExpression::List(vec![un()])),
            egal(
                LogicalExpression::FunctionCall {
                    name: "id".into(),
                    args: vec![LogicalExpression::Variable("g".into())],
                    distinct: false,
                },
                BinaryOp::Eq,
                LogicalExpression::Parameter("x".into()),
            ),
            egal(
                egal(prop("g"), BinaryOp::Gt, un()),
                BinaryOp::And,
                egal(LogicalExpression::Id("g".into()), BinaryOp::Eq, un()),
            ),
        ] {
            assert_eq!(reancrer(&motif(predicat), &["p"]).unwrap_err(), refus);
        }
        // Un filtre qui laisse balayer le label, ou une égalité entre deux
        // variables, ne fixe rien : le chemin est retourné.
        for predicat in [
            egal(prop("g"), BinaryOp::StartsWith, un()),
            egal(prop("g"), BinaryOp::Gt, un()),
            egal(prop("g"), BinaryOp::Eq, prop("g")),
            egal(prop("g"), BinaryOp::In, prop("g")),
            prop("g"),
        ] {
            let c = reancrer(&motif(predicat), &["p"]).unwrap();
            assert!(c.retourne);
            assert_eq!(c.label_du_scan.as_deref(), Some("L"));
        }
        // Ancré au départ, le motif n'a rien à retourner : l'égalité sur un autre
        // nœud reste un filtre du sous-plan.
        let depuis_g = filtrer(
            egal(prop("p"), BinaryOp::Eq, un()),
            saut("g", "p", None, ExpandDirection::Incoming, scan("g", None)),
        );
        assert!(reancrer(&depuis_g, &["g"]).is_ok());
    }

    #[test]
    fn deux_extremites_liees_l_autre_est_renommee_et_verifiee() {
        let droite = saut("a", "b", None, ExpandDirection::Outgoing, scan("a", None));
        let c = reancrer(&droite, &["a", "b"]).unwrap();
        assert_eq!(
            forme(&c.sous_plan),
            "meme(b,b__opt1) > a->b__opt1 > Param[a,b]"
        );
        assert_eq!(c.importees, vec!["a", "b"]);
        assert_eq!(c.renommees, vec!["b__opt1"]);
    }

    #[test]
    fn retournement_avec_un_noeud_intermediaire_lie() {
        // (a)-[:T]->(m)-[:T]->(z), m et z liés, a libre : ancre z, m vérifié.
        let droite = saut(
            "m",
            "z",
            None,
            ExpandDirection::Outgoing,
            saut("a", "m", None, ExpandDirection::Outgoing, scan("a", None)),
        );
        let c = reancrer(&droite, &["m", "z"]).unwrap();
        assert_eq!(
            forme(&c.sous_plan),
            "m<-a > meme(m,m__opt1) > z<-m__opt1 > Param[z,m]"
        );
        assert_eq!(c.renommees, vec!["m__opt1"]);
    }

    #[test]
    fn les_formes_non_couvertes_sont_refusees_avec_leur_raison() {
        let simple = saut(
            "a",
            "b",
            Some("r"),
            ExpandDirection::Outgoing,
            scan("a", None),
        );
        assert_eq!(
            reancrer(&simple, &["x"]).unwrap_err(),
            "aucune variable de nœud liée à gauche"
        );
        assert_eq!(
            reancrer(&simple, &["a", "r"]).unwrap_err(),
            "arête déjà liée à gauche"
        );
        let scalaires = HashSet::from(["a".to_string()]);
        assert_eq!(
            Planner::reancrer_optionnel(&simple, &["a".to_string()], &scalaires).unwrap_err(),
            "variable liée portée par une colonne scalaire"
        );
        let milieu = saut("m", "z", None, ExpandDirection::Outgoing, simple_vers_m());
        assert_eq!(
            reancrer(&milieu, &["m"]).unwrap_err(),
            "variable liée au milieu du motif seulement"
        );
        // Longueur variable à retourner : refusée ; ancrée au départ : gardée.
        let mut variable = saut("a", "b", None, ExpandDirection::Outgoing, scan("a", None));
        if let LogicalOperator::Expand(e) = &mut variable {
            e.max_hops = Some(3);
        }
        assert_eq!(
            reancrer(&variable, &["b"]).unwrap_err(),
            "saut de longueur variable ou chemin nommé à retourner"
        );
        assert!(reancrer(&variable, &["a"]).is_ok());
        // Arbre : (a)->(b), (a)->(c), c lié.
        let arbre = saut(
            "a",
            "c",
            None,
            ExpandDirection::Outgoing,
            saut("a", "b", None, ExpandDirection::Outgoing, scan("a", None)),
        );
        assert_eq!(
            reancrer(&arbre, &["c"]).unwrap_err(),
            "motif en arbre : le retournement demande un chemin"
        );
        // Nœud répété, saut orphelin, scan chaîné, filtre étranger, autre opérateur.
        let boucle = saut("b", "a", None, ExpandDirection::Outgoing, simple.clone());
        assert_eq!(
            reancrer(&boucle, &["a"]).unwrap_err(),
            "nœud répété dans le motif"
        );
        let orphelin = saut("q", "b", None, ExpandDirection::Outgoing, scan("a", None));
        assert_eq!(
            reancrer(&orphelin, &["a"]).unwrap_err(),
            "saut qui ne part pas d'un nœud du motif"
        );
        let chaine = LogicalOperator::NodeScan(NodeScanOp {
            variable: "a".into(),
            label: None,
            input: Some(Box::new(scan("z", None))),
            pushdown_hint: None,
        });
        assert_eq!(
            reancrer(&chaine, &["a"]).unwrap_err(),
            "scan de départ avec entrée propre"
        );
        assert_eq!(
            reancrer(&filtre("ailleurs", scan("a", None)), &["a"]).unwrap_err(),
            "filtre à sous-requête ou à variable étrangère au motif"
        );
        assert_eq!(
            reancrer(&LogicalOperator::Empty, &["a"]).unwrap_err(),
            "côté optionnel hors colonne Expand/Filter/NodeScan"
        );
        // Scan borné par un hint, arête répétée, chemin nommé déjà lié.
        let borne = LogicalOperator::NodeScan(NodeScanOp {
            variable: "a".into(),
            label: None,
            input: None,
            pushdown_hint: Some(crate::query::plan::PushdownHint::LabelFirst),
        });
        assert_eq!(
            reancrer(&borne, &["a"]).unwrap_err(),
            "scan de départ borné par un hint"
        );
        let meme_arete = saut(
            "b",
            "c",
            Some("r"),
            ExpandDirection::Outgoing,
            simple.clone(),
        );
        assert_eq!(
            reancrer(&meme_arete, &["a"]).unwrap_err(),
            "arête répétée dans le motif"
        );
        let mut nomme = simple.clone();
        if let LogicalOperator::Expand(e) = &mut nomme {
            e.path_alias = Some("p".into());
        }
        assert_eq!(
            reancrer(&nomme, &["a", "p"]).unwrap_err(),
            "chemin déjà lié à gauche"
        );
        // Un chemin nommé NEUF, ancré au départ, est gardé tel quel.
        let c = reancrer(&nomme, &["a"]).unwrap();
        let LogicalOperator::Expand(e) = &c.sous_plan else {
            panic!("saut attendu au sommet");
        };
        assert_eq!(e.path_alias.as_deref(), Some("p"));
    }

    fn simple_vers_m() -> LogicalOperator {
        saut("a", "m", None, ExpandDirection::Outgoing, scan("a", None))
    }

    #[test]
    fn une_gauche_est_ancree_si_elle_part_d_un_scan_fixe_par_une_egalite() {
        let egalite = |variable: &str| LogicalExpression::Binary {
            left: Box::new(LogicalExpression::Property {
                variable: variable.into(),
                property: "name".into(),
            }),
            op: BinaryOp::Eq,
            right: Box::new(LogicalExpression::Parameter("x".into())),
        };
        let ancre = |variable: &str| filtrer(egalite(variable), scan(variable, Some("L")));

        // `MATCH (f:L {name: $x})`, seul ou étendu, filtré, sous d'autres filtres.
        assert!(gauche_ancree(&ancre("f")));
        assert!(gauche_ancree(&filtre("f", ancre("f"))));
        let etendue = filtre(
            "g",
            saut("f", "g", None, ExpandDirection::Outgoing, ancre("f")),
        );
        assert!(gauche_ancree(&etendue));
        // Un label balayé en entier, filtré sans égalité ou étendu : non.
        assert!(!gauche_ancree(&scan("f", Some("L"))));
        assert!(!gauche_ancree(&filtre("f", scan("f", Some("L")))));
        assert!(!gauche_ancree(&saut(
            "f",
            "g",
            None,
            ExpandDirection::Outgoing,
            scan("f", Some("L"))
        )));
        // L'égalité porte sur une autre variable que celle du scan : non.
        assert!(!gauche_ancree(&filtrer(
            egalite("ailleurs"),
            scan("f", None)
        )));
        // Un scan chaîné sur une entrée (produit) n'est pas une ancre.
        let produit = LogicalOperator::NodeScan(NodeScanOp {
            variable: "c".into(),
            label: None,
            input: Some(Box::new(ancre("f"))),
            pushdown_hint: None,
        });
        assert!(!gauche_ancree(&produit));
        assert!(!gauche_ancree(&filtrer(egalite("c"), produit)));

        // Les opérateurs qui laissent passer la gauche la laissent ancrée.
        use crate::query::plan::{
            AggregateOp, ApplyOp, DistinctOp, JoinOp, JoinType, LeftJoinOp, LimitOp, ProjectOp,
            SkipOp, SortOp,
        };
        let boite = |op: LogicalOperator| Box::new(op);
        let passe = |input: LogicalOperator| -> Vec<LogicalOperator> {
            vec![
                LogicalOperator::LeftJoin(LeftJoinOp {
                    left: boite(input.clone()),
                    right: boite(scan("z", None)),
                    condition: None,
                }),
                LogicalOperator::Apply(ApplyOp {
                    input: boite(input.clone()),
                    subplan: boite(scan("z", None)),
                    shared_variables: Vec::new(),
                    optional: true,
                }),
                LogicalOperator::Project(ProjectOp {
                    projections: Vec::new(),
                    input: boite(input.clone()),
                    pass_through_input: true,
                }),
                LogicalOperator::Sort(SortOp {
                    keys: Vec::new(),
                    input: boite(input.clone()),
                }),
                LogicalOperator::Distinct(DistinctOp {
                    input: boite(input.clone()),
                    columns: None,
                }),
                LogicalOperator::Limit(LimitOp {
                    count: 10.into(),
                    input: boite(input.clone()),
                }),
                LogicalOperator::Skip(SkipOp {
                    count: 10.into(),
                    input: boite(input),
                }),
            ]
        };
        for op in passe(ancre("f")) {
            assert!(gauche_ancree(&op), "{op:?}");
        }
        for op in passe(scan("f", Some("L"))) {
            assert!(!gauche_ancree(&op), "{op:?}");
        }
        // Jointure : les deux côtés doivent être ancrés.
        let jointure = |gauche: LogicalOperator, droite: LogicalOperator| {
            LogicalOperator::Join(JoinOp {
                left: boite(gauche),
                right: boite(droite),
                join_type: JoinType::Inner,
                conditions: Vec::new(),
            })
        };
        assert!(gauche_ancree(&jointure(ancre("f"), ancre("g"))));
        assert!(!gauche_ancree(&jointure(ancre("f"), scan("g", None))));
        // Un agrégat sans clé de groupe rend une ligne ; groupé, il suit son entrée.
        let agregat = |cles: Vec<LogicalExpression>, input: LogicalOperator| {
            LogicalOperator::Aggregate(AggregateOp {
                group_by: cles,
                aggregates: Vec::new(),
                input: boite(input),
                having: None,
                semantics: obrain_core::execution::operators::AggregateSemantics::OpenCypher,
            })
        };
        let cle = || vec![LogicalExpression::Variable("f".into())];
        assert!(gauche_ancree(&agregat(Vec::new(), scan("f", Some("L")))));
        assert!(!gauche_ancree(&agregat(cle(), scan("f", Some("L")))));
        assert!(gauche_ancree(&agregat(cle(), ancre("f"))));
        // Le reste (ligne vide, UNWIND, …) n'affirme rien.
        assert!(gauche_ancree(&LogicalOperator::ParameterScan(
            ParameterScanOp {
                columns: vec!["f".into()],
            }
        )));
        assert!(!gauche_ancree(&LogicalOperator::Empty));
    }

    #[test]
    fn les_deux_sens_et_le_sens_libre_s_inversent() {
        assert_eq!(
            sens_inverse(ExpandDirection::Outgoing),
            ExpandDirection::Incoming
        );
        assert_eq!(
            sens_inverse(ExpandDirection::Incoming),
            ExpandDirection::Outgoing
        );
        assert_eq!(sens_inverse(ExpandDirection::Both), ExpandDirection::Both);
    }
    /// Revue #508 : un nom « frais » ne doit entrer en collision avec aucun nom
    /// du motif ni de la gauche. Les attendus ci-dessous sont écrits à la main ;
    /// `b__opt1` appartient à l'utilisateur, le nom frais de `b` est donc `__opt2`.
    #[test]
    fn un_noeud_du_motif_nomme_comme_un_nom_frais_n_est_pas_ecrase() {
        // MATCH (a)-[:T]->(b) OPTIONAL MATCH (a)-[:T]->(b)-[:T]->(b__opt1)
        let droite = saut(
            "b",
            "b__opt1",
            None,
            ExpandDirection::Outgoing,
            saut("a", "b", None, ExpandDirection::Outgoing, scan("a", None)),
        );
        let c = reancrer(&droite, &["a", "b"]).unwrap();
        assert_eq!(
            forme(&c.sous_plan),
            "b->b__opt1 > meme(b,b__opt2) > a->b__opt2 > Param[a,b]"
        );
        assert_eq!(c.renommees, vec!["b__opt2"]);
        assert!(!c.renommees.contains(&"b__opt1".to_string()));
    }

    #[test]
    fn une_arete_nommee_comme_un_nom_frais_n_est_pas_ecrasee() {
        let droite = saut(
            "a",
            "b",
            Some("b__opt1"),
            ExpandDirection::Outgoing,
            scan("a", None),
        );
        let c = reancrer(&droite, &["a", "b"]).unwrap();
        assert_eq!(c.renommees, vec!["b__opt2"]);
    }

    #[test]
    fn un_alias_de_chemin_nomme_comme_un_nom_frais_n_est_pas_ecrase() {
        let mut droite = saut("a", "b", None, ExpandDirection::Outgoing, scan("a", None));
        if let LogicalOperator::Expand(e) = &mut droite {
            e.path_alias = Some("b__opt1".into());
        }
        let c = reancrer(&droite, &["a", "b"]).unwrap();
        assert_eq!(c.renommees, vec!["b__opt2"]);
    }

    #[test]
    fn une_colonne_de_gauche_nommee_comme_un_nom_frais_n_est_pas_ecrasee() {
        let droite = saut("a", "b", None, ExpandDirection::Outgoing, scan("a", None));
        let c = reancrer(&droite, &["a", "b", "b__opt1"]).unwrap();
        assert_eq!(c.renommees, vec!["b__opt2"]);
    }

    #[test]
    fn le_retournement_reserve_aussi_ses_noms_frais() {
        // (m__opt1)-[:T]->(m)-[:T]->(z), m et z liés : `m__opt1` est le départ libre.
        let droite = saut(
            "m",
            "z",
            None,
            ExpandDirection::Outgoing,
            saut(
                "m__opt1",
                "m",
                None,
                ExpandDirection::Outgoing,
                scan("m__opt1", None),
            ),
        );
        let c = reancrer(&droite, &["m", "z"]).unwrap();
        assert_eq!(c.renommees, vec!["m__opt2"]);
    }
}
