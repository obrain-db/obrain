//! Barrière entre deux clauses (obrain-db/obrain#522).
//!
//! En Cypher, une clause lit le graphe tel que les clauses PRÉCÉDENTES l'ont laissé, et sans
//! les écritures des SUIVANTES. L'exécution est tirée par le haut, lot par lot (2 048 lignes) :
//! sans rien entre deux clauses, un lot est lu, écrit, puis le suivant est lu dans un graphe
//! déjà modifié (`WHERE b.v = 0 SET b.v = 1` ne traite que 2 048 lignes), et une jointure en
//! boucle imbriquée évalue sa droite (la lecture qui suit) avant de tirer sa gauche (l'écriture).
//!
//! Ce module décide QUAND une clause doit attendre que son entrée soit allée au bout : quand
//! ce que l'une écrit croise ce que l'autre lit. Les effets se comparent par ÉTIQUETTES, TYPES
//! D'ARÊTE et CLÉS DE PROPRIÉTÉ ; tout ce qui n'est pas analysé compte pour « tout ». Quand
//! rien ne se croise (`UNWIND … CREATE`, un import en lot), le flux est conservé.
//!
//! L'analyse est TYPÉE : elle lit `LogicalOperator` et `LogicalExpression`, jamais une
//! représentation textuelle. Une forme inconnue (variante non listée, fonction qui prend une
//! entité entière, sous-requête) est lue comme « toutes les propriétés, toutes les étiquettes,
//! tous les types ».
//!
//! LIMITES. La décision porte sur le plan logique, pas sur le contenu du graphe.
//! Un sous-plan corrélé (`Apply`) est comparé à son entrée. Il lit ses propres écritures à
//! chaque ligne externe. `Join`, `LeftJoin` et `AntiJoin` mettent leur gauche avant leur
//! droite quand leurs effets se croisent. Un `EdgeScan` qui porte une entrée n'est pas
//! traité. Une chaîne d'expansions factorisée n'est pas isolée par cette barrière. Une
//! entrée isolée est gardée en mémoire en entier, donc la mémoire croît avec le nombre de
//! lignes.

use std::collections::HashSet;

use obrain_common::utils::error::Result;
use obrain_core::execution::operators::{EagerOperator, Operator, PrealableOperator};

use super::{Planner, Restituer};
use crate::query::plan::{
    LogicalExpression as Ex, LogicalOperator as Lo, MapProjectionEntry, NodeScanOp,
};

/// Un ensemble de noms, ou « tout ».
#[derive(Default, Debug)]
struct Ens {
    tout: bool,
    noms: HashSet<String>,
}

impl Ens {
    fn ajouter(&mut self, nom: &str) {
        self.noms.insert(nom.to_string());
    }
    fn vide(&self) -> bool {
        !self.tout && self.noms.is_empty()
    }
    fn se_croise(&self, autre: &Ens) -> bool {
        if self.vide() || autre.vide() {
            return false;
        }
        self.tout || autre.tout || self.noms.iter().any(|n| autre.noms.contains(n))
    }
}

/// Marque d'un nœud sans étiquette.
const SANS_ETIQUETTE: &str = "\u{0}";

/// Ce qu'un sous-plan lit et ce qu'il écrit.
#[derive(Default, Debug)]
struct Empreinte {
    lit_noeuds: Ens,
    lit_aretes: Ens,
    lit_props: Ens,
    ecrit_noeuds: Ens,
    ecrit_aretes: Ens,
    ecrit_props: Ens,
}

impl Empreinte {
    fn lit_ce_que_ecrit(&self, autre: &Empreinte) -> bool {
        self.lit_noeuds.se_croise(&autre.ecrit_noeuds)
            || self.lit_aretes.se_croise(&autre.ecrit_aretes)
            || self.lit_props.se_croise(&autre.ecrit_props)
    }

    /// L'une lit ce que l'autre écrit, dans un sens ou dans l'autre.
    fn en_conflit_avec(&self, autre: &Empreinte) -> bool {
        self.lit_ce_que_ecrit(autre) || autre.lit_ce_que_ecrit(self)
    }

    fn tout_lire(&mut self) {
        self.lit_noeuds.tout = true;
        self.lit_aretes.tout = true;
        self.lit_props.tout = true;
    }

    fn tout_ecrire(&mut self) {
        self.ecrit_noeuds.tout = true;
        self.ecrit_aretes.tout = true;
        self.ecrit_props.tout = true;
    }

    fn etiquettes_ecrites(&mut self, labels: &[String]) {
        if labels.is_empty() {
            self.ecrit_noeuds.ajouter(SANS_ETIQUETTE);
        }
        for l in labels {
            self.ecrit_noeuds.ajouter(l);
        }
    }

    fn types_lus(&mut self, types: &[String]) {
        if types.is_empty() {
            self.lit_aretes.tout = true;
        }
        for t in types {
            self.lit_aretes.ajouter(t);
        }
    }

    /// Les lectures d'une expression.
    fn lire_expression(&mut self, e: &Ex) {
        match e {
            Ex::Literal(_) | Ex::Variable(_) | Ex::Parameter(_) | Ex::Id(_) | Ex::Type(_) => {}
            Ex::Property { property, .. } => self.lit_props.ajouter(property),
            Ex::Labels(_) => self.lit_noeuds.tout = true,
            Ex::Binary { left, right, .. } => {
                self.lire_expression(left);
                self.lire_expression(right);
            }
            Ex::Unary { operand, .. } => self.lire_expression(operand),
            Ex::FunctionCall { name, args, .. } => {
                // Une fonction qui reçoit une entité entière peut lire toutes ses propriétés
                // (`properties(n)`, `keys(n)`, …) : seules celles-ci ne le font jamais.
                const SANS_LECTURE: &[&str] = &[
                    "count",
                    "collect",
                    "id",
                    "elementid",
                    "size",
                    "length",
                    "coalesce",
                    "type",
                    "startnode",
                    "endnode",
                    "range",
                    "head",
                    "last",
                    "tail",
                    "tostring",
                    "tointeger",
                    "tofloat",
                    "toboolean",
                    "abs",
                    "rand",
                    "now",
                ];
                let sure = SANS_LECTURE.contains(&name.to_lowercase().as_str());
                for a in args {
                    if !sure && matches!(a, Ex::Variable(_)) {
                        self.tout_lire();
                    }
                    self.lire_expression(a);
                }
            }
            Ex::List(v) => v.iter().for_each(|x| self.lire_expression(x)),
            Ex::Map(v) => v.iter().for_each(|(_, x)| self.lire_expression(x)),
            Ex::IndexAccess { base, index } => {
                // Un index dynamique sur une entité peut viser n'importe quelle propriété.
                self.lit_props.tout = true;
                self.lire_expression(base);
                self.lire_expression(index);
            }
            Ex::SliceAccess { base, start, end } => {
                self.lire_expression(base);
                for x in [start, end].into_iter().flatten() {
                    self.lire_expression(x);
                }
            }
            Ex::Case {
                operand,
                when_clauses,
                else_clause,
            } => {
                for x in operand.iter().chain(else_clause.iter()) {
                    self.lire_expression(x);
                }
                for (a, b) in when_clauses {
                    self.lire_expression(a);
                    self.lire_expression(b);
                }
            }
            Ex::ListComprehension {
                list_expr,
                filter_expr,
                map_expr,
                ..
            } => {
                self.lire_expression(list_expr);
                if let Some(f) = filter_expr {
                    self.lire_expression(f);
                }
                self.lire_expression(map_expr);
            }
            Ex::ListPredicate {
                list_expr,
                predicate,
                ..
            } => {
                self.lire_expression(list_expr);
                self.lire_expression(predicate);
            }
            Ex::Reduce {
                initial,
                list,
                expression,
                ..
            } => {
                self.lire_expression(initial);
                self.lire_expression(list);
                self.lire_expression(expression);
            }
            Ex::MapProjection { entries, .. } => {
                for entree in entries {
                    match entree {
                        MapProjectionEntry::PropertySelector(k) => self.lit_props.ajouter(k),
                        MapProjectionEntry::LiteralEntry(_, x) => self.lire_expression(x),
                        MapProjectionEntry::AllProperties => self.lit_props.tout = true,
                    }
                }
            }
            // Une sous-requête lit ce que son plan lit ; ses effets, s'il y en avait, aussi.
            Ex::ExistsSubquery(p) | Ex::CountSubquery(p) | Ex::ValueSubquery(p) => {
                self.tout_lire();
                self.descendre(p);
            }
            Ex::PatternComprehension {
                subplan,
                projection,
            } => {
                self.tout_lire();
                self.descendre(subplan);
                self.lire_expression(projection);
            }
        }
    }

    fn lire_paires(&mut self, v: &[(String, Ex)], lit: bool, ecrit: bool) {
        for (k, x) in v {
            if lit {
                self.lit_props.ajouter(k);
            }
            if ecrit {
                self.ecrit_props.ajouter(k);
            }
            self.lire_expression(x);
        }
    }

    /// Ce que l'opérateur `op` lui-même lit et écrit, sans ses enfants.
    fn propre(&mut self, op: &Lo) {
        match op {
            Lo::NodeScan(s) => {
                match &s.label {
                    Some(l) => self.lit_noeuds.ajouter(l),
                    None => self.lit_noeuds.tout = true,
                }
                if s.pushdown_hint.is_some() {
                    self.lit_props.tout = true;
                }
            }
            Lo::EdgeScan(s) => self.types_lus(&s.edge_types),
            Lo::Expand(x) => self.types_lus(&x.edge_types),
            Lo::ShortestPath(x) => self.types_lus(&x.edge_types),
            Lo::Filter(f) => {
                if f.pushdown_hint.is_some() {
                    self.lit_props.tout = true;
                }
                self.lire_expression(&f.predicate);
            }
            Lo::Project(p) => p
                .projections
                .iter()
                .for_each(|x| self.lire_expression(&x.expression)),
            Lo::Return(r) => r
                .items
                .iter()
                .for_each(|x| self.lire_expression(&x.expression)),
            Lo::Sort(s) => s
                .keys
                .iter()
                .for_each(|k| self.lire_expression(&k.expression)),
            Lo::Unwind(u) => self.lire_expression(&u.expression),
            Lo::Aggregate(a) => {
                a.group_by.iter().for_each(|x| self.lire_expression(x));
                for ag in &a.aggregates {
                    for x in ag.expression.iter().chain(ag.expression2.iter()) {
                        self.lire_expression(x);
                    }
                }
                if let Some(h) = &a.having {
                    self.lire_expression(h);
                }
            }
            Lo::Join(j) => {
                for c in &j.conditions {
                    self.lire_expression(&c.left);
                    self.lire_expression(&c.right);
                }
            }
            // Sans expression propre : seuls leurs enfants comptent.
            Lo::Limit(_) | Lo::Skip(_) | Lo::Distinct(_) | Lo::Empty | Lo::Apply(_) => {}
            Lo::ParameterScan(_) => {}
            // Lectures pures, sans écriture : seules leurs expressions et leurs enfants comptent.
            Lo::Union(_)
            | Lo::Except(_)
            | Lo::Intersect(_)
            | Lo::Otherwise(_)
            | Lo::AntiJoin(_) => {}
            Lo::LeftJoin(j) => {
                if let Some(c) = &j.condition {
                    self.lire_expression(c);
                }
            }
            Lo::MultiWayJoin(j) => {
                for c in &j.conditions {
                    self.lire_expression(&c.left);
                    self.lire_expression(&c.right);
                }
            }
            Lo::Bind(b) => self.lire_expression(&b.expression),
            Lo::MapCollect(_) => {}
            Lo::HorizontalAggregate(h) => self.lit_props.ajouter(&h.property),
            Lo::CreateNode(c) => {
                self.etiquettes_ecrites(&c.labels);
                self.lire_paires(&c.properties, false, true);
            }
            Lo::CreateEdge(c) => {
                self.ecrit_aretes.ajouter(&c.edge_type);
                self.lire_paires(&c.properties, false, true);
            }
            Lo::CreateExternalEdge(_) => self.ecrit_aretes.tout = true,
            Lo::DeleteNode(d) => {
                self.ecrit_noeuds.tout = true;
                // Un nœud ne se supprime que sans relation : la clause lit les relations.
                self.lit_aretes.tout = true;
                if d.detach {
                    self.ecrit_aretes.tout = true;
                }
            }
            Lo::DeleteEdge(_) => self.ecrit_aretes.tout = true,
            Lo::SetProperty(s) => {
                if s.replace || s.properties.is_empty() {
                    self.ecrit_props.tout = true;
                }
                self.lire_paires(&s.properties, false, true);
            }
            Lo::AddLabel(a) => self.etiquettes_ecrites(&a.labels),
            Lo::RemoveLabel(a) => self.etiquettes_ecrites(&a.labels),
            Lo::Merge(m) => {
                for l in &m.labels {
                    self.lit_noeuds.ajouter(l);
                }
                if m.labels.is_empty() {
                    self.lit_noeuds.tout = true;
                }
                self.etiquettes_ecrites(&m.labels);
                self.lire_paires(&m.match_properties, true, true);
                self.lire_paires(&m.on_create, false, true);
                self.lire_paires(&m.on_match, false, true);
            }
            Lo::MergeRelationship(m) => {
                self.lit_aretes.ajouter(&m.edge_type);
                self.ecrit_aretes.ajouter(&m.edge_type);
                self.lire_paires(&m.match_properties, true, true);
                self.lire_paires(&m.on_create, false, true);
                self.lire_paires(&m.on_match, false, true);
            }
            // Variante non analysée (RDF, DDL, procédures, imports, ensembles, jointures
            // externes…) : on suppose qu'elle lit et écrit tout.
            _ => {
                self.tout_lire();
                self.tout_ecrire();
            }
        }
    }

    /// Ce que le sous-plan `op` lit et écrit, enfants compris.
    fn descendre(&mut self, op: &Lo) {
        self.propre(op);
        for enfant in op.children() {
            self.descendre(enfant);
        }
    }
}

fn empreinte(op: &Lo) -> Empreinte {
    let mut e = Empreinte::default();
    e.descendre(op);
    e
}

fn empreinte_propre(op: &Lo) -> Empreinte {
    let mut e = Empreinte::default();
    e.propre(op);
    e
}

/// L'entrée de `op` qui doit aller au bout AVANT que `op` ne commence, si `op` croise ce
/// qu'elle fait. Un balayage à entrée (`MATCH` qui suit une clause) est traité à part, dans
/// `plan_node_scan` : sa jointure a besoin d'un ordre, voir [`scan_en_conflit`].
fn entree_en_conflit(op: &Lo) -> Option<&Lo> {
    let entree: &Lo = match op {
        Lo::CreateNode(c) => c.input.as_deref()?,
        Lo::CreateEdge(c) => &c.input,
        Lo::DeleteNode(c) => &c.input,
        Lo::DeleteEdge(c) => &c.input,
        Lo::SetProperty(c) => &c.input,
        Lo::AddLabel(c) => &c.input,
        Lo::RemoveLabel(c) => &c.input,
        Lo::Merge(c) => &c.input,
        Lo::MergeRelationship(c) => &c.input,
        Lo::Expand(c) => &c.input,
        // Une sous-requête (`CALL { … }`, corps de `FOREACH`) lit et écrit ce que son plan
        // lit et écrit ; son entrée est tirée par lots.
        Lo::Apply(c) => {
            return empreinte(&c.subplan)
                .en_conflit_avec(&empreinte(&c.input))
                .then_some(&*c.input);
        }
        _ => return None,
    };
    empreinte_propre(op)
        .en_conflit_avec(&empreinte(entree))
        .then_some(entree)
}

/// Le balayage `scan`, qui porte une entrée, lit-il ce que cette entrée écrit ? Il lit des
/// nœuds d'une étiquette, et la suite lit leurs propriétés : toute écriture de propriété,
/// d'étiquette concernée ou de suppression compte. Aucune copie du balayage.
pub(super) fn scan_en_conflit(scan: &NodeScanOp) -> bool {
    let Some(entree) = scan.input.as_deref() else {
        return false;
    };
    let e = empreinte(entree);
    let mut lecture = Empreinte::default();
    match &scan.label {
        Some(l) => lecture.lit_noeuds.ajouter(l),
        None => lecture.lit_noeuds.tout = true,
    }
    lecture.lit_props.tout = true;
    lecture.lit_ce_que_ecrit(&e)
}

/// Une jointure construit son côté droit avant de tirer le gauche : si le gauche écrit ce que
/// le droit lit (`SET … WITH … MATCH`), le gauche doit aller au bout d'abord.
pub(super) fn jointure_en_conflit(gauche: &Lo, droite: &Lo) -> bool {
    empreinte(droite).lit_ce_que_ecrit(&empreinte(gauche))
}

/// Combien d'écritures porte le plan (une variante non analysée compte pour une).
fn compter_ecritures(op: &Lo) -> usize {
    let e = empreinte_propre(op);
    let ecrit = !(e.ecrit_noeuds.vide() && e.ecrit_aretes.vide() && e.ecrit_props.vide());
    usize::from(ecrit)
        + op.children()
            .into_iter()
            .map(compter_ecritures)
            .sum::<usize>()
}

/// Nature de l'entrée à isoler pendant la planification de sa clause. Les clauses visées
/// planifient leur entrée en premier appel de `plan_operator` ; la marque est consommée par
/// ce premier appel, et ne vaut que si la nature correspond. Pas d'adresse : le planificateur
/// reste `Send`.
pub(super) type EntreeMarquee = Option<std::mem::Discriminant<Lo>>;

/// L'état de la barrière, dans le planificateur.
#[derive(Default)]
pub(super) struct Etat {
    /// Nature de l'entrée marquée par la clause en cours de planification.
    entree: std::cell::Cell<EntreeMarquee>,
    /// Écritures du plan entier, comptées à la racine.
    ecritures_du_plan: std::cell::Cell<usize>,
    /// Écritures dont l'opérateur en cours de planification est un descendant.
    ecrivains_au_dessus: std::cell::Cell<usize>,
    /// Profondeur de sous-plans REJOUÉS (`Apply`) en cours de planification.
    rejeu: std::cell::Cell<usize>,
}

impl Etat {
    /// À la racine d'un plan.
    pub(super) fn initialiser(&self, racine: &Lo) {
        self.entree.set(None);
        self.ecrivains_au_dessus.set(0);
        self.rejeu.set(0);
        self.ecritures_du_plan.set(compter_ecritures(racine));
    }

    /// Le temps de planifier le sous-plan d'un `Apply`, rejoué à chaque ligne externe.
    pub(super) fn entrer_rejeu(&self) -> Restituer<'_, usize> {
        Restituer::poser(&self.rejeu, self.rejeu.get() + 1)
    }
}

/// Ce que `plan_operator` garde pendant qu'il planifie un opérateur.
pub(super) struct GardeBarriere<'a> {
    _marque: Option<Restituer<'a, EntreeMarquee>>,
    _ecrivain: Option<Restituer<'a, usize>>,
}

impl Planner {
    /// Si `op` est l'entrée marquée par sa clause, la planifier puis la faire aller au bout
    /// avant que la clause ne tire sa première ligne.
    pub(super) fn isoler_si_marquee(
        &self,
        op: &Lo,
    ) -> Option<Result<(Box<dyn Operator>, Vec<String>)>> {
        // La marque est consommée par le premier appel, qu'elle vaille ou non.
        let attendue = self.barriere.entree.replace(None)?;
        if attendue != std::mem::discriminant(op) {
            return None;
        }
        Some(self.plan_operator(op).map(|(physique, colonnes)| {
            let (eager, _prise) = EagerOperator::new(physique, None);
            (Box::new(eager) as Box<dyn Operator>, colonnes)
        }))
    }

    /// Marque la nature de l'entrée de `op` si `op` croise ce qu'elle fait, et compte `op`
    /// parmi les écritures au-dessus de ce qu'il planifie. Restitué à la sortie, erreur
    /// comprise. Pas pour une chaîne d'expansions factorisée (elle planifie sa base elle-même).
    pub(super) fn marquer_entree(&self, op: &Lo) -> GardeBarriere<'_> {
        let b = &self.barriere;
        let e = empreinte_propre(op);
        let ecrit = !(e.ecrit_noeuds.vide() && e.ecrit_aretes.vide() && e.ecrit_props.vide());
        let ecrivain = ecrit
            .then(|| Restituer::poser(&b.ecrivains_au_dessus, b.ecrivains_au_dessus.get() + 1));
        let chaine = matches!(op, Lo::Expand(_))
            && self.factorized_execution
            && self.session_context.base_registry.is_none()
            && Self::count_expand_chain(op).0 >= 2;
        let marque = if chaine {
            None
        } else {
            entree_en_conflit(op)
                .map(|entree| Restituer::poser(&b.entree, Some(std::mem::discriminant(entree))))
        };
        GardeBarriere {
            _marque: marque,
            _ecrivain: ecrivain,
        }
    }

    /// Une lecture faite À LA PLANIFICATION (index, compteur, extrémité ordonnée) voit le
    /// graphe d'avant toute écriture. C'est exact seulement si toutes les écritures du plan
    /// sont AU-DESSUS de la lecture (elles s'exécutent après elle) et si elle n'est pas dans un
    /// sous-plan rejoué (la 2e ligne externe verrait la liste de la 1re). Sinon : chemin
    /// ordinaire, que la barrière ordonne.
    pub(super) fn lecture_precoce_permise(&self) -> bool {
        let b = &self.barriere;
        let total = b.ecritures_du_plan.get();
        total == 0 || (b.rejeu.get() == 0 && total == b.ecrivains_au_dessus.get())
    }

    /// `gauche` va au bout avant que `droite` ne soit construite (jointure à hachage).
    pub(super) fn gauche_avant_droite(
        &self,
        gauche: &Lo,
        droite: &Lo,
        op_gauche: Box<dyn Operator>,
        op_droite: Box<dyn Operator>,
    ) -> (Box<dyn Operator>, Box<dyn Operator>) {
        if !jointure_en_conflit(gauche, droite) {
            return (op_gauche, op_droite);
        }
        let (eager, prise) = EagerOperator::new(op_gauche, None);
        (
            Box::new(eager),
            Box::new(PrealableOperator::new(op_droite, prise)),
        )
    }

    /// `gauche` va au bout avant que ses lignes ne servent d'entrée à `droite` (jointure
    /// corrélée : la droite est rejouée ligne par ligne, après la gauche).
    pub(super) fn gauche_entiere_avant_droite(
        &self,
        gauche: &Lo,
        droite: &Lo,
        op_gauche: Box<dyn Operator>,
    ) -> Box<dyn Operator> {
        if !jointure_en_conflit(gauche, droite) {
            return op_gauche;
        }
        let (eager, _prise) = EagerOperator::new(op_gauche, None);
        Box::new(eager)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::plan::{
        BinaryOp, CreateNodeOp, FilterOp, NodeScanOp, SetPropertyOp, UnwindOp,
    };
    use obrain_common::types::Value;

    fn scan(var: &str, label: &str) -> Lo {
        Lo::NodeScan(NodeScanOp {
            variable: var.into(),
            label: Some(label.into()),
            input: None,
            pushdown_hint: None,
        })
    }

    fn prop(var: &str, k: &str) -> Ex {
        Ex::Property {
            variable: var.into(),
            property: k.into(),
        }
    }

    fn bin(a: Ex, op: BinaryOp, b: Ex) -> Ex {
        Ex::Binary {
            left: Box::new(a),
            op,
            right: Box::new(b),
        }
    }

    fn set(entree: Lo, cle: &str) -> Lo {
        Lo::SetProperty(SetPropertyOp {
            variable: "b".into(),
            properties: vec![(cle.into(), Ex::Literal(Value::Int64(1)))],
            replace: false,
            is_edge: false,
            remove: false,
            input: Box::new(entree),
        })
    }

    fn filtre(entree: Lo, predicat: Ex) -> Lo {
        Lo::Filter(FilterOp {
            predicate: predicat,
            input: Box::new(entree),
            pushdown_hint: None,
        })
    }

    #[test]
    fn un_predicat_compose_est_lu_cle_par_cle() {
        let p = bin(
            bin(prop("b", "v"), BinaryOp::Eq, Ex::Literal(Value::Int64(0))),
            BinaryOp::And,
            Ex::Unary {
                op: crate::query::plan::UnaryOp::Not,
                operand: Box::new(bin(
                    prop("b", "w"),
                    BinaryOp::Lt,
                    Ex::Literal(Value::Int64(0)),
                )),
            },
        );
        // SET sur `v` ou `w` : conflit ; sur une autre clé : aucun.
        assert!(entree_en_conflit(&set(filtre(scan("b", "P"), p.clone()), "v")).is_some());
        assert!(entree_en_conflit(&set(filtre(scan("b", "P"), p.clone()), "w")).is_some());
        assert!(entree_en_conflit(&set(filtre(scan("b", "P"), p), "autre")).is_none());
    }

    #[test]
    fn une_forme_non_analysee_lit_tout() {
        // Un index dynamique peut viser n'importe quelle clé.
        let p = Ex::IndexAccess {
            base: Box::new(Ex::Variable("b".into())),
            index: Box::new(Ex::Variable("k".into())),
        };
        assert!(entree_en_conflit(&set(filtre(scan("b", "P"), p), "zz")).is_some());
        // Une fonction qui reçoit l'entité entière aussi.
        let f = Ex::FunctionCall {
            name: "properties".into(),
            args: vec![Ex::Variable("b".into())],
            distinct: false,
        };
        assert!(entree_en_conflit(&set(filtre(scan("b", "P"), f), "zz")).is_some());
    }

    #[test]
    fn un_import_en_lot_ne_materialise_pas() {
        // UNWIND range(..) AS i CREATE (:M {k: i}) : ni lecture du graphe ni conflit.
        let unwind = Lo::Unwind(UnwindOp {
            expression: Ex::FunctionCall {
                name: "range".into(),
                args: vec![Ex::Literal(Value::Int64(1)), Ex::Literal(Value::Int64(9))],
                distinct: false,
            },
            variable: "i".into(),
            ordinality_var: None,
            offset_var: None,
            input: Box::new(Lo::Empty),
        });
        let create = Lo::CreateNode(CreateNodeOp {
            variable: "m".into(),
            labels: vec!["M".into()],
            properties: vec![("k".into(), Ex::Variable("i".into()))],
            input: Some(Box::new(unwind)),
        });
        assert!(entree_en_conflit(&create).is_none());
    }

    #[test]
    fn une_lecture_seule_ne_marque_rien() {
        let l = filtre(
            scan("b", "P"),
            bin(prop("b", "v"), BinaryOp::Eq, Ex::Literal(Value::Int64(0))),
        );
        assert!(entree_en_conflit(&l).is_none());
    }
}
