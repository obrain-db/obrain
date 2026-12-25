//! Les écritures d'une clause `SET`, et celles d'un `MERGE` (`ON CREATE SET`, `ON MATCH SET`).
//!
//! Cypher et GQL lisent chacun leur syntaxe, puis partagent ce module.

use std::collections::HashSet;

use super::common::{collect_expression_variables, fermer_foreach, ouvrir_foreach, wrap_filter};
use super::sous_requetes::{Releveur, a_relever_pour_ecrire};
use crate::query::plan::{
    AddLabelOp, LogicalExpression, LogicalOperator, MapProjectionEntry, SetPropertyOp, UnaryOp,
    UnionOp,
};
use obrain_common::types::Value;
use obrain_common::utils::error::Result;

/// La clé sous laquelle s'écrit une carte entière : `n += carte`, `n = carte`.
pub(super) const CARTE: &str = "*";
/// Ce qu'a changé une écriture d'étiquettes. Ce n'est pas une clé.
const ETIQUETTES: &str = ":";

/// Un élément d'une clause `SET`.
pub(super) enum Ecriture {
    /// `n.cle = valeur`, ou une carte sous la clé [`CARTE`].
    Propriete {
        variable: String,
        cle: String,
        valeur: LogicalExpression,
        /// `n = carte` : les autres propriétés sont retirées.
        remplace: bool,
        /// Le traducteur sait que la variable est une relation.
        arete: bool,
    },
    /// `n:Etiquette`.
    Etiquettes {
        variable: String,
        etiquettes: Vec<String>,
    },
}

/// Pose ces écritures sur `entree`, dans l'ordre. La sous-requête que lit une valeur est
/// relevée juste dessous l'écriture : elle voit donc celles qui la précèdent (obrain#588).
pub(super) fn poser_en_relevant(
    releveur: &Releveur<'_>,
    entree: LogicalOperator,
    ecritures: Vec<Ecriture>,
) -> Result<LogicalOperator> {
    (ecritures.into_iter()).try_fold(entree, |entree, mut ecriture| {
        let mut plan = entree;
        if let Ecriture::Propriete { valeur, .. } = &mut ecriture
            && a_relever_pour_ecrire(valeur, &plan)
        {
            let a_lire = std::mem::replace(valeur, LogicalExpression::Literal(Value::Null));
            (plan, *valeur) = releveur.expression(plan, a_lire)?;
        }
        Ok(ecriture.poser(plan))
    })
}

impl Ecriture {
    /// Pose cette écriture sur chaque ligne de `entree`.
    pub(super) fn poser(self, entree: LogicalOperator) -> LogicalOperator {
        let input = Box::new(entree);
        match self {
            Self::Propriete {
                variable,
                cle,
                valeur,
                remplace,
                arete,
            } => LogicalOperator::SetProperty(SetPropertyOp {
                variable,
                properties: vec![(cle, valeur)],
                replace: remplace,
                is_edge: arete,
                remove: false,
                input,
            }),
            Self::Etiquettes {
                variable,
                etiquettes,
            } => LogicalOperator::AddLabel(AddLabelOp {
                variable,
                labels: etiquettes,
                input,
            }),
        }
    }

    /// Vrai si l'opérateur de `MERGE` peut écrire cette propriété de `variable` lui-même : il
    /// évalue ses valeurs avant d'écrire, elles ne doivent donc rien lire de l'entité, ni de ce
    /// que `changements` a modifié.
    fn est_directe(&self, variable: &str, changements: &HashSet<String>) -> bool {
        let Self::Propriete {
            variable: cible,
            valeur,
            remplace: false,
            ..
        } = self
        else {
            return false;
        };
        let mut lues = HashSet::new();
        collect_expression_variables(valeur, &mut lues);
        cible == variable && !lues.contains(variable) && !relit(valeur, changements)
    }

    /// La clé écrite, [`CARTE`] ou [`ETIQUETTES`].
    fn changement(&self) -> String {
        match self {
            Self::Propriete { cle, .. } => cle.clone(),
            Self::Etiquettes { .. } => ETIQUETTES.to_string(),
        }
    }
}

/// Vrai si `valeur` peut différer une fois `changements` faits : elle lit une clé écrite, le
/// contenu entier d'une variable, qui peut désigner la même entité, ou le graphe.
fn relit(valeur: &LogicalExpression, changements: &HashSet<String>) -> bool {
    use LogicalExpression as E;
    let relit = |e: &E| relit(e, changements);
    let ecrite = |cle: &str| changements.contains(cle) || changements.contains(CARTE);
    let etiquettes = changements.contains(ETIQUETTES);
    let proprietes = changements.iter().any(|ecrit| ecrit != ETIQUETTES);
    match valeur {
        E::Literal(_) | E::Parameter(_) | E::Variable(_) | E::Id(_) | E::Type(_) => false,
        E::Property { property, .. } => ecrite(property),
        E::Labels(_) => etiquettes,
        E::Binary { left, right, .. } => relit(left) || relit(right),
        E::Unary { operand, .. } => relit(operand),
        E::FunctionCall { name, args, .. } => {
            args.iter().any(relit)
                || match name.to_lowercase().as_str() {
                    "properties" | "keys" => proprietes,
                    "labels" | "haslabel" => etiquettes,
                    _ => false,
                }
        }
        E::List(elements) => elements.iter().any(relit),
        E::Map(entrees) => entrees.iter().any(|(_, e)| relit(e)),
        E::IndexAccess { base, index } => {
            let lue = match &**index {
                E::Literal(Value::String(cle)) => ecrite(cle),
                E::Literal(_) => false,
                _ => proprietes,
            };
            lue || relit(base) || relit(index)
        }
        E::SliceAccess { base, start, end } => {
            relit(base) || start.iter().chain(end).any(|borne| relit(borne))
        }
        E::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            operand.iter().chain(else_clause).any(|e| relit(e))
                || (when_clauses.iter()).any(|(condition, rendu)| relit(condition) || relit(rendu))
        }
        E::ListComprehension {
            list_expr,
            filter_expr,
            map_expr,
            ..
        } => relit(list_expr) || relit(map_expr) || filter_expr.iter().any(|e| relit(e)),
        E::ListPredicate {
            list_expr,
            predicate,
            ..
        } => relit(list_expr) || relit(predicate),
        E::Reduce {
            initial,
            list,
            expression,
            ..
        } => relit(initial) || relit(list) || relit(expression),
        E::MapProjection { entries, .. } => entries.iter().any(|entree| match entree {
            MapProjectionEntry::PropertySelector(cle) => ecrite(cle),
            MapProjectionEntry::LiteralEntry(_, e) => relit(e),
            MapProjectionEntry::AllProperties => proprietes,
        }),
        // Elles voient l'entité que le `MERGE` crée.
        E::ExistsSubquery(_)
        | E::CountSubquery(_)
        | E::ValueSubquery(_)
        | E::PatternComprehension { .. } => true,
    }
}

/// Ce qu'un `MERGE` écrit après avoir créé ou trouvé son entité.
#[derive(Default)]
pub(super) struct Actions {
    /// `ON CREATE SET` : écrites avec la création, les contraintes les voient.
    pub(super) on_create: Vec<(String, LogicalExpression)>,
    /// `ON MATCH SET` : écrites par l'opérateur, dès qu'il a trouvé.
    pub(super) on_match: Vec<(String, LogicalExpression)>,
    /// Le reste, qu'un vrai `SET` joue ensuite.
    pub(super) suite: Suite,
}

/// Les écritures d'un `MERGE` que son opérateur ne sait pas faire : sur une autre variable, sur
/// les étiquettes, à partir de ce que l'entité porte déjà, ou à la place de ses propriétés.
#[derive(Default)]
pub(super) struct Suite {
    creation: Vec<Ecriture>,
    correspondance: Vec<Ecriture>,
}

impl Actions {
    /// Répartit les écritures d'un `MERGE` sur `variable`, en gardant l'effet de leur ordre.
    pub(super) fn repartir(
        variable: &str,
        creation: Vec<Ecriture>,
        correspondance: Vec<Ecriture>,
    ) -> Self {
        let mut actions = Self::default();

        // Aucune autre variable ne désigne une entité toute neuve : seule la suite gêne. Une
        // propriété obligatoire écrite après elle passe quand même devant, si rien n'en dépend.
        let mut changements = HashSet::new();
        let mut proprietes_a_suivre = false;
        for ecriture in creation {
            if !proprietes_a_suivre
                && ecriture.est_directe(variable, &changements)
                && let Ecriture::Propriete { cle, valeur, .. } = ecriture
            {
                actions.on_create.push((cle, valeur));
                continue;
            }
            changements.insert(ecriture.changement());
            proprietes_a_suivre |= matches!(
                &ecriture, Ecriture::Propriete { variable: cible, .. } if cible == variable
            );
            actions.suite.creation.push(ecriture);
        }

        let mut changements = HashSet::new();
        for ecriture in correspondance {
            if actions.suite.correspondance.is_empty()
                && ecriture.est_directe(variable, &changements)
                && let Ecriture::Propriete { cle, valeur, .. } = ecriture
            {
                changements.insert(cle.clone());
                actions.on_match.push((cle, valeur));
                continue;
            }
            actions.suite.correspondance.push(ecriture);
        }
        actions
    }
}

impl Suite {
    /// Le nom de la colonne où le `MERGE` dit s'il a créé, quand la suite en a besoin.
    pub(super) fn temoin(&self, nom_libre: impl FnOnce() -> String) -> Option<String> {
        (!self.creation.is_empty() || !self.correspondance.is_empty()).then(nom_libre)
    }

    /// Joue la suite après `fusion`. Chaque ligne fait toutes ses écritures avant la suivante.
    pub(super) fn poser(self, fusion: LogicalOperator, temoin: Option<String>) -> LogicalOperator {
        let Some(temoin) = temoin else {
            return fusion;
        };
        let ligne = ouvrir_foreach(&fusion);
        let cree = LogicalExpression::Variable(temoin);
        let trouve = LogicalExpression::Unary {
            op: UnaryOp::Not,
            operand: Box::new(cree.clone()),
        };
        let branches: Vec<LogicalOperator> = [(self.creation, cree), (self.correspondance, trouve)]
            .into_iter()
            .filter(|(ecritures, _)| !ecritures.is_empty())
            .map(|(ecritures, condition)| {
                let concernee = wrap_filter(ligne.clone(), condition);
                (ecritures.into_iter()).fold(concernee, |plan, ecriture| ecriture.poser(plan))
            })
            .collect();
        let corps = match <[LogicalOperator; 1]>::try_from(branches) {
            Ok([seule]) => seule,
            Err(inputs) => LogicalOperator::Union(UnionOp { inputs }),
        };
        fermer_foreach(fusion, corps)
    }
}

#[cfg(all(test, feature = "cypher"))]
mod tests {
    use super::*;
    use crate::query::translators::cypher;

    fn plan(requete: &str) -> LogicalOperator {
        (cypher::translate(requete).unwrap_or_else(|e| panic!("{requete} : {e}"))).root
    }

    fn expression(texte: &str) -> LogicalExpression {
        match plan(&format!("MATCH (x) RETURN {texte} AS v")) {
            LogicalOperator::Return(rendu) => rendu.items[0].expression.clone(),
            autre => panic!("{texte} : {autre:?}"),
        }
    }

    /// Ce qu'une valeur relit, parmi la clé `a`, une carte entière et des étiquettes.
    #[test]
    fn une_valeur_relit_ce_que_d_autres_ecritures_changent() {
        for (texte, attendus) in [
            ("1 + $p", ""),
            ("x", ""),
            ("id(x)", ""),
            ("x.a", "a *"),
            ("x.b", "*"),
            ("labels(x)", ":"),
            ("x:Vu", ":"),
            ("properties(x)", "a *"),
            ("size(keys(x))", "a *"),
            ("NOT x.a", "a *"),
            ("1 + x.a", "a *"),
            ("[1, x.a]", "a *"),
            ("[1, 2]", ""),
            ("{k: x.a}", "a *"),
            ("$p['a']", "a *"),
            ("$p['b']", "*"),
            ("$p[0]", ""),
            ("$p[$q]", "a *"),
            ("$p[x.a..2]", "a *"),
            ("$p[1..x.a]", "a *"),
            ("$p[..2]", ""),
            ("CASE x.a WHEN 1 THEN 2 END", "a *"),
            ("CASE WHEN true THEN x.a END", "a *"),
            ("CASE WHEN true THEN 1 ELSE x.a END", "a *"),
            ("CASE WHEN x.b THEN 1 ELSE 2 END", "*"),
            ("[i IN [1] | i + x.a]", "a *"),
            ("[i IN [1] WHERE i = x.a | i]", "a *"),
            ("[i IN x.a | i]", "a *"),
            ("[i IN [1] WHERE i > 0 | i]", ""),
            ("any(i IN [1] WHERE i = x.a)", "a *"),
            ("all(i IN x.a WHERE i = 1)", "a *"),
            ("reduce(s = 0, i IN [1] | s + x.a)", "a *"),
            ("reduce(s = x.a, i IN [1] | s)", "a *"),
            ("x {.a}", "a *"),
            ("x {.b}", "*"),
            ("x {.*}", "a *"),
            ("x {.b, k: x.a}", "a *"),
        ] {
            let valeur = expression(texte);
            assert!(!relit(&valeur, &HashSet::new()), "{texte}, rien d'écrit");
            for ecrit in ["a", CARTE, ETIQUETTES] {
                let changements = HashSet::from([ecrit.to_string()]);
                let attendu = attendus.split(' ').any(|a| a == ecrit);
                assert_eq!(
                    relit(&valeur, &changements),
                    attendu,
                    "{texte}, après {ecrit}"
                );
            }
        }
        // Une sous-requête voit l'entité que le `MERGE` crée.
        let motif = || Box::new(LogicalOperator::Empty);
        for valeur in [
            LogicalExpression::ExistsSubquery(motif()),
            LogicalExpression::CountSubquery(motif()),
            LogicalExpression::ValueSubquery(motif()),
            LogicalExpression::PatternComprehension {
                subplan: motif(),
                projection: Box::new(expression("1")),
            },
        ] {
            assert!(relit(&valeur, &HashSet::new()), "{valeur:?}");
        }
    }

    /// Les clés que l'opérateur écrit à la création, à la correspondance, et s'il a un témoin.
    fn repartition(actions: &str) -> (String, String, bool) {
        fn fusion(op: &LogicalOperator) -> Option<(String, String, bool)> {
            let cles = |ecrites: &[(String, LogicalExpression)]| {
                (ecrites.iter().map(|(cle, _)| cle.as_str()))
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            match op {
                LogicalOperator::Merge(m) => Some((
                    cles(&m.on_create),
                    cles(&m.on_match),
                    m.created_flag.is_some(),
                )),
                autre => autre.children().into_iter().find_map(fusion),
            }
        }
        fusion(&plan(&format!("MATCH (m) MERGE (n:T {{id: 1}}) {actions}"))).unwrap()
    }

    #[test]
    fn l_operateur_ecrit_ce_qui_ne_depend_de_rien() {
        for (actions, creation, correspondance, temoin) in [
            ("", "", "", false),
            (
                "ON CREATE SET n.a = 1, n.b = m.a, n += $p ON MATCH SET n.a = 1, n.b = m.b",
                "a b *",
                "a b",
                false,
            ),
            // Une autre variable, les étiquettes, un remplacement, l'entité elle-même.
            ("ON CREATE SET m.a = 1", "", "", true),
            ("ON CREATE SET n:Neuf", "", "", true),
            ("ON CREATE SET n = {a: 1}", "", "", true),
            ("ON MATCH SET n.a = n.a + 1", "", "", true),
            // À la création, ce qui ne dépend pas de la suite passe devant elle.
            ("ON CREATE SET n:Neuf, n.a = m.a", "a", "", true),
            ("ON CREATE SET m.a = 1, n.b = m.b, n.c = m.a", "b", "", true),
            ("ON CREATE SET n:Neuf, n.a = size(labels(m))", "", "", true),
            ("ON CREATE SET n = {a: 1}, n.b = 2", "", "", true),
            ("ON CREATE SET n.a = 1, n.b = n.a, n.c = 3", "a", "", true),
            // À la correspondance, `m` peut désigner le même nœud : l'ordre est gardé.
            ("ON MATCH SET n.a = 1, n.b = m.a, n.c = 3", "", "a", true),
            ("ON MATCH SET n:Vu, n.a = 1", "", "", true),
            ("ON MATCH SET n += $p, n.b = m.b", "", "*", true),
        ] {
            let attendue = (creation.to_string(), correspondance.to_string(), temoin);
            assert_eq!(repartition(actions), attendue, "{actions}");
        }
    }
}
