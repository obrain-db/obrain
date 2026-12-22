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
//! Rien n'est deviné. Ce qui n'est pas prouvé est [`Genre::Inconnu`] et garde le
//! comportement d'avant ; ce qui est prouvé n'être pas une entité, ou être tantôt
//! l'une, tantôt l'autre, est refusé à l'écriture ([`super::Planner::cible_ecrite`]).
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
    AggregateFunction, BinaryOp, JoinType, LogicalExpression, LogicalOperator, MapProjectionEntry,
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
    /// Une carte aux clés connues. Une clé absente vaut NULL.
    Carte(BTreeMap<String, Genre>),
    /// NULL écrit dans la requête : compatible avec tout genre.
    Nul,
    /// Tantôt un nœud, tantôt une arête ou autre chose, selon la ligne ou
    /// l'élément : PROUVÉ indécidable, puisque la valeur ne le dit pas.
    Melange,
    /// Rien n'est prouvé.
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
            Self::Valeur => Self::Valeur,
            Self::Nul => Self::Nul,
            _ => Self::Inconnu,
        }
    }

    /// Genre du champ `cle` de cette valeur (`x.cle`).
    fn champ(&self, cle: &str) -> Self {
        match self {
            Self::Carte(champs) => champs.get(cle).cloned().unwrap_or(Self::Nul),
            // Une propriété n'est jamais une entité, ni un composant de date.
            Self::Noeud | Self::Arete | Self::Valeur | Self::Liste(_) => Self::Valeur,
            Self::Nul => Self::Nul,
            Self::Melange | Self::Inconnu => Self::Inconnu,
        }
    }

    /// Genre d'une valeur qui vient de `self` ou de `autre` : les branches d'un
    /// `CASE`, les arguments d'un `coalesce`, les éléments d'une liste.
    fn ou(self, autre: Self) -> Self {
        match (self, autre) {
            (Self::Nul, genre) | (genre, Self::Nul) => genre,
            (a, b) if a == b => a,
            (Self::Inconnu, _) | (_, Self::Inconnu) => Self::Inconnu,
            (Self::Liste(a), Self::Liste(b)) => a.ou(*b).en_liste(),
            (Self::Carte(mut a), Self::Carte(b)) => {
                for (cle, genre) in b {
                    let deja = a.remove(&cle).unwrap_or(Self::Nul);
                    a.insert(cle, deja.ou(genre));
                }
                Self::Carte(a)
            }
            // Une entité d'un côté, autre chose de l'autre.
            (Self::Noeud | Self::Arete | Self::Melange, _)
            | (_, Self::Noeud | Self::Arete | Self::Melange) => Self::Melange,
            _ => Self::Inconnu,
        }
    }

    /// Vrai si une entité, ou quelque chose d'inconnu, peut se trouver dans
    /// cette valeur.
    fn peut_contenir_une_entite(&self) -> bool {
        match self {
            Self::Valeur | Self::Nul => false,
            Self::Liste(element) => element.peut_contenir_une_entite(),
            Self::Carte(champs) => champs.values().any(Self::peut_contenir_une_entite),
            Self::Noeud | Self::Arete | Self::Melange | Self::Inconnu => true,
        }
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
            (a, b) if a.peut_contenir_une_entite() || b.peut_contenir_une_entite() => {
                Genre::Inconnu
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
        ),
        E::MapProjection { base, entries } => {
            let base = noms.get(base).cloned().unwrap_or(Genre::Inconnu);
            let mut champs = BTreeMap::new();
            let mut toutes = false;
            for entree in entries {
                match entree {
                    MapProjectionEntry::PropertySelector(cle) => {
                        champs.insert(cle.clone(), base.champ(cle));
                    }
                    MapProjectionEntry::LiteralEntry(cle, e) => {
                        champs.insert(cle.clone(), genre_expression(e, noms));
                    }
                    MapProjectionEntry::AllProperties => toutes = true,
                }
            }
            // `.*` ajoute des clés que le plan ne nomme pas.
            if toutes && champs.values().any(Genre::peut_contenir_une_entite) {
                Genre::Inconnu
            } else if toutes {
                Genre::Valeur
            } else {
                Genre::Carte(champs)
            }
        }
        E::IndexAccess { base, index } => match (genre_expression(base, noms), index.as_ref()) {
            // `carte['cle']`, `noeud['cle']`.
            (genre, E::Literal(Value::String(cle))) => genre.champ(cle),
            (genre, _) => genre.element(),
        },
        E::SliceAccess { base, .. } => match genre_expression(base, noms) {
            genre @ (Genre::Liste(_) | Genre::Valeur | Genre::Nul) => genre,
            _ => Genre::Inconnu,
        },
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
            let depart = genre_expression(initial, noms);
            let mut dedans = noms.clone();
            dedans.insert(variable.clone(), genre_expression(list, noms).element());
            dedans.insert(accumulator.clone(), depart.clone());
            depart.ou(genre_expression(expression, &dedans))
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
                _ => Genre::Inconnu,
            }
        }
        E::FunctionCall { name, args, .. } => genre_appel(name, args, expression, noms),
    }
}

/// Genre du résultat d'une fonction.
fn genre_appel(
    nom: &str,
    args: &[LogicalExpression],
    appel: &LogicalExpression,
    noms: &Noms,
) -> Genre {
    use crate::query::translators::common::{VariableKind, expression_kind};
    let premier = || {
        args.first()
            .map_or(Genre::Inconnu, |e| genre_expression(e, noms))
    };
    match nom.to_ascii_lowercase().as_str() {
        // Enveloppes d'identité posées par les traducteurs.
        "__genre_noeuds" | "__genre_aretes" => premier(),
        // `<expression>.<propriété>`.
        "__component" => match args.get(1) {
            Some(LogicalExpression::Literal(Value::String(cle))) => premier().champ(cle),
            _ => Genre::Inconnu,
        },
        "nodes" => Genre::Noeud.en_liste(),
        "relationships" | "edges" => Genre::Arete.en_liste(),
        "startnode" | "endnode" => Genre::Noeud,
        "head" | "last" => premier().element(),
        "tail" | "reverse" => match premier() {
            genre @ (Genre::Liste(_) | Genre::Valeur | Genre::Nul) => genre,
            _ => Genre::Inconnu,
        },
        "coalesce" => genre_commun(args, noms),
        "nullif" => premier(),
        // Les fonctions que les traducteurs tiennent pour scalaires.
        _ => match expression_kind(appel, &HashMap::new()) {
            VariableKind::Scalar => Genre::Valeur,
            _ => Genre::Inconnu,
        },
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
                let un_seul_saut = saut.min_hops == 1 && saut.max_hops == Some(1);
                noms.insert(
                    arete.clone(),
                    if un_seul_saut {
                        Genre::Arete
                    } else {
                        Genre::Arete.en_liste()
                    },
                );
            }
            if let Some(chemin) = &saut.path_alias {
                noms.insert(chemin.clone(), Genre::Inconnu);
            }
        }
        LO::ShortestPath(recherche) => {
            collecter(&recherche.input, importes, noms);
            noms.insert(recherche.path_alias.clone(), Genre::Inconnu);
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
                        AggregateFunction::Min | AggregateFunction::Max | AggregateFunction::Sample,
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
            let entree = noms_visibles(&carte.input, importes);
            let genre = match entree.get(&carte.value_var) {
                Some(valeur) if !valeur.peut_contenir_une_entite() => Genre::Valeur,
                _ => Genre::Inconnu,
            };
            noms.extend(entree);
            noms.insert(carte.alias.clone(), genre);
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
        }
        LO::MergeRelationship(fusion) => {
            collecter(&fusion.input, importes, noms);
            noms.insert(fusion.variable.clone(), Genre::Arete);
        }
        LO::CallProcedure(appel) => {
            for item in appel.yield_items.iter().flatten() {
                let nom = item.alias.as_ref().unwrap_or(&item.field_name);
                noms.insert(nom.clone(), Genre::Inconnu);
            }
        }
        LO::LoadData(lecture) => {
            noms.insert(lecture.variable.clone(), Genre::Valeur);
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
    /// `nom` est prouvé n'être pas une entité, ou l'être tantôt d'une sorte, tantôt
    /// d'une autre : l'écriture viserait l'entité qui porte par hasard le même
    /// entier.
    pub(super) fn cible_prouvee(
        &self,
        clause: &str,
        nom: &str,
        entree: &LogicalOperator,
    ) -> Result<Option<Cible>> {
        let raison = match self.genres_visibles(entree).remove(nom) {
            Some(Genre::Noeud) => return Ok(Some(Cible::Noeud)),
            Some(Genre::Arete) => return Ok(Some(Cible::Arete)),
            Some(Genre::Inconnu | Genre::Nul) | None => return Ok(None),
            Some(Genre::Valeur) => "est une valeur (nombre, texte, propriété…)",
            Some(Genre::Liste(_)) => "est une liste ; la dérouler d'abord avec UNWIND",
            Some(Genre::Carte(_)) => "est une carte ; en sortir l'entité avec WITH",
            Some(Genre::Melange) => {
                "désigne tantôt un nœud, tantôt autre chose. Une valeur ne dit pas à quelle \
                 sorte d'entité son identifiant appartient : traiter chaque sorte à part"
            }
        };
        Err(Error::Query(QueryError::new(
            QueryErrorKind::Semantic,
            format!("{clause} attend un nœud ou une relation : « {nom} » {raison}"),
        )))
    }

    /// Comme [`Self::cible_prouvee`] ; quand rien n'est prouvé, ce que disent les
    /// ensembles du planificateur, comme avant : une arête si le nom en a déjà
    /// désigné une, un nœud sinon.
    ///
    /// # Errors
    ///
    /// Les mêmes.
    pub(super) fn cible_ecrite(
        &self,
        clause: &str,
        nom: &str,
        entree: &LogicalOperator,
    ) -> Result<Cible> {
        Ok(match self.cible_prouvee(clause, nom, entree)? {
            Some(cible) => cible,
            None if self.edge_columns.borrow().contains(nom) => Cible::Arete,
            None => Cible::Noeud,
        })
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

    fn carte(champs: &[(&str, Genre)]) -> Genre {
        Genre::Carte(
            champs
                .iter()
                .map(|(cle, genre)| ((*cle).to_string(), genre.clone()))
                .collect(),
        )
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
            (cas(vec![var("r")], Some(var("x"))), Genre::Inconnu),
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
            (appel("inconnue", vec![var("rs")]), Genre::Inconnu),
            (
                appel("__genre_aretes", vec![var("rs")]),
                liste(Genre::Arete),
            ),
            (
                appel("__component", vec![var("m"), texte("e")]),
                Genre::Arete,
            ),
            (
                appel("__component", vec![var("m"), entier(1)]),
                Genre::Inconnu,
            ),
            (LogicalExpression::Parameter("p".into()), Genre::Valeur),
            (LogicalExpression::Id("r".into()), Genre::Valeur),
            (var("absente"), Genre::Inconnu),
            (nul(), Genre::Nul),
        ] {
            assert_eq!(g(&expression), attendu, "{expression:?}");
        }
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
            (somme(var("x"), entier(2)), Genre::Inconnu),
            (index(var("rs"), entier(0)), Genre::Arete),
            (index(var("m"), texte("e")), Genre::Arete),
            (index(var("n"), texte("k")), Genre::Valeur),
            (index(var("x"), entier(0)), Genre::Inconnu),
            (tranche(var("rs")), liste(Genre::Arete)),
            (tranche(var("n")), Genre::Inconnu),
            (champ("m", "e"), Genre::Arete),
            (champ("m", "k"), Genre::Valeur),
            // Une clé absente d'une carte vaut NULL.
            (champ("m", "absente"), Genre::Nul),
            (champ("n", "k"), Genre::Valeur),
            (champ("x", "k"), Genre::Inconnu),
            (champ("z", "k"), Genre::Nul),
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
            (
                projection("n", vec![MapProjectionEntry::AllProperties]),
                Genre::Valeur,
            ),
            // `.*` ajoute des clés que le plan ne nomme pas.
            (
                projection(
                    "n",
                    vec![
                        MapProjectionEntry::AllProperties,
                        MapProjectionEntry::LiteralEntry("r".into(), var("r")),
                    ],
                ),
                Genre::Inconnu,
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
