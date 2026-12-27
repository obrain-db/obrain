//! Ce que désigne un nom : un nœud, une arête, une valeur, ou une liste ou une
//! carte qui en contiennent (obrain#511).
//!
//! ## Pourquoi
//!
//! Dans une liste, une carte ou le résultat d'une expression, un nœud et une
//! arête ne sont que des entiers, et les deux séries se recouvrent : 5 désigne le
//! plus souvent un nœud ET une arête. Une écriture qui se trompe de série ne lève
//! aucune erreur, elle modifie ou supprime l'autre entité :
//!
//! ```cypher
//! MATCH (:X)-[r:R]->(:X) WITH collect(r) AS rs UNWIND rs AS q DETACH DELETE q
//! ```
//!
//! supprimait les NŒUDS de mêmes identifiants que les relations.
//!
//! ## Ce que fait ce module
//!
//! La valeur ne dit pas ce qu'elle désigne ; la requête, si. On le lit donc dans le
//! plan logique : le genre de chaque nom visible à la sortie d'un opérateur
//! ([`noms_visibles`]), puis celui d'une expression qui lit ces noms
//! ([`genre_expression`]). C'est une fonction du plan, sans état : la portée d'un
//! `WITH`, un nom réemployé et deux alias échangés y sont justes par construction.
//!
//! Rien n'est deviné. Une écriture sur ce qui n'est pas une entité, qui peut être
//! l'une ou l'autre selon la ligne, ou dont le plan ne dit rien, est refusée avant
//! d'avoir commencé ([`super::Planner::cible_ecrite`]). Seule la colonne d'une
//! procédure qui déclare rendre des nœuds (recherche vectorielle, spatiale) est
//! prouvée, par sa signature.
//!
//! ## Et `VariableKind` ?
//!
//! Les traducteurs ont leur propre lecture (`translators::common::visible_variables`),
//! qui décide de l'ANCRAGE des motifs : l'élément d'un `UNWIND` y reste d'un genre
//! inconnu, et le prouver nœud changerait la forme des plans. Les deux lectures ne
//! servent pas la même décision ; celle-ci va plus loin (listes, cartes, branches
//! d'un `CASE`) parce qu'une écriture ne se rattrape pas.

use std::collections::{BTreeMap, HashMap};

use obrain_common::types::{LogicalType, Value};
use obrain_common::utils::error::{Error, QueryError, QueryErrorKind, Result};

use crate::query::plan::{
    AggregateFunction, BinaryOp, JoinType, LoadDataFormat, LogicalExpression, LogicalOperator,
    MapProjectionEntry,
};
use crate::query::planner::common::{
    default_aggregate_column_name, expression_to_string, group_key_column_names,
};

/// Ce que désigne une valeur du plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Genre {
    /// Un nœud.
    Noeud,
    /// Une arête.
    Arete,
    /// Une valeur dans laquelle il n'y a, preuve faite, aucune entité : nombre,
    /// texte, date, propriété, liste de nombres.
    Valeur,
    /// Une liste dont tous les éléments ont ce genre.
    Liste(Box<Genre>),
    /// Une carte : le genre de ses clés connues, puis celui de toute autre clé. Dans
    /// une carte écrite `{…}`, une autre clé vaut NULL ; `n {.*, …}` y ajoute des
    /// propriétés.
    Carte(BTreeMap<String, Genre>, Box<Genre>),
    /// Un chemin. Ni un nœud ni une arête : `nodes` et `relationships` l'ouvrent.
    Chemin,
    /// NULL écrit dans la requête : compatible avec tout genre.
    Nul,
    /// Un nœud, une arête ou autre chose, selon la ligne ou l'élément : PROUVÉ
    /// indécidable, puisque la valeur ne le dit pas.
    Melange,
    /// Une colonne que rend une procédure, ou un nom que l'analyse ne connaît pas.
    Inconnu,
}

/// Le genre de chaque nom visible.
pub(super) type Noms = HashMap<String, Genre>;

impl Genre {
    fn en_liste(self) -> Self {
        Self::Liste(Box::new(self))
    }

    /// Type de la colonne qui porte une valeur de ce genre. Un identifiant sorti
    /// d'une liste ou d'une expression n'est plus qu'un entier : c'est le type
    /// déclaré qui lui rend sa sorte, et la lecture d'une propriété en dépend.
    pub(super) fn type_de_colonne(&self) -> LogicalType {
        match self {
            Self::Noeud => LogicalType::Node,
            Self::Arete => LogicalType::Edge,
            _ => LogicalType::Any,
        }
    }

    /// Genre d'un élément de cette valeur, si on la déroule ou l'indexe par un rang.
    pub(super) fn element(&self) -> Self {
        match self {
            Self::Liste(element) => (**element).clone(),
            // Rien à en tirer qui soit une entité.
            Self::Noeud | Self::Arete | Self::Valeur | Self::Carte(..) | Self::Chemin => {
                Self::Valeur
            }
            Self::Nul | Self::Melange | Self::Inconnu => self.clone(),
        }
    }

    /// Genre du champ `cle` de cette valeur (`x.cle`, `x['cle']`).
    fn champ(&self, cle: &str) -> Self {
        match self {
            Self::Carte(champs, reste) => champs.get(cle).unwrap_or(reste).clone(),
            // Une propriété n'est jamais une entité, ni un composant de date.
            Self::Noeud | Self::Arete | Self::Valeur | Self::Liste(_) | Self::Chemin => {
                Self::Valeur
            }
            Self::Nul => Self::Nul,
            Self::Melange | Self::Inconnu => Self::Melange,
        }
    }

    /// Genre de `x[index]`. Une clé calculée peut nommer n'importe quel champ d'une
    /// carte, ou aucun.
    fn a_l_index(&self, index: &LogicalExpression) -> Self {
        match (self, index) {
            (_, LogicalExpression::Literal(Value::String(cle))) => self.champ(cle),
            (Self::Carte(champs, reste), _) => {
                champs.values().cloned().fold((**reste).clone(), Self::ou)
            }
            _ => self.element(),
        }
    }

    /// Genre d'une partie de cette valeur, si c'est une liste : une tranche, `tail`,
    /// `reverse`.
    fn partie(self) -> Self {
        match self {
            Self::Liste(_) | Self::Nul | Self::Melange | Self::Inconnu => self,
            _ => Self::Valeur,
        }
    }

    /// Genre d'une valeur qui vient de `self` ou de `autre` : les branches d'un
    /// `CASE`, les arguments d'un `coalesce`, les éléments d'une liste.
    fn ou(self, autre: Self) -> Self {
        match (self, autre) {
            (Self::Nul, genre) | (genre, Self::Nul) => genre,
            (a, b) if a == b => a,
            (Self::Liste(a), Self::Liste(b)) => a.ou(*b).en_liste(),
            (a @ Self::Carte(..), b @ Self::Carte(..)) => a.ou_carte(&b),
            // Une procédure rend un nœud, par convention.
            (Self::Inconnu, Self::Noeud) | (Self::Noeud, Self::Inconnu) => Self::Inconnu,
            // Un nombre ou une carte de nombres : aucune entité, d'un côté ni de l'autre.
            (a, b) if a.est_sans_entite() && b.est_sans_entite() => Self::Valeur,
            _ => Self::Melange,
        }
    }

    /// Il n'y a dans cette valeur, preuve faite, aucune entité.
    fn est_sans_entite(&self) -> bool {
        match self {
            Self::Valeur | Self::Nul => true,
            Self::Liste(element) => element.est_sans_entite(),
            Self::Carte(champs, reste) => {
                reste.est_sans_entite() && champs.values().all(Self::est_sans_entite)
            }
            Self::Noeud | Self::Arete | Self::Chemin | Self::Melange | Self::Inconnu => false,
        }
    }

    /// Deux cartes possibles, clé par clé.
    fn ou_carte(&self, autre: &Self) -> Self {
        let (Self::Carte(champs, reste), Self::Carte(champs_b, reste_b)) = (self, autre) else {
            return Self::Melange;
        };
        Self::Carte(
            champs
                .keys()
                .chain(champs_b.keys())
                .map(|cle| (cle.clone(), self.champ(cle).ou(autre.champ(cle))))
                .collect(),
            Box::new((**reste).clone().ou((**reste_b).clone())),
        )
    }
}

/// Genre commun à plusieurs expressions dont une seule donnera la valeur.
fn genre_commun<'a>(
    expressions: impl IntoIterator<Item = &'a LogicalExpression>,
    noms: &Noms,
) -> Genre {
    expressions
        .into_iter()
        .map(|e| genre_expression(e, noms))
        .fold(Genre::Nul, Genre::ou)
}

/// Genre de la valeur d'une expression, dont les variables ont les genres `noms`.
pub(super) fn genre_expression(expression: &LogicalExpression, noms: &Noms) -> Genre {
    use LogicalExpression as E;
    match expression {
        E::Variable(nom) => noms.get(nom).cloned().unwrap_or(Genre::Inconnu),
        E::Literal(Value::Null) => Genre::Nul,
        E::Property { variable, property } => noms
            .get(variable)
            .map_or(Genre::Inconnu, |genre| genre.champ(property)),
        // `UNWIND $lignes AS ligne` : chaque élément est une carte, jamais un nombre.
        E::Literal(Value::List(elements))
            if !elements.is_empty() && elements.iter().all(|e| matches!(e, Value::Map(_))) =>
        {
            carte_de_valeurs().en_liste()
        }
        E::Literal(Value::Map(_)) => carte_de_valeurs(),
        // Un littéral ou un paramètre vient du texte de la requête ou de
        // l'appelant : il ne porte pas d'entité.
        E::Literal(_)
        | E::Parameter(_)
        | E::Id(_)
        | E::Labels(_)
        | E::Type(_)
        | E::Unary { .. }
        | E::ListPredicate { .. }
        | E::ExistsSubquery(_)
        | E::CountSubquery(_) => Genre::Valeur,
        E::Binary {
            left,
            op: BinaryOp::Add | BinaryOp::Concat,
            right,
        } => match (genre_expression(left, noms), genre_expression(right, noms)) {
            (Genre::Liste(a), Genre::Liste(b)) => a.ou(*b).en_liste(),
            // `liste + élément`, `élément + liste`.
            (Genre::Liste(a), b) | (b, Genre::Liste(a)) => a.ou(b).en_liste(),
            // L'un des deux peut être une liste d'entités.
            (Genre::Melange | Genre::Inconnu, _) | (_, Genre::Melange | Genre::Inconnu) => {
                Genre::Melange
            }
            _ => Genre::Valeur,
        },
        E::Binary { .. } => Genre::Valeur,
        E::List(elements) => genre_commun(elements, noms).en_liste(),
        E::Map(entrees) => Genre::Carte(
            entrees
                .iter()
                .map(|(cle, e)| (cle.clone(), genre_expression(e, noms)))
                .collect(),
            Box::new(Genre::Nul),
        ),
        E::MapProjection { base, entries } => {
            let base = noms.get(base).cloned().unwrap_or(Genre::Inconnu);
            let mut champs: BTreeMap<String, Genre> = BTreeMap::new();
            let mut reste = Genre::Nul;
            for entree in entries {
                match entree {
                    MapProjectionEntry::PropertySelector(cle) => {
                        champs.insert(cle.clone(), base.champ(cle));
                    }
                    MapProjectionEntry::LiteralEntry(cle, e) => {
                        champs.insert(cle.clone(), genre_expression(e, noms));
                    }
                    // `.*` ajoute des clés que le plan ne nomme pas, et peut recouvrir
                    // celles qui le précèdent.
                    MapProjectionEntry::AllProperties => {
                        let (siennes, autres) = match &base {
                            Genre::Carte(siennes, autres) => (siennes.clone(), (**autres).clone()),
                            autre => (BTreeMap::new(), autre.champ("")),
                        };
                        for (cle, genre) in &mut champs {
                            let sien = siennes.get(cle).unwrap_or(&autres).clone();
                            *genre = genre.clone().ou(sien);
                        }
                        for (cle, genre) in siennes {
                            champs.entry(cle).or_insert(genre);
                        }
                        reste = autres;
                    }
                }
            }
            Genre::Carte(champs, Box::new(reste))
        }
        E::IndexAccess { base, index } => genre_expression(base, noms).a_l_index(index),
        E::SliceAccess { base, .. } => genre_expression(base, noms).partie(),
        E::Case {
            when_clauses,
            else_clause,
            ..
        } => genre_commun(
            when_clauses
                .iter()
                .map(|(_, valeur)| valeur)
                .chain(else_clause.as_deref()),
            noms,
        ),
        E::ListComprehension {
            variable,
            list_expr,
            map_expr,
            ..
        } => {
            let mut dedans = noms.clone();
            dedans.insert(
                variable.clone(),
                genre_expression(list_expr, noms).element(),
            );
            genre_expression(map_expr, &dedans).en_liste()
        }
        E::Reduce {
            accumulator,
            initial,
            variable,
            list,
            expression,
        } => {
            let mut dedans = noms.clone();
            dedans.insert(variable.clone(), genre_expression(list, noms).element());
            // Ce que rend un tour est lu par le suivant : jusqu'à ne plus changer.
            let mut genre = genre_expression(initial, noms);
            for _ in 0..TOURS_DE_REDUCE {
                dedans.insert(accumulator.clone(), genre.clone());
                let suivant = genre.clone().ou(genre_expression(expression, &dedans));
                if suivant == genre {
                    return genre;
                }
                genre = suivant;
            }
            Genre::Melange
        }
        E::PatternComprehension {
            subplan,
            projection,
        } => {
            let mut dedans = noms.clone();
            dedans.extend(noms_visibles(subplan, noms));
            genre_expression(projection, &dedans).en_liste()
        }
        // `VALUE { … RETURN x }` : la seule colonne du sous-plan.
        E::ValueSubquery(sous_plan) => {
            let mut colonnes = noms_visibles(sous_plan, noms).into_values();
            match (colonnes.next(), colonnes.next()) {
                (Some(genre), None) => genre,
                _ => Genre::Melange,
            }
        }
        E::FunctionCall { name, args, .. } => genre_appel(name, args, noms),
    }
}

/// Une carte dont on ne connaît pas les clés, et dont aucune ne porte d'entité.
fn carte_de_valeurs() -> Genre {
    Genre::Carte(BTreeMap::new(), Box::new(Genre::Valeur))
}

/// Un `reduce` dont l'accumulateur change encore de genre après ce nombre de tours
/// (`reduce(l = [], x IN xs | [l])`) n'en a pas.
const TOURS_DE_REDUCE: usize = 8;

/// Genre du résultat d'une fonction.
///
/// Une fonction ne rend une entité que si elle l'a reçue, ou la tire d'un chemin ou
/// d'une arête : toutes celles-là sont ici. Les autres rendent une valeur.
fn genre_appel(nom: &str, args: &[LogicalExpression], noms: &Noms) -> Genre {
    let premier = || {
        args.first()
            .map_or(Genre::Nul, |e| genre_expression(e, noms))
    };
    match nom.to_ascii_lowercase().as_str() {
        // Enveloppes d'identité posées par les traducteurs.
        "__genre_noeuds" | "__genre_aretes" => premier(),
        // `<expression>.<propriété>`.
        "__component" => args
            .get(1)
            .map_or(Genre::Melange, |cle| premier().a_l_index(cle)),
        "path" => Genre::Chemin,
        "nodes" => Genre::Noeud.en_liste(),
        "relationships" | "edges" => Genre::Arete.en_liste(),
        "startnode" | "endnode" => Genre::Noeud,
        "head" | "last" => premier().element(),
        "tail" | "reverse" | "apoc.coll.toset" | "apoc.coll.sort" => premier().partie(),
        // Une liste ressort telle quelle, le reste dans une liste d'un élément.
        "tolist" | "totypedlist" => match premier() {
            genre @ (Genre::Liste(_) | Genre::Nul | Genre::Melange | Genre::Inconnu) => genre,
            genre => genre.en_liste(),
        },
        "coalesce" => genre_commun(args, noms),
        "nullif" => premier(),
        _ => Genre::Valeur,
    }
}

/// Les noms visibles à la sortie de `op`, et ce qu'ils désignent.
///
/// `importes` : le genre des noms que la requête englobante passe à un sous-plan
/// corrélé, c'est-à-dire des colonnes de son `ParameterScan`.
pub(super) fn noms_visibles(op: &LogicalOperator, importes: &Noms) -> Noms {
    let mut noms = Noms::new();
    collecter(op, importes, &mut noms);
    noms
}

fn collecter(op: &LogicalOperator, importes: &Noms, noms: &mut Noms) {
    use LogicalOperator as LO;
    // Une projection FERME la portée : seules ses colonnes restent visibles,
    // toutes lues sur son entrée (`WITH a AS b, b AS a` échange bien les deux).
    let projeter =
        |noms: &mut Noms, entree: &Noms, expression: &LogicalExpression, alias: Option<&String>| {
            let nom = alias
                .cloned()
                .unwrap_or_else(|| expression_to_string(expression));
            noms.insert(nom, genre_expression(expression, entree));
        };
    match op {
        LO::NodeScan(scan) => {
            if let Some(entree) = &scan.input {
                collecter(entree, importes, noms);
            }
            noms.insert(scan.variable.clone(), Genre::Noeud);
        }
        LO::EdgeScan(scan) => {
            if let Some(entree) = &scan.input {
                collecter(entree, importes, noms);
            }
            noms.insert(scan.variable.clone(), Genre::Arete);
        }
        LO::Expand(saut) => {
            collecter(&saut.input, importes, noms);
            noms.insert(saut.to_variable.clone(), Genre::Noeud);
            if let Some(arete) = &saut.edge_variable {
                noms.insert(
                    arete.clone(),
                    if saut.une_seule_relation() {
                        Genre::Arete
                    } else {
                        Genre::Arete.en_liste()
                    },
                );
            }
            if let Some(chemin) = &saut.path_alias {
                noms.insert(chemin.clone(), Genre::Chemin);
            }
        }
        LO::ShortestPath(recherche) => {
            collecter(&recherche.input, importes, noms);
            noms.insert(recherche.path_alias.clone(), Genre::Chemin);
            if let Some(relation) = &recherche.edge_variable {
                let genre = if recherche.une_seule_relation() {
                    Genre::Arete
                } else {
                    Genre::Arete.en_liste()
                };
                noms.insert(relation.clone(), genre);
            }
        }
        LO::Unwind(deroule) => {
            collecter(&deroule.input, importes, noms);
            let element = genre_expression(&deroule.expression, noms).element();
            noms.insert(deroule.variable.clone(), element);
            for rang in [&deroule.ordinality_var, &deroule.offset_var]
                .into_iter()
                .flatten()
            {
                noms.insert(rang.clone(), Genre::Valeur);
            }
        }
        LO::Bind(liaison) => {
            collecter(&liaison.input, importes, noms);
            let genre = genre_expression(&liaison.expression, noms);
            noms.insert(liaison.variable.clone(), genre);
        }
        LO::Project(projection) => {
            // Celle qui garde son entrée y ajoute ses colonnes. En recopier les noms à chaque
            // étage coûtait le cube du nombre de `LET` (obrain#635).
            if projection.pass_through_input && noms.is_empty() {
                collecter(&projection.input, importes, noms);
                let genres: Vec<Genre> = (projection.projections.iter())
                    .map(|item| genre_expression(&item.expression, noms))
                    .collect();
                for (item, genre) in projection.projections.iter().zip(genres) {
                    let nom = (item.alias.clone())
                        .unwrap_or_else(|| expression_to_string(&item.expression));
                    noms.insert(nom, genre);
                }
                return;
            }
            let entree = noms_visibles(&projection.input, importes);
            if projection.pass_through_input {
                noms.extend(entree.clone());
            }
            for item in &projection.projections {
                projeter(noms, &entree, &item.expression, item.alias.as_ref());
            }
        }
        LO::Return(retour) => {
            let entree = noms_visibles(&retour.input, importes);
            for item in &retour.items {
                if matches!(&item.expression, LogicalExpression::Variable(v) if v == "*") {
                    noms.extend(entree.clone());
                } else {
                    projeter(noms, &entree, &item.expression, item.alias.as_ref());
                }
            }
        }
        LO::Aggregate(agregat) => {
            let entree = noms_visibles(&agregat.input, importes);
            let cles = group_key_column_names(&agregat.group_by);
            for (nom, cle) in cles.into_iter().zip(&agregat.group_by) {
                noms.insert(nom, genre_expression(cle, &entree));
            }
            for item in &agregat.aggregates {
                let genre = match (item.function, &item.expression) {
                    (AggregateFunction::Collect, Some(e)) => {
                        genre_expression(e, &entree).en_liste()
                    }
                    // Rendent une des valeurs lues.
                    (
                        AggregateFunction::Min
                        | AggregateFunction::Max
                        | AggregateFunction::Sample
                        | AggregateFunction::Single,
                        Some(e),
                    ) => genre_expression(e, &entree),
                    _ => Genre::Valeur,
                };
                let nom = item
                    .alias
                    .clone()
                    .unwrap_or_else(|| default_aggregate_column_name(item.function));
                noms.insert(nom, genre);
            }
        }
        LO::HorizontalAggregate(agregat) => {
            collecter(&agregat.input, importes, noms);
            noms.insert(agregat.alias.clone(), Genre::Valeur);
        }
        LO::MapCollect(carte) => {
            collecter(&carte.input, importes, noms);
            // Ses clés sont celles que donnent les lignes.
            let valeur = noms
                .get(&carte.value_var)
                .cloned()
                .unwrap_or(Genre::Melange);
            noms.insert(
                carte.alias.clone(),
                Genre::Carte(BTreeMap::new(), Box::new(valeur)),
            );
        }
        LO::CreateNode(creation) => {
            if let Some(entree) = &creation.input {
                collecter(entree, importes, noms);
            }
            noms.insert(creation.variable.clone(), Genre::Noeud);
        }
        LO::CreateEdge(creation) => {
            collecter(&creation.input, importes, noms);
            if let Some(variable) = &creation.variable {
                noms.insert(variable.clone(), Genre::Arete);
            }
        }
        LO::Merge(fusion) => {
            collecter(&fusion.input, importes, noms);
            noms.insert(fusion.variable.clone(), Genre::Noeud);
            noms.extend((fusion.created_flag.clone()).map(|temoin| (temoin, Genre::Valeur)));
        }
        LO::MergeRelationship(fusion) => {
            collecter(&fusion.input, importes, noms);
            noms.insert(fusion.variable.clone(), Genre::Arete);
            noms.extend((fusion.created_flag.clone()).map(|temoin| (temoin, Genre::Valeur)));
        }
        LO::CallProcedure(appel) => {
            // Une procédure qui déclare rendre des NŒUDS dans certaines colonnes
            // (recherche vectorielle, spatiale) : c'est sa signature, pas une
            // supposition. Toute autre colonne reste inconnue.
            let noeuds = colonnes_noeud_de(&appel.name.join("."));
            let genre = |champ: &str| {
                if noeuds.contains(&champ) {
                    Genre::Noeud
                } else {
                    Genre::Inconnu
                }
            };
            match &appel.yield_items {
                Some(items) => {
                    for item in items {
                        let nom = item.alias.as_ref().unwrap_or(&item.field_name);
                        noms.insert(nom.clone(), genre(&item.field_name));
                    }
                }
                // Sans `YIELD`, les colonnes portent le nom que la procédure leur donne.
                None => {
                    for champ in noeuds {
                        noms.insert((*champ).to_string(), Genre::Noeud);
                    }
                }
            }
        }
        LO::LoadData(lecture) => {
            let ligne = match lecture.format {
                LoadDataFormat::Csv if lecture.with_headers => carte_de_valeurs(),
                LoadDataFormat::Csv => Genre::Valeur.en_liste(),
                _ => Genre::Valeur,
            };
            noms.insert(lecture.variable.clone(), ligne);
        }
        LO::ParameterScan(parametres) => {
            for nom in &parametres.columns {
                if nom == "*" {
                    // `CALL { WITH * … }`.
                    noms.extend(importes.clone());
                } else {
                    let genre = importes.get(nom).cloned().unwrap_or(Genre::Inconnu);
                    noms.insert(nom.clone(), genre);
                }
            }
        }
        LO::Apply(application) => {
            // L'entrée reste visible ; du sous-plan, seules ses colonnes de sortie.
            collecter(&application.input, importes, noms);
            if rend_des_colonnes(&application.subplan) {
                let dedans = noms_visibles(&application.subplan, noms);
                noms.extend(dedans);
            }
        }
        // Le côté optionnel peut partir de la ligne : il en importe alors des noms, qui y
        // désignent ce qu'ils désignent à gauche.
        LO::LeftJoin(jointure) => {
            collecter(&jointure.left, importes, noms);
            for (nom, genre) in noms_visibles(&jointure.right, noms) {
                noms.entry(nom).or_insert(genre);
            }
        }
        // Le côté droit ne fait que filtrer la gauche.
        LO::AntiJoin(jointure) => collecter(&jointure.left, importes, noms),
        LO::Join(jointure) if matches!(jointure.join_type, JoinType::Semi | JoinType::Anti) => {
            collecter(&jointure.left, importes, noms);
        }
        // Une ligne vient d'une branche OU de l'autre.
        LO::Union(union) => {
            for (rang, branche) in union.inputs.iter().enumerate() {
                let dedans = noms_visibles(branche, importes);
                if rang == 0 {
                    noms.extend(dedans);
                } else {
                    reunir(noms, dedans);
                }
            }
        }
        LO::Otherwise(choix) => {
            collecter(&choix.left, importes, noms);
            reunir(noms, noms_visibles(&choix.right, importes));
        }
        LO::Except(difference) => collecter(&difference.left, importes, noms),
        LO::Intersect(intersection) => collecter(&intersection.left, importes, noms),
        autre => {
            for enfant in autre.children() {
                collecter(enfant, importes, noms);
            }
        }
    }
}

/// Le genre de `nom` à la sortie de `op`, quand l'opérateur qui le lie est en vue : sous
/// des écritures et des motifs, sans projection entre les deux. `None` : relever tous
/// les noms ([`noms_visibles`]).
///
/// Une instruction qui crée mille nœuds et mille relations demande deux noms par
/// relation ; relever à chaque fois tous ceux du plan doublait son temps.
fn genre_en_vue(op: &LogicalOperator, nom: &str) -> Option<Genre> {
    use LogicalOperator as LO;
    let mut op = op;
    loop {
        let (lie, entree) = match op {
            LO::NodeScan(scan) => (Some((&scan.variable, Genre::Noeud)), scan.input.as_deref()),
            LO::CreateNode(creation) => (
                Some((&creation.variable, Genre::Noeud)),
                creation.input.as_deref(),
            ),
            LO::CreateEdge(creation) => (
                creation.variable.as_ref().map(|v| (v, Genre::Arete)),
                Some(&*creation.input),
            ),
            LO::Merge(fusion) => (Some((&fusion.variable, Genre::Noeud)), Some(&*fusion.input)),
            LO::MergeRelationship(fusion) => {
                (Some((&fusion.variable, Genre::Arete)), Some(&*fusion.input))
            }
            LO::SetProperty(ecriture) => (None, Some(&*ecriture.input)),
            LO::Filter(filtre) => (None, Some(&*filtre.input)),
            _ => return None,
        };
        match lie {
            Some((variable, genre)) if variable == nom => return Some(genre),
            _ => op = entree?,
        }
    }
}

/// Les colonnes où la procédure `nom` déclare rendre des identifiants de NŒUDS :
/// celles que `plan_call_procedure` passe à `plan_static_result_avec_noeuds`.
fn colonnes_noeud_de(nom: &str) -> &'static [&'static str] {
    #[cfg(feature = "vector-index")]
    {
        use crate::database::vector_query_nodes;
        if vector_query_nodes::est_query_nodes(nom) {
            return &vector_query_nodes::COLONNES_NOEUD;
        }
    }
    use crate::database::spatial_procedure;
    if spatial_procedure::est_procedure_spatiale(nom) {
        return &spatial_procedure::COLONNES_NOEUD;
    }
    &[]
}

/// Ajoute à `noms` ceux d'une autre branche d'une union.
fn reunir(noms: &mut Noms, branche: Noms) {
    for (nom, genre) in branche {
        let deja = noms.remove(&nom).unwrap_or(Genre::Inconnu);
        noms.insert(nom, deja.ou(genre));
    }
}

/// Le sous-plan d'un `Apply` rend-il des colonnes choisies (un `RETURN`, une
/// projection, un agrégat, éventuellement triés ou bornés), ou n'est-il qu'un
/// motif dont les variables restent internes ?
fn rend_des_colonnes(op: &LogicalOperator) -> bool {
    use LogicalOperator as LO;
    match op {
        LO::Return(_) | LO::Project(_) | LO::Aggregate(_) | LO::Union(_) => true,
        LO::Sort(tri) => rend_des_colonnes(&tri.input),
        LO::Limit(borne) => rend_des_colonnes(&borne.input),
        LO::Skip(saut) => rend_des_colonnes(&saut.input),
        LO::Distinct(distinct) => rend_des_colonnes(&distinct.input),
        _ => false,
    }
}

/// Ce que vise une écriture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cible {
    Noeud,
    Arete,
}

impl super::Planner {
    /// Les noms visibles à la sortie de `op`, vus par le planificateur : dans un
    /// sous-plan corrélé, les noms importés ont le genre qu'ils ont dehors.
    pub(super) fn genres_visibles(&self, op: &LogicalOperator) -> Noms {
        noms_visibles(op, &self.genres_importes.borrow())
    }

    /// Sorte de l'entité que désigne `nom` : `Some(true)` une arête, `Some(false)`
    /// un nœud, `None` s'il n'en désigne pas une. Ce que le plan prouve d'abord ;
    /// sinon la convention d'avant ([`Self::genre_entite`]).
    pub(super) fn sorte_d_entite(&self, nom: &str, noms: &Noms) -> Option<bool> {
        match noms.get(nom) {
            Some(Genre::Noeud) => Some(false),
            Some(Genre::Arete) => Some(true),
            Some(Genre::Inconnu) | None => self.genre_entite(nom),
            Some(_) => None,
        }
    }

    /// L'entité que vise une écriture sur `nom`, tel que le lit la clause
    /// `clause` à la sortie de `entree`, si le plan la prouve.
    ///
    /// # Errors
    ///
    /// `nom` n'est pas une entité, ou n'en est une que sur certaines lignes, ou est
    /// tantôt d'une sorte, tantôt de l'autre : l'écriture viserait l'entité qui porte
    /// par hasard le même entier.
    pub(super) fn cible_ecrite(
        &self,
        clause: &str,
        nom: &str,
        entree: &LogicalOperator,
    ) -> Result<Cible> {
        let genre = genre_en_vue(entree, nom).or_else(|| self.genres_visibles(entree).remove(nom));
        let raison = match genre {
            Some(Genre::Noeud) => return Ok(Cible::Noeud),
            Some(Genre::Arete) => return Ok(Cible::Arete),
            Some(Genre::Nul) => "vaut toujours NULL",
            Some(Genre::Inconnu) | None => {
                "n'est pas prouvé être une entité : la requête ne dit pas s'il désigne un \
                 nœud ou une relation. Le lier par un motif (MATCH), ou le tirer d'une \
                 liste ou d'une carte dont toutes les valeurs sont de la même sorte"
            }
            Some(Genre::Valeur) => "est une valeur (nombre, texte, propriété…)",
            Some(Genre::Liste(_)) => "est une liste ; la dérouler d'abord avec UNWIND",
            Some(Genre::Carte(..)) => "est une carte ; en sortir l'entité avec WITH",
            Some(Genre::Chemin) => {
                "est un chemin ; en dérouler les entités avec UNWIND nodes(…) ou relationships(…)"
            }
            Some(Genre::Melange) => {
                "peut désigner un nœud, une relation ou autre chose selon la ligne. Une valeur \
                 ne dit pas à quelle sorte d'entité son identifiant appartient : traiter \
                 chaque sorte à part"
            }
        };
        Err(Error::Query(QueryError::new(
            QueryErrorKind::Semantic,
            format!("{clause} attend un nœud ou une relation : « {nom} » {raison}"),
        )))
    }

    /// Comme [`Self::cible_ecrite`], pour une clause qui n'accepte qu'un nœud :
    /// étiquette, extrémité d'une relation à créer.
    ///
    /// # Errors
    ///
    /// Les mêmes, et `nom` est une relation.
    pub(super) fn exiger_un_noeud(
        &self,
        clause: &str,
        nom: &str,
        entree: &LogicalOperator,
    ) -> Result<()> {
        match self.cible_ecrite(clause, nom, entree)? {
            Cible::Noeud => Ok(()),
            Cible::Arete => Err(Error::Query(QueryError::new(
                QueryErrorKind::Semantic,
                format!("{clause} attend un nœud : « {nom} » est une relation"),
            ))),
        }
    }

    /// Note ce que porte la colonne `nom` qu'un `WITH` ou un `UNWIND` vient de
    /// lier à une entité : elle n'est plus la valeur ou la liste que ce nom
    /// désignait avant. Rend `true` si `genre` est bien celui d'une entité.
    pub(super) fn noter_une_entite(&self, nom: &str, genre: &Genre) -> bool {
        let arete = match genre {
            Genre::Noeud => false,
            Genre::Arete => true,
            _ => return false,
        };
        self.oublier_liste_entites(nom);
        self.group_list_variables.borrow_mut().remove(nom);
        self.scalar_columns.borrow_mut().remove(nom);
        if arete {
            self.edge_columns.borrow_mut().insert(nom.to_string());
        } else {
            self.edge_columns.borrow_mut().remove(nom);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::translators::gql;

    /// Genre des colonnes que rend une requête GQL.
    fn genres(requete: &str) -> Noms {
        let plan = gql::translate(requete).unwrap_or_else(|e| panic!("{requete}\n{e}"));
        noms_visibles(&plan.root, &Noms::new())
    }

    fn liste(element: Genre) -> Genre {
        Genre::Liste(Box::new(element))
    }

    /// Une carte de ces champs, et `reste` pour toute autre clé.
    fn carte_et(champs: &[(&str, Genre)], reste: Genre) -> Genre {
        Genre::Carte(
            champs
                .iter()
                .map(|(cle, genre)| ((*cle).to_string(), genre.clone()))
                .collect(),
            Box::new(reste),
        )
    }

    fn carte(champs: &[(&str, Genre)]) -> Genre {
        carte_et(champs, Genre::Nul)
    }

    fn var(nom: &str) -> LogicalExpression {
        LogicalExpression::Variable(nom.into())
    }

    fn texte(valeur: &str) -> LogicalExpression {
        LogicalExpression::Literal(Value::String(valeur.into()))
    }

    fn entier(valeur: i64) -> LogicalExpression {
        LogicalExpression::Literal(Value::Int64(valeur))
    }

    fn appel(nom: &str, args: Vec<LogicalExpression>) -> LogicalExpression {
        LogicalExpression::FunctionCall {
            name: nom.into(),
            args,
            distinct: false,
        }
    }

    /// `n` un nœud, `r` une arête, `rs` des arêtes, `v` une valeur, `m` une carte
    /// `{e: arête, k: valeur}`, `x` rien de prouvé, `z` NULL.
    fn env() -> Noms {
        Noms::from([
            ("n".into(), Genre::Noeud),
            ("r".into(), Genre::Arete),
            ("rs".into(), liste(Genre::Arete)),
            ("v".into(), Genre::Valeur),
            (
                "m".into(),
                carte(&[("e", Genre::Arete), ("k", Genre::Valeur)]),
            ),
            ("x".into(), Genre::Inconnu),
            ("z".into(), Genre::Nul),
        ])
    }

    fn g(expression: &LogicalExpression) -> Genre {
        genre_expression(expression, &env())
    }

    #[test]
    fn un_motif_puis_un_with_puis_un_unwind() {
        for (requete, colonne, attendu) in [
            ("MATCH (a)-[r]->(b) RETURN a, r, b", "a", Genre::Noeud),
            ("MATCH (a)-[r]->(b) RETURN a, r, b", "r", Genre::Arete),
            ("MATCH (a)-[r]->(b) RETURN r.c AS c", "c", Genre::Valeur),
            ("MATCH (a)-[r]->(b) RETURN r AS q", "q", Genre::Arete),
            // Une relation de longueur variable est une liste.
            ("MATCH (a)-[r*1..3]->(b) RETURN r", "r", liste(Genre::Arete)),
            // Deux alias échangés.
            (
                "MATCH (a)-[r]->(b) WITH r AS b, b AS r RETURN b, r",
                "b",
                Genre::Arete,
            ),
            (
                "MATCH (a)-[r]->(b) WITH r AS b, b AS r RETURN b, r",
                "r",
                Genre::Noeud,
            ),
            // Un nom qui a changé de sens derrière une projection.
            (
                "MATCH (a)-[r]->(b) WITH count(r) AS r RETURN r",
                "r",
                Genre::Valeur,
            ),
            (
                "MATCH (a)-[r]->(b) WITH collect(r) AS rs RETURN rs",
                "rs",
                liste(Genre::Arete),
            ),
            (
                "MATCH (a)-[r]->(b) WITH collect(r) AS rs UNWIND rs AS q RETURN q",
                "q",
                Genre::Arete,
            ),
            (
                "MATCH (a)-[r]->(b) WITH collect([a, b]) AS l UNWIND l AS p UNWIND p AS q RETURN q",
                "q",
                Genre::Noeud,
            ),
            (
                "MATCH (a)-[r]->(b) WITH a, max(r) AS q, count(*) AS n RETURN a, q, n",
                "q",
                Genre::Arete,
            ),
            (
                "MATCH (a)-[r]->(b) WITH a, max(r) AS q, count(*) AS n RETURN a, q, n",
                "n",
                Genre::Valeur,
            ),
            (
                "MATCH (a)-[r]->(b) WITH coalesce(r, null) AS q, count(*) AS n RETURN q",
                "q",
                Genre::Arete,
            ),
            (
                "MATCH p = (a)-[r]->(b) UNWIND nodes(p) AS q RETURN q",
                "q",
                Genre::Noeud,
            ),
            (
                "MATCH p = (a)-[r]->(b) UNWIND relationships(p) AS q RETURN q",
                "q",
                Genre::Arete,
            ),
            ("MATCH p = (a)-[r]->(b) RETURN p", "p", Genre::Chemin),
            ("UNWIND [1, 2] AS i RETURN i", "i", Genre::Valeur),
            ("UNWIND range(1, 3) AS i RETURN i", "i", Genre::Valeur),
            (
                "MATCH (a)-[r]->(b) OPTIONAL MATCH (b)-[s]->(c) RETURN s, c",
                "s",
                Genre::Arete,
            ),
            // Un sous-plan corrélé : ce qu'il importe a le genre qu'il a dehors, et
            // ses noms internes ne sortent pas.
            (
                "MATCH (a)-[r]->(b) CALL { WITH r RETURN r AS q } RETURN q",
                "q",
                Genre::Arete,
            ),
            (
                "MATCH (a)-[r]->(b) \
                 CALL { WITH b MATCH (b)-[s]->(y) WITH y AS r RETURN count(r) AS n } RETURN r, n",
                "r",
                Genre::Arete,
            ),
        ] {
            assert_eq!(
                genres(requete).get(colonne),
                Some(&attendu),
                "{colonne} dans {requete}"
            );
        }
    }

    #[test]
    fn une_expression_garde_le_genre_de_ce_qu_elle_choisit() {
        let cas = |valeurs: Vec<LogicalExpression>, sinon: Option<LogicalExpression>| {
            LogicalExpression::Case {
                operand: None,
                when_clauses: valeurs.into_iter().map(|v| (entier(1), v)).collect(),
                else_clause: sinon.map(Box::new),
            }
        };
        let nul = || LogicalExpression::Literal(Value::Null);
        for (expression, attendu) in [
            (cas(vec![var("r")], None), Genre::Arete),
            (cas(vec![var("r")], Some(nul())), Genre::Arete),
            (cas(vec![var("r")], Some(var("n"))), Genre::Melange),
            (cas(vec![var("n")], Some(entier(5))), Genre::Melange),
            // Une procédure rend un nœud par convention, donc pas une arête.
            (cas(vec![var("n")], Some(var("x"))), Genre::Inconnu),
            (cas(vec![var("r")], Some(var("x"))), Genre::Melange),
            (cas(vec![entier(1)], Some(var("x"))), Genre::Melange),
            (cas(vec![entier(1)], Some(texte("a"))), Genre::Valeur),
            (appel("coalesce", vec![nul(), var("r")]), Genre::Arete),
            (appel("COALESCE", vec![var("n"), var("n")]), Genre::Noeud),
            (appel("nullIf", vec![var("r"), var("r")]), Genre::Arete),
            (appel("head", vec![var("rs")]), Genre::Arete),
            (appel("last", vec![var("rs")]), Genre::Arete),
            (appel("tail", vec![var("rs")]), liste(Genre::Arete)),
            (appel("reverse", vec![var("rs")]), liste(Genre::Arete)),
            (appel("reverse", vec![var("x")]), Genre::Inconnu),
            (appel("startNode", vec![var("r")]), Genre::Noeud),
            (appel("size", vec![var("rs")]), Genre::Valeur),
            // Toute autre fonction rend une valeur.
            (appel("sign", vec![var("v")]), Genre::Valeur),
            (appel("properties", vec![var("r")]), Genre::Valeur),
            (appel("toList", vec![var("r")]), liste(Genre::Arete)),
            (appel("toList", vec![var("rs")]), liste(Genre::Arete)),
            (
                appel("path", vec![var("n"), var("r"), var("n")]),
                Genre::Chemin,
            ),
            (
                appel("__genre_aretes", vec![var("rs")]),
                liste(Genre::Arete),
            ),
            (
                appel("__component", vec![var("m"), texte("e")]),
                Genre::Arete,
            ),
            // Une clé calculée nomme n'importe quel champ.
            (
                appel("__component", vec![var("m"), var("v")]),
                Genre::Melange,
            ),
            (LogicalExpression::Parameter("p".into()), Genre::Valeur),
            (LogicalExpression::Id("r".into()), Genre::Valeur),
            (var("absente"), Genre::Inconnu),
            (nul(), Genre::Nul),
        ] {
            assert_eq!(g(&expression), attendu, "{expression:?}");
        }
    }

    /// Des valeurs de plusieurs formes restent des valeurs ; une entité parmi elles, non.
    #[test]
    fn des_valeurs_de_formes_differentes() {
        let melees = |genres: Vec<Genre>| genres.into_iter().fold(Genre::Nul, Genre::ou);
        let nombres = || liste(Genre::Valeur);
        let champs = || carte(&[("k", Genre::Valeur)]);
        assert_eq!(melees(vec![Genre::Valeur, champs()]), Genre::Valeur);
        assert_eq!(melees(vec![nombres(), Genre::Valeur]), Genre::Valeur);
        assert_eq!(melees(vec![champs(), nombres()]), Genre::Valeur);
        for entite in [
            Genre::Noeud,
            Genre::Chemin,
            liste(Genre::Arete),
            carte(&[("e", Genre::Noeud)]),
            carte_et(&[], Genre::Melange),
        ] {
            let genre = melees(vec![Genre::Valeur, entite]);
            assert_eq!(genre, Genre::Melange);
        }
        // `$lignes` : une liste de cartes, dont les champs sont des valeurs.
        let ligne = Value::Map(std::sync::Arc::new(BTreeMap::new()));
        let lignes = LogicalExpression::Literal(Value::List(vec![ligne.clone()].into()));
        let genre = genre_expression(&lignes, &Noms::new());
        assert_eq!(genre, liste(carte_et(&[], Genre::Valeur)));
        let seule = LogicalExpression::Literal(ligne);
        assert_eq!(
            genre_expression(&seule, &Noms::new()),
            carte_et(&[], Genre::Valeur)
        );
    }

    #[test]
    fn listes_et_cartes() {
        let somme = |a: LogicalExpression, b: LogicalExpression| LogicalExpression::Binary {
            left: Box::new(a),
            op: BinaryOp::Add,
            right: Box::new(b),
        };
        let index =
            |base: LogicalExpression, i: LogicalExpression| LogicalExpression::IndexAccess {
                base: Box::new(base),
                index: Box::new(i),
            };
        let tranche = |base: LogicalExpression| LogicalExpression::SliceAccess {
            base: Box::new(base),
            start: Some(Box::new(entier(1))),
            end: None,
        };
        let champ = |variable: &str, property: &str| LogicalExpression::Property {
            variable: variable.into(),
            property: property.into(),
        };
        let projection =
            |base: &str, entries: Vec<MapProjectionEntry>| LogicalExpression::MapProjection {
                base: base.into(),
                entries,
            };
        let autre_carte = LogicalExpression::Map(vec![("e".into(), var("n"))]);
        for (expression, attendu) in [
            (
                LogicalExpression::List(vec![var("r"), var("r")]),
                liste(Genre::Arete),
            ),
            (
                LogicalExpression::List(vec![var("r"), var("n")]),
                liste(Genre::Melange),
            ),
            (LogicalExpression::List(vec![]), liste(Genre::Nul)),
            (somme(var("rs"), var("rs")), liste(Genre::Arete)),
            (somme(var("rs"), var("r")), liste(Genre::Arete)),
            (somme(var("n"), var("rs")), liste(Genre::Melange)),
            (somme(entier(1), entier(2)), Genre::Valeur),
            // `x` peut être une liste d'entités, une carte non.
            (somme(var("x"), entier(2)), Genre::Melange),
            (somme(var("m"), entier(2)), Genre::Valeur),
            (somme(var("n"), entier(2)), Genre::Valeur),
            (index(var("rs"), entier(0)), Genre::Arete),
            (index(var("rs"), var("v")), Genre::Arete),
            (index(var("m"), texte("e")), Genre::Arete),
            (index(var("n"), texte("k")), Genre::Valeur),
            // Une clé calculée : n'importe quel champ, ou aucun.
            (index(var("n"), var("v")), Genre::Valeur),
            (index(var("m"), var("v")), Genre::Melange),
            (
                index(
                    LogicalExpression::Map(vec![("a".into(), var("r")), ("b".into(), var("r"))]),
                    var("v"),
                ),
                Genre::Arete,
            ),
            (index(var("x"), entier(0)), Genre::Inconnu),
            (tranche(var("rs")), liste(Genre::Arete)),
            (tranche(var("n")), Genre::Valeur),
            (tranche(var("x")), Genre::Inconnu),
            (champ("m", "e"), Genre::Arete),
            (champ("m", "k"), Genre::Valeur),
            // Une clé absente d'une carte vaut NULL.
            (champ("m", "absente"), Genre::Nul),
            (champ("n", "k"), Genre::Valeur),
            (champ("x", "k"), Genre::Melange),
            (champ("z", "k"), Genre::Nul),
            // Une valeur ou une liste, selon la ligne.
            (appel("coalesce", vec![var("v"), var("rs")]), Genre::Melange),
            (appel("coalesce", vec![var("m"), var("rs")]), Genre::Melange),
            // Deux cartes possibles : clé par clé.
            (
                appel("coalesce", vec![var("m"), autre_carte]),
                carte(&[("e", Genre::Melange), ("k", Genre::Valeur)]),
            ),
            (
                projection(
                    "m",
                    vec![
                        MapProjectionEntry::PropertySelector("e".into()),
                        MapProjectionEntry::LiteralEntry("n".into(), var("n")),
                    ],
                ),
                carte(&[("e", Genre::Arete), ("n", Genre::Noeud)]),
            ),
            // `.*` ajoute des clés que le plan ne nomme pas : des propriétés.
            (
                projection("n", vec![MapProjectionEntry::AllProperties]),
                carte_et(&[], Genre::Valeur),
            ),
            (
                projection(
                    "n",
                    vec![
                        MapProjectionEntry::AllProperties,
                        MapProjectionEntry::LiteralEntry("r".into(), var("r")),
                    ],
                ),
                carte_et(&[("r", Genre::Arete)], Genre::Valeur),
            ),
            // Après une clé, il peut la recouvrir.
            (
                projection(
                    "n",
                    vec![
                        MapProjectionEntry::LiteralEntry("r".into(), var("r")),
                        MapProjectionEntry::AllProperties,
                    ],
                ),
                carte_et(&[("r", Genre::Melange)], Genre::Valeur),
            ),
            (
                projection(
                    "m",
                    vec![
                        MapProjectionEntry::LiteralEntry("e".into(), var("r")),
                        MapProjectionEntry::LiteralEntry("n".into(), var("n")),
                        MapProjectionEntry::AllProperties,
                    ],
                ),
                carte(&[
                    ("e", Genre::Arete),
                    ("k", Genre::Valeur),
                    ("n", Genre::Noeud),
                ]),
            ),
            (
                LogicalExpression::ListComprehension {
                    variable: "y".into(),
                    list_expr: Box::new(var("rs")),
                    filter_expr: None,
                    map_expr: Box::new(var("y")),
                },
                liste(Genre::Arete),
            ),
            (
                LogicalExpression::ListComprehension {
                    variable: "y".into(),
                    list_expr: Box::new(var("rs")),
                    filter_expr: None,
                    map_expr: Box::new(champ("y", "c")),
                },
                liste(Genre::Valeur),
            ),
            (
                LogicalExpression::Reduce {
                    accumulator: "acc".into(),
                    initial: Box::new(LogicalExpression::Literal(Value::Null)),
                    variable: "y".into(),
                    list: Box::new(var("rs")),
                    expression: Box::new(var("y")),
                },
                Genre::Arete,
            ),
            // Le deuxième tour lit ce que le premier a mis dans `acc.a`.
            (
                LogicalExpression::Reduce {
                    accumulator: "acc".into(),
                    initial: Box::new(LogicalExpression::Map(vec![("a".into(), var("n"))])),
                    variable: "y".into(),
                    list: Box::new(var("rs")),
                    expression: Box::new(LogicalExpression::Map(vec![
                        ("a".into(), var("y")),
                        ("b".into(), champ("acc", "a")),
                    ])),
                },
                carte(&[("a", Genre::Melange), ("b", Genre::Melange)]),
            ),
            // Une liste de plus à chaque tour : aucun genre ne tient.
            (
                LogicalExpression::Reduce {
                    accumulator: "acc".into(),
                    initial: Box::new(LogicalExpression::Literal(Value::Null)),
                    variable: "y".into(),
                    list: Box::new(var("rs")),
                    expression: Box::new(LogicalExpression::List(vec![var("acc")])),
                },
                Genre::Melange,
            ),
        ] {
            assert_eq!(g(&expression), attendu, "{expression:?}");
        }
    }

    #[test]
    fn deux_branches_d_une_union() {
        let retour = |variable: &str| {
            gql::translate(&format!("MATCH (a)-[r]->(b) RETURN {variable} AS q"))
                .unwrap()
                .root
        };
        let union = |gauche: &str, droite: &str| {
            let plan = LogicalOperator::Union(crate::query::plan::UnionOp {
                inputs: vec![retour(gauche), retour(droite)],
            });
            noms_visibles(&plan, &Noms::new()).remove("q")
        };
        assert_eq!(union("r", "r"), Some(Genre::Arete));
        assert_eq!(union("r", "b"), Some(Genre::Melange));
        let sinon = LogicalOperator::Otherwise(crate::query::plan::OtherwiseOp {
            left: Box::new(retour("a")),
            right: Box::new(retour("b")),
        });
        assert_eq!(
            noms_visibles(&sinon, &Noms::new()).remove("q"),
            Some(Genre::Noeud)
        );
    }

    /// Ce que chaque opérateur lie, pour ceux que les requêtes ci-dessus n'atteignent
    /// pas.
    #[test]
    fn les_noms_que_lie_chaque_operateur() {
        use crate::query::plan::{
            AntiJoinOp, BindOp, CallProcedureOp, EdgeScanOp, EntityKind, ExceptOp,
            HorizontalAggregateOp, IntersectOp, JoinOp, MapCollectOp, ProcedureYield, ProjectOp,
            Projection, UnwindOp,
        };
        use obrain_core::execution::operators::AggregateSemantics;
        let noeud = |variable: &str| {
            Box::new(
                gql::translate(&format!("MATCH ({variable}) RETURN {variable}"))
                    .unwrap()
                    .root,
            )
        };
        // `r` une arête, `n` un nœud.
        let arete = || {
            Box::new(LogicalOperator::EdgeScan(EdgeScanOp {
                variable: "r".into(),
                edge_types: Vec::new(),
                input: Some(noeud("n")),
            }))
        };
        let jointure = |join_type: JoinType| {
            LogicalOperator::Join(JoinOp {
                left: noeud("n"),
                right: noeud("b"),
                join_type,
                conditions: Vec::new(),
            })
        };
        let cartes = |valeur: &str| {
            LogicalOperator::MapCollect(MapCollectOp {
                key_var: "n".into(),
                value_var: valeur.into(),
                alias: "q".into(),
                input: Box::new(LogicalOperator::Bind(BindOp {
                    expression: entier(1),
                    variable: "v".into(),
                    input: arete(),
                })),
            })
        };
        for (plan, attendus) in [
            (
                *arete(),
                vec![("r", Some(Genre::Arete)), ("n", Some(Genre::Noeud))],
            ),
            (
                LogicalOperator::Bind(BindOp {
                    expression: var("r"),
                    variable: "q".into(),
                    input: arete(),
                }),
                vec![("q", Some(Genre::Arete)), ("n", Some(Genre::Noeud))],
            ),
            (
                LogicalOperator::Unwind(UnwindOp {
                    expression: LogicalExpression::List(vec![var("r")]),
                    variable: "q".into(),
                    ordinality_var: Some("i".into()),
                    offset_var: Some("j".into()),
                    input: arete(),
                }),
                vec![
                    ("q", Some(Genre::Arete)),
                    ("i", Some(Genre::Valeur)),
                    ("j", Some(Genre::Valeur)),
                ],
            ),
            // Une projection qui ajoute ses colonnes à celles de son entrée.
            (
                LogicalOperator::Project(ProjectOp {
                    projections: vec![Projection {
                        expression: var("r"),
                        alias: Some("q".into()),
                    }],
                    input: arete(),
                    pass_through_input: true,
                }),
                vec![("q", Some(Genre::Arete)), ("n", Some(Genre::Noeud))],
            ),
            (
                LogicalOperator::HorizontalAggregate(HorizontalAggregateOp {
                    list_column: "rs".into(),
                    entity_kind: EntityKind::Edge,
                    function: AggregateFunction::Sum,
                    property: "w".into(),
                    alias: "q".into(),
                    semantics: AggregateSemantics::default(),
                    input: arete(),
                }),
                vec![("q", Some(Genre::Valeur)), ("r", Some(Genre::Arete))],
            ),
            // Une carte construite ligne à ligne : ses clés ne sont pas dans le plan.
            (cartes("v"), vec![("q", Some(carte_et(&[], Genre::Valeur)))]),
            (cartes("r"), vec![("q", Some(carte_et(&[], Genre::Arete)))]),
            (
                LogicalOperator::CallProcedure(CallProcedureOp {
                    name: vec!["p".into()],
                    arguments: Vec::new(),
                    yield_items: Some(vec![
                        ProcedureYield {
                            field_name: "noeud".into(),
                            alias: Some("q".into()),
                        },
                        ProcedureYield {
                            field_name: "score".into(),
                            alias: None,
                        },
                    ]),
                }),
                vec![
                    ("q", Some(Genre::Inconnu)),
                    ("score", Some(Genre::Inconnu)),
                    ("noeud", None),
                ],
            ),
            // Le côté droit d'un filtre ne rend rien.
            (
                LogicalOperator::AntiJoin(AntiJoinOp {
                    left: noeud("n"),
                    right: noeud("b"),
                }),
                vec![("n", Some(Genre::Noeud)), ("b", None)],
            ),
            (
                jointure(JoinType::Semi),
                vec![("n", Some(Genre::Noeud)), ("b", None)],
            ),
            (
                jointure(JoinType::Inner),
                vec![("n", Some(Genre::Noeud)), ("b", Some(Genre::Noeud))],
            ),
            (
                LogicalOperator::Except(ExceptOp {
                    left: noeud("n"),
                    right: noeud("b"),
                    all: false,
                }),
                vec![("n", Some(Genre::Noeud)), ("b", None)],
            ),
            (
                LogicalOperator::Intersect(IntersectOp {
                    left: noeud("n"),
                    right: noeud("b"),
                    all: false,
                }),
                vec![("n", Some(Genre::Noeud)), ("b", None)],
            ),
        ] {
            let mut noms = noms_visibles(&plan, &Noms::new());
            for (nom, attendu) in attendus {
                assert_eq!(noms.remove(nom), attendu, "{nom} dans {plan:?}");
            }
        }
        assert_eq!(
            genres("MATCH (a)-[r]->(b) RETURN *").get("r"),
            Some(&Genre::Arete)
        );
    }

    /// D'un sous-plan, seules les colonnes de sortie sont visibles, qu'il les trie, les
    /// borne ou les dédoublonne. S'il n'est qu'un motif, rien n'en sort.
    #[test]
    fn les_colonnes_d_un_sous_plan() {
        use crate::query::plan::{
            ApplyOp, CountExpr, DistinctOp, LimitOp, SkipOp, SortKey, SortOp, SortOrder,
        };
        let motif = |requete: &str| gql::translate(requete).unwrap().root;
        let apply = |subplan: LogicalOperator| {
            let plan = LogicalOperator::Apply(ApplyOp {
                input: Box::new(motif("MATCH (a) RETURN a")),
                subplan: Box::new(subplan),
                shared_variables: Vec::new(),
                optional: false,
            });
            noms_visibles(&plan, &Noms::new())
        };
        let trie = LogicalOperator::Sort(SortOp {
            keys: vec![SortKey {
                expression: var("q"),
                order: SortOrder::Ascending,
                nulls: None,
            }],
            input: Box::new(LogicalOperator::Distinct(DistinctOp {
                input: Box::new(motif("MATCH (x)-[r]->(y) RETURN r AS q")),
                columns: None,
            })),
        });
        let borne = LogicalOperator::Limit(LimitOp {
            count: CountExpr::Literal(2),
            input: Box::new(LogicalOperator::Skip(SkipOp {
                count: CountExpr::Literal(1),
                input: Box::new(trie),
            })),
        });
        let noms = apply(borne);
        assert_eq!(noms.get("q"), Some(&Genre::Arete));
        assert_eq!(noms.get("a"), Some(&Genre::Noeud));
        assert_eq!(noms.get("r"), None);

        let interne = LogicalOperator::EdgeScan(crate::query::plan::EdgeScanOp {
            variable: "r".into(),
            edge_types: Vec::new(),
            input: None,
        });
        assert_eq!(apply(interne).get("r"), None);
    }

    /// Une sous-requête scalaire a le genre de sa seule colonne ; une compréhension de
    /// motif, celui de sa projection, faite sur les noms du motif.
    #[test]
    fn les_sous_requetes_dans_une_expression() {
        let sous_plan = |requete: &str| Box::new(gql::translate(requete).unwrap().root);
        for (expression, attendu) in [
            (
                LogicalExpression::ValueSubquery(sous_plan("MATCH ()-[s]->(y) RETURN s")),
                Genre::Arete,
            ),
            (
                LogicalExpression::ValueSubquery(sous_plan("MATCH ()-[s]->(y) RETURN s, y")),
                Genre::Melange,
            ),
            (
                LogicalExpression::PatternComprehension {
                    subplan: sous_plan("MATCH ()-[s]->(y) RETURN s, y"),
                    projection: Box::new(LogicalExpression::List(vec![var("s"), var("r")])),
                },
                liste(liste(Genre::Arete)),
            ),
        ] {
            assert_eq!(g(&expression), attendu, "{expression:?}");
        }
    }

    /// Le raccourci répond comme le relevé complet, ou ne répond pas.
    #[test]
    fn le_raccourci_dit_la_meme_chose_que_le_releve() {
        let plan = gql::translate(
            "MATCH (a:X)-[r:R]->(b) WITH a, r AS q, b AS n \
             CREATE (c:Y)-[s:S]->(d:Y) SET c.k = 1 \
             MERGE (e:Y {k: 2}) MERGE (e)-[t:T]->(c) CREATE (c)-[:U]->(d)",
        )
        .unwrap();
        let mut op = &plan.root;
        while !matches!(op, LogicalOperator::CreateEdge(_)) {
            op = op.children()[0];
        }
        let noms = noms_visibles(op, &Noms::new());
        for (nom, en_vue) in [
            ("c", true),
            ("s", true),
            ("d", true),
            ("e", true),
            ("t", true),
            // Derrière la projection : au relevé complet de répondre.
            ("a", false),
            ("q", false),
            ("r", false),
            ("absent", false),
        ] {
            let genre = genre_en_vue(op, nom);
            assert_eq!(genre.is_some(), en_vue, "{nom}");
            if en_vue {
                assert_eq!(genre.as_ref(), noms.get(nom), "{nom}");
            }
        }
        // Un nom que rien ne lie, jusqu'au premier scan.
        let motif = gql::translate("MATCH (a:X) WHERE a.k = 1 SET a.k = 2")
            .unwrap()
            .root;
        let mut op = &motif;
        while !matches!(op, LogicalOperator::SetProperty(_)) {
            op = op.children()[0];
        }
        assert_eq!(genre_en_vue(op, "a"), Some(Genre::Noeud));
        assert_eq!(genre_en_vue(op, "b"), None);
    }

    /// Quand le plan ne prouve rien, l'écriture est refusée : ni les ensembles du
    /// planificateur ni le traducteur ne décident. Une étiquette ne va pas sur une
    /// relation prouvée.
    #[test]
    fn une_cible_dont_rien_n_est_prouve_est_refusee() {
        let store = obrain_substrate::SubstrateStore::open_tempfile().unwrap();
        let planner = super::super::Planner::new(std::sync::Arc::new(store));
        let entree = LogicalOperator::ParameterScan(crate::query::plan::ParameterScanOp {
            columns: vec!["x".into()],
        });
        for clause in ["SET", "DELETE"] {
            let refus = planner.cible_ecrite(clause, "x", &entree).unwrap_err();
            assert!(refus.to_string().contains("n'est pas prouvé"), "{refus}");
        }
        assert!(planner.exiger_un_noeud("SET", "x", &entree).is_err());

        // Un nom que le plan ne lie pas : refusé aussi, même si le planificateur
        // l'a déjà vu désigner une relation.
        planner.edge_columns.borrow_mut().insert("x".into());
        assert!(planner.cible_ecrite("DELETE", "x", &entree).is_err());
        assert!(planner.cible_ecrite("DELETE", "absent", &entree).is_err());

        // Prouvé : accepté, avec la sorte que dit le plan.
        let noeud = LogicalOperator::NodeScan(crate::query::plan::NodeScanOp {
            variable: "q".into(),
            label: None,
            input: None,
            pushdown_hint: None,
        });
        assert_eq!(
            planner.cible_ecrite("DELETE", "q", &noeud).unwrap(),
            Cible::Noeud
        );
        planner.exiger_un_noeud("SET", "q", &noeud).unwrap();
    }

    /// Une procédure qui déclare rendre des nœuds dans une colonne la prouve ; ses
    /// autres colonnes, et celles de toute autre procédure, restent inconnues.
    #[test]
    fn une_procedure_ne_prouve_que_les_colonnes_qu_elle_declare() {
        use crate::query::plan::{CallProcedureOp, ProcedureYield};
        let appel = |nom: &[&str], yields: Option<Vec<(&str, Option<&str>)>>| {
            let op = LogicalOperator::CallProcedure(CallProcedureOp {
                name: nom.iter().map(|s| (*s).to_string()).collect(),
                arguments: vec![],
                yield_items: yields.map(|items| {
                    items
                        .into_iter()
                        .map(|(champ, alias)| ProcedureYield {
                            field_name: champ.into(),
                            alias: alias.map(Into::into),
                        })
                        .collect()
                }),
            });
            noms_visibles(&op, &Noms::new())
        };
        let spatial = ["obrain", "spatial", "nearest"];
        let noms = appel(
            &spatial,
            Some(vec![("node", Some("q")), ("distance", None)]),
        );
        assert_eq!(noms.get("q"), Some(&Genre::Noeud));
        assert_eq!(noms.get("distance"), Some(&Genre::Inconnu));
        assert_eq!(appel(&spatial, None).get("node"), Some(&Genre::Noeud));
        let autre = appel(&["obrain", "pagerank"], Some(vec![("node", None)]));
        assert_eq!(autre.get("node"), Some(&Genre::Inconnu));
    }

    #[test]
    fn un_nom_importe_a_le_genre_qu_il_a_dehors() {
        let parametres = LogicalOperator::ParameterScan(crate::query::plan::ParameterScanOp {
            columns: vec!["r".into(), "inconnu".into()],
        });
        let noms = noms_visibles(&parametres, &env());
        assert_eq!(noms.get("r"), Some(&Genre::Arete));
        assert_eq!(noms.get("inconnu"), Some(&Genre::Inconnu));
        assert_eq!(noms.len(), 2);

        // `WITH *` importe tout.
        let tout = LogicalOperator::ParameterScan(crate::query::plan::ParameterScanOp {
            columns: vec!["*".into()],
        });
        assert_eq!(noms_visibles(&tout, &env()), env());
    }
}
