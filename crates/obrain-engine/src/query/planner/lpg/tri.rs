//! `ORDER BY` : trier, puis projeter.
//!
//! Une clé de tri lit ce que la clause rend (`RETURN a.nom AS n ORDER BY n`) et, tant que
//! rien n'a fondu les lignes, ce qu'elle ne rend pas (`RETURN a.nom ORDER BY a.age`). Le tri
//! se fait donc sous la projection, là où les deux se calculent ; la projection retire
//! ensuite ce qui n'a servi qu'à trier. Sous un `LIMIT`, elle ne traite que les lignes
//! gardées.
//!
//! `DISTINCT` fond des lignes : il passe avant le tri, qui ne lit plus que ce qu'il rend.

use obrain_common::utils::error::{QueryError, QueryErrorKind};

use super::genres::{Genre, genre_expression};
use super::{
    Arc, Error, GraphStore, HashMap, LogicalExpression, LogicalOperator, LogicalType, NullOrder,
    Operator, PhysicalSortKey, ProjectExpr, ProjectOperator, Result, SortDirection, SortOp,
    SortOperator, SortOrder, common, expression_to_string,
};
use crate::query::plan::{NullsOrdering, Projection, ReturnItem, ReturnOp, SortKey};
use crate::query::planner::common::group_key_column_names;
use crate::query::translators::common::variable_porteuse;

/// Un opérateur, et le nom de ses colonnes.
type Planifie = (Box<dyn Operator>, Vec<String>);

/// Ce que rend une clause : le nom de chaque colonne, et l'expression qu'elle calcule.
type Rendus = Vec<(String, LogicalExpression)>;

/// Les colonnes que le tri calcule, en plus de celles qu'il reçoit.
#[derive(Default)]
struct Calculs {
    colonnes: Rendus,
    /// Pour une colonne rendue que lit une clé, celle qui la calcule.
    rendues: HashMap<String, String>,
}

impl Calculs {
    /// La colonne qui calcule `expression`, ajoutée si aucune ne le fait.
    fn colonne(&mut self, expression: LogicalExpression) -> String {
        if let Some((nom, _)) = (self.colonnes.iter()).find(|(_, e)| e.s_ecrit_comme(&expression)) {
            return nom.clone();
        }
        // Le `_` la cache à un `RETURN *`.
        let nom = format!("_tri_{}", self.colonnes.len());
        self.colonnes.push((nom.clone(), expression));
        nom
    }

    /// La colonne qui calcule `expression`, que la clause rend sous le nom `rendue`.
    fn colonne_rendue(&mut self, rendue: &str, expression: &LogicalExpression) -> String {
        if let Some(nom) = self.rendues.get(rendue) {
            return nom.clone();
        }
        let nom = self.colonne(expression.clone());
        self.rendues.insert(rendue.to_string(), nom.clone());
        nom
    }

    fn contient(&self, nom: &str) -> bool {
        self.colonnes.iter().any(|(calculee, _)| calculee == nom)
    }
}

impl super::Planner {
    /// Plans a SORT (ORDER BY) operator.
    ///
    /// `limite` : quand l'appelant SAIT qu'au plus k lignes seront consommées
    /// — c'est `plan_limit` qui le sait, en voyant `Limit(k) → Sort` — le tri
    /// devient borné : `O(n log k)` au lieu de `O(n log n)`, et
    /// `SortOperator` n'émet que k lignes.
    ///
    /// La limite est un plafond de lignes ÉMISES. Un `Skip` intercalé la
    /// changerait en `skip + limit` ; `plan_limit` ne descend donc la limite
    /// que sur un `Sort` DIRECT, et laisse toute autre forme au chemin
    /// générique.
    pub(super) fn plan_sort(&self, sort: &SortOp, limite: Option<usize>) -> Result<Planifie> {
        if let Some(corrige) = self.separer_les_valeurs_d_un_tri(sort) {
            return self.plan_sort(&corrige, limite);
        }
        match sort.input.as_ref() {
            LogicalOperator::Return(ret) if ret.distinct => {
                self.trier_un_return_distinct(ret, sort, limite)
            }
            LogicalOperator::Return(ret) => {
                let (interieur, _clause) = self.entrer_dans_un_retour();
                let mut rendus = rendus_d_un_retour(&ret.items);
                let (entree, colonnes) =
                    self.trier_sous_la_projection(&mut rendus, sort, &ret.input, limite)?;
                let items: Vec<ReturnItem> = (rendus.into_iter())
                    .map(|(nom, expression)| ReturnItem {
                        expression,
                        alias: Some(nom),
                    })
                    .collect();
                // Trié dans un `CALL { … }` que suit une clause, il garde ses nœuds (#582).
                if interieur {
                    return self.projeter_un_retour(&items, &ret.input, entree, colonnes);
                }
                self.plan_return_with_input(&items, &ret.input, entree, colonnes)
            }
            LogicalOperator::Project(projet) if !projet.pass_through_input => {
                let mut rendus = rendus_par(&projet.projections);
                let (entree, colonnes) =
                    self.trier_sous_la_projection(&mut rendus, sort, &projet.input, limite)?;
                let projections = projections(rendus);
                self.plan_project_with_input(&projections, false, &projet.input, entree, colonnes)
            }
            entree => {
                let planifiee = self.planifier_sous_un_tri(&sort.keys, None, entree)?;
                let rendus = match entree {
                    LogicalOperator::Distinct(distinct) => match distinct.input.as_ref() {
                        LogicalOperator::Project(projet) => rendus_par(&projet.projections),
                        _ => Vec::new(),
                    },
                    _ => cles_de_groupe(entree),
                };
                self.trier_la_sortie(&rendus, entree, planifiee, &sort.keys, limite)
            }
        }
    }

    /// Trie `entree`, ce que lit la projection que `sort` trie, et rend ce que la projection
    /// doit lire à la place.
    ///
    /// Une colonne de `rendus` que le tri a calculée devient une lecture de cette colonne :
    /// elle ne se calcule pas deux fois.
    fn trier_sous_la_projection(
        &self,
        rendus: &mut Rendus,
        sort: &SortOp,
        entree: &LogicalOperator,
        limite: Option<usize>,
    ) -> Result<Planifie> {
        let (operateur, colonnes) =
            self.planifier_sous_un_tri(&sort.keys, Some(&sort.input), entree)?;
        let groupes = cles_de_groupe(entree);
        let mut calculs = Calculs::default();
        let mut lues = Vec::with_capacity(sort.keys.len());
        for cle in &sort.keys {
            let mut expression = cle.expression.clone();
            lire_les_colonnes(&mut expression, &groupes);
            lire_les_colonnes(&mut expression, rendus);
            lire_sous_la_projection(&mut expression, rendus, &mut calculs);
            verifier_la_portee(&expression, &colonnes, &calculs, entree)?;
            lues.push((colonne_de(expression, &mut calculs), cle));
        }
        let genres = self.genres_visibles(entree);
        for (rendue, expression) in rendus.iter_mut() {
            // Une entité se résout d'après l'expression qui la rend : ne la lui retirer que
            // si elle ne rend qu'une valeur.
            if let Some(nom) = calculs.rendues.get(rendue)
                && matches!(genre_expression(expression, &genres), Genre::Valeur)
            {
                self.scalar_columns.borrow_mut().insert(nom.clone());
                *expression = LogicalExpression::Variable(nom.clone());
            }
        }
        self.trier(operateur, colonnes, calculs, &lues, limite)
    }

    /// `RETURN DISTINCT … ORDER BY …` : comme `WITH DISTINCT … ORDER BY … RETURN …`. Les
    /// entités y restent des entités jusqu'au tri, qui peut en lire `id`, `labels`…
    fn trier_un_return_distinct(
        &self,
        ret: &ReturnOp,
        sort: &SortOp,
        limite: Option<usize>,
    ) -> Result<Planifie> {
        let (interieur, _clause) = self.entrer_dans_un_retour();
        let (operateur, colonnes) =
            self.planifier_sous_un_tri(&sort.keys, Some(&sort.input), &ret.input)?;
        let items = self.sans_etoile(&ret.items, &ret.input, &colonnes);
        let rendus = rendus_d_un_retour(&items);
        let (operateur, colonnes) = self.plan_project_with_input(
            &projections(rendus.clone()),
            false,
            &ret.input,
            operateur,
            colonnes,
        )?;
        let schema = self.derive_schema_from_columns(&colonnes);
        let distinctes = common::build_distinct(operateur, colonnes, None, schema);
        let retour = sort.input.as_ref();
        let (operateur, colonnes) =
            self.trier_la_sortie(&rendus, retour, distinctes, &sort.keys, limite)?;
        // Dans un `CALL { … }` que suit une clause, les entités restent des entités (#582).
        if interieur {
            return Ok((operateur, colonnes));
        }
        let items: Vec<ReturnItem> = (rendus.into_iter())
            .map(|(nom, _)| ReturnItem {
                expression: LogicalExpression::Variable(nom),
                alias: None,
            })
            .collect();
        self.plan_return_with_input(&items, retour, operateur, colonnes)
    }

    /// Trie la sortie de `source`, dont les colonnes `rendus` calculent ces expressions. Rend
    /// les mêmes colonnes qu'elle.
    fn trier_la_sortie(
        &self,
        rendus: &Rendus,
        source: &LogicalOperator,
        (operateur, colonnes): Planifie,
        cles: &[SortKey],
        limite: Option<usize>,
    ) -> Result<Planifie> {
        let mut calculs = Calculs::default();
        let mut lues = Vec::with_capacity(cles.len());
        for cle in cles {
            let mut expression = cle.expression.clone();
            lire_les_colonnes(&mut expression, rendus);
            verifier_la_portee(&expression, &colonnes, &calculs, source)?;
            lues.push((colonne_de(expression, &mut calculs), cle));
        }
        let rendues = colonnes.len();
        let (operateur, mut colonnes) = self.trier(operateur, colonnes, calculs, &lues, limite)?;
        if colonnes.len() == rendues {
            return Ok((operateur, colonnes));
        }
        colonnes.truncate(rendues);
        let types = self.derive_schema_from_columns(&colonnes);
        let gardees = (0..rendues).collect();
        let operateur = ProjectOperator::select_columns(operateur, gardees, types);
        Ok((Box::new(operateur), colonnes))
    }

    /// Calcule `calculs`, puis trie sur les colonnes `cles`. Les colonnes calculées restent, à
    /// la suite des autres.
    fn trier(
        &self,
        operateur: Box<dyn Operator>,
        colonnes: Vec<String>,
        calculs: Calculs,
        cles: &[(String, &SortKey)],
        limite: Option<usize>,
    ) -> Result<Planifie> {
        // Une clé peut lire une colonne rendue que le tri calcule aussi : d'abord celles-ci.
        let (ensuite, dabord): (Rendus, Rendus) =
            (calculs.colonnes.iter().cloned()).partition(|(_, expression)| {
                expression
                    .noms_lus()
                    .iter()
                    .any(|nom| calculs.contient(nom))
            });
        let planifiee = self.ajouter_des_colonnes((operateur, colonnes), &dabord)?;
        let (operateur, colonnes) = self.ajouter_des_colonnes(planifiee, &ensuite)?;

        let cles = (cles.iter())
            .map(|(nom, cle)| {
                let column = (colonnes.iter())
                    .position(|colonne| colonne == nom)
                    .ok_or_else(|| Error::Internal(format!("ORDER BY : colonne '{nom}' perdue")))?;
                Ok(PhysicalSortKey {
                    column,
                    direction: match cle.order {
                        SortOrder::Ascending => SortDirection::Ascending,
                        SortOrder::Descending => SortDirection::Descending,
                    },
                    null_order: match (cle.nulls, cle.order) {
                        (Some(NullsOrdering::First), _) => NullOrder::NullsFirst,
                        (Some(NullsOrdering::Last), _) => NullOrder::NullsLast,
                        // NULL est la plus grande valeur (convention PostgreSQL et Neo4j) : en
                        // queue si l'on monte, en tête si l'on descend.
                        (None, SortOrder::Ascending) => NullOrder::NullsLast,
                        (None, SortOrder::Descending) => NullOrder::NullsFirst,
                    },
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let schema = self.derive_schema_from_columns(&colonnes);
        let tri = SortOperator::new(operateur, cles, schema);
        // Tri borné : voir la preuve de stabilité sur `bounded_top_k`. Le résultat est le
        // PRÉFIXE EXACT du tri complet, ex æquo compris.
        let tri = match limite {
            Some(k) => tri.with_limit(k),
            None => tri,
        };
        Ok((Box::new(tri), colonnes))
    }

    /// Ajoute à ce que rend un opérateur les colonnes `nouvelles`, calculées sur la ligne.
    fn ajouter_des_colonnes(
        &self,
        (operateur, mut colonnes): Planifie,
        nouvelles: &[(String, LogicalExpression)],
    ) -> Result<Planifie> {
        if nouvelles.is_empty() {
            return Ok((operateur, colonnes));
        }
        let rangs: HashMap<String, usize> = (colonnes.iter().enumerate())
            .map(|(rang, nom)| (nom.clone(), rang))
            .collect();
        let mut projections: Vec<ProjectExpr> =
            (0..colonnes.len()).map(ProjectExpr::Column).collect();
        let mut types: Vec<LogicalType> = self.derive_schema_from_columns(&colonnes);
        for (nom, expression) in nouvelles {
            let (projection, type_) = self.projeter_une_expression(expression, &rangs)?;
            projections.push(projection);
            types.push(type_);
            colonnes.push(nom.clone());
        }
        let operateur = ProjectOperator::with_store(
            operateur,
            projections,
            types,
            Arc::clone(&self.store) as Arc<dyn GraphStore>,
        )
        .with_transaction_context(self.viewing_epoch, self.transaction_id)
        .with_read_only(self.read_only)
        .with_session_context(self.session_context.clone());
        Ok((Box::new(operateur), colonnes))
    }
}

/// Le nom d'une colonne rendue.
fn nom_rendu(alias: Option<&String>, expression: &LogicalExpression) -> String {
    alias
        .cloned()
        .unwrap_or_else(|| expression_to_string(expression))
}

fn rendus_d_un_retour(items: &[ReturnItem]) -> Rendus {
    (items.iter())
        .map(|item| {
            (
                nom_rendu(item.alias.as_ref(), &item.expression),
                item.expression.clone(),
            )
        })
        .collect()
}

fn rendus_par(projections: &[Projection]) -> Rendus {
    (projections.iter())
        .map(|p| {
            (
                nom_rendu(p.alias.as_ref(), &p.expression),
                p.expression.clone(),
            )
        })
        .collect()
}

fn projections(rendus: Rendus) -> Vec<Projection> {
    (rendus.into_iter())
        .map(|(nom, expression)| Projection {
            expression,
            alias: Some(nom),
        })
        .collect()
}

/// Les clés de groupe d'un agrégat : chacune se lit ensuite dans sa colonne.
fn cles_de_groupe(op: &LogicalOperator) -> Rendus {
    match op {
        LogicalOperator::Aggregate(agregat) => group_key_column_names(&agregat.group_by)
            .into_iter()
            .zip(agregat.group_by.iter().cloned())
            .collect(),
        _ => Vec::new(),
    }
}

/// Réécrit une clé sur ce que rend `entree`, l'opérateur qu'elle trie : ce que la clause calcule
/// se lit dans sa colonne, même si un alias a pris le nom d'une variable qu'elle lit.
pub(super) fn lire_ce_que_rend(expression: &mut LogicalExpression, entree: &LogicalOperator) {
    let (rendus, source) = match entree {
        LogicalOperator::Return(ret) => (rendus_d_un_retour(&ret.items), Some(&*ret.input)),
        LogicalOperator::Project(projet) if !projet.pass_through_input => {
            (rendus_par(&projet.projections), Some(&*projet.input))
        }
        LogicalOperator::Distinct(distinct) => match &*distinct.input {
            LogicalOperator::Project(projet) => (rendus_par(&projet.projections), None),
            _ => (Vec::new(), None),
        },
        _ => (cles_de_groupe(entree), None),
    };
    if let Some(source) = source {
        lire_les_colonnes(expression, &cles_de_groupe(source));
    }
    lire_les_colonnes(expression, &rendus);
}

/// La colonne où se lit `expression`.
fn colonne_de(expression: LogicalExpression, calculs: &mut Calculs) -> String {
    match expression {
        LogicalExpression::Variable(nom) => nom,
        calculee => calculs.colonne(calculee),
    }
}

/// Réécrit une clé sur ce que rendent les colonnes `rendus` : chaque sous-expression que
/// l'une calcule, et chaque variable que l'une recopie, s'y lit.
fn lire_les_colonnes(expression: &mut LogicalExpression, rendus: &Rendus) {
    let deja_lue = match expression {
        LogicalExpression::Literal(_) => true,
        // Dans `RETURN b AS a, a AS b ORDER BY a`, `a` est la première colonne.
        LogicalExpression::Variable(nom) => rendus.iter().any(|(rendue, _)| rendue == nom),
        _ => false,
    };
    if deja_lue {
        return;
    }
    if let Some((nom, _)) = rendus.iter().find(|(_, e)| e.s_ecrit_comme(expression)) {
        *expression = LogicalExpression::Variable(nom.clone());
        return;
    }
    // `RETURN DISTINCT a AS b ORDER BY a.nom`.
    if let LogicalExpression::Property { variable, .. }
    | LogicalExpression::Labels(variable)
    | LogicalExpression::Type(variable)
    | LogicalExpression::Id(variable) = expression
        && !rendus.iter().any(|(nom, _)| nom == variable)
        && let Some((nom, _)) = (rendus.iter())
            .find(|(_, e)| matches!(e, LogicalExpression::Variable(v) if v == variable))
    {
        variable.clone_from(nom);
        return;
    }
    for sous_expression in expression.sur_la_ligne_mut() {
        lire_les_colonnes(sous_expression, rendus);
    }
}

/// Réécrit une clé, qui nomme les colonnes `rendus`, sur ce que lit leur projection : un alias
/// y devient la variable qu'il renomme, ou la colonne qui calcule ce qu'il nomme.
fn lire_sous_la_projection(
    expression: &mut LogicalExpression,
    rendus: &Rendus,
    calculs: &mut Calculs,
) {
    expression.pour_chaque_nom(&mut |nom| {
        // `length(q)` se lit dans `_path_length_q`.
        let porteuse = variable_porteuse(nom).to_string();
        match rendus.iter().find(|(rendue, _)| *rendue == porteuse) {
            Some((_, LogicalExpression::Variable(source))) => {
                nom.replace_range(nom.len() - porteuse.len().., source);
            }
            Some((_, nommee)) if *nom == porteuse => {
                *nom = calculs.colonne_rendue(&porteuse, nommee);
            }
            _ => {}
        }
    });
}

/// Refuse une clé qui lit un nom que ni `colonnes` ni `calculs` ne portent.
fn verifier_la_portee(
    expression: &LogicalExpression,
    colonnes: &[String],
    calculs: &Calculs,
    source: &LogicalOperator,
) -> Result<()> {
    let absent = (expression.noms_lus().into_iter())
        .find(|nom| !colonnes.contains(nom) && !calculs.contient(nom));
    let Some(nom) = absent else {
        return Ok(());
    };
    let nom = variable_porteuse(&nom);
    let raison = match source {
        LogicalOperator::Aggregate(_) | LogicalOperator::HorizontalAggregate(_) => {
            " : une agrégation ne garde que ses clés de groupe et ses résultats. Trier sur \
             l'agrégat lui-même, ou grouper aussi par cette clé"
        }
        LogicalOperator::Distinct(_) | LogicalOperator::Return(_) => {
            " : un DISTINCT ne garde que ce qu'il rend. Rendre aussi cette clé"
        }
        _ => "",
    };
    Err(Error::Query(QueryError::new(
        QueryErrorKind::Semantic,
        format!("ORDER BY lit '{nom}', qui n'est pas en portée{raison}"),
    )))
}
