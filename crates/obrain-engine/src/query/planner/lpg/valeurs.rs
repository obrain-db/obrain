//! Une valeur n'est pas une entité (obrain#568).
//!
//! Dans une colonne, un nœud n'est que son identifiant, un entier. L'évaluateur lisait donc
//! `x.n`, pour `x` valant 1, sur le nœud 1 : `UNWIND [1, 2] AS x RETURN x.n` rendait les
//! données de deux nœuds que la requête ne désigne pas, sans erreur.
//!
//! La valeur ne dit pas ce qu'elle désigne, mais le plan le dit souvent ([`super::genres`]).
//! Quand il prouve que `x` est une valeur, l'expression est réécrite pour ne lire qu'elle :
//! `x.n` devient `(x)['n']`, qui lit une carte ou une date, et vaut NULL pour un nombre, comme
//! pour un texte. Un nom dont le plan ne sait rien garde la lecture d'avant.

use std::collections::{HashMap, HashSet};

use obrain_common::types::Value;

use super::genres::{Genre, Noms, genre_expression};
use super::motifs::repris_par;
use super::tri::lire_ce_que_rend;
use crate::query::plan::{
    AggregateOp, LogicalExpression as Ex, LogicalOperator as Lo, MapProjectionEntry, ProjectOp,
    Projection, SortKey, SortOp,
};
use crate::query::planner::common::{
    default_aggregate_column_name, expression_to_string, group_key_column_names,
};

/// Ce qu'un plan dit de ses noms, lu une fois avant de le planifier.
#[derive(Default)]
pub(super) struct NomsDuPlan {
    /// Ceux qu'il donne à autre chose qu'un motif : eux seuls peuvent être des valeurs. Sans
    /// eux, il n'y a rien à réécrire, donc rien à chercher.
    pub(super) calcules: HashSet<String>,
    /// Ceux qu'un motif reprend et qui sont peut-être autre chose ([`super::motifs`]).
    pub(super) suspects: HashSet<String>,
}

impl NomsDuPlan {
    pub(super) fn lire(racine: &Lo) -> Self {
        let mut releve = Releve::default();
        releve.operateur(racine);
        releve.suivre_les_renommages();
        let Releve {
            calcules,
            noeuds,
            aretes,
            chemins,
            ..
        } = releve;
        let entites = noeuds.iter().chain(&aretes);
        let suspects = (noeuds.intersection(&aretes))
            .chain(entites.filter(|nom| calcules.contains(**nom) || chemins.contains(*nom)))
            .map(ToString::to_string)
            .collect();
        Self { calcules, suspects }
    }
}

#[derive(Default)]
struct Releve<'a> {
    calcules: HashSet<String>,
    /// Pour chaque nom, ceux qu'un `WITH` lui donne ensuite.
    renommes: HashMap<&'a str, Vec<&'a str>>,
    /// Les noms qu'un motif prend pour des nœuds, et pour des relations.
    noeuds: HashSet<&'a str>,
    aretes: HashSet<&'a str>,
    /// Ceux qu'un motif donne à un chemin, ou aux relations d'un chemin.
    chemins: HashSet<&'a str>,
}

impl<'a> Releve<'a> {
    fn operateur(&mut self, op: &'a Lo) {
        for (nom, genre) in repris_par(op) {
            match genre {
                Genre::Arete => self.aretes.insert(nom),
                _ => self.noeuds.insert(nom),
            };
        }
        match op {
            Lo::Project(p) => {
                (p.projections.iter()).for_each(|x| self.colonne(&x.expression, x.alias.as_ref()));
            }
            Lo::Return(r) => {
                (r.items.iter()).for_each(|x| self.colonne(&x.expression, x.alias.as_ref()));
            }
            Lo::Aggregate(a) => {
                let cles = group_key_column_names(&a.group_by).into_iter();
                let calculees = cles
                    .zip(&a.group_by)
                    .filter(|(_, cle)| !est_une_variable(cle));
                self.calcules.extend(calculees.map(|(nom, _)| nom));
                self.calcules.extend(a.aggregates.iter().map(|x| {
                    (x.alias.clone()).unwrap_or_else(|| default_aggregate_column_name(x.function))
                }));
            }
            Lo::HorizontalAggregate(a) => self.calcule(&a.alias),
            Lo::Unwind(u) => {
                self.calcule(&u.variable);
                (u.ordinality_var.iter().chain(&u.offset_var)).for_each(|nom| self.calcule(nom));
            }
            Lo::Bind(b) => self.colonne(&b.expression, Some(&b.variable)),
            Lo::LoadData(l) => self.calcule(&l.variable),
            Lo::Expand(saut) => {
                self.chemins.extend(saut.path_alias.as_deref());
                if !saut.une_seule_relation() {
                    self.chemins.extend(saut.edge_variable.as_deref());
                }
            }
            Lo::ShortestPath(chemin) => {
                self.chemins.insert(&chemin.path_alias);
                self.chemins.extend(chemin.edge_variable.as_deref());
            }
            _ => {}
        }
        (op.expressions().into_iter()).for_each(|e| self.expression(e));
        (op.children().into_iter()).for_each(|enfant| self.operateur(enfant));
    }

    fn calcule(&mut self, nom: &str) {
        self.calcules.insert(nom.to_string());
    }

    fn colonne(&mut self, expression: &'a Ex, nom: Option<&'a String>) {
        match (expression, nom) {
            (Ex::Variable(source), Some(nom)) => {
                (self.renommes.entry(source).or_default()).push(nom);
            }
            (_, Some(nom)) => self.calcule(nom),
            (_, None) => {}
        }
    }

    /// Les noms donnés dans une expression : l'élément d'une liste, et ceux d'un sous-plan.
    fn expression(&mut self, e: &'a Ex) {
        match e {
            Ex::ListComprehension { variable, .. }
            | Ex::ListPredicate { variable, .. }
            | Ex::Reduce { variable, .. } => self.calcule(variable),
            Ex::ExistsSubquery(plan) | Ex::CountSubquery(plan) | Ex::ValueSubquery(plan) => {
                self.operateur(plan);
            }
            Ex::PatternComprehension {
                subplan,
                projection,
            } => {
                self.operateur(subplan);
                self.expression(projection);
            }
            _ => {}
        }
        for partie in e.sur_la_ligne().into_iter().chain(par_element(e)) {
            self.expression(partie);
        }
    }

    /// Un nom calculé qu'on renomme en reste un.
    fn suivre_les_renommages(&mut self) {
        if self.renommes.is_empty() {
            return;
        }
        let mut a_suivre: Vec<String> = self.calcules.iter().cloned().collect();
        while let Some(nom) = a_suivre.pop() {
            for suivant in self.renommes.remove(&*nom).unwrap_or_default() {
                if self.calcules.insert(suivant.to_string()) {
                    a_suivre.push(suivant.to_string());
                }
            }
        }
    }
}

fn est_une_variable(e: &Ex) -> bool {
    matches!(e, Ex::Variable(_))
}

impl super::Planner {
    /// `op`, dont les expressions ne prennent plus une valeur pour une entité. `None` : il n'y
    /// a rien à changer.
    pub(super) fn separer_les_valeurs(&self, op: &Lo) -> Option<Lo> {
        // Une clé de tri lit aussi ce que lit la projection dessous : `plan_sort` s'en charge.
        if matches!(op, Lo::Sort(_)) || !self.lit_un_nom_calcule(op.expressions()) {
            return None;
        }
        let mut noms = Noms::new();
        for entree in op.children() {
            noms.extend(self.genres_visibles(entree));
        }
        let mut corrige = op.clone();
        let change = match &mut corrige {
            Lo::Return(retour) => {
                let colonnes = retour.items.iter_mut();
                relire_des_colonnes(colonnes.map(|x| (&mut x.expression, &mut x.alias)), &noms)
            }
            Lo::Project(projet) => {
                let colonnes = projet.projections.iter_mut();
                relire_des_colonnes(colonnes.map(|x| (&mut x.expression, &mut x.alias)), &noms)
            }
            Lo::Aggregate(agregat) => relire_un_agregat(agregat, &noms),
            autre => relire_toutes(autre.expressions_mut(), &noms),
        };
        change.then_some(corrige)
    }

    /// `sort`, dont ni les clés ni la projection qu'il trie ne prennent une valeur pour une
    /// entité. Une clé lit ce que la projection rend, et ce qu'elle lit.
    pub(super) fn separer_les_valeurs_d_un_tri(&self, sort: &SortOp) -> Option<SortOp> {
        let projection = match &*sort.input {
            Lo::Return(_) | Lo::Project(_) => self.separer_les_valeurs(&sort.input),
            _ => None,
        };
        let cles = sort.keys.iter().map(|cle| &cle.expression);
        if projection.is_none() && !self.lit_un_nom_calcule(cles) {
            return None;
        }
        let mut noms = Noms::new();
        if let Lo::Return(_) | Lo::Project(_) = &*sort.input {
            for entree in sort.input.children() {
                noms.extend(self.genres_visibles(entree));
            }
        }
        noms.extend(self.genres_visibles(&sort.input));
        let mut keys: Vec<SortKey> = sort.keys.clone();
        // `RETURN a.n AS a ORDER BY a.n` : cette clé est la colonne, pas une propriété d'elle.
        for cle in &mut keys {
            lire_ce_que_rend(&mut cle.expression, &sort.input);
        }
        let relues = relire_toutes(keys.iter_mut().map(|cle| &mut cle.expression), &noms);
        (relues || projection.is_some()).then(|| SortOp {
            keys,
            input: projection.map_or_else(|| sort.input.clone(), Box::new),
        })
    }

    /// Une de ces expressions lit-elle l'entité que nommerait un nom calculé ? Presque jamais :
    /// c'est ce qui rend la réécriture gratuite.
    fn lit_un_nom_calcule<'a>(&self, expressions: impl IntoIterator<Item = &'a Ex>) -> bool {
        let calcules = self.noms_calcules.borrow();
        !calcules.is_empty()
            && (expressions.into_iter()).any(|e| lit_l_entite_d_un_de(e, &calcules))
    }
}

fn lit_l_entite_d_un_de(e: &Ex, noms: &HashSet<String>) -> bool {
    let calcule = |e: &Ex| matches!(e, Ex::Variable(nom) if noms.contains(nom));
    let ici = match e {
        Ex::Property { variable, .. } | Ex::Labels(variable) => noms.contains(variable),
        Ex::Type(variable) | Ex::Id(variable) => noms.contains(variable),
        Ex::MapProjection { base, .. } => noms.contains(base),
        Ex::FunctionCall { args, .. } => args.iter().any(calcule),
        Ex::IndexAccess { base, .. } => calcule(base),
        _ => false,
    };
    ici || (e.sur_la_ligne().into_iter())
        .chain(par_element(e))
        .any(|partie| lit_l_entite_d_un_de(partie, noms))
}

/// Ce qu'une compréhension calcule pour chaque élément de sa liste.
fn par_element(e: &Ex) -> Vec<&Ex> {
    match e {
        Ex::ListComprehension {
            filter_expr,
            map_expr,
            ..
        } => filter_expr.iter().chain([map_expr]).map(|e| &**e).collect(),
        Ex::ListPredicate { predicate, .. } => vec![predicate],
        Ex::Reduce { expression, .. } => vec![expression],
        _ => Vec::new(),
    }
}

/// Relit des colonnes. Chacune garde le nom que son expression lui donnait.
fn relire_des_colonnes<'a>(
    colonnes: impl Iterator<Item = (&'a mut Ex, &'a mut Option<String>)>,
    noms: &Noms,
) -> bool {
    let mut change = false;
    for (e, alias) in colonnes {
        let nom = expression_to_string(e);
        if relire(e, noms) {
            alias.get_or_insert(nom);
            change = true;
        }
    }
    change
}

/// Relit un agrégat. Le nom d'une clé vient de son expression, et la suite de la requête s'en
/// sert : une clé qui change se calcule dessous, dans une colonne de ce nom.
fn relire_un_agregat(agregat: &mut AggregateOp, noms: &Noms) -> bool {
    let colonnes = group_key_column_names(&agregat.group_by);
    let mut projections = Vec::new();
    for (cle, colonne) in agregat.group_by.iter_mut().zip(colonnes) {
        if relire(cle, noms) {
            projections.push(Projection {
                expression: std::mem::replace(cle, Ex::Variable(colonne.clone())),
                alias: Some(colonne),
            });
        }
    }
    let arguments = (agregat.aggregates.iter_mut())
        .flat_map(|a| a.expression.iter_mut().chain(&mut a.expression2));
    let change = relire_toutes(arguments, noms);
    if projections.is_empty() {
        return change;
    }
    let input = std::mem::replace(&mut agregat.input, Box::new(Lo::Empty));
    *agregat.input = Lo::Project(ProjectOp {
        projections,
        input,
        pass_through_input: true,
    });
    true
}

fn relire_toutes<'a>(expressions: impl IntoIterator<Item = &'a mut Ex>, noms: &Noms) -> bool {
    let mut change = false;
    for e in expressions {
        change |= relire(e, noms);
    }
    change
}

/// Réécrit `e` pour qu'aucune valeur n'y passe pour une entité. Vrai si elle a changé.
fn relire(e: &mut Ex, noms: &Noms) -> bool {
    let est_une_valeur = |nom: &String| matches!(noms.get(nom), Some(Genre::Valeur));
    let texte = |cle: &str| Box::new(Ex::Literal(Value::from(cle)));
    let nouvelle = match e {
        Ex::Property { variable, property } if est_une_valeur(variable) => Some(Ex::IndexAccess {
            base: Box::new(sans_entite(variable)),
            index: texte(property),
        }),
        // Un nombre n'a ni étiquettes, ni type, ni identifiant.
        Ex::Labels(nom) | Ex::Type(nom) | Ex::Id(nom) if est_une_valeur(nom) => {
            Some(Ex::Literal(Value::Null))
        }
        Ex::MapProjection { base, entries } if est_une_valeur(base) => Some(Ex::Map(
            (entries.drain(..))
                .map(|entree| match entree {
                    MapProjectionEntry::PropertySelector(cle) => {
                        let index = texte(&cle);
                        let base = Box::new(sans_entite(base));
                        (cle, Ex::IndexAccess { base, index })
                    }
                    MapProjectionEntry::LiteralEntry(cle, valeur) => (cle, valeur),
                    // La carte entière, versée dans celle-ci.
                    MapProjectionEntry::AllProperties => ("*".to_string(), sans_entite(base)),
                })
                .collect(),
        )),
        _ => None,
    };
    if let Some(nouvelle) = nouvelle {
        *e = nouvelle;
        relire_toutes(e.sur_la_ligne_mut(), noms);
        return true;
    }

    // Une fonction, ou `x['n']`, ne cherche une entité que derrière une variable nue.
    let nues: Vec<&mut Ex> = match e {
        Ex::FunctionCall { args, .. } => args.iter_mut().collect(),
        Ex::IndexAccess { base, .. } => vec![&mut **base],
        _ => Vec::new(),
    };
    let mut change = false;
    for nue in nues {
        if let Ex::Variable(nom) = nue
            && est_une_valeur(nom)
        {
            *nue = sans_entite(nom);
            change = true;
        }
    }

    // L'élément d'une liste de valeurs en est une.
    let dedans = |variable: &String, liste: &Ex| {
        let mut dedans = noms.clone();
        dedans.insert(variable.clone(), genre_expression(liste, noms).element());
        dedans
    };
    change |= match e {
        Ex::ListComprehension {
            variable,
            list_expr,
            filter_expr,
            map_expr,
        } => {
            let noms = dedans(variable, list_expr);
            relire_toutes(
                filter_expr.iter_mut().chain([map_expr]).map(|e| &mut **e),
                &noms,
            )
        }
        Ex::ListPredicate {
            variable,
            list_expr,
            predicate,
            ..
        } => relire(predicate, &dedans(variable, list_expr)),
        Ex::Reduce {
            variable,
            list,
            expression,
            ..
        } => relire(expression, &dedans(variable, list)),
        _ => false,
    };
    relire_toutes(e.sur_la_ligne_mut(), noms) || change
}

/// `nom`, sous une forme où l'évaluateur ne cherche pas d'entité : `CASE ELSE nom END`.
fn sans_entite(nom: &str) -> Ex {
    Ex::Case {
        operand: None,
        when_clauses: Vec::new(),
        else_clause: Some(Box::new(Ex::Variable(nom.to_string()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "cypher")]
    use crate::query::translators::cypher;
    use crate::query::translators::gql;

    fn var(nom: &str) -> Ex {
        Ex::Variable(nom.into())
    }

    fn appel(nom: &str, args: Vec<Ex>) -> Ex {
        Ex::FunctionCall {
            name: nom.into(),
            args,
            distinct: false,
        }
    }

    fn propriete(variable: &str) -> Ex {
        Ex::Property {
            variable: variable.into(),
            property: "k".into(),
        }
    }

    fn index(base: Ex) -> Ex {
        Ex::IndexAccess {
            base: Box::new(base),
            index: Box::new(Ex::Literal(Value::from("k"))),
        }
    }

    /// `x` est un nombre, `p` un nœud, `l` une liste de nombres, `m` une carte, et rien n'est su
    /// de `i`.
    fn noms() -> Noms {
        Noms::from([
            ("x".to_string(), Genre::Valeur),
            ("p".to_string(), Genre::Noeud),
            ("l".to_string(), Genre::Liste(Box::new(Genre::Valeur))),
            (
                "m".to_string(),
                Genre::Carte(std::collections::BTreeMap::new(), Box::new(Genre::Nul)),
            ),
            ("i".to_string(), Genre::Inconnu),
        ])
    }

    /// `e`, relue, et si elle a changé.
    fn relue(mut e: Ex) -> (String, bool) {
        let change = relire(&mut e, &noms());
        (format!("{e:?}"), change)
    }

    #[test]
    fn une_valeur_ne_se_lit_que_comme_une_valeur() {
        let nul = || Ex::Literal(Value::Null);
        let projection = |base: &str| Ex::MapProjection {
            base: base.into(),
            entries: vec![
                MapProjectionEntry::PropertySelector("k".into()),
                MapProjectionEntry::AllProperties,
                MapProjectionEntry::LiteralEntry("z".into(), propriete(base)),
            ],
        };
        let sur_chaque = |liste: &str, lue: Ex, garde: Ex| Ex::ListComprehension {
            variable: "e".into(),
            list_expr: Box::new(var(liste)),
            filter_expr: Some(Box::new(garde)),
            map_expr: Box::new(lue),
        };
        let predicat = |predicate: Ex| Ex::ListPredicate {
            kind: crate::query::plan::ListPredicateKind::Any,
            variable: "e".into(),
            list_expr: Box::new(var("l")),
            predicate: Box::new(predicate),
        };
        let repli = |expression: Ex| Ex::Reduce {
            accumulator: "a".into(),
            initial: Box::new(nul()),
            variable: "e".into(),
            list: Box::new(var("l")),
            expression: Box::new(expression),
        };
        for (avant, apres) in [
            (propriete("x"), index(sans_entite("x"))),
            (index(var("x")), index(sans_entite("x"))),
            (Ex::Labels("x".into()), nul()),
            (Ex::Type("x".into()), nul()),
            (Ex::Id("x".into()), nul()),
            (
                appel("keys", vec![var("x")]),
                appel("keys", vec![sans_entite("x")]),
            ),
            (
                projection("x"),
                Ex::Map(vec![
                    ("k".into(), index(sans_entite("x"))),
                    ("*".into(), sans_entite("x")),
                    ("z".into(), index(sans_entite("x"))),
                ]),
            ),
            (
                sur_chaque("l", propriete("e"), propriete("x")),
                sur_chaque("l", index(sans_entite("e")), index(sans_entite("x"))),
            ),
            (predicat(propriete("e")), predicat(index(sans_entite("e")))),
            (repli(propriete("e")), repli(index(sans_entite("e")))),
        ] {
            assert_eq!(relue(avant), (format!("{apres:?}"), true));
        }
        // Une entité, une carte, et ce dont rien n'est su.
        for inchangee in [
            propriete("p"),
            propriete("m"),
            propriete("i"),
            propriete("absent"),
            index(var("p")),
            appel("keys", vec![var("p"), var("i")]),
            Ex::Labels("p".into()),
            projection("p"),
            sur_chaque("p", var("e"), propriete("p")),
            var("x"),
        ] {
            assert_eq!(relue(inchangee.clone()), (format!("{inchangee:?}"), false));
        }
    }

    #[cfg(feature = "cypher")]
    fn cypher(requete: &str) -> NomsDuPlan {
        NomsDuPlan::lire(&(cypher::translate(requete)).unwrap().root)
    }

    fn tries(noms: &HashSet<String>) -> Vec<&str> {
        let mut noms: Vec<&str> = (noms.iter().map(String::as_str))
            .filter(|nom| !nom.starts_with('_') && !nom.contains(['(', '.']))
            .collect();
        noms.sort_unstable();
        noms
    }

    /// Un nom est calculé par la clause qui le donne, ou par celle dont une autre le tient.
    #[cfg(feature = "cypher")]
    #[test]
    fn les_noms_calcules_d_un_plan() {
        for (requete, attendus) in [
            ("MATCH (p:P)-[r]->(q) RETURN p.k, r, q", &[][..]),
            ("MATCH (p) WITH p AS q WITH q AS z RETURN z.k", &[]),
            (
                "UNWIND [1] AS x WITH x AS y WITH y AS z RETURN z",
                &["x", "y", "z"],
            ),
            (
                "MATCH (p) WITH p.k AS k, count(*) AS n RETURN k, n",
                &["k", "n"],
            ),
            (
                "MATCH (p) WITH id(p) AS k, count(*) AS n RETURN k, n",
                &["k", "n"],
            ),
            (
                "RETURN [x IN [1] | x], any(y IN [1] WHERE y = 1)",
                &["x", "y"],
            ),
            ("RETURN reduce(a = 0, z IN [1] | a + z)", &["z"]),
            (
                "MATCH (p) WHERE EXISTS { MATCH (p)-->(q) WHERE any(y IN [1] WHERE y = q.k) } RETURN p",
                &["y"],
            ),
            (
                "MATCH (p) RETURN [(p)-->(q) | [y IN [1] | y]] AS l",
                &["l", "y"],
            ),
            (
                "LOAD CSV WITH HEADERS FROM 'f.csv' AS ligne RETURN ligne.k",
                &["ligne"],
            ),
        ] {
            assert_eq!(tries(&cypher(requete).calcules), attendus, "{requete}");
        }
    }

    #[test]
    fn les_noms_calcules_d_un_plan_gql() {
        let plan =
            gql::translate("FOR x IN [1] WITH ORDINALITY i LET y = x, z = 1 RETURN y").unwrap();
        let noms = NomsDuPlan::lire(&plan.root);
        assert_eq!(tries(&noms.calcules), ["i", "x", "y", "z"]);
    }

    /// Un motif ne reprend d'ordinaire que des nœuds et des relations : rien à vérifier.
    #[cfg(feature = "cypher")]
    #[test]
    fn les_noms_suspects_d_un_plan() {
        for (requete, attendus) in [
            ("MATCH (p:P)-[r]->(q) MATCH (q)-[s]->(p) RETURN p", &[][..]),
            ("UNWIND [1] AS x MATCH (p {k: x}) RETURN p", &[]),
            ("UNWIND $l AS x MATCH (x)-->(p) RETURN p", &["x"]),
            ("UNWIND $l AS x MATCH (p)-->(x) RETURN p", &["x"]),
            ("UNWIND $l AS x MATCH (p)-[x]->() RETURN p", &["x"]),
            ("MATCH ()-[r]->() OPTIONAL MATCH (r)-->(p) RETURN p", &["r"]),
            ("MATCH c = (:P)-->(:P) MATCH (c)-->(p) RETURN p", &["c"]),
            (
                "MATCH (a), (b) MATCH c = shortestPath((a)-[*]->(b)) MATCH (c)-->(p) RETURN p",
                &["c"],
            ),
        ] {
            assert_eq!(tries(&cypher(requete).suspects), attendus, "{requete}");
        }
        // Une liste de relations n'est pas un nœud : la requête est refusée avant d'en arriver là.
        let refus = cypher::translate("MATCH (:P)-[r*1..2]->(:P) MATCH (r)-->(p) RETURN p");
        let refus = refus.unwrap_err().to_string();
        assert!(refus.contains("liée à une liste d'arêtes"), "{refus}");
    }
}
