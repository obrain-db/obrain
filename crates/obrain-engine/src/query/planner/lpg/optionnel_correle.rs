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
//! correspondance sort complétée de NULL, comme la jointure externe. Les
//! sous-requêtes d'un `WHERE` et les motifs que [`super::ancrage`] fait partir
//! d'un autre nœud passent par la même réécriture, `reancrer`.
//!
//! Le motif est une colonne vertébrale `Expand`/`Filter` posée sur un unique
//! `NodeScan`. Il part d'un nœud que la gauche lie :
//!
//! - **le départ écrit** : le scan devient le `ParameterScan`, le reste du motif
//!   ne bouge pas ;
//! - **un autre nœud** : les sauts qui mènent de lui au départ écrit sont
//!   RETOURNÉS, les autres gardent leur sens, et chaque filtre du motif se pose
//!   dès que ses variables sont liées. Un chemin nommé et une liste de relations
//!   se lisent depuis le départ : leur saut ne se retourne pas.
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
//! - le motif, joué seul, part d'un nœud que la requête désigne et lit moins
//!   (`(g {name: 'x'})…(p)` avec `p` lié) : partir de `p` ferait parcourir tout
//!   son voisinage — 107 ms contre 0,09 ms à 32 000 fichiers. L'inverse arrive
//!   aussi, quand c'est `g` qui a le grand voisinage : [`super::ancrage`]
//!   compare ce que lit chaque départ ;
//! - la gauche n'a pas d'ancre (`MATCH (n:L) OPTIONAL MATCH (n)-->(m)`) :
//!   rejouer le sous-plan coûte par LIGNE de gauche, quand la jointure balaie
//!   une fois puis sonde. À 96 000 lignes de gauche, 427 ms contre 322 ms
//!   (minima de cinq tours) ; sur une gauche plus large que le scan évité,
//!   l'écart grandit avec elle. Le planificateur ne prend donc le plan corrélé
//!   que si la gauche part d'un petit nombre de lignes que le plan montre
//!   ([`lignes_d_ancrage`]) : une gauche de taille inconnue garde la jointure.
//!
//! Toute forme non couverte rend un REFUS nommé et la jointure externe par
//! hachage reste en place : perdre l'accélération est permis, changer la
//! réponse ne l'est pas. `OBRAIN_DEBUG_OPTIONNEL=1` imprime le refus ;
//! `OBRAIN_OPTIONAL_CORRELE=0` coupe la réécriture.

use std::collections::{HashMap, HashSet};

use obrain_common::types::Value;

use super::genres::{Noms, noms_visibles};
use crate::query::plan::{
    BinaryOp, ExpandDirection, ExpandOp, FilterOp, LogicalExpression, LogicalOperator,
    ParameterScanOp, alias_segment, lire_alias_de_segment, rang_qui_manque,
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
pub(super) fn a_le_label(variable: &str, label: &str) -> LogicalExpression {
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
/// jointure. Pas `fraiche = liee`, qui déclencherait l'expansion guidée par la
/// cible, coûteuse depuis un nœud très relié.
pub(super) fn meme_noeud(fraiche: &str, liee: &str) -> LogicalExpression {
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
/// colonnes cachées. Le premier suffixe libre est retenu, et réservé. Le souligné de tête
/// le cache à un `RETURN *`.
fn frais(nom: &str, renommees: &mut Vec<String>, pris: &mut HashSet<String>) -> String {
    let mut k = renommees.len() + 1;
    let candidat = loop {
        let c = format!("_{nom}__opt{k}");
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

/// Le prédicat fixe-t-il `variable` par une égalité à une valeur de la ligne d'où part son scan
/// (`UNWIND $noms AS nom MATCH (f {name: nom})`) ?
fn ancre_par_la_ligne(predicat: &LogicalExpression, variable: &str) -> bool {
    let de_la_variable = |e: &LogicalExpression| {
        let mut lues = HashSet::new();
        super::Planner::collect_expression_variables(e, &mut lues);
        lues.contains(variable)
    };
    let mut parties = Vec::new();
    conjoints(predicat, &mut parties);
    parties.into_iter().any(|partie| match partie {
        LogicalExpression::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        } => de_la_variable(left) != de_la_variable(right),
        _ => false,
    })
}

/// Au plus combien de lignes cette liste déroule, si l'on peut le lire dans le plan. Une liste
/// calculée depuis une gauche ancrée en vient : elle est à sa mesure.
fn longueur_de_liste(liste: &LogicalExpression) -> u128 {
    match liste {
        LogicalExpression::Literal(Value::List(elements)) => elements.len() as u128,
        LogicalExpression::List(elements) => elements.len() as u128,
        LogicalExpression::Literal(_) | LogicalExpression::Parameter(_) => u128::MAX,
        LogicalExpression::FunctionCall { name, args, .. }
            if name.eq_ignore_ascii_case("range") =>
        {
            let borne = |e: &LogicalExpression| match e {
                LogicalExpression::Literal(Value::Int64(n)) => Some(i128::from(*n)),
                _ => None,
            };
            match args.as_slice() {
                [de, a] => (borne(de).zip(borne(a)))
                    .map_or(1, |(de, a)| u128::try_from(a - de + 1).unwrap_or(0)),
                _ => 1,
            }
        }
        _ => 1,
    }
}

/// D'où part la gauche, si c'est d'un petit nombre de lignes que le plan montre : un scan fixé
/// par une égalité ([`ancre_selective`]), ou une liste écrite. Le reste du plan ne fait que
/// l'étendre.
///
/// C'est la forme des requêtes applicatives (`MATCH (f {name: $x}) … OPTIONAL
/// MATCH …`) : peu de lignes à gauche, donc peu de rejeux. Tout ce qui ne la
/// montre pas — un label balayé en entier, un produit de scans, un opérateur
/// non listé — rend `None` : la taille de la gauche est alors inconnue, et la
/// jointure par hachage reste le choix prudent.
pub(super) fn lignes_d_ancrage(op: &LogicalOperator) -> Option<u128> {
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
                LogicalOperator::NodeScan(scan) => match scan.input.as_deref() {
                    None => (predicats.iter())
                        .any(|p| ancre_selective(p, &scan.variable))
                        .then_some(1),
                    // Une valeur de la ligne fixe le scan, ligne par ligne, ou c'est la ligne qui
                    // porte ce nœud.
                    Some(entree) => ((predicats.iter())
                        .any(|p| ancre_par_la_ligne(p, &scan.variable))
                        || donne(entree, &scan.variable))
                    .then(|| lignes_d_ancrage(entree))
                    .flatten(),
                },
                autre => lignes_d_ancrage(autre),
            }
        }
        LogicalOperator::NodeScan(scan) => (scan.input.as_deref())
            .filter(|entree| donne(entree, &scan.variable))
            .and_then(lignes_d_ancrage),
        LogicalOperator::Expand(e) => lignes_d_ancrage(&e.input),
        // Le côté optionnel n'ajoute ni ne retire de ligne de gauche.
        LogicalOperator::LeftJoin(j) => lignes_d_ancrage(&j.left),
        LogicalOperator::Apply(a) => lignes_d_ancrage(&a.input),
        LogicalOperator::Join(j) => {
            Some(lignes_d_ancrage(&j.left)?.saturating_mul(lignes_d_ancrage(&j.right)?))
        }
        LogicalOperator::Project(p) => lignes_d_ancrage(&p.input),
        LogicalOperator::Sort(s) => lignes_d_ancrage(&s.input),
        LogicalOperator::Distinct(d) => lignes_d_ancrage(&d.input),
        LogicalOperator::Limit(l) => lignes_d_ancrage(&l.input),
        LogicalOperator::Skip(k) => lignes_d_ancrage(&k.input),
        // Un agrégat sans clé de groupe rend une ligne.
        LogicalOperator::Aggregate(a) if a.group_by.is_empty() => Some(1),
        LogicalOperator::Aggregate(a) => lignes_d_ancrage(&a.input),
        LogicalOperator::Unwind(u) => {
            Some(lignes_d_ancrage(&u.input)?.saturating_mul(longueur_de_liste(&u.expression)))
        }
        LogicalOperator::ParameterScan(_) | LogicalOperator::Empty => Some(1),
        _ => None,
    }
}

/// `plan` donne-t-il `nom` à chacune de ses lignes ? Un scan de ce nœud ne lit alors rien.
pub(super) fn donne(plan: &LogicalOperator, nom: &str) -> bool {
    noms_visibles(plan, &Noms::new()).contains_key(nom)
}

pub(super) fn sens_inverse(direction: ExpandDirection) -> ExpandDirection {
    match direction {
        ExpandDirection::Outgoing => ExpandDirection::Incoming,
        ExpandDirection::Incoming => ExpandDirection::Outgoing,
        ExpandDirection::Both => ExpandDirection::Both,
    }
}

impl super::Planner {
    /// [`Self::reancrer`], sans reprendre un nom frais déjà donné dans ce plan : deux morceaux
    /// d'un même motif, réécrits chacun de leur côté, se rejoignent ensuite.
    pub(super) fn reancrer_dans_ce_plan(
        &self,
        droite: &LogicalOperator,
        colonnes_gauche: &[String],
        scalaires: &HashSet<String>,
        ancre: Option<&str>,
    ) -> std::result::Result<OptionnelCorrele, &'static str> {
        let mut deja = self.noms_frais.borrow_mut();
        let mut correle = Self::reancrer(droite, colonnes_gauche, scalaires, ancre, &deja)?;
        deja.extend(correle.renommees.iter().cloned());
        if correle.retourne
            && let Some(marqueur) = self.marqueur_segment.borrow().as_deref()
        {
            renommer_les_segments(&mut correle.sous_plan, marqueur);
        }
        Ok(correle)
    }

    /// Réécrit le côté droit d'une jointure externe en sous-plan corrélé sur
    /// les variables de nœud déjà liées à gauche.
    ///
    /// `colonnes_gauche` : colonnes produites par le côté gauche ;
    /// `scalaires` : celles qui ne portent pas un identifiant (alias de `WITH`,
    /// agrégats). `ancre` : le nœud lié d'où partir ; par défaut le départ écrit, s'il
    /// est lié, sinon le dernier nœud lié. `reserves` : les noms qu'un nom frais ne reprend
    /// pas, outre ceux d'ici. `Err` porte la raison du refus.
    pub(super) fn reancrer(
        droite: &LogicalOperator,
        colonnes_gauche: &[String],
        scalaires: &HashSet<String>,
        ancre: Option<&str>,
        reserves: &HashSet<String>,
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
        let ancre = match ancre {
            Some(ancre) => (liees.iter()).find(|v| *v == ancre),
            None => (liees.iter().find(|v| **v == depart)).or(liees.last()),
        };
        let ancre = ancre.ok_or("ancre qui n'est pas liée à gauche")?.clone();

        let mut renommees: Vec<String> = Vec::new();
        // Noms réservés : tout ce qu'un nom frais ne doit pas recouvrir.
        let mut pris: HashSet<String> = gauche.iter().map(|v| (*v).to_owned()).collect();
        pris.extend(reserves.iter().cloned());
        pris.extend(produites.iter().cloned());
        for e in &sauts {
            if let Some(alias) = &e.path_alias {
                for prefixe in ["", "_path_length_", "_path_nodes_", "_path_edges_"] {
                    pris.insert(format!("{prefixe}{alias}"));
                }
            }
        }

        if ancre == depart {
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
                            repeated: e.repeated,
                            input: Box::new(plan),
                            path_alias: e.path_alias.clone(),
                            path_mode: e.path_mode,
                            backwards: e.backwards,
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

        // ── Ancrée ailleurs : le motif, un arbre de sauts, part de ce nœud. Les
        // sauts qui mènent de lui au départ sont retournés ; les autres, qui s'en
        // éloignent, gardent leur sens.
        let mut retournes: Vec<&ExpandOp> = Vec::new();
        let mut noeud = &ancre;
        while noeud != &depart {
            let saut = (sauts.iter().find(|e| &e.to_variable == noeud))
                .ok_or("nœud qu'aucun saut n'atteint")?;
            retournes.push(saut);
            noeud = &saut.from_variable;
        }
        let filtres: Vec<&FilterOp> = pile
            .iter()
            .rev()
            .filter_map(|etage| match *etage {
                Etage::Filtre(f) => Some(f),
                Etage::Saut(_) => None,
            })
            .collect();
        let mut importees = vec![ancre.clone()];
        importees.extend(liees.iter().filter(|v| **v != ancre).cloned());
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
        let depuis_l_ancre =
            (retournes.iter().map(|e| (*e, true))).chain((sauts.iter()).filter_map(|e| {
                let retourne = retournes.iter().any(|r| r.to_variable == e.to_variable);
                (!retourne).then_some((*e, false))
            }));
        for (e, retourne) in depuis_l_ancre {
            // Motif écrit : `from → to`. Retourné : on part de `to`, lié ou
            // déjà atteint, et on rejoint `from` par le sens opposé.
            let (de, vers, direction) = if retourne {
                (&e.to_variable, &e.from_variable, sens_inverse(e.direction))
            } else {
                (&e.from_variable, &e.to_variable, e.direction)
            };
            let lie = liees.contains(vers);
            let cible = if lie {
                frais(vers, &mut renommees, &mut pris)
            } else {
                vers.clone()
            };
            plan = LogicalOperator::Expand(ExpandOp {
                from_variable: de.clone(),
                to_variable: cible.clone(),
                edge_variable: e.edge_variable.clone(),
                direction,
                edge_types: e.edge_types.clone(),
                min_hops: e.min_hops,
                max_hops: e.max_hops,
                repeated: e.repeated,
                input: Box::new(plan),
                path_alias: e.path_alias.clone(),
                path_mode: e.path_mode,
                backwards: e.backwards != retourne,
            });
            if lie {
                plan = filtrer(meme_noeud(&cible, vers), plan);
            }
            disponibles.insert(vers.clone());
            disponibles.extend(e.edge_variable.clone());
            if *vers == depart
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

/// Le segment d'un chemin nommé que le plan parcourt en dernier porte le nom du chemin, que la suite
/// lit ; les autres, le rang où ils s'écrivent. Un motif retourné ne finit plus par le même.
fn renommer_les_segments(plan: &mut LogicalOperator, marqueur: &str) {
    // De chaque chemin, ses segments, du dernier parcouru au premier.
    let mut chemins: HashMap<String, Vec<&mut String>> = HashMap::new();
    let mut courant = plan;
    loop {
        courant = match courant {
            LogicalOperator::Expand(ExpandOp {
                path_alias, input, ..
            }) => {
                if let Some(segment) = path_alias {
                    let chemin = lire_alias_de_segment(segment, marqueur).0.to_string();
                    chemins.entry(chemin).or_default().push(segment);
                }
                input
            }
            LogicalOperator::Filter(filtre) => &mut filtre.input,
            _ => break,
        };
    }
    for (chemin, mut segments) in chemins {
        let rangs: Vec<_> = (segments.iter())
            .map(|segment| lire_alias_de_segment(segment, marqueur).1)
            .collect();
        if let Some(sans_rang) = rangs.iter().position(Option::is_none) {
            let rang = rang_qui_manque(&rangs.iter().copied().flatten().collect());
            *segments[sans_rang] = alias_segment(&chemin, rang, marqueur);
        }
        *segments[0] = chemin;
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
            repeated: false,
            input: Box::new(input),
            path_alias: None,
            path_mode: PathMode::Walk,
            backwards: false,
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
        Planner::reancrer(droite, &colonnes, &HashSet::new(), None, &HashSet::new())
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

    /// Ce qui fixe un nœud : une égalité à une constante. Un filtre qui laisse balayer
    /// l'étiquette, ou une égalité entre deux variables, n'en est pas une.
    #[test]
    fn une_egalite_a_une_constante_fixe_un_noeud() {
        let egal = |gauche: LogicalExpression, op: BinaryOp, droite: LogicalExpression| {
            LogicalExpression::Binary {
                left: Box::new(gauche),
                op,
                right: Box::new(droite),
            }
        };
        let prop = || LogicalExpression::Property {
            variable: "g".into(),
            property: "name".into(),
        };
        let un = || LogicalExpression::Literal(Value::Int64(1));
        for predicat in [
            egal(prop(), BinaryOp::Eq, un()),
            egal(un(), BinaryOp::Eq, prop()),
            egal(prop(), BinaryOp::In, LogicalExpression::List(vec![un()])),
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
                egal(prop(), BinaryOp::Gt, un()),
                BinaryOp::And,
                egal(LogicalExpression::Id("g".into()), BinaryOp::Eq, un()),
            ),
        ] {
            assert!(ancre_selective(&predicat, "g"), "{predicat:?}");
            assert!(!ancre_selective(&predicat, "p"), "{predicat:?}");
        }
        for predicat in [
            egal(prop(), BinaryOp::StartsWith, un()),
            egal(prop(), BinaryOp::Gt, un()),
            egal(prop(), BinaryOp::Eq, prop()),
            egal(prop(), BinaryOp::In, prop()),
            prop(),
        ] {
            assert!(!ancre_selective(&predicat, "g"), "{predicat:?}");
        }
    }

    /// L'ancre se choisit : le départ écrit, lié lui aussi, est alors renommé et vérifié.
    #[test]
    fn l_ancre_demandee_prime_sur_le_depart_ecrit() {
        let droite = saut(
            "a",
            "b",
            None,
            ExpandDirection::Outgoing,
            scan("a", Some("L")),
        );
        let liees = ["a".to_string(), "b".to_string()];
        let rien = HashSet::new();
        let depuis = |ancre| Planner::reancrer(&droite, &liees, &rien, Some(ancre), &rien);
        assert_eq!(
            forme(&depuis("a").unwrap().sous_plan),
            "meme(_b__opt1,b) > a->_b__opt1 > hasLabel(a) > Param[a,b]"
        );
        assert_eq!(
            forme(&depuis("b").unwrap().sous_plan),
            "hasLabel(a) > meme(_a__opt1,a) > b<-_a__opt1 > Param[b,a]"
        );
        assert_eq!(
            depuis("c").unwrap_err(),
            "ancre qui n'est pas liée à gauche"
        );
    }

    #[test]
    fn deux_extremites_liees_l_autre_est_renommee_et_verifiee() {
        let droite = saut("a", "b", None, ExpandDirection::Outgoing, scan("a", None));
        let c = reancrer(&droite, &["a", "b"]).unwrap();
        assert_eq!(
            forme(&c.sous_plan),
            "meme(_b__opt1,b) > a->_b__opt1 > Param[a,b]"
        );
        assert_eq!(c.importees, vec!["a", "b"]);
        assert_eq!(c.renommees, vec!["_b__opt1"]);
    }

    /// Deux relations d'un motif diffèrent : ce filtre se pose dès que les deux sont liées.
    #[test]
    fn l_unicite_des_relations_se_pose_quand_les_deux_sont_liees() {
        let difference = LogicalExpression::Binary {
            left: Box::new(LogicalExpression::Variable("e0".into())),
            op: BinaryOp::Ne,
            right: Box::new(LogicalExpression::Variable("e1".into())),
        };
        let deux_sauts = |suite: &dyn Fn(LogicalOperator) -> LogicalOperator| {
            let premier = saut(
                "n",
                "x",
                Some("e0"),
                ExpandDirection::Incoming,
                scan("n", None),
            );
            suite(saut(
                "x",
                "p",
                Some("e1"),
                ExpandDirection::Incoming,
                premier,
            ))
        };
        let droite = deux_sauts(&|motif| filtrer(difference.clone(), motif));
        let c = reancrer(&droite, &["p"]).unwrap();
        assert_eq!(forme(&c.sous_plan), "meme(e0,e1) > x->n > p->x > Param[p]");
        let droite = deux_sauts(&|motif| {
            saut(
                "p",
                "z",
                None,
                ExpandDirection::Outgoing,
                filtrer(difference.clone(), motif),
            )
        });
        let c = reancrer(&droite, &["n"]).unwrap();
        assert_eq!(
            forme(&c.sous_plan),
            "p->z > meme(e0,e1) > x<-p > n<-x > Param[n]"
        );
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
            "m<-a > meme(_m__opt1,m) > z<-_m__opt1 > Param[z,m]"
        );
        assert_eq!(c.renommees, vec!["_m__opt1"]);
    }

    /// Un saut retourné le dit, pour que son chemin et sa liste de relations gardent l'ordre
    /// écrit ; retourné deux fois, il ne l'est plus. Le dernier segment parcouru d'un chemin en
    /// prend le nom, les autres gardent le rang où ils s'écrivent.
    #[test]
    fn un_chemin_retourne_garde_ses_noms_et_son_sens() {
        let nommer = |mut plan: LogicalOperator, alias: &str| {
            if let LogicalOperator::Expand(e) = &mut plan {
                e.path_alias = Some(alias.into());
            }
            plan
        };
        let lire = |plan: &LogicalOperator| {
            let (mut lus, mut dessous) = (Vec::new(), plan);
            while let LogicalOperator::Expand(e) = dessous {
                lus.push((
                    format!("{}{}", e.from_variable, e.to_variable),
                    e.path_alias.clone().unwrap_or_default(),
                    e.backwards,
                ));
                dessous = &e.input;
            }
            lus.reverse();
            lus
        };
        let ecrit = |de: &str, alias: &str, rebours| (de.to_string(), alias.to_string(), rebours);
        // p = (a)-->(b)-->(c)-->(d)
        let sortant = ExpandDirection::Outgoing;
        let plan = nommer(saut("a", "b", None, sortant, scan("a", None)), "p#0");
        let plan = nommer(saut("b", "c", None, sortant, plan), "p#1");
        let plan = nommer(saut("c", "d", None, sortant, plan), "p");
        let depuis = |plan: &LogicalOperator, ancre: &str| {
            let mut plan = reancrer(plan, &[ancre]).unwrap().sous_plan;
            renommer_les_segments(&mut plan, "#");
            plan
        };
        let mut de_d = depuis(&plan, "d");
        assert_eq!(
            lire(&de_d),
            [
                ecrit("dc", "p#2", true),
                ecrit("cb", "p#1", true),
                ecrit("ba", "p", true)
            ]
        );
        assert_eq!(
            lire(&depuis(&plan, "c")),
            [
                ecrit("cb", "p#1", true),
                ecrit("ba", "p#0", true),
                ecrit("cd", "p", false)
            ]
        );
        // Déjà retourné, il repart d'ailleurs, d'un scan au lieu des lignes reçues.
        fn feuille(plan: &mut LogicalOperator) -> &mut LogicalOperator {
            match plan {
                LogicalOperator::Expand(e) => feuille(&mut e.input),
                autre => autre,
            }
        }
        *feuille(&mut de_d) = scan("d", None);
        assert_eq!(
            lire(&depuis(&de_d, "b")),
            [
                ecrit("bc", "p#1", false),
                ecrit("cd", "p#2", false),
                ecrit("ba", "p", true)
            ]
        );
        // Deux chemins, dont un à deux segments, ne s'échangent pas leurs noms.
        let plan = nommer(saut("a", "b", None, sortant, scan("a", None)), "q#0");
        let plan = nommer(saut("b", "c", None, sortant, plan), "q");
        let plan = nommer(saut("c", "d", None, sortant, plan), "p");
        assert_eq!(
            lire(&depuis(&plan, "d")),
            [
                ecrit("dc", "p", true),
                ecrit("cb", "q#1", true),
                ecrit("ba", "q", true)
            ]
        );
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
            Planner::reancrer(
                &simple,
                &["a".to_string()],
                &scalaires,
                None,
                &HashSet::new()
            )
            .unwrap_err(),
            "variable liée portée par une colonne scalaire"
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

    /// Un motif part de n'importe lequel de ses nœuds : seuls les sauts qui mènent au départ se
    /// retournent.
    #[test]
    fn un_motif_part_du_milieu_ou_d_une_branche() {
        use ExpandDirection::{Incoming, Outgoing};
        // (a)->(m)->(z), m lié.
        let milieu = saut("m", "z", None, Outgoing, simple_vers_m());
        let c = reancrer(&milieu, &["m"]).unwrap();
        assert_eq!(forme(&c.sous_plan), "m->z > m<-a > Param[m]");
        // (a)->(b), (a)<-(c)->(d), c lié : un arbre.
        let arbre = filtre(
            "d",
            saut(
                "c",
                "d",
                None,
                Outgoing,
                saut(
                    "a",
                    "c",
                    None,
                    Incoming,
                    filtre("b", saut("a", "b", None, Outgoing, scan("a", Some("L")))),
                ),
            ),
        );
        let c = reancrer(&arbre, &["c"]).unwrap();
        assert_eq!(
            forme(&c.sous_plan),
            "F(d) > c->d > F(b) > a->b > hasLabel(a) > c->a > Param[c]"
        );
        assert_eq!(c.label_du_scan.as_deref(), Some("L"));
        // Une longueur variable se parcourt dans les deux sens.
        let mut variable = saut("a", "b", None, Outgoing, scan("a", None));
        if let LogicalOperator::Expand(e) = &mut variable {
            (e.min_hops, e.max_hops) = (0, None);
        }
        let c = reancrer(&variable, &["b"]).unwrap();
        let LogicalOperator::Expand(e) = &c.sous_plan else {
            panic!("un saut");
        };
        assert_eq!((e.direction, e.min_hops, e.max_hops), (Incoming, 0, None));
    }

    fn gauche_ancree(op: &LogicalOperator) -> bool {
        lignes_d_ancrage(op).is_some()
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
        // Un scan chaîné sur une entrée (produit) n'est pas une ancre, sauf si une égalité le
        // fixe, à une constante ou à une valeur de la ligne, et si l'entrée en est une.
        let sur = |entree: LogicalOperator| {
            LogicalOperator::NodeScan(NodeScanOp {
                variable: "c".into(),
                label: None,
                input: Some(Box::new(entree)),
                pushdown_hint: None,
            })
        };
        let par_la_ligne = LogicalExpression::Binary {
            left: Box::new(LogicalExpression::Property {
                variable: "c".into(),
                property: "name".into(),
            }),
            op: BinaryOp::Eq,
            right: Box::new(LogicalExpression::Variable("nom".into())),
        };
        assert!(!gauche_ancree(&sur(ancre("f"))));
        assert!(!gauche_ancree(&filtre("c", sur(ancre("f")))));
        assert!(gauche_ancree(&filtrer(egalite("c"), sur(ancre("f")))));
        assert!(gauche_ancree(&filtrer(
            par_la_ligne.clone(),
            sur(ancre("f"))
        )));
        assert!(!gauche_ancree(&filtrer(
            par_la_ligne.clone(),
            sur(scan("f", Some("L")))
        )));

        // Une liste écrite a sa longueur ; un paramètre inconnu n'en a pas.
        let deroule = |expression: LogicalExpression, input: LogicalOperator| {
            LogicalOperator::Unwind(crate::query::plan::UnwindOp {
                expression,
                variable: "nom".into(),
                ordinality_var: None,
                offset_var: None,
                input: Box::new(input),
            })
        };
        let noms = LogicalExpression::Literal(Value::List(
            vec![Value::from("a"), Value::from("b"), Value::from("c")].into(),
        ));
        let lignes = |liste: LogicalExpression, input: LogicalOperator| {
            lignes_d_ancrage(&filtrer(par_la_ligne.clone(), sur(deroule(liste, input))))
        };
        assert_eq!(lignes(noms.clone(), LogicalOperator::Empty), Some(3));
        let deux = LogicalExpression::List(vec![noms.clone(), noms.clone()]);
        assert_eq!(lignes(deux, LogicalOperator::Empty), Some(2));
        assert_eq!(lignes(noms.clone(), deroule(noms, ancre("f"))), Some(9));
        let calculee = LogicalExpression::Variable("noms".into());
        assert_eq!(lignes(calculee, ancre("f")), Some(1));
        let inconnue = LogicalExpression::Parameter("noms".into());
        assert_eq!(lignes(inconnue, LogicalOperator::Empty), Some(u128::MAX));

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
        // Une ligne passée par la requête englobante, ou celle d'une requête sans entrée.
        assert!(gauche_ancree(&LogicalOperator::ParameterScan(
            ParameterScanOp {
                columns: vec!["f".into()],
            }
        )));
        assert!(gauche_ancree(&LogicalOperator::Empty));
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
    /// `_b__opt1` appartient à l'utilisateur, le nom frais de `b` est donc `_b__opt2`.
    #[test]
    fn un_noeud_du_motif_nomme_comme_un_nom_frais_n_est_pas_ecrase() {
        // MATCH (a)-[:T]->(b) OPTIONAL MATCH (a)-[:T]->(b)-[:T]->(_b__opt1)
        let droite = saut(
            "b",
            "_b__opt1",
            None,
            ExpandDirection::Outgoing,
            saut("a", "b", None, ExpandDirection::Outgoing, scan("a", None)),
        );
        let c = reancrer(&droite, &["a", "b"]).unwrap();
        assert_eq!(
            forme(&c.sous_plan),
            "b->_b__opt1 > meme(_b__opt2,b) > a->_b__opt2 > Param[a,b]"
        );
        assert_eq!(c.renommees, vec!["_b__opt2"]);
        assert!(!c.renommees.contains(&"_b__opt1".to_string()));
    }

    #[test]
    fn une_arete_nommee_comme_un_nom_frais_n_est_pas_ecrasee() {
        let droite = saut(
            "a",
            "b",
            Some("_b__opt1"),
            ExpandDirection::Outgoing,
            scan("a", None),
        );
        let c = reancrer(&droite, &["a", "b"]).unwrap();
        assert_eq!(c.renommees, vec!["_b__opt2"]);
    }

    #[test]
    fn un_alias_de_chemin_nomme_comme_un_nom_frais_n_est_pas_ecrase() {
        let mut droite = saut("a", "b", None, ExpandDirection::Outgoing, scan("a", None));
        if let LogicalOperator::Expand(e) = &mut droite {
            e.path_alias = Some("_b__opt1".into());
        }
        let c = reancrer(&droite, &["a", "b"]).unwrap();
        assert_eq!(c.renommees, vec!["_b__opt2"]);
    }

    #[test]
    fn une_colonne_de_gauche_nommee_comme_un_nom_frais_n_est_pas_ecrasee() {
        let droite = saut("a", "b", None, ExpandDirection::Outgoing, scan("a", None));
        let c = reancrer(&droite, &["a", "b", "_b__opt1"]).unwrap();
        assert_eq!(c.renommees, vec!["_b__opt2"]);
    }

    #[test]
    fn le_retournement_reserve_aussi_ses_noms_frais() {
        // (_m__opt1)-[:T]->(m)-[:T]->(z), m et z liés : `_m__opt1` est le départ libre.
        let droite = saut(
            "m",
            "z",
            None,
            ExpandDirection::Outgoing,
            saut(
                "_m__opt1",
                "m",
                None,
                ExpandDirection::Outgoing,
                scan("_m__opt1", None),
            ),
        );
        let c = reancrer(&droite, &["m", "z"]).unwrap();
        assert_eq!(c.renommees, vec!["_m__opt2"]);
    }
}
