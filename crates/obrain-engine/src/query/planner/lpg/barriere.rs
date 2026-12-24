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
//! Une clause qui ne fait que lire ses lignes (projection, filtre, tri, agrégat) attend aussi,
//! sauf quand chaque entité n'a qu'une ligne : la sienne suffit alors
//! ([`lit_une_entite_que_d_autres_lignes_ecrivent`]).
//!
//! LIMITES. La décision porte sur le plan logique, pas sur le contenu du graphe.
//! Un sous-plan corrélé (`Apply`) est comparé à son entrée. Il lit ses propres écritures à
//! chaque ligne externe. `Join`, `LeftJoin` et `AntiJoin` mettent leur gauche avant leur
//! droite quand leurs effets se croisent. Un `EdgeScan` qui porte une entrée n'est pas
//! traité (aucun traducteur n'en fait). Une chaîne d'expansions n'est pas factorisée quand
//! elle lit ce que sa base écrit ([`chaine_en_conflit`]) : elle n'aurait pas de place pour
//! une barrière. Une entrée isolée est gardée en mémoire en entier, donc la mémoire croît
//! avec le nombre de lignes.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use obrain_common::utils::error::Result;
use obrain_core::execution::operators::{EagerOperator, Operator, PrealableOperator};

use super::genres::{Genre, Noms, noms_visibles};
use super::{Planner, Restituer};
use crate::query::plan::{
    AggregateOp, ExpandDirection, LogicalExpression as Ex, LogicalOperator as Lo,
    MapProjectionEntry, NodeScanOp, SortKey, SortOp,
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
    fn absorber(&mut self, autre: &Ens) {
        self.tout |= autre.tout;
        for nom in &autre.noms {
            if !self.noms.contains(nom) {
                self.noms.insert(nom.clone());
            }
        }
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

#[cfg(test)]
thread_local! {
    /// (test) Opérateurs dont l'empreinte propre a été lue par ce fil.
    static OPERATEURS_LUS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Ce qu'un sous-plan lit et ce qu'il écrit.
#[derive(Default, Debug)]
struct Empreinte {
    lit_noeuds: Ens,
    lit_aretes: Ens,
    lit_props: Ens,
    ecrit_noeuds: Ens,
    ecrit_aretes: Ens,
    ecrit_props: Ens,
    /// Sous-ensemble de `ecrit_props` : propriétés écrites sur des nœuds qui PEUVENT exister
    /// déjà (`SET`, `ON MATCH SET`, remplacement). Exclut les propriétés posées à la CRÉATION
    /// d'un nœud (`CREATE (:Z {k})`, clés d'appariement et `ON CREATE` d'un `MERGE`) : un nœud
    /// neuf n'a que les étiquettes qu'on lui donne, déjà comptées dans `ecrit_noeuds`.
    ecrit_props_existants: Ens,
}

impl Empreinte {
    fn lit_ce_que_ecrit(&self, autre: &Empreinte) -> bool {
        self.lit_noeuds.se_croise(&autre.ecrit_noeuds)
            || self.lit_aretes.se_croise(&autre.ecrit_aretes)
            || self.lit_props.se_croise(&autre.ecrit_props)
    }

    /// Comme `lit_ce_que_ecrit`, pour une lecture d'ensemble de nœuds (étiquette + propriétés
    /// d'un prédicat) : les propriétés posées sur des nœuds NEUFS ne la changent que si leur
    /// étiquette est lue, ce que `ecrit_noeuds` dit déjà.
    fn lecture_de_noeuds_croisee_par(&self, ecritures: &Empreinte) -> bool {
        self.lit_noeuds.se_croise(&ecritures.ecrit_noeuds)
            || self.lit_aretes.se_croise(&ecritures.ecrit_aretes)
            || self.lit_props.se_croise(&ecritures.ecrit_props_existants)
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
        self.ecrit_props_existants.tout = true;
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
                self.ecrit_props_existants.ajouter(k);
            }
            self.lire_expression(x);
        }
    }

    /// Comme `lire_paires(.., ecrit = true)`, pour des propriétés posées à la CRÉATION d'un
    /// nœud : comptées dans `ecrit_props`, pas dans `ecrit_props_existants`.
    fn lire_paires_a_la_creation(&mut self, v: &[(String, Ex)], lit: bool) {
        self.lire_paires(v, lit, false);
        for (k, _) in v {
            self.ecrit_props.ajouter(k);
        }
    }

    /// Ce que l'opérateur `op` lui-même lit et écrit, sans ses enfants.
    fn propre(&mut self, op: &Lo) {
        #[cfg(test)]
        OPERATEURS_LUS.with(|lus| lus.set(lus.get() + 1));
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
            // Un fichier, pas le graphe.
            Lo::LoadData(_) => {}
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
                self.lire_paires_a_la_creation(&c.properties, false);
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
                // `SET n += {…}` et `SET n = m` portent la clé « * » : des clés qu'on ne lit pas ici.
                if s.replace
                    || s.properties.is_empty()
                    || s.properties.iter().any(|(k, _)| k == "*")
                {
                    self.ecrit_props.tout = true;
                    self.ecrit_props_existants.tout = true;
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
                self.lire_paires_a_la_creation(&m.match_properties, true);
                self.lire_paires_a_la_creation(&m.on_create, false);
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
        // Sans récursion : une clause `CREATE` de mille éléments fait une chaîne de deux
        // mille opérateurs (obrain#586).
        let mut a_lire = vec![op];
        while let Some(op) = a_lire.pop() {
            self.propre(op);
            a_lire.extend(op.children());
        }
    }

    /// Ajoute à cette empreinte ce que `autre` lit et écrit.
    fn absorber(&mut self, autre: &Empreinte) {
        self.lit_noeuds.absorber(&autre.lit_noeuds);
        self.lit_aretes.absorber(&autre.lit_aretes);
        self.lit_props.absorber(&autre.lit_props);
        self.ecrit_noeuds.absorber(&autre.ecrit_noeuds);
        self.ecrit_aretes.absorber(&autre.ecrit_aretes);
        self.ecrit_props.absorber(&autre.ecrit_props);
        self.ecrit_props_existants
            .absorber(&autre.ecrit_props_existants);
    }
}

fn empreinte(op: &Lo) -> Empreinte {
    let mut e = Empreinte::default();
    e.descendre(op);
    e
}

/// L'adresse d'un opérateur du plan en cours : la clé de [`Empreintes`].
fn adresse(op: &Lo) -> usize {
    std::ptr::from_ref(op) as usize
}

/// L'empreinte de CHAQUE sous-plan du plan en cours de planification, calculée une fois.
///
/// `entree_en_conflit` compare chaque opérateur à l'empreinte de son entrée. La recalculer à
/// chaque opérateur relisait tout le sous-arbre : sur une chaîne de `n` écritures (un `CREATE`
/// de `n` éléments), `n²/2` lectures. Mesuré à 700 nœuds et 700 relations : 58 % des
/// instructions de la requête (obrain#586).
///
/// La clé est l'adresse de l'opérateur. Elle ne vaut que pour les opérateurs du plan lu par
/// [`Etat::initialiser`], que le planificateur emprunte et ne déplace pas, et que le temps de
/// le planifier : la table est vidée à la sortie ([`Etat::oublier_le_plan`]). Un opérateur
/// bâti en cours de route (réécriture, chaîne recomposée) n'y est pas, et ne peut pas y être
/// pris pour un autre : il vit à une adresse qu'aucun opérateur du plan n'occupe. Son
/// empreinte est calculée à la demande, comme avant.
#[derive(Default)]
struct Empreintes(HashMap<usize, Arc<Empreinte>>);

impl Empreintes {
    /// Les empreintes de tous les sous-plans de `racine`, des feuilles vers la racine.
    fn du_plan(racine: &Lo) -> Self {
        let mut du_haut_vers_le_bas = Vec::new();
        let mut a_lire = vec![racine];
        while let Some(op) = a_lire.pop() {
            du_haut_vers_le_bas.push(op);
            a_lire.extend(op.children());
        }
        let mut table = HashMap::with_capacity(du_haut_vers_le_bas.len());
        // Un enfant est toujours rangé après son parent : à rebours, il est connu avant lui.
        for op in du_haut_vers_le_bas.into_iter().rev() {
            let mut e = Empreinte::default();
            e.propre(op);
            for enfant in op.children() {
                let connue: &Arc<Empreinte> = &table[&adresse(enfant)];
                e.absorber(connue);
            }
            table.insert(adresse(op), Arc::new(e));
        }
        Self(table)
    }

    /// L'empreinte du sous-plan `op` : lue si `op` est du plan, calculée sinon.
    fn de(&self, op: &Lo) -> Arc<Empreinte> {
        match self.0.get(&adresse(op)) {
            Some(connue) => Arc::clone(connue),
            None => Arc::new(empreinte(op)),
        }
    }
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
    entree_en_conflit_avec(op, &Empreintes::default())
}

/// [`entree_en_conflit`], les empreintes des sous-plans étant lues dans `connues`.
fn entree_en_conflit_avec<'a>(op: &'a Lo, connues: &Empreintes) -> Option<&'a Lo> {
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
            return (connues.de(&c.subplan))
                .en_conflit_avec(&connues.de(&c.input))
                .then_some(&*c.input);
        }
        // Un tri isole lui-même ce qu'il lit ([`Planner::planifier_sous_un_tri`]).
        Lo::Project(_)
        | Lo::Return(_)
        | Lo::Filter(_)
        | Lo::Unwind(_)
        | Lo::Aggregate(_)
        | Lo::HorizontalAggregate(_) => {
            let entree = op.children().into_iter().next()?;
            return lit_une_entite_que_d_autres_lignes_ecrivent(op, entree).then_some(entree);
        }
        _ => return None,
    };
    empreinte_propre(op)
        .en_conflit_avec(&connues.de(entree))
        .then_some(entree)
}

/// La clause `op`, qui lit ses lignes sans rien écrire, lit-elle ce que d'autres lignes
/// d'`entree` peuvent encore écrire ?
///
/// Elle doit lire le graphe d'après TOUTES les écritures qui la précèdent. Quand chaque
/// entité n'a qu'une ligne, celle-ci suffit : `MATCH (n:X) SET n.t = 1 RETURN n.t` garde son
/// flux. Mais `MATCH (x)-[:S]->(b) SET b.t = x.k RETURN b.t` écrit `b` une fois par `x`, et
/// chaque lot lisait la valeur laissée par sa dernière ligne.
fn lit_une_entite_que_d_autres_lignes_ecrivent(op: &Lo, entree: &Lo) -> bool {
    let mut ecritures = Vec::new();
    ecritures_en_cours(entree, false, &mut ecritures);
    if ecritures.is_empty() {
        return false;
    }
    let mut lecture = empreinte_propre(op);
    let mut lues = HashSet::new();
    let connues = op
        .expressions()
        .into_iter()
        .all(|e| entites_lues(e, &mut lues));
    // Un `RETURN n` rend l'entité entière, telle qu'elle est quand sa ligne passe.
    if let Lo::Return(retour) = op {
        for item in &retour.items {
            if let Ex::Variable(nom) = &item.expression {
                lues.insert(nom);
                lecture.lit_noeuds.tout = true;
                lecture.lit_props.tout = true;
            }
        }
    }
    ecritures.retain(|ecriture| lecture.lit_ce_que_ecrit(&empreinte_propre(ecriture)));
    if ecritures.is_empty() {
        return false;
    }
    if !connues || lues.is_empty() || lues.contains("*") {
        return true;
    }
    // Un nombre, un texte, une carte n'ont pas d'entité à lire.
    let noms = noms_visibles(entree, &Noms::new());
    lues.retain(|nom| {
        !matches!(
            noms.get(*nom),
            Some(Genre::Valeur | Genre::Carte(..) | Genre::Liste(_) | Genre::Chemin | Genre::Nul)
        )
    });
    lues.into_iter().any(|lue| {
        ecritures.iter().any(|ecriture| match ecriture {
            // Une entité neuve n'est à aucune autre ligne.
            Lo::CreateNode(_) | Lo::CreateEdge(_) => false,
            autre => cible(autre) != Some(lue),
        }) || !a_une_ligne_par_entite(entree, lue)
    })
}

/// Les écritures d'`op` qui peuvent n'être pas finies quand sa première ligne sort.
/// `rejoue` : `op` est dans un sous-plan, joué une fois par ligne externe.
fn ecritures_en_cours<'a>(op: &'a Lo, rejoue: bool, vers: &mut Vec<&'a Lo>) {
    match op {
        // Lisent toute leur entrée avant de rendre une ligne.
        Lo::Aggregate(_) | Lo::Sort(_) if !rejoue => return,
        // Rend ses lignes d'un bloc, une fois jouée.
        Lo::CallProcedure(_) => return,
        Lo::Apply(apply) => {
            ecritures_en_cours(&apply.input, rejoue, vers);
            ecritures_en_cours(&apply.subplan, true, vers);
            return;
        }
        _ => {}
    }
    if ecrit(op) {
        vers.push(op);
    }
    for enfant in op.children() {
        ecritures_en_cours(enfant, rejoue, vers);
    }
}

/// Ajoute à `lues` les variables dont `e` lit une propriété ou une étiquette. Faux si une
/// sous-requête lit on ne sait quoi.
fn entites_lues<'a>(e: &'a Ex, lues: &mut HashSet<&'a str>) -> bool {
    match e {
        Ex::Property { variable, .. } | Ex::Labels(variable) => {
            lues.insert(variable);
        }
        Ex::MapProjection { base, .. } => {
            lues.insert(base);
        }
        Ex::FunctionCall { args, .. } => {
            lues.extend(args.iter().filter_map(nom_nu));
        }
        Ex::IndexAccess { base, .. } => lues.extend(nom_nu(base)),
        Ex::ExistsSubquery(_)
        | Ex::CountSubquery(_)
        | Ex::ValueSubquery(_)
        | Ex::PatternComprehension { .. } => return false,
        _ => {}
    }
    let par_element = match e {
        Ex::ListComprehension {
            filter_expr,
            map_expr,
            ..
        } => vec![filter_expr.as_deref(), Some(&**map_expr)],
        Ex::ListPredicate { predicate, .. } => vec![Some(&**predicate)],
        Ex::Reduce { expression, .. } => vec![Some(&**expression)],
        _ => Vec::new(),
    };
    (e.sur_la_ligne().into_iter())
        .chain(par_element.into_iter().flatten())
        .all(|partie| entites_lues(partie, lues))
}

fn nom_nu(e: &Ex) -> Option<&str> {
    match e {
        Ex::Variable(nom) => Some(nom),
        _ => None,
    }
}

/// L'entité que vise une écriture.
fn cible(ecriture: &Lo) -> Option<&str> {
    match ecriture {
        Lo::SetProperty(c) => Some(&c.variable),
        Lo::AddLabel(c) => Some(&c.variable),
        Lo::RemoveLabel(c) => Some(&c.variable),
        Lo::Merge(c) => Some(&c.variable),
        Lo::MergeRelationship(c) => Some(&c.variable),
        Lo::DeleteNode(c) => Some(&c.variable),
        Lo::DeleteEdge(c) => Some(&c.variable),
        _ => None,
    }
}

/// Chaque entité que nomme `nom` a-t-elle au plus une ligne à la sortie d'`op` ? Faux quand
/// le plan ne le prouve pas.
fn a_une_ligne_par_entite(op: &Lo, nom: &str) -> bool {
    let dans = |entree: &Lo| a_une_ligne_par_entite(entree, nom);
    let projetee = |expression: &Ex, alias: &Option<String>, entree: &Lo| match nom_nu(expression) {
        Some(source) if alias.as_deref().unwrap_or(source) == nom => {
            Some(a_une_ligne_par_entite(entree, source))
        }
        _ => None,
    };
    match op {
        Lo::NodeScan(scan) => scan.input.is_none() && scan.variable == nom,
        Lo::CreateNode(c) => c.variable == nom || c.input.as_deref().is_some_and(dans),
        Lo::CreateEdge(c) => c.variable.as_deref() == Some(nom) || dans(&c.input),
        // Une relation ne sort que d'un nœud, et n'entre que dans un.
        Lo::Expand(saut) => {
            saut.edge_variable.as_deref() == Some(nom)
                && saut.direction != ExpandDirection::Both
                && saut.une_seule_relation()
                && a_une_ligne_par_entite(&saut.input, &saut.from_variable)
        }
        Lo::Filter(_)
        | Lo::Limit(_)
        | Lo::Skip(_)
        | Lo::Sort(_)
        | Lo::Distinct(_)
        | Lo::SetProperty(_)
        | Lo::AddLabel(_)
        | Lo::RemoveLabel(_)
        | Lo::DeleteNode(_)
        | Lo::DeleteEdge(_) => op.children().into_iter().all(dans),
        Lo::Project(p) => (p.projections.iter())
            .find_map(|x| projetee(&x.expression, &x.alias, &p.input))
            .unwrap_or_else(|| p.pass_through_input && dans(&p.input)),
        // Un sous-plan fermé par un agrégat sans clé rend une ligne par ligne externe.
        Lo::Apply(apply) => {
            matches!(&*apply.subplan, Lo::Aggregate(a) if a.group_by.is_empty())
                && dans(&apply.input)
        }
        _ => false,
    }
}

/// Une chaîne d'expansions se planifie d'un bloc, sans place pour une barrière. L'une d'elles
/// lit-elle ce que la base de la chaîne écrit ?
pub(super) fn chaine_en_conflit(chaine: &Lo) -> bool {
    let mut lecture = Empreinte::default();
    let mut op = chaine;
    while let Lo::Expand(saut) = op {
        lecture.propre(op);
        op = &saut.input;
    }
    lecture.lit_ce_que_ecrit(&empreinte(op))
}

/// L'agrégat `agregat` doit-il attendre que son entrée soit allée au bout ?
fn agregat_en_conflit(agregat: &AggregateOp) -> bool {
    entree_en_conflit(&Lo::Aggregate(agregat.clone())).is_some()
}

/// Le balayage `scan`, qui porte une entrée, lit-il ce que cette entrée écrit ? Il lit des
/// nœuds d'une étiquette, et la suite lit leurs propriétés : toute écriture de propriété,
/// d'étiquette concernée ou de suppression compte. Aucune copie du balayage.
fn scan_en_conflit(scan: &NodeScanOp) -> bool {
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

/// Le filtre `filter`, posé sur un balayage d'étiquette, lit-il quelque chose que `ecritures`
/// (ce que le plan entier écrit) change ? Faux pour toute autre forme d'entrée : le chemin
/// ordinaire s'applique. Décision pure, testée sans planificateur.
fn filtre_sans_croisement(filter: &crate::query::plan::FilterOp, ecritures: &Empreinte) -> bool {
    let Lo::NodeScan(scan) = filter.input.as_ref() else {
        return false;
    };
    let mut lecture = Empreinte::default();
    match &scan.label {
        Some(l) => lecture.lit_noeuds.ajouter(l),
        None => lecture.lit_noeuds.tout = true,
    }
    lecture.lire_expression(&filter.predicate);
    !lecture.lecture_de_noeuds_croisee_par(ecritures)
}

/// `op` lui-même écrit-il ?
fn ecrit(op: &Lo) -> bool {
    let e = empreinte_propre(op);
    !(e.ecrit_noeuds.vide() && e.ecrit_aretes.vide() && e.ecrit_props.vide())
}

/// Combien d'écritures porte le plan (une variante non analysée compte pour une).
fn compter_ecritures(op: &Lo) -> usize {
    let mut ecritures = 0;
    let mut a_lire = vec![op];
    while let Some(op) = a_lire.pop() {
        ecritures += usize::from(ecrit(op));
        a_lire.extend(op.children());
    }
    ecritures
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
    /// Ce que TOUTES les écritures du plan écrivent (seuls les champs `ecrit_*` servent).
    ecrit_par_le_plan: std::cell::RefCell<Empreinte>,
    /// Le plan lu à la racine n'écrit rien : aucune lecture n'y croise une écriture, et aucun
    /// opérateur n'a à être analysé. Faux tant qu'aucune racine n'a été lue.
    lecture_seule: std::cell::Cell<bool>,
    /// Les empreintes des sous-plans du plan en cours, s'il écrit. Vide hors planification.
    empreintes: std::cell::RefCell<Empreintes>,
}

impl Etat {
    /// À la racine d'un plan.
    pub(super) fn initialiser(&self, racine: &Lo) {
        self.entree.set(None);
        self.ecrivains_au_dessus.set(0);
        self.rejeu.set(0);
        // Une lecture, le cas de loin le plus courant, se reconnaît en une passe.
        let ecrit = empreinte(racine);
        let lecture_seule =
            ecrit.ecrit_noeuds.vide() && ecrit.ecrit_aretes.vide() && ecrit.ecrit_props.vide();
        let (ecritures, empreintes) = if lecture_seule {
            (0, Empreintes::default())
        } else {
            (compter_ecritures(racine), Empreintes::du_plan(racine))
        };
        self.lecture_seule.set(lecture_seule);
        self.ecritures_du_plan.set(ecritures);
        *self.ecrit_par_le_plan.borrow_mut() = ecrit;
        *self.empreintes.borrow_mut() = empreintes;
    }

    /// À la sortie du plan lu par [`Self::initialiser`] : ses adresses ne valent plus rien.
    pub(super) fn oublier_le_plan(&self) {
        *self.empreintes.borrow_mut() = Empreintes::default();
    }

    /// Le plan en cours n'écrit rien. La barrière ordonne des lectures et des écritures : sans
    /// écriture, elle n'a rien à chercher. Ses analyses coûtaient 11 % des instructions d'une
    /// lecture ponctuelle (obrain#189).
    pub(super) fn lecture_seule(&self) -> bool {
        self.lecture_seule.get()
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
    /// [`agregat_en_conflit`], que rien n'a à chercher dans un plan qui n'écrit pas.
    pub(super) fn agregat_en_conflit(&self, agregat: &AggregateOp) -> bool {
        !self.barriere.lecture_seule() && agregat_en_conflit(agregat)
    }

    /// [`scan_en_conflit`], que rien n'a à chercher dans un plan qui n'écrit pas.
    pub(super) fn scan_en_conflit(&self, scan: &NodeScanOp) -> bool {
        !self.barriere.lecture_seule() && scan_en_conflit(scan)
    }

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

    /// Planifie `entree`, que lisent un tri et, s'il est posé dessous, la projection qu'il
    /// trie. Elle va au bout avant qu'ils ne commencent, si l'un d'eux lit ce que d'autres
    /// lignes peuvent encore y écrire : ses clés se calculent au fil des lignes.
    pub(super) fn planifier_sous_un_tri(
        &self,
        cles: &[SortKey],
        projection: Option<&Lo>,
        entree: &Lo,
    ) -> Result<(Box<dyn Operator>, Vec<String>)> {
        let (physique, colonnes) = self.plan_ou_ligne_vide(entree)?;
        let attend = self.barriere.ecritures_du_plan.get() > 0 && {
            let tri = Lo::Sort(SortOp {
                keys: cles.to_vec(),
                input: Box::new(Lo::Empty),
            });
            (std::iter::once(&tri).chain(projection))
                .any(|op| lit_une_entite_que_d_autres_lignes_ecrivent(op, entree))
        };
        if !attend {
            return Ok((physique, colonnes));
        }
        let (eager, _prise) = EagerOperator::new(physique, None);
        Ok((Box::new(eager), colonnes))
    }

    /// Marque la nature de l'entrée de `op` si `op` croise ce qu'elle fait, et compte `op`
    /// parmi les écritures au-dessus de ce qu'il planifie. Restitué à la sortie, erreur
    /// comprise. Pas pour une chaîne d'expansions factorisée (elle planifie sa base elle-même).
    pub(super) fn marquer_entree(&self, op: &Lo) -> GardeBarriere<'_> {
        let b = &self.barriere;
        if b.lecture_seule() {
            return GardeBarriere {
                _marque: None,
                _ecrivain: None,
            };
        }
        let ecrivain = ecrit(op)
            .then(|| Restituer::poser(&b.ecrivains_au_dessus, b.ecrivains_au_dessus.get() + 1));
        let marque = if self.chaine_factorisee(op) {
            None
        } else {
            entree_en_conflit_avec(op, &b.empreintes.borrow())
                .map(|entree| Restituer::poser(&b.entree, Some(std::mem::discriminant(entree))))
        };
        GardeBarriere {
            _marque: marque,
            _ecrivain: ecrivain,
        }
    }

    /// `op` termine-t-il une chaîne d'expansions planifiée d'un bloc ? Le chemin factorisé ne
    /// connaît pas le bras externe d'une expansion : avec un registre de bases, il perdrait des
    /// arêtes. Un saut qui rejoint un nœud déjà lié se planifie seul, pour le savoir.
    pub(super) fn chaine_factorisee(&self, op: &Lo) -> bool {
        self.factorized_execution
            && self.session_context.base_registry.is_none()
            && Self::count_expand_chain(op).0 >= 2
            && !matches!(op, Lo::Expand(saut) if self.fermeture(saut).is_some())
            && (self.barriere.lecture_seule() || !chaine_en_conflit(op))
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

    /// Variante de [`Self::lecture_precoce_permise`] pour un `Filter` posé sur un balayage
    /// d'étiquette : l'index lu à la planification est aussi exact quand AUCUNE écriture du
    /// plan (au-dessus ou non) n'écrit ce que ce filtre lit — les nœuds de l'étiquette et les
    /// propriétés de son prédicat. Hors rejeu. Toute forme non analysée lit « tout » et
    /// retombe sur le chemin ordinaire (`SET a.k` puis `MATCH (b {k})`, création d'un nœud de
    /// la même étiquette, suppression, procédure…). Rien n'est exécuté à la planification.
    pub(super) fn lecture_precoce_filtre_permise(
        &self,
        filter: &crate::query::plan::FilterOp,
    ) -> bool {
        if self.lecture_precoce_permise() {
            return true;
        }
        if self.barriere.rejeu.get() != 0 {
            return false;
        }
        filtre_sans_croisement(filter, &self.barriere.ecrit_par_le_plan.borrow())
    }

    /// `gauche` va au bout avant que `droite` ne soit construite (jointure à hachage).
    pub(super) fn gauche_avant_droite(
        &self,
        gauche: &Lo,
        droite: &Lo,
        op_gauche: Box<dyn Operator>,
        op_droite: Box<dyn Operator>,
    ) -> (Box<dyn Operator>, Box<dyn Operator>) {
        if self.barriere.lecture_seule() || !jointure_en_conflit(gauche, droite) {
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
        if self.barriere.lecture_seule() || !jointure_en_conflit(gauche, droite) {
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

    /// Un plan qui n'écrit rien se reconnaît à sa racine, pas avant : un planificateur qui n'a
    /// lu aucune racine analyse tout.
    #[test]
    fn une_lecture_se_reconnait_a_la_racine() {
        let etat = Etat::default();
        assert!(!etat.lecture_seule());
        let un = Ex::Literal(Value::Int64(1));
        etat.initialiser(&filtre(
            scan("a", "P"),
            bin(prop("a", "k"), BinaryOp::Eq, un),
        ));
        assert!(etat.lecture_seule());
        assert_eq!(etat.ecritures_du_plan.get(), 0);
        assert!(etat.ecrit_par_le_plan.borrow().ecrit_props.vide());
        // Une écriture, où qu'elle soit, et la barrière reprend ses analyses.
        etat.initialiser(&filtre(set(scan("b", "P"), "k"), prop("b", "k")));
        assert!(!etat.lecture_seule());
        assert_eq!(etat.ecritures_du_plan.get(), 1);
        assert!(!etat.ecrit_par_le_plan.borrow().ecrit_props.vide());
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

    /// Tous les opérateurs d'un plan, racine comprise.
    fn tous(racine: &Lo) -> Vec<&Lo> {
        let mut vus = Vec::new();
        let mut a_lire = vec![racine];
        while let Some(op) = a_lire.pop() {
            vus.push(op);
            a_lire.extend(op.children());
        }
        vus
    }

    /// `CREATE (n0:L0), (n1:L1), …` : une chaîne de `n` créations, chacune sur la précédente.
    fn creations(n: usize, etiquette: impl Fn(usize) -> String) -> Lo {
        (0..n).fold(Lo::Empty, |entree, i| {
            Lo::CreateNode(CreateNodeOp {
                variable: format!("n{i}"),
                labels: vec![etiquette(i)],
                properties: vec![("i".into(), Ex::Literal(Value::Int64(i as i64)))],
                input: Some(Box::new(entree)),
            })
        })
    }

    /// La table rend, pour chaque opérateur d'un plan, la décision que rend le calcul direct.
    #[test]
    fn les_empreintes_connues_rendent_les_memes_decisions() {
        let lit_v = bin(prop("b", "v"), BinaryOp::Eq, Ex::Literal(Value::Int64(0)));
        let plans = [
            // Une lecture qui croise l'écriture posée dessus, puis une qui ne la croise pas.
            set(filtre(scan("b", "P"), lit_v.clone()), "v"),
            set(filtre(scan("b", "P"), lit_v.clone()), "autre"),
            // Deux écritures l'une sur l'autre, et un filtre entre elles.
            set(filtre(set(scan("b", "P"), "v"), lit_v.clone()), "w"),
            set(set(filtre(scan("b", "P"), lit_v), "w"), "v"),
            // Des créations en chaîne : rien ne s'y croise.
            creations(40, |i| format!("L{}", i % 3)),
        ];
        for plan in &plans {
            let connues = Empreintes::du_plan(plan);
            for op in tous(plan) {
                let directe = entree_en_conflit(op).map(adresse);
                let lue = entree_en_conflit_avec(op, &connues).map(adresse);
                assert_eq!(lue, directe, "{op:?}");
                // Et l'empreinte lue est celle du sous-plan, pas d'un autre.
                assert_eq!(
                    format!("{:?}", trier(&connues.de(op))),
                    format!("{:?}", trier(&empreinte(op))),
                    "{op:?}"
                );
            }
        }
    }

    /// Une empreinte dans un ordre fixe, pour la comparer.
    fn trier(e: &Empreinte) -> Vec<(bool, Vec<&String>)> {
        [
            &e.lit_noeuds,
            &e.lit_aretes,
            &e.lit_props,
            &e.ecrit_noeuds,
            &e.ecrit_aretes,
            &e.ecrit_props,
            &e.ecrit_props_existants,
        ]
        .map(|ens| {
            let mut noms: Vec<&String> = ens.noms.iter().collect();
            noms.sort();
            (ens.tout, noms)
        })
        .to_vec()
    }

    /// Un opérateur qui n'est pas du plan lu n'est pas pris pour un autre : son empreinte est
    /// calculée, pas lue à l'adresse d'un voisin.
    #[test]
    fn un_operateur_hors_du_plan_est_calcule() {
        let plan = set(scan("b", "P"), "v");
        let connues = Empreintes::du_plan(&plan);
        let ailleurs = set(scan("c", "Q"), "w");
        assert!(connues.de(&ailleurs).ecrit_props.noms.contains("w"));
        assert!(!connues.de(&ailleurs).ecrit_props.noms.contains("v"));
        assert!(
            Empreintes::default()
                .de(&plan)
                .ecrit_props
                .noms
                .contains("v")
        );
    }

    /// Le coût : sur une chaîne de `n` écritures, chaque opérateur est lu un nombre de fois
    /// qui ne dépend pas de `n`. Sans la table, chaque décision relisait tout le sous-arbre :
    /// `n²/2` lectures (obrain#586).
    #[test]
    fn une_chaine_d_ecritures_se_lit_en_temps_lineaire() {
        let lus_pour = |n: usize, avec_la_table: bool| {
            let plan = creations(n, |_| "X".into());
            let chaine = tous(&plan);
            OPERATEURS_LUS.with(|lus| lus.set(0));
            let connues = if avec_la_table {
                Empreintes::du_plan(&plan)
            } else {
                Empreintes::default()
            };
            for op in chaine {
                assert!(entree_en_conflit_avec(op, &connues).is_none());
            }
            OPERATEURS_LUS.with(std::cell::Cell::get)
        };
        // `n` créations et la feuille vide : une lecture pour la table, une par décision.
        assert_eq!(lus_pour(100, true), 201);
        assert_eq!(lus_pour(1_000, true), 2_001);
        // Sans elle : la somme des hauteurs.
        assert_eq!(lus_pour(100, false), 100 + 100 * 101 / 2);
    }

    /// Mille étiquettes différentes : chaque sous-plan garde les siennes, et rien que les
    /// siennes.
    #[test]
    fn chaque_sous_plan_garde_ses_etiquettes() {
        let plan = creations(1_000, |i| format!("L{i}"));
        let connues = Empreintes::du_plan(&plan);
        let chaine = tous(&plan);
        // `chaine[0]` est la racine (la dernière création), `chaine[999]` la première.
        assert_eq!(connues.de(chaine[0]).ecrit_noeuds.noms.len(), 1_000);
        assert_eq!(connues.de(chaine[990]).ecrit_noeuds.noms.len(), 10);
        assert!(connues.de(chaine[999]).ecrit_noeuds.noms.contains("L0"));
        assert!(!connues.de(chaine[999]).ecrit_noeuds.noms.contains("L1"));
    }
}

/// Conflits et indépendances entre clauses, forme par forme : chaque test dit ce qu'une clause
/// lit ou écrit, puis vérifie qu'elle croise (ou non) ce que fait sa voisine. Aucun graphe.
#[cfg(test)]
mod tests_conflits {
    use super::*;
    use crate::query::plan::{
        AddLabelOp, AggregateFunction, ApplyOp, BinaryOp, BindOp, CallProcedureOp, CreateEdgeOp,
        CreateExternalEdgeOp, CreateNodeOp, DeleteEdgeOp, DeleteNodeOp, EdgeScanOp, EntityKind,
        ExpandDirection, ExpandOp, FilterOp, HorizontalAggregateOp, JoinCondition, JoinOp,
        JoinType, LeftJoinOp, MapCollectOp, MergeOp, MultiWayJoinOp, PathMode, RemoveLabelOp,
        SetPropertyOp, ShortestPathOp,
    };
    use obrain_common::types::Value;
    use obrain_core::execution::operators::AggregateSemantics;

    fn entier(i: i64) -> Ex {
        Ex::Literal(Value::Int64(i))
    }

    fn prop(cle: &str) -> Ex {
        Ex::Property {
            variable: "b".into(),
            property: cle.into(),
        }
    }

    fn egal(cle: &str) -> Ex {
        Ex::Binary {
            left: Box::new(prop(cle)),
            op: BinaryOp::Eq,
            right: Box::new(entier(1)),
        }
    }

    fn scan(label: Option<&str>, entree: Option<Lo>) -> NodeScanOp {
        NodeScanOp {
            variable: "b".into(),
            label: label.map(Into::into),
            input: entree.map(Box::new),
            pushdown_hint: None,
        }
    }

    fn noeuds(label: &str) -> Lo {
        Lo::NodeScan(scan(Some(label), None))
    }

    fn filtre(entree: Lo, predicat: Ex) -> Lo {
        Lo::Filter(FilterOp {
            predicate: predicat,
            input: Box::new(entree),
            pushdown_hint: None,
        })
    }

    fn pose(entree: Lo, cle: &str) -> Lo {
        Lo::SetProperty(SetPropertyOp {
            variable: "b".into(),
            properties: vec![(cle.into(), entier(1))],
            replace: false,
            is_edge: false,
            remove: false,
            input: Box::new(entree),
        })
    }

    fn pose_en_remplacant(entree: Lo) -> Lo {
        Lo::SetProperty(SetPropertyOp {
            variable: "b".into(),
            properties: vec![("k".into(), entier(1))],
            replace: true,
            is_edge: false,
            remove: false,
            input: Box::new(entree),
        })
    }

    fn etiquette(entree: Lo, label: &str) -> Lo {
        Lo::AddLabel(AddLabelOp {
            variable: "b".into(),
            labels: vec![label.into()],
            input: Box::new(entree),
        })
    }

    fn arete_creee(entree: Lo, type_: &str) -> Lo {
        Lo::CreateEdge(CreateEdgeOp {
            variable: None,
            from_variable: "a".into(),
            to_variable: "b".into(),
            edge_type: type_.into(),
            properties: vec![],
            input: Box::new(entree),
        })
    }

    fn parcours(entree: Lo, types: &[&str]) -> Lo {
        Lo::Expand(ExpandOp {
            from_variable: "b".into(),
            to_variable: "c".into(),
            edge_variable: None,
            direction: ExpandDirection::Outgoing,
            edge_types: types.iter().map(|t| (*t).to_string()).collect(),
            min_hops: 1,
            max_hops: Some(1),
            repeated: false,
            input: Box::new(entree),
            path_alias: None,
            path_mode: PathMode::Walk,
            backwards: false,
        })
    }

    fn balayage_aretes(types: &[&str]) -> Lo {
        Lo::EdgeScan(EdgeScanOp {
            variable: "r".into(),
            edge_types: types.iter().map(|t| (*t).to_string()).collect(),
            input: None,
        })
    }

    fn en_conflit(consommateur: &Lo) -> bool {
        entree_en_conflit(consommateur).is_some()
    }

    /// Ce que lit une expression, vu depuis une pose de propriété : `Some(true)` si elle croise
    /// la clé écrite, et on vérifie aussi qu'une autre clé ne la croise pas.
    fn lit_la_cle(expression: Ex) -> bool {
        let croise = en_conflit(&pose(filtre(noeuds("P"), expression.clone()), "k"));
        let independant = !en_conflit(&pose(filtre(noeuds("P"), expression), "autre"));
        assert!(
            !croise || independant,
            "une expression qui ne lit que `k` ne doit pas croiser l'écriture de `autre`"
        );
        croise
    }

    #[test]
    fn chaque_forme_d_expression_lit_ses_proprietes() {
        let formes = vec![
            Ex::List(vec![prop("k")]),
            Ex::Map(vec![("x".into(), prop("k"))]),
            Ex::SliceAccess {
                base: Box::new(Ex::List(vec![prop("k")])),
                start: Some(Box::new(entier(0))),
                end: Some(Box::new(prop("k"))),
            },
            Ex::Case {
                operand: Some(Box::new(prop("k"))),
                when_clauses: vec![(entier(1), entier(2))],
                else_clause: None,
            },
            Ex::Case {
                operand: None,
                when_clauses: vec![(egal("k"), entier(2))],
                else_clause: Some(Box::new(entier(3))),
            },
            Ex::Case {
                operand: None,
                when_clauses: vec![(entier(1), prop("k"))],
                else_clause: Some(Box::new(prop("k"))),
            },
            Ex::ListComprehension {
                variable: "x".into(),
                list_expr: Box::new(Ex::List(vec![prop("k")])),
                filter_expr: Some(Box::new(egal("k"))),
                map_expr: Box::new(entier(1)),
            },
            Ex::ListComprehension {
                variable: "x".into(),
                list_expr: Box::new(Ex::List(vec![])),
                filter_expr: None,
                map_expr: Box::new(prop("k")),
            },
            Ex::ListPredicate {
                kind: crate::query::plan::ListPredicateKind::Any,
                variable: "x".into(),
                list_expr: Box::new(Ex::List(vec![prop("k")])),
                predicate: Box::new(entier(1)),
            },
            Ex::ListPredicate {
                kind: crate::query::plan::ListPredicateKind::All,
                variable: "x".into(),
                list_expr: Box::new(Ex::List(vec![])),
                predicate: Box::new(egal("k")),
            },
            Ex::Reduce {
                accumulator: "a".into(),
                initial: Box::new(prop("k")),
                variable: "x".into(),
                list: Box::new(Ex::List(vec![])),
                expression: Box::new(entier(1)),
            },
            Ex::Reduce {
                accumulator: "a".into(),
                initial: Box::new(entier(0)),
                variable: "x".into(),
                list: Box::new(Ex::List(vec![prop("k")])),
                expression: Box::new(prop("k")),
            },
            Ex::MapProjection {
                base: "b".into(),
                entries: vec![MapProjectionEntry::PropertySelector("k".into())],
            },
            Ex::MapProjection {
                base: "b".into(),
                entries: vec![MapProjectionEntry::LiteralEntry("x".into(), prop("k"))],
            },
        ];
        for (i, forme) in formes.into_iter().enumerate() {
            assert!(lit_la_cle(forme), "forme n° {i} : la clé lue n'est pas vue");
        }
    }

    #[test]
    fn les_formes_non_bornables_lisent_tout() {
        // Toutes les propriétés : croise n'importe quelle clé écrite.
        let toutes = Ex::MapProjection {
            base: "b".into(),
            entries: vec![MapProjectionEntry::AllProperties],
        };
        assert!(en_conflit(&pose(filtre(noeuds("P"), toutes), "nimporte")));
        // Une sous-requête : toutes les lectures de son plan, et ce qu'elle lit croise.
        let existe = Ex::ExistsSubquery(Box::new(parcours(noeuds("P"), &["T"])));
        assert!(en_conflit(&arete_creee(filtre(noeuds("P"), existe), "T")));
        let compte = Ex::CountSubquery(Box::new(noeuds("P")));
        assert!(en_conflit(&pose(filtre(noeuds("P"), compte), "k")));
        let valeur = Ex::ValueSubquery(Box::new(noeuds("P")));
        assert!(en_conflit(&pose(filtre(noeuds("P"), valeur), "k")));
        let comprehension = Ex::PatternComprehension {
            subplan: Box::new(parcours(noeuds("P"), &["T"])),
            projection: Box::new(prop("k")),
        };
        assert!(en_conflit(&pose(filtre(noeuds("P"), comprehension), "k")));
    }

    #[test]
    fn les_etiquettes_lues_ne_croisent_que_les_etiquettes_ecrites() {
        let labels = Ex::Labels("b".into());
        // `labels(b)` lit les étiquettes : elle croise un ajout d'étiquette…
        assert!(en_conflit(&etiquette(
            filtre(noeuds("P"), labels.clone()),
            "Z"
        )));
        // …et pas une pose de propriété, qui n'en change aucune.
        assert!(!en_conflit(&pose(filtre(noeuds("P"), labels), "k")));
    }

    #[test]
    fn une_etiquette_retiree_croise_la_lecture_de_cette_etiquette_seulement() {
        let retire = |entree: Lo, label: &str| {
            Lo::RemoveLabel(RemoveLabelOp {
                variable: "b".into(),
                labels: vec![label.into()],
                input: Box::new(entree),
            })
        };
        assert!(en_conflit(&retire(noeuds("P"), "P")));
        assert!(!en_conflit(&retire(noeuds("P"), "Q")));
        // Le retrait, devenu l'entrée d'un parcours, change ce que celui-ci peut lire.
        assert!(!en_conflit(&parcours(retire(noeuds("P"), "Q"), &["T"])));
    }

    #[test]
    fn les_types_d_arete_lus_ne_croisent_que_les_types_ecrits() {
        let lecture = |types: &[&str]| balayage_aretes(types);
        assert!(en_conflit(&arete_creee(lecture(&["T"]), "T")));
        assert!(!en_conflit(&arete_creee(lecture(&["T"]), "U")));
        // Aucun type nommé : toutes les arêtes.
        assert!(en_conflit(&arete_creee(lecture(&[]), "U")));
        // Un plus court chemin lit ses types, comme un parcours.
        let chemin = |types: &[&str]| {
            Lo::ShortestPath(ShortestPathOp {
                input: Box::new(noeuds("P")),
                source_var: "a".into(),
                target_var: "b".into(),
                edge_types: types.iter().map(|t| (*t).to_string()).collect(),
                direction: ExpandDirection::Outgoing,
                path_alias: "p".into(),
                edge_variable: None,
                all_paths: false,
                selection: Default::default(),
                min_hops: 1,
                max_hops: None,
            })
        };
        assert!(en_conflit(&arete_creee(chemin(&["T"]), "T")));
        assert!(!en_conflit(&arete_creee(chemin(&["T"]), "U")));
    }

    #[test]
    fn une_arete_supprimee_croise_toute_lecture_d_aretes() {
        let supprime = |entree: Lo| {
            Lo::DeleteEdge(DeleteEdgeOp {
                variable: "r".into(),
                input: Box::new(entree),
            })
        };
        // La suppression est elle-même la clause : elle croise ce que son entrée lit.
        assert!(en_conflit(&supprime(balayage_aretes(&["T"]))));
        assert!(!en_conflit(&supprime(noeuds("P"))));
        // Devenue l'entrée d'un parcours, elle croise ce qu'il lit, quel que soit le type.
        assert!(en_conflit(&parcours(supprime(noeuds("P")), &["U"])));
    }

    #[test]
    fn une_arete_externe_creee_croise_toute_lecture_d_aretes() {
        let externe = Lo::CreateExternalEdge(CreateExternalEdgeOp {
            from_variable: "b".into(),
            edge_type: "T".into(),
            to_host: None,
            to_store: "autre".into(),
            to_key: "1".into(),
            merge: false,
            input: Box::new(noeuds("P")),
        });
        assert!(en_conflit(&parcours(externe, &["U"])));
    }

    #[test]
    fn un_noeud_supprime_lit_les_aretes_et_ecrit_les_noeuds() {
        let supprime = |detach: bool, entree: Lo| {
            Lo::DeleteNode(DeleteNodeOp {
                variable: "b".into(),
                detach,
                input: Box::new(entree),
            })
        };
        // Sans DETACH : la clause lit les relations, donc croise leur création.
        assert!(en_conflit(&supprime(false, arete_creee(noeuds("P"), "T"))));
        // Avec DETACH, elle les écrit aussi : un parcours placé avant elle les voit disparaître.
        assert!(en_conflit(&supprime(true, parcours(noeuds("P"), &["T"]))));
        // Un nœud supprimé était lu par la clause d'avant : elle va d'abord au bout.
        assert!(en_conflit(&supprime(true, noeuds("P"))));
    }

    #[test]
    fn un_remplacement_de_proprietes_croise_toute_lecture_de_propriete() {
        // `SET b = {…}` réécrit tout : une clé lue plus bas, quelle qu'elle soit, est concernée.
        // Une lecture de `zz` en amont d'une pose de `k` : clés distinctes, pas de croisement.
        let lecteur = pose(filtre(noeuds("P"), egal("zz")), "k");
        assert!(!en_conflit(&lecteur));
        let apres = |ecrit: Lo| {
            Lo::SetProperty(SetPropertyOp {
                variable: "b".into(),
                properties: vec![("v".into(), prop("zz"))],
                replace: false,
                is_edge: false,
                remove: false,
                input: Box::new(ecrit),
            })
        };
        assert!(en_conflit(&apres(pose_en_remplacant(noeuds("P")))));
        // Une pose ordinaire d'une autre clé ne la croise pas.
        assert!(!en_conflit(&apres(pose(noeuds("P"), "k"))));
    }

    #[test]
    fn un_noeud_sans_etiquette_croise_un_balayage_sans_etiquette_seulement() {
        let cree = |labels: &[&str]| {
            Lo::CreateNode(CreateNodeOp {
                variable: "n".into(),
                labels: labels.iter().map(|l| (*l).to_string()).collect(),
                properties: vec![],
                input: None,
            })
        };
        let balaie = |label: Option<&str>, entree: Lo| scan_en_conflit(&scan(label, Some(entree)));
        assert!(balaie(None, cree(&[])));
        assert!(balaie(None, cree(&["Q"])));
        // Un balayage d'une étiquette ne voit pas un nœud sans cette étiquette…
        assert!(!balaie(Some("P"), cree(&["Q"])));
        assert!(!balaie(Some("P"), cree(&[])));
        // …mais il voit celui qui la porte.
        assert!(balaie(Some("P"), cree(&["P"])));
    }

    #[test]
    fn un_balayage_sans_entree_n_a_rien_a_attendre() {
        assert!(!scan_en_conflit(&scan(Some("P"), None)));
        assert!(!scan_en_conflit(&scan(None, None)));
        // Une entrée qui ne fait que lire n'a rien à faire attendre.
        assert!(!scan_en_conflit(&scan(Some("P"), Some(noeuds("P")))));
        // Une entrée qui écrit une propriété, si.
        assert!(scan_en_conflit(&scan(
            Some("P"),
            Some(pose(noeuds("P"), "k"))
        )));
    }

    #[test]
    fn un_merge_lit_et_ecrit_ce_qu_il_apparie() {
        let merge = |labels: &[&str], entree: Lo| {
            Lo::Merge(MergeOp {
                variable: "m".into(),
                labels: labels.iter().map(|l| (*l).to_string()).collect(),
                match_properties: vec![("k".into(), entier(1))],
                on_create: vec![],
                on_match: vec![],
                created_flag: None,
                input: Box::new(entree),
            })
        };
        // Un MERGE sans étiquette apparie n'importe quel nœud : il croise tout ajout d'étiquette.
        assert!(en_conflit(&etiquette(merge(&[], noeuds("P")), "Z")));
        // Avec une étiquette, il ne croise que cette étiquette.
        assert!(en_conflit(&etiquette(merge(&["M"], noeuds("P")), "M")));
        assert!(!en_conflit(&etiquette(merge(&["M"], noeuds("P")), "Z")));
        // Il apparie par propriété : la clé de son motif est lue ET écrite.
        assert!(en_conflit(&merge(&["M"], pose(noeuds("P"), "k"))));
        assert!(!en_conflit(&merge(&["M"], pose(noeuds("P"), "autre"))));
        // Un MERGE qui peut créer des `M` croise un balayage de `M` placé avant lui.
        assert!(en_conflit(&merge(&["M"], noeuds("M"))));
        assert!(!en_conflit(&merge(&["M"], noeuds("P"))));
    }

    #[test]
    fn une_procedure_lit_et_ecrit_tout() {
        let appel = || {
            Lo::CallProcedure(CallProcedureOp {
                name: vec!["db".into(), "inconnue".into()],
                arguments: vec![],
                yield_items: None,
            })
        };
        // Toute clause qui la suit la croise, quoi qu'elle écrive.
        assert!(en_conflit(&pose(appel(), "k")));
        assert!(en_conflit(&arete_creee(appel(), "T")));
        // Et tout compte pour une écriture au plan.
        assert_eq!(compter_ecritures(&appel()), 1);
    }

    #[test]
    fn les_lectures_des_jointures_et_des_liaisons_sont_comptees() {
        let lit_k = || filtre(noeuds("P"), egal("k"));
        let condition = JoinCondition {
            left: prop("k"),
            right: entier(1),
        };
        let jointure = Lo::Join(JoinOp {
            left: Box::new(noeuds("P")),
            right: Box::new(noeuds("Q")),
            join_type: JoinType::Inner,
            conditions: vec![condition],
        });
        assert!(en_conflit(&pose(jointure, "k")));
        let gauche = Lo::LeftJoin(LeftJoinOp {
            left: Box::new(noeuds("P")),
            right: Box::new(noeuds("Q")),
            condition: Some(egal("k")),
        });
        assert!(en_conflit(&pose(gauche, "k")));
        let sans_condition = Lo::LeftJoin(LeftJoinOp {
            left: Box::new(noeuds("P")),
            right: Box::new(noeuds("Q")),
            condition: None,
        });
        assert!(!en_conflit(&pose(sans_condition, "k")));
        let multi = Lo::MultiWayJoin(MultiWayJoinOp {
            inputs: vec![noeuds("P"), noeuds("Q")],
            conditions: vec![JoinCondition {
                left: prop("k"),
                right: prop("k"),
            }],
            shared_variables: vec!["b".into()],
        });
        assert!(en_conflit(&pose(multi, "k")));
        let lie = Lo::Bind(BindOp {
            expression: prop("k"),
            variable: "v".into(),
            input: Box::new(noeuds("P")),
        });
        assert!(en_conflit(&pose(lie, "k")));
        assert!(!en_conflit(&pose(
            Lo::Bind(BindOp {
                expression: entier(1),
                variable: "v".into(),
                input: Box::new(noeuds("P")),
            }),
            "k"
        )));
        let collecte = Lo::MapCollect(MapCollectOp {
            key_var: "a".into(),
            value_var: "b".into(),
            alias: "m".into(),
            input: Box::new(lit_k()),
        });
        // La collecte ne lit rien de plus que son entrée : celle-ci lit `k`.
        assert!(en_conflit(&pose(collecte, "k")));
    }

    #[test]
    fn un_agregat_horizontal_lit_sa_propriete() {
        let agregat = Lo::HorizontalAggregate(HorizontalAggregateOp {
            list_column: "noeuds".into(),
            entity_kind: EntityKind::Node,
            function: AggregateFunction::Count,
            property: "k".into(),
            alias: "n".into(),
            semantics: AggregateSemantics::Gql,
            input: Box::new(noeuds("P")),
        });
        assert!(en_conflit(&pose(agregat, "k")));
    }

    #[test]
    fn un_apply_croise_son_entree_par_ce_que_lit_ou_ecrit_son_sous_plan() {
        let apply = |entree: Lo, sous_plan: Lo| {
            Lo::Apply(ApplyOp {
                input: Box::new(entree),
                subplan: Box::new(sous_plan),
                shared_variables: vec!["b".into()],
                optional: false,
            })
        };
        // Le sous-plan lit `k` ; l'entrée l'écrit : l'entrée va d'abord au bout.
        assert!(en_conflit(&apply(
            pose(noeuds("P"), "k"),
            filtre(noeuds("P"), egal("k"))
        )));
        // Le sous-plan écrit `k` ; l'entrée le lit (un `FOREACH` après un filtre).
        assert!(en_conflit(&apply(
            filtre(noeuds("P"), egal("k")),
            pose(noeuds("P"), "k")
        )));
        // Indépendants : l'entrée lit `k`, le sous-plan écrit autre chose.
        assert!(!en_conflit(&apply(
            filtre(noeuds("P"), egal("k")),
            pose(noeuds("P"), "autre")
        )));
    }

    #[test]
    fn des_clauses_sans_entree_ou_sans_ecriture_ne_marquent_rien() {
        let cree = Lo::CreateNode(CreateNodeOp {
            variable: "n".into(),
            labels: vec!["P".into()],
            properties: vec![],
            input: None,
        });
        assert!(!en_conflit(&cree));
        assert!(!en_conflit(&noeuds("P")));
        assert!(!en_conflit(&filtre(noeuds("P"), egal("k"))));
        assert!(!en_conflit(&Lo::Empty));
    }

    #[test]
    fn deux_ecritures_sur_des_cles_distinctes_sont_independantes() {
        let a = pose(noeuds("P"), "a");
        assert!(!en_conflit(&pose(a, "b")));
        let meme = pose(pose(noeuds("P"), "a"), "a");
        // Le même `SET` deux fois n'a pas de lecture entre les deux : pas de barrière.
        assert!(!en_conflit(&meme));
    }

    #[test]
    fn les_ecritures_du_plan_se_comptent_sur_toute_l_arbre() {
        let lecture = filtre(noeuds("P"), egal("k"));
        assert_eq!(compter_ecritures(&lecture), 0);
        let deux = pose(etiquette(noeuds("P"), "Z"), "k");
        assert_eq!(compter_ecritures(&deux), 2);
        // Un sous-plan qui écrit compte, comme le corps d'un `FOREACH`.
        let apply = Lo::Apply(ApplyOp {
            input: Box::new(noeuds("P")),
            subplan: Box::new(pose(noeuds("P"), "k")),
            shared_variables: vec![],
            optional: false,
        });
        assert_eq!(compter_ecritures(&apply), 1);
    }

    #[test]
    fn une_jointure_ne_fait_attendre_la_droite_que_si_elle_lit_ce_que_la_gauche_ecrit() {
        let gauche = pose(noeuds("P"), "k");
        assert!(jointure_en_conflit(
            &gauche,
            &filtre(noeuds("P"), egal("k"))
        ));
        assert!(!jointure_en_conflit(
            &gauche,
            &filtre(noeuds("P"), egal("autre"))
        ));
        // Une gauche qui ne fait que lire n'a rien à faire attendre.
        assert!(!jointure_en_conflit(
            &noeuds("P"),
            &filtre(noeuds("P"), egal("k"))
        ));
    }

    // ── #524 : la lecture par clé garde l'index quand rien ne la croise ─────────────

    /// Le filtre `MATCH (b:X {k: 1})` garde-t-il l'index (vrai) ou retombe-t-il sur le
    /// chemin ordinaire (faux), face à ce que `plan` écrit ?
    fn index_garde(plan: &Lo) -> bool {
        let lecture = FilterOp {
            predicate: egal("k"),
            input: Box::new(noeuds("X")),
            pushdown_hint: None,
        };
        filtre_sans_croisement(&lecture, &empreinte(plan))
    }

    fn cree(labels: &[&str], props: &[&str], entree: Option<Lo>) -> Lo {
        Lo::CreateNode(CreateNodeOp {
            variable: "a".into(),
            labels: labels.iter().map(|l| (*l).to_string()).collect(),
            properties: props
                .iter()
                .map(|k| ((*k).to_string(), entier(1)))
                .collect(),
            input: entree.map(Box::new),
        })
    }

    fn apparie(labels: &[&str], on_create: &[&str], on_match: &[&str], entree: Lo) -> Lo {
        let paires = |v: &[&str]| -> Vec<(String, Ex)> {
            v.iter().map(|k| ((*k).to_string(), entier(1))).collect()
        };
        Lo::Merge(MergeOp {
            variable: "a".into(),
            labels: labels.iter().map(|l| (*l).to_string()).collect(),
            match_properties: paires(&["k"]),
            on_create: paires(on_create),
            on_match: paires(on_match),
            created_flag: None,
            input: Box::new(entree),
        })
    }

    #[test]
    fn l_index_reste_pour_les_quatre_formes_du_ralentissement() {
        // 1. CREATE (a:Z {k}) … MATCH (b:X {k})
        assert!(index_garde(&cree(&["Z"], &["k"], None)));
        // 2. MERGE (a:Z {k}) … MATCH (b:X {k})
        assert!(index_garde(&apparie(&["Z"], &[], &[], Lo::Empty)));
        // 3. MATCH (a:X {k}) SET a.v = 1 … MATCH (b:X {k})
        assert!(index_garde(&pose(noeuds("X"), "v")));
        // 4. MATCH (a:X {k}) CREATE (a)-[:R]->(z:Z {k}) … MATCH (c:X {k})
        assert!(index_garde(&cree(&["Z"], &["k"], Some(noeuds("X")))));
        assert!(index_garde(&arete_creee(noeuds("X"), "R")));
    }

    #[test]
    fn l_index_est_refuse_quand_une_ecriture_croise_la_lecture() {
        // Un nœud neuf de la même étiquette, ou sans étiquette.
        assert!(!index_garde(&cree(&["X"], &["k"], None)));
        assert!(!index_garde(&cree(&["Z", "X"], &[], None)));
        assert!(!index_garde(&apparie(&["X"], &[], &[], Lo::Empty)));
        // Un nœud existant dont la clé change : SET, remplacement, map `+=`, ON MATCH SET.
        assert!(!index_garde(&pose(noeuds("X"), "k")));
        assert!(!index_garde(&pose_en_remplacant(noeuds("X"))));
        assert!(!index_garde(&apparie(&["Z"], &[], &["k"], Lo::Empty)));
        let map = Lo::SetProperty(SetPropertyOp {
            variable: "b".into(),
            properties: vec![("*".into(), entier(1))],
            replace: false,
            is_edge: false,
            remove: false,
            input: Box::new(noeuds("X")),
        });
        assert!(!index_garde(&map));
        // Étiquette ajoutée ou retirée, suppression, forme non analysée.
        assert!(!index_garde(&etiquette(noeuds("P"), "X")));
        assert!(!index_garde(&Lo::DeleteNode(DeleteNodeOp {
            variable: "b".into(),
            detach: false,
            input: Box::new(noeuds("X")),
        })));
        assert!(!index_garde(&Lo::CallProcedure(CallProcedureOp {
            name: vec!["p".into()],
            arguments: vec![],
            yield_items: None,
        })));
    }

    #[test]
    fn les_proprietes_d_un_noeud_neuf_d_une_autre_etiquette_ne_croisent_pas_mais_restent_ecrites() {
        let creation = cree(&["Z"], &["k"], None);
        let e = empreinte(&creation);
        // Globalement `k` reste écrite (les gardes de jointure sont inchangées)…
        assert!(e.ecrit_props.noms.contains("k"));
        // … mais pas parmi les propriétés écrites sur des nœuds qui peuvent exister déjà.
        assert!(e.ecrit_props_existants.vide());
        let remplace = empreinte(&pose(noeuds("X"), "k"));
        assert!(remplace.ecrit_props_existants.noms.contains("k"));
    }

    /// Les clauses de `requete` qui attendent que leur entrée soit allée au bout.
    #[cfg(feature = "cypher")]
    fn attendent(requete: &str) -> Vec<&'static str> {
        fn visiter(op: &Lo, vers: &mut Vec<&'static str>) {
            let nom = match op {
                Lo::Return(_) => "Return",
                Lo::Project(_) => "Project",
                Lo::Filter(_) => "Filter",
                Lo::Unwind(_) => "Unwind",
                Lo::Aggregate(_) => "Aggregate",
                _ => "une écriture",
            };
            if en_conflit(op) {
                vers.push(nom);
            }
            for enfant in op.children() {
                visiter(enfant, vers);
            }
        }
        let plan = crate::query::translators::cypher::translate(requete).unwrap();
        let mut noms = Vec::new();
        visiter(&plan.root, &mut noms);
        noms
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn une_lecture_attend_si_une_autre_ligne_peut_ecrire_son_entite() {
        const PLUSIEURS: &str = "MATCH (x:X)-[:S]->(b) SET b.t = x.k";
        const UNE: &str = "MATCH (b:X) SET b.t = b.k";
        for (debut, suite, attendu) in [
            (PLUSIEURS, "RETURN b.t", vec!["Return"]),
            (PLUSIEURS, "RETURN b", vec!["Return"]),
            (PLUSIEURS, "RETURN *", vec!["Return"]),
            (PLUSIEURS, "RETURN sum(b.t)", vec!["Aggregate"]),
            (PLUSIEURS, "WITH b.t AS t RETURN t", vec!["Project"]),
            (PLUSIEURS, "WITH b WHERE b.t > 1 RETURN 1", vec!["Filter"]),
            (PLUSIEURS, "UNWIND [b.t] AS t RETURN t", vec!["Unwind"]),
            (PLUSIEURS, "RETURN [n IN [b] | n.t]", vec!["Return"]),
            (
                PLUSIEURS,
                "RETURN any(n IN [b] WHERE n.t = 1)",
                vec!["Return"],
            ),
            (
                PLUSIEURS,
                "RETURN reduce(s = 0, n IN [b] | s + n.t)",
                vec!["Return"],
            ),
            // `x` et `b` peuvent être le même nœud.
            (PLUSIEURS, "RETURN x.t", vec!["Return"]),
            // Rien d'écrit n'est lu.
            (PLUSIEURS, "RETURN b.autre, count(b), id(b)", vec![]),
            (PLUSIEURS, "WITH x, b RETURN 1", vec![]),
            // Un agrégat a déjà lu toutes les lignes.
            (PLUSIEURS, "WITH b, count(*) AS n RETURN b.t", vec![]),
            // Une ligne par nœud : la sienne suffit.
            (UNE, "RETURN b.t, b", vec![]),
            (
                UNE,
                "WITH b WHERE b.t > 1 WITH b LIMIT 3 RETURN b.t",
                vec![],
            ),
            (UNE, "FOREACH (i IN [1] | SET b.t = i) RETURN b.t", vec![]),
            (UNE, "WITH b UNWIND [1, 2] AS i RETURN b.t", vec!["Return"]),
            // Un nom changé n'est pas suivi.
            (UNE, "WITH b AS c RETURN c.t", vec!["Return"]),
        ] {
            let requete = format!("{debut} {suite}");
            assert_eq!(attendent(&requete), attendu, "{requete}");
        }
        for (requete, attendu) in [
            (
                "UNWIND [1, 2] AS i CREATE (n:N {t: i}) RETURN n.t, i",
                vec![],
            ),
            (
                "UNWIND [1, 2] AS i CREATE (n:N) SET n.t = i RETURN n.t",
                vec![],
            ),
            (
                "UNWIND [1, 2] AS i MERGE (n:N {t: 1}) RETURN n.t",
                vec!["Return"],
            ),
            ("MATCH (x)-[s:S]->() SET s.w = 1 RETURN s.w", vec![]),
            ("MATCH (x)-[s:S]-() SET s.w = 1 RETURN s.w", vec!["Return"]),
            (
                "MATCH (x:X) CREATE (x)-[s:S {w: 1}]->(:N) RETURN s.w, x.w",
                vec![],
            ),
            // Une carte n'est pas une entité.
            (
                "UNWIND [{t: 1}] AS l MATCH (n:N {k: l.k}) SET n.t = l.t RETURN l.t",
                vec![],
            ),
            // Un fichier non plus.
            ("LOAD CSV FROM 'f' AS l CREATE (:N {t: l[0]})", vec![]),
        ] {
            assert_eq!(attendent(requete), attendu, "{requete}");
        }
    }

    #[test]
    fn une_chaine_qui_lit_ce_que_sa_base_ecrit_n_est_pas_factorisee() {
        let chaine = |ecrit| parcours(parcours(arete_creee(noeuds("P"), ecrit), &["R"]), &["T"]);
        assert!(chaine_en_conflit(&chaine("R")));
        assert!(chaine_en_conflit(&chaine("T")));
        assert!(!chaine_en_conflit(&chaine("U")));
        assert!(!chaine_en_conflit(&parcours(noeuds("P"), &["R"])));
    }

    #[test]
    fn un_filtre_sur_autre_chose_qu_un_balayage_n_a_pas_l_index() {
        let f = FilterOp {
            predicate: egal("k"),
            input: Box::new(filtre(noeuds("X"), egal("k"))),
            pushdown_hint: None,
        };
        assert!(!filtre_sans_croisement(&f, &Empreinte::default()));
    }
}
