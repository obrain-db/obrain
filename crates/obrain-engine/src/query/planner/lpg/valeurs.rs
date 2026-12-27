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
//!
//! Dans l'autre sens (obrain#584) : `MATCH (p) WHERE p = 1` comparait l'identifiant de `p` à
//! 1, et rendait le nœud qui porte cet identifiant. Un nœud n'est égal à aucun nombre. Quand
//! le plan prouve qu'un côté d'une comparaison est une entité et que l'autre n'en est pas une,
//! la comparaison est réécrite en ce qu'elle vaut : voir [`comparer_une_entite`].
//!
//! Derrière une expression, l'accès à une propriété est un appel, `__component(a.ref, 'x')`, et
//! l'évaluateur y lisait de même l'entité qui porte l'entier obtenu : `a.ref.x`, pour `ref`
//! valant 2, rendait la propriété `x` du nœud 2. Le plan lui dit ce qu'est la base, quand il le
//! prouve : voir [`dire_le_genre_de_la_base`].
//!
//! `labels`, `type`, `id`, `keys`, `properties` et `x:A` ne lisent une entité que dans une
//! colonne. `labels(startNode(r))`, `type(relationships(p)[0])` et `id(m.n)` valaient NULL, et
//! `WHERE startNode(r):A` ne gardait aucune ligne (obrain#631). L'entité calculée y est mise
//! dans une colonne, comme l'aurait fait un `WITH` : voir [`nommer_les_entites`].

use std::collections::{HashMap, HashSet};

use obrain_common::types::Value;

use super::genres::{Genre, Noms, genre_expression};
use super::motifs::repris_par;
use super::tri::lire_ce_que_rend;
use crate::query::plan::{
    AggregateFunction, AggregateOp, BinaryOp, ListPredicateKind, LogicalExpression as Ex,
    LogicalOperator as Lo, MapProjectionEntry, ProjectOp, Projection, SortKey, SortOp, UnaryOp,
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
    /// Ceux qu'un motif lie comme nœud, et que rien d'autre ne donne : ni une relation, ni un
    /// chemin, ni un calcul.
    noeuds_seuls: HashSet<String>,
    /// De même pour une relation.
    aretes_seules: HashSet<String>,
    /// Les noms calculés qui, à coup sûr, ne sont pas une entité et n'en portent pas :
    /// l'élément d'un paramètre ou d'une liste écrite, un compte, une propriété. Les trois
    /// ensembles ne servent qu'à ne rien chercher quand il n'y a rien à trouver
    /// ([`Self::peut_comparer_une_entite`]) ; un nom qui n'y est pas est examiné.
    valeurs_sures: HashSet<String>,
    /// Les noms liés hors d'un calcul et qui peuvent être une carte : une colonne de procédure,
    /// la carte d'un `MapCollect`.
    cartes_possibles: HashSet<String>,
    /// Une procédure appelée sans `YIELD` donne des colonnes dont le plan n'écrit pas le nom :
    /// aucun nom n'est alors tenu pour sûr.
    tout_examiner: bool,
    /// Aucune comparaison du plan, sous-plans compris, ne demande d'examen : c'est le cas de
    /// presque toutes les requêtes, et la question ne se repose plus opérateur par opérateur.
    rien_a_examiner: bool,
    appels: Appels,
}

/// Les appels d'un plan que l'évaluateur ne sait pas jouer seul. Presque aucun plan n'en a.
#[derive(Clone, Copy, Default)]
struct Appels {
    /// L'un lit la propriété d'une expression sans dire ce qu'elle est
    /// ([`est_un_acces_sans_genre`]).
    acces_sans_genre: bool,
    /// L'un demande ses étiquettes, son type… à une expression ([`demande_une_entite`]).
    demande_une_entite: bool,
}

/// Ce qu'une expression est, à sa seule écriture et d'après les noms du plan.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Sorte {
    /// Ni une entité, ni rien qui en porte une.
    Valeur,
    Noeud,
    Arete,
    /// L'écriture ne le dit pas.
    Inconnue,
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
            sures,
            mut pas_sures,
            a_juger,
            cartes_possibles,
            colonnes_sans_nom,
            comparaisons,
            appels,
            ..
        } = releve;
        let entites = noeuds.iter().chain(&aretes);
        let suspects = (noeuds.intersection(&aretes))
            .chain(entites.filter(|nom| calcules.contains(**nom) || chemins.contains(*nom)))
            .map(ToString::to_string)
            .collect();
        // Les trois ensembles ne servent qu'à classer une comparaison qui met en jeu une
        // variable nue, ou la propriété d'un nom calculé. Presque aucun plan n'en a : ils ne
        // sont alors pas bâtis, et `sorte` répond sans eux (au pire, elle répond « inconnue »).
        let utile = colonnes_sans_nom
            || (comparaisons.iter()).any(|c| demande_les_noms(c, &calcules, &cartes_possibles));
        if !utile {
            let mut noms = Self {
                calcules,
                suspects,
                cartes_possibles: cartes_possibles.iter().map(ToString::to_string).collect(),
                appels,
                ..Self::default()
            };
            noms.rien_a_examiner = !(comparaisons.iter()).any(|c| noms.est_a_examiner(c));
            return noms;
        }
        // Un nom n'entre dans un de ces ensembles que si TOUTES ses définitions le permettent.
        let seuls = |les_uns: &HashSet<&str>, les_autres: &HashSet<&str>| -> HashSet<String> {
            (les_uns.iter())
                .filter(|nom| {
                    !les_autres.contains(**nom)
                        && !chemins.contains(**nom)
                        && !calcules.contains(**nom)
                        && !pas_sures.contains(**nom)
                })
                .map(ToString::to_string)
                .collect()
        };
        let noeuds_seuls = seuls(&noeuds, &aretes);
        let aretes_seules = seuls(&aretes, &noeuds);
        let pas_une_entite =
            |nom: &str| !noeuds.contains(nom) && !aretes.contains(nom) && !chemins.contains(nom);
        // Premier tour : ce que l'écriture seule dit. Un nom qui a une définition à lire
        // attend le second.
        let en_attente: HashSet<&str> = a_juger.iter().map(|(nom, _)| *nom).collect();
        let valeurs_sures = (sures.iter())
            .filter(|nom| {
                !pas_sures.contains(**nom) && !en_attente.contains(**nom) && pas_une_entite(nom)
            })
            .map(ToString::to_string)
            .collect();
        let mut noms = Self {
            calcules,
            suspects,
            noeuds_seuls,
            aretes_seules,
            valeurs_sures,
            cartes_possibles: cartes_possibles.iter().map(ToString::to_string).collect(),
            tout_examiner: colonnes_sans_nom,
            rien_a_examiner: false,
            appels,
        };
        // Second tour : `WITH coalesce(p.rang, 0) AS rang`, `UNWIND $ids AS id`. La définition
        // est lue avec les noms du premier tour, qui ne dépendent d'aucune autre.
        for (nom, definition) in &a_juger {
            if noms.sorte(definition) != Sorte::Valeur {
                pas_sures.insert((*nom).to_string());
            }
        }
        let jugees = (en_attente.into_iter())
            .filter(|nom| !pas_sures.contains(*nom) && pas_une_entite(nom))
            .map(ToString::to_string);
        noms.valeurs_sures.extend(jugees);
        noms.rien_a_examiner = !(comparaisons.iter()).any(|c| noms.est_a_examiner(c));
        noms
    }

    /// `e` compare-t-elle deux choses dont l'une peut être une entité et l'autre non, sans que
    /// l'écriture et ces noms suffisent à l'exclure ? (obrain#584)
    ///
    /// Presque jamais : `p.id = $id`, `a <> b` entre deux nœuds d'un motif, `p.id = pid` où
    /// `pid` sort d'un `UNWIND $ids`, `coalesce(p.rang, 0) > 5` ne demandent aucune recherche.
    /// C'est ce qui rend la réécriture gratuite pour les requêtes qu'elle ne touche pas.
    fn peut_comparer_une_entite(&self, e: &Ex) -> bool {
        if self.rien_a_examiner {
            return false;
        }
        self.est_a_examiner(e)
            || (e.sur_la_ligne().into_iter())
                .chain(par_element(e))
                .any(|partie| self.peut_comparer_une_entite(partie))
    }

    /// `e` est-elle une comparaison dont les deux côtés ne sont pas, à coup sûr, de la même
    /// sorte ? Ce qu'elle contient n'est pas regardé.
    fn est_a_examiner(&self, e: &Ex) -> bool {
        match e {
            Ex::Binary { left, op, right } if est_une_comparaison(*op) => {
                if rend_un_identifiant(left) || rend_un_identifiant(right) {
                    return false;
                }
                let gauche = self.sorte(left);
                let droite = match (&**right, op) {
                    // `x IN [a, b]` compare `x` à chaque élément.
                    (Ex::List(elements), BinaryOp::In) => self.sorte_commune(elements),
                    _ => self.sorte(right),
                };
                gauche == Sorte::Inconnue || gauche != droite
            }
            _ => false,
        }
    }

    /// Ce que `e` est, sans rien calculer : la même lecture que [`genre_expression`], réduite à
    /// ce que l'écriture et les trois ensembles permettent d'affirmer. Dans le doute,
    /// [`Sorte::Inconnue`], et la comparaison est examinée pour de bon.
    fn sorte(&self, e: &Ex) -> Sorte {
        use Sorte::{Arete, Inconnue, Noeud, Valeur};
        let valeur_si = |condition: bool| if condition { Valeur } else { Inconnue };
        match e {
            Ex::Variable(_) if self.tout_examiner => Inconnue,
            Ex::Variable(nom) if self.noeuds_seuls.contains(nom) => Noeud,
            Ex::Variable(nom) if self.aretes_seules.contains(nom) => Arete,
            Ex::Variable(nom) => valeur_si(self.valeurs_sures.contains(nom)),
            // La propriété d'une entité est une valeur ; celle d'une carte est ce que la carte
            // porte, et une carte vient d'un calcul ou d'une procédure.
            Ex::Property { variable, .. } => valeur_si(
                !self.tout_examiner
                    && (self.valeurs_sures.contains(variable)
                        || !(self.calcules.contains(variable)
                            || self.cartes_possibles.contains(variable))),
            ),
            Ex::Literal(_)
            | Ex::Parameter(_)
            | Ex::Id(_)
            | Ex::Labels(_)
            | Ex::Type(_)
            | Ex::Unary { .. }
            | Ex::ListPredicate { .. }
            | Ex::ExistsSubquery(_)
            | Ex::CountSubquery(_) => Valeur,
            // Deux listes mises bout à bout portent ce que chacune porte.
            Ex::Binary {
                left,
                op: BinaryOp::Add | BinaryOp::Concat,
                right,
            } => valeur_si(self.sorte(left) == Valeur && self.sorte(right) == Valeur),
            Ex::Binary { .. } => Valeur,
            Ex::List(elements) => {
                valeur_si(elements.iter().all(|element| self.sorte(element) == Valeur))
            }
            Ex::Case {
                when_clauses,
                else_clause,
                ..
            } => self.sorte_commune(
                (when_clauses.iter().map(|(_, valeur)| valeur)).chain(else_clause.as_deref()),
            ),
            // L'élément ou la partie d'une valeur est une valeur.
            Ex::IndexAccess { base, .. } | Ex::SliceAccess { base, .. } => {
                valeur_si(self.sorte(base) == Valeur)
            }
            Ex::FunctionCall { name, args, .. } => self.sorte_d_un_appel(name, args),
            _ => Inconnue,
        }
    }

    /// Les fonctions qui rendent une entité, ou ce qu'elles ont reçu, sont celles de
    /// `genres::genre_appel`. Toute autre rend une valeur.
    fn sorte_d_un_appel(&self, nom: &str, args: &[Ex]) -> Sorte {
        let est = |noms: &[&str]| noms.iter().any(|n| nom.eq_ignore_ascii_case(n));
        if est(&["startnode", "endnode"]) {
            // L'identifiant d'un nœud (obrain#180) : ni un nœud, ni une valeur comme une autre.
            Sorte::Inconnue
        } else if est(&["coalesce"]) {
            self.sorte_commune(args)
        } else if est(&["nullif"]) {
            args.first().map_or(Sorte::Valeur, |e| self.sorte(e))
        } else if est(&[
            "head",
            "last",
            "tail",
            "reverse",
            "apoc.coll.toset",
            "apoc.coll.sort",
            "tolist",
            "totypedlist",
            "__component",
        ]) {
            // Ce qu'elles rendent sort de leur premier argument.
            match args.first().map(|e| self.sorte(e)) {
                None | Some(Sorte::Valeur) => Sorte::Valeur,
                Some(_) => Sorte::Inconnue,
            }
        } else if est(&[
            "__genre_noeuds",
            "__genre_aretes",
            "path",
            "nodes",
            "relationships",
            "edges",
        ]) {
            Sorte::Inconnue
        } else {
            Sorte::Valeur
        }
    }

    /// La sorte que partagent ces expressions, `NULL` écrit mis à part : `coalesce(a, b)`, les
    /// branches d'un `CASE`, les éléments d'une liste écrite.
    fn sorte_commune<'e>(&self, parties: impl IntoIterator<Item = &'e Ex>) -> Sorte {
        let mut commune = None;
        for partie in parties {
            if matches!(partie, Ex::Literal(Value::Null)) {
                continue;
            }
            let sorte = self.sorte(partie);
            match commune {
                None => commune = Some(sorte),
                Some(deja) if deja == sorte => {}
                Some(_) => return Sorte::Inconnue,
            }
        }
        commune.unwrap_or(Sorte::Valeur)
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
    /// Les noms calculés dont une définition, à sa seule écriture, n'est pas une entité ; ceux
    /// dont une définition ne le dit pas ; et ceux qui sont la propriété d'une variable, à
    /// juger quand on saura ce qu'est cette variable.
    sures: HashSet<&'a str>,
    pas_sures: HashSet<String>,
    /// Les noms dont une définition est une expression à lire une fois les motifs connus :
    /// `WITH p.rang AS rang`, `UNWIND $ids AS id`, `min(p.age) AS age`.
    a_juger: Vec<(&'a str, &'a Ex)>,
    /// Les noms qu'une procédure ou un `MapCollect` lie, et qui peuvent être une carte.
    cartes_possibles: HashSet<&'a str>,
    /// Une procédure appelée sans `YIELD` donne des colonnes dont le plan n'écrit pas le nom.
    colonnes_sans_nom: bool,
    /// Les comparaisons du plan, où qu'elles soient.
    comparaisons: Vec<&'a Ex>,
    appels: Appels,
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
                // Un compte, une somme ou une moyenne nommés ne sont pas des entités. Une clé
                // calculée ou un agrégat sans nom ne disent rien.
                for (nom, _) in group_key_column_names(&a.group_by)
                    .into_iter()
                    .zip(&a.group_by)
                    .filter(|(_, cle)| !est_une_variable(cle))
                {
                    self.douter(&nom);
                }
                for agregat in &a.aggregates {
                    match (&agregat.alias, &agregat.expression) {
                        (Some(alias), _) if est_un_nombre_agrege(agregat.function) => {
                            self.sures.insert(alias);
                        }
                        // `min(p.age)`, `collect(p.nom)` : ce que l'agrégat lit, il le rend.
                        (Some(alias), Some(lu)) if agregat.expression2.is_none() => {
                            self.a_juger.push((alias, lu));
                        }
                        (Some(alias), _) => self.douter(alias),
                        (None, _) => self.douter(&default_aggregate_column_name(agregat.function)),
                    }
                }
            }
            Lo::HorizontalAggregate(a) => {
                self.calcule(&a.alias);
                self.sures.insert(&a.alias);
            }
            Lo::Unwind(u) => {
                self.calcule(&u.variable);
                // L'élément d'une liste de valeurs est une valeur.
                self.a_juger.push((&u.variable, &u.expression));
                for rang in u.ordinality_var.iter().chain(&u.offset_var) {
                    self.calcule(rang);
                    self.sures.insert(rang);
                }
            }
            Lo::Bind(b) => self.colonne(&b.expression, Some(&b.variable)),
            Lo::LoadData(l) => {
                self.calcule(&l.variable);
                self.douter(&l.variable);
            }
            // Ce qui suit lie un nom sans passer par un motif ni par un calcul. La liste est
            // celle de `genres::collecter` : un nom lié ici n'est tenu ni pour un nœud de
            // motif, ni pour une valeur sûre, quoi qu'en dise une autre définition.
            Lo::CreateNode(creation) => self.douter(&creation.variable),
            Lo::CreateEdge(creation) => {
                (creation.variable.iter()).for_each(|nom| self.douter(nom));
            }
            Lo::Merge(fusion) => {
                self.douter(&fusion.variable);
                (fusion.created_flag.iter()).for_each(|nom| self.douter(nom));
            }
            Lo::MergeRelationship(fusion) => {
                self.douter(&fusion.variable);
                (fusion.created_flag.iter()).for_each(|nom| self.douter(nom));
            }
            Lo::MapCollect(carte) => {
                self.douter(&carte.alias);
                self.cartes_possibles.insert(&carte.alias);
            }
            Lo::CallProcedure(appel) => match &appel.yield_items {
                Some(colonnes) => {
                    for colonne in colonnes {
                        let nom = colonne.alias.as_ref().unwrap_or(&colonne.field_name);
                        self.douter(nom);
                        self.cartes_possibles.insert(nom);
                    }
                }
                None => self.colonnes_sans_nom = true,
            },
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

    /// Une définition de `nom` ne dit pas ce qu'il porte, ou dit qu'il porte une entité qu'aucun
    /// motif ne lie : il sera examiné, où qu'il soit comparé.
    fn douter(&mut self, nom: &str) {
        self.pas_sures.insert(nom.to_string());
    }

    fn colonne(&mut self, expression: &'a Ex, nom: Option<&'a String>) {
        match (expression, nom) {
            (Ex::Variable(source), Some(nom)) => {
                (self.renommes.entry(source).or_default()).push(nom);
                // Ce que porte `source` n'est pas su ici.
                self.douter(nom);
            }
            (_, Some(nom)) => {
                self.calcule(nom);
                self.a_juger.push((nom, expression));
            }
            (_, None) => {}
        }
    }

    /// Les noms donnés dans une expression : l'élément d'une liste, et ceux d'un sous-plan.
    fn expression(&mut self, e: &'a Ex) {
        if matches!(e, Ex::Binary { op, .. } if est_une_comparaison(*op)) {
            self.comparaisons.push(e);
        }
        self.appels.acces_sans_genre |= est_un_acces_sans_genre(e);
        self.appels.demande_une_entite |= demande_une_entite(e);
        match e {
            Ex::ListComprehension { variable, .. }
            | Ex::ListPredicate { variable, .. }
            | Ex::Reduce { variable, .. } => {
                self.calcule(variable);
                self.douter(variable);
            }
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
        if matches!(op, Lo::Sort(_)) {
            return None;
        }
        let lit_un_nom_calcule = self.lit_un_nom_calcule(op.expressions());
        let compare = {
            let noms = self.noms_du_plan.borrow();
            (op.expressions().into_iter()).any(|e| noms.peut_comparer_une_entite(e))
        };
        let a_nommer = self.demande_une_entite_calculee(op.expressions());
        if !(lit_un_nom_calcule
            || compare
            || a_nommer
            || self.lit_un_acces_sans_genre(op.expressions()))
        {
            return None;
        }
        let mut noms = Noms::new();
        for entree in op.children() {
            noms.extend(self.genres_visibles(entree));
        }
        if a_nommer && let Some(nomme) = nommer_les_entites(op, &noms) {
            return Some(nomme);
        }
        // `WHERE a <> b`, deux nœuds : rien ne change, et il n'y a pas à copier le sous-plan
        // pour l'apprendre.
        if !lit_un_nom_calcule
            && !(op.expressions().into_iter()).any(|e| relire(&mut e.clone(), &noms))
        {
            return None;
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
        if projection.is_none()
            && !self.lit_un_nom_calcule(cles.clone())
            && !self.lit_un_acces_sans_genre(cles)
        {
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
        let calcules = &self.noms_du_plan.borrow().calcules;
        !calcules.is_empty() && (expressions.into_iter()).any(|e| lit_l_entite_d_un_de(e, calcules))
    }
}

impl super::Planner {
    /// Une de ces expressions lit-elle la propriété d'une expression sans dire ce qu'elle est ?
    /// Le relevé du plan entier répond d'abord : presque aucune requête n'en a.
    fn lit_un_acces_sans_genre<'a>(&self, expressions: impl IntoIterator<Item = &'a Ex>) -> bool {
        fn contient(e: &Ex) -> bool {
            est_un_acces_sans_genre(e)
                || (e.sur_la_ligne().into_iter())
                    .chain(par_element(e))
                    .any(contient)
        }
        self.noms_du_plan.borrow().appels.acces_sans_genre && expressions.into_iter().any(contient)
    }
}

impl super::Planner {
    /// Une de ces expressions demande-t-elle quelque chose à une entité calculée ? Le relevé du
    /// plan entier répond d'abord : `labels(n)` n'en est pas une.
    fn demande_une_entite_calculee<'a>(
        &self,
        expressions: impl IntoIterator<Item = &'a Ex>,
    ) -> bool {
        fn contient(e: &Ex) -> bool {
            demande_une_entite(e) || e.sur_la_ligne().into_iter().any(contient)
        }
        self.noms_du_plan.borrow().appels.demande_une_entite
            && expressions.into_iter().any(contient)
    }
}

/// `labels(<expression>)`, `type(…)`, `<expression>:A` : une fonction qui ne lit une entité que
/// dans une colonne, appelée sur autre chose qu'une variable.
fn demande_une_entite(e: &Ex) -> bool {
    const SUR_UNE_COLONNE: [&str; 8] = [
        "id",
        "elementid",
        "element_id",
        "labels",
        "type",
        "keys",
        "properties",
        "haslabel",
    ];
    matches!(e, Ex::FunctionCall { name, args, .. }
        if args.first().is_some_and(|a| !matches!(a, Ex::Variable(_) | Ex::Literal(_) | Ex::Map(_)))
            && SUR_UNE_COLONNE.iter().any(|n| name.eq_ignore_ascii_case(n)))
}

/// `op`, où chaque entité calculée à laquelle une fonction demande ses étiquettes, son type… est
/// une colonne de plus, que `op` lit. `None` : le plan ne prouve d'aucune que c'en est une, ou
/// `op` n'a pas une entrée et une seule.
fn nommer_les_entites(op: &Lo, noms: &Noms) -> Option<Lo> {
    fn nommer(e: &mut Ex, noms: &Noms, colonnes: &mut Vec<Projection>) {
        if demande_une_entite(e)
            && let Ex::FunctionCall { args, .. } = e
            && let Genre::Noeud | Genre::Arete = genre_expression(&args[0], noms)
        {
            let ecrite = format!("{:?}", args[0]);
            let deja = (colonnes.iter())
                .find(|c| format!("{:?}", c.expression) == ecrite)
                .and_then(|c| c.alias.clone());
            let nom = deja.unwrap_or_else(|| {
                // Un de plus que de noms pris : l'un d'eux est libre.
                let nom = (0..=noms.len() + colonnes.len())
                    .map(|n| format!("_entite_{n}"))
                    .find(|nom| {
                        !noms.contains_key(nom)
                            && !colonnes.iter().any(|c| c.alias.as_ref() == Some(nom))
                    })
                    .expect("un nom libre");
                colonnes.push(Projection {
                    expression: args[0].clone(),
                    alias: Some(nom.clone()),
                });
                nom
            });
            args[0] = Ex::Variable(nom);
        }
        for partie in e.sur_la_ligne_mut() {
            nommer(partie, noms, colonnes);
        }
    }
    if op.children().len() != 1 {
        return None;
    }
    let mut nomme = op.clone();
    let mut colonnes = Vec::new();
    match &mut nomme {
        // Une colonne garde le nom que son expression lui donnait.
        Lo::Return(retour) => {
            for colonne in &mut retour.items {
                let nom = expression_to_string(&colonne.expression);
                let ecrite = format!("{:?}", colonne.expression);
                nommer(&mut colonne.expression, noms, &mut colonnes);
                if format!("{:?}", colonne.expression) != ecrite {
                    colonne.alias.get_or_insert(nom);
                }
            }
        }
        Lo::Project(projet) => {
            for colonne in &mut projet.projections {
                let nom = expression_to_string(&colonne.expression);
                let ecrite = format!("{:?}", colonne.expression);
                nommer(&mut colonne.expression, noms, &mut colonnes);
                if format!("{:?}", colonne.expression) != ecrite {
                    colonne.alias.get_or_insert(nom);
                }
            }
        }
        // La suite de la requête lit une clé sous le nom que son expression lui donne : la clé
        // entière est calculée dessous, et c'est là que son entité sera nommée.
        Lo::Aggregate(agregat) => {
            let noms_des_cles = group_key_column_names(&agregat.group_by);
            for (cle, nom) in agregat.group_by.iter_mut().zip(noms_des_cles) {
                let mut essai = Vec::new();
                nommer(&mut cle.clone(), noms, &mut essai);
                if !essai.is_empty() {
                    colonnes.push(Projection {
                        expression: std::mem::replace(cle, Ex::Variable(nom.clone())),
                        alias: Some(nom),
                    });
                }
            }
            let arguments = (agregat.aggregates.iter_mut())
                .flat_map(|a| a.expression.iter_mut().chain(&mut a.expression2));
            for argument in arguments {
                nommer(argument, noms, &mut colonnes);
            }
        }
        autre => {
            for e in autre.expressions_mut() {
                nommer(e, noms, &mut colonnes);
            }
        }
    }
    if colonnes.is_empty() {
        return None;
    }
    let entree = nomme.children_mut().into_iter().next()?;
    let input = Box::new(std::mem::replace(entree, Lo::Empty));
    *entree = Lo::Project(ProjectOp {
        projections: colonnes,
        input,
        pass_through_input: true,
    });
    Some(nomme)
}

/// `<expression>.<propriété>`, tel que les analyseurs l'écrivent : deux arguments, la base et
/// la propriété. Un troisième dit le genre de la base.
fn est_un_acces_sans_genre(e: &Ex) -> bool {
    matches!(e, Ex::FunctionCall { name, args, .. } if name == "__component" && args.len() == 2)
}

/// Dit à l'accès `e` ce qu'est sa base, quand le plan le prouve. Vrai si `e` a changé.
///
/// Un nœud ou une relation sortis d'une liste ne sont qu'un identifiant, un entier : sans ce
/// mot, l'évaluateur prend tout entier pour l'un d'eux, et lit la propriété d'une entité que la
/// requête ne désigne pas. Avec lui, un nombre est refusé comme l'est déjà un texte.
fn dire_le_genre_de_la_base(e: &mut Ex, noms: &Noms) -> bool {
    if !est_un_acces_sans_genre(e) {
        return false;
    }
    let Ex::FunctionCall { args, .. } = e else {
        return false;
    };
    let genre = match genre_expression(&args[0], noms) {
        Genre::Noeud => "node",
        Genre::Arete => "edge",
        Genre::Valeur => "value",
        _ => return false,
    };
    args.push(Ex::Literal(Value::from(genre)));
    true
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
    if let Ex::Binary { left, op, right } = e
        && let Some(verdict) = comparer_une_entite(left, *op, right, noms)
    {
        *e = verdict;
        // Ses opérandes y sont encore, sous `IS NULL`.
        relire_toutes(e.sur_la_ligne_mut(), noms);
        return true;
    }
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

    let mut change = dire_le_genre_de_la_base(e, noms);
    // Une fonction, ou `x['n']`, ne cherche une entité que derrière une variable nue.
    let nues: Vec<&mut Ex> = match e {
        Ex::FunctionCall { args, .. } => args.iter_mut().collect(),
        Ex::IndexAccess { base, .. } => vec![&mut **base],
        _ => Vec::new(),
    };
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
            let dit = dire_le_genre_des_elements(list_expr, noms);
            let noms = dedans(variable, list_expr);
            relire_toutes(
                filter_expr.iter_mut().chain([map_expr]).map(|e| &mut **e),
                &noms,
            ) || dit
        }
        Ex::ListPredicate {
            variable,
            list_expr,
            predicate,
            ..
        } => {
            let dit = dire_le_genre_des_elements(list_expr, noms);
            relire(predicate, &dedans(variable, list_expr)) || dit
        }
        Ex::Reduce {
            variable,
            list,
            expression,
            ..
        } => {
            let dit = dire_le_genre_des_elements(list, noms);
            relire(expression, &dedans(variable, list)) || dit
        }
        _ => false,
    };
    relire_toutes(e.sur_la_ligne_mut(), noms) || change
}

/// Pose sur la liste que parcourt une compréhension le genre de ses éléments, quand le plan
/// le prouve. Vrai si la liste a changé.
///
/// Dans une liste, un nœud ou une relation n'est que son identifiant, et les deux séries se
/// recoupent : devant `x.nom`, l'évaluateur ne sait pas lequel lire (« l'identifiant 1 désigne
/// à la fois un nœud et une arête »). Le traducteur Cypher pose cette enveloppe lui-même ;
/// celui de GQL ne suit pas le genre d'une liste nommée par un `WITH` (obrain#589). Le plan,
/// lui, le sait pour toutes les langues.
fn dire_le_genre_des_elements(liste: &mut Ex, noms: &Noms) -> bool {
    const ENVELOPPES: [&str; 2] = ["__genre_noeuds", "__genre_aretes"];
    if matches!(liste, Ex::FunctionCall { name, .. } if ENVELOPPES.contains(&name.as_str())) {
        return false;
    }
    let enveloppe = match genre_expression(liste, noms) {
        Genre::Liste(element) if *element == Genre::Noeud => ENVELOPPES[0],
        Genre::Liste(element) if *element == Genre::Arete => ENVELOPPES[1],
        _ => return false,
    };
    let nue = std::mem::replace(liste, Ex::Literal(Value::Null));
    *liste = Ex::FunctionCall {
        name: enveloppe.into(),
        args: vec![nue],
        distinct: false,
    };
    true
}

/// `e` contient-elle ce que seuls les ensembles de noms savent classer : une variable nue, ou
/// la propriété d'un nom calculé ?
fn demande_les_noms(e: &Ex, calcules: &HashSet<String>, cartes: &HashSet<&str>) -> bool {
    match e {
        Ex::Variable(_) => true,
        Ex::Property { variable, .. } => {
            calcules.contains(variable) || cartes.contains(variable.as_str())
        }
        Ex::Literal(_) | Ex::Parameter(_) => false,
        _ => (e.sur_la_ligne().into_iter())
            .chain(par_element(e))
            .any(|partie| demande_les_noms(partie, calcules, cartes)),
    }
}

/// Un agrégat qui rend un nombre, quoi qu'il lise.
fn est_un_nombre_agrege(fonction: AggregateFunction) -> bool {
    use AggregateFunction::{Avg, Count, CountNonNull, Sum};
    matches!(fonction, Count | CountNonNull | Sum | Avg)
}

fn est_une_comparaison(op: BinaryOp) -> bool {
    use BinaryOp::{Eq, Ge, Gt, In, Le, Lt, Ne};
    matches!(op, Eq | Ne | Lt | Le | Gt | Ge | In)
}

/// Deux valeurs de ces genres sont-elles, preuve faite, de natures différentes ? Un nœud et un
/// nombre, un nœud et une relation, une relation et une liste. Deux nœuds, non ; ce que le plan
/// ne sait pas, non plus.
fn de_natures_differentes(a: &Genre, b: &Genre) -> bool {
    let entite = |g: &Genre| matches!(g, Genre::Noeud | Genre::Arete);
    let autre_chose = |g: &Genre| {
        matches!(
            g,
            Genre::Valeur | Genre::Liste(_) | Genre::Carte(..) | Genre::Chemin
        )
    };
    (entite(a) && autre_chose(b))
        || (autre_chose(a) && entite(b))
        || (entite(a) && entite(b) && a != b)
}

/// Ce que vaut `gauche op droite` quand l'un des deux est une entité et l'autre, preuve
/// faite, n'en est pas une (obrain#584). `None` : la comparaison se joue comme avant.
///
/// Dans une colonne, un nœud n'est que son identifiant : `p = 1` comparait deux entiers, et
/// rendait le nœud d'identifiant 1. Or une entité n'est égale à aucune valeur, et ne se range
/// ni avant ni après elle. La réécriture garde la logique à trois valeurs :
///
/// - `=` : NULL si l'un des deux est NULL, faux sinon ;
/// - `<>` : NULL si l'un des deux est NULL, vrai sinon ;
/// - `<`, `<=`, `>`, `>=` : NULL, il n'y a pas d'ordre entre eux ;
/// - `IN` : NULL si l'entité, la liste ou l'un de ses éléments est NULL, faux sinon.
///
/// Retrouver un nœud par son identifiant s'écrit `id(p) = 1`, qui n'est pas touché : `id(p)`
/// est une valeur.
fn comparer_une_entite(gauche: &Ex, op: BinaryOp, droite: &Ex, noms: &Noms) -> Option<Ex> {
    if !est_une_comparaison(op) || rend_un_identifiant(gauche) || rend_un_identifiant(droite) {
        return None;
    }
    let (genre_gauche, genre_droite) = (
        genre_expression(gauche, noms),
        genre_expression(droite, noms),
    );
    let binaire = |left: Ex, op: BinaryOp, right: Ex| Ex::Binary {
        left: Box::new(left),
        op,
        right: Box::new(right),
    };
    let est_nul = |e: &Ex| Ex::Unary {
        op: UnaryOp::IsNull,
        operand: Box::new(e.clone()),
    };
    let nul = || Ex::Literal(Value::Null);
    if op == BinaryOp::In {
        // L'entité est à gauche, ou chaque élément de la liste en est une et la gauche n'en
        // est pas une : dans les deux cas aucun élément n'est égal à la gauche.
        let element = match &genre_droite {
            Genre::Liste(element) => (**element).clone(),
            // Une liste écrite ou passée en paramètre : des valeurs.
            Genre::Valeur => Genre::Valeur,
            _ => return None,
        };
        if !de_natures_differentes(&genre_gauche, &element) {
            return None;
        }
        let variable = "\u{1}element".to_string();
        let un_element_nul = Ex::ListPredicate {
            kind: ListPredicateKind::Any,
            list_expr: Box::new(droite.clone()),
            predicate: Box::new(est_nul(&Ex::Variable(variable.clone()))),
            variable,
        };
        let inconnu = binaire(
            binaire(est_nul(gauche), BinaryOp::Or, est_nul(droite)),
            BinaryOp::Or,
            un_element_nul,
        );
        return Some(binaire(inconnu, BinaryOp::And, nul()));
    }
    if !de_natures_differentes(&genre_gauche, &genre_droite) {
        return None;
    }
    let l_un_est_nul = binaire(est_nul(gauche), BinaryOp::Or, est_nul(droite));
    Some(match op {
        BinaryOp::Eq => binaire(l_un_est_nul, BinaryOp::And, nul()),
        BinaryOp::Ne => {
            let aucun = Ex::Unary {
                op: UnaryOp::Not,
                operand: Box::new(l_un_est_nul),
            };
            binaire(aucun, BinaryOp::Or, nul())
        }
        _ => nul(),
    })
}

/// `e` passe-t-elle par `startNode(r)` ou `endNode(r)` ?
///
/// Ces deux fonctions rendent l'identifiant du nœud, un entier (obrain#180,
/// `tests/start_end_node.rs`). Il se compare à un nœud, `startNode(r) = a`, comme à un
/// identifiant lu plus tôt, `startNode(r) = 12` : une comparaison qui en porte un se joue
/// comme avant, sur les identifiants.
fn rend_un_identifiant(e: &Ex) -> bool {
    matches!(e, Ex::FunctionCall { name, .. }
        if name.eq_ignore_ascii_case("startnode") || name.eq_ignore_ascii_case("endnode"))
        || (e.sur_la_ligne().into_iter())
            .chain(par_element(e))
            .any(rend_un_identifiant)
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

    fn compare(gauche: Ex, op: BinaryOp, droite: Ex) -> Ex {
        Ex::Binary {
            left: Box::new(gauche),
            op,
            right: Box::new(droite),
        }
    }

    /// Une entité et ce qui, preuve faite, n'en est pas une : la comparaison est réécrite.
    /// Deux entités de même sorte, ou un nom dont le plan ne sait rien : elle ne l'est pas.
    #[test]
    fn une_comparaison_n_est_reecrite_que_sur_preuve() {
        use BinaryOp::{Add, Eq, Ge, Gt, In, Le, Lt, Ne};
        let un = || Ex::Literal(Value::Int64(1));
        let mut noms = noms();
        noms.insert("q".to_string(), Genre::Noeud);
        noms.insert("r".to_string(), Genre::Arete);
        let change = |e: Ex| relire(&mut e.clone(), &noms);
        for op in [Eq, Ne, Lt, Le, Gt, Ge] {
            // Un nœud et un nombre, une valeur, une liste, une carte, une relation.
            for autre in [un(), var("x"), var("l"), var("m"), var("r")] {
                assert!(
                    change(compare(var("p"), op, autre.clone())),
                    "{op:?} {autre:?}"
                );
                assert!(
                    change(compare(autre.clone(), op, var("p"))),
                    "{op:?} {autre:?}"
                );
            }
            // Deux nœuds, un inconnu, NULL écrit : comme avant.
            for autre in [var("q"), var("i"), var("absent"), Ex::Literal(Value::Null)] {
                assert!(
                    !change(compare(var("p"), op, autre.clone())),
                    "{op:?} {autre:?}"
                );
                assert!(
                    !change(compare(autre.clone(), op, var("p"))),
                    "{op:?} {autre:?}"
                );
            }
            // Deux valeurs ne sont pas l'affaire de cette réécriture.
            assert!(!change(compare(var("x"), op, un())), "{op:?}");
        }
        // `IN` : une liste de valeurs, écrite ou nommée ; pas une liste de nœuds.
        let liste = |elements: Vec<Ex>| Ex::List(elements);
        assert!(change(compare(var("p"), In, liste(vec![un(), un()]))));
        assert!(change(compare(var("p"), In, var("l"))));
        assert!(change(compare(var("p"), In, var("x"))));
        assert!(!change(compare(var("p"), In, liste(vec![var("q")]))));
        assert!(!change(compare(var("p"), In, var("i"))));
        // Une addition n'est pas une comparaison.
        assert!(!change(compare(var("p"), Add, un())));
        // Et la comparaison se trouve sous un NOT ou dans un OR.
        let sous = Ex::Unary {
            op: UnaryOp::Not,
            operand: Box::new(compare(var("p"), Eq, un())),
        };
        assert!(change(sous));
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

    /// Une comparaison de cette requête demande-t-elle qu'on regarde ce qu'elle compare ?
    #[cfg(feature = "cypher")]
    fn a_examiner(requete: &str) -> bool {
        let plan = (cypher::translate(requete)).unwrap();
        let noms = NomsDuPlan::lire(&plan.root);
        let mut a_lire = vec![&plan.root];
        let mut trouve = false;
        while let Some(op) = a_lire.pop() {
            trouve |= (op.expressions().into_iter()).any(|e| noms.peut_comparer_une_entite(e));
            a_lire.extend(op.children());
        }
        trouve
    }

    /// La porte reste fermée pour les comparaisons de tous les jours, et s'ouvre dès qu'un
    /// nœud ou une relation peut y être comparé à autre chose (obrain#584).
    #[cfg(feature = "cypher")]
    #[test]
    fn les_comparaisons_ordinaires_ne_demandent_aucune_recherche() {
        for requete in [
            // Pas de variable nue.
            "MATCH (p:A) WHERE p.id = 1 RETURN p",
            "MATCH (p:A) WHERE id(p) = 1 RETURN p",
            "MATCH (p:A {id: $id}) RETURN p",
            // Deux nœuds d'un motif, deux relations d'un motif.
            "MATCH (a)-->(b), (c)-->(d) WHERE b <> d RETURN a",
            "MATCH (a)-[r]->(b) MATCH (c)-[s]->(d) WHERE r <> s RETURN a",
            // L'élément d'un paramètre ou d'une liste écrite, contre une propriété.
            "UNWIND $ids AS pid MATCH (p:Plan {id: pid}) RETURN p",
            "UNWIND [1, 2] AS i MATCH (p:A) WHERE p.id = i RETURN p",
            "UNWIND range(1, 3) AS i MATCH (p:A) WHERE p.id = i + 1 RETURN p",
            // Un compte et une propriété nommés.
            "MATCH (f:File) WITH count(f) AS total WHERE total > 0 RETURN total",
            "MATCH (f:File) WITH f.risk AS r MATCH (g:File) WHERE g.risk = r RETURN g",
            "MATCH (f:File) WITH f.risk AS r WHERE r = $seuil RETURN r",
            // Ce qu'une expression rend à coup sûr : une valeur, ou un nœud face à un nœud.
            "MATCH (p:A) WHERE coalesce(p.rang, 0) > 5 RETURN p",
            "MATCH (p:A) WHERE toLower(p.nom) = $nom RETURN p",
            "MATCH (p:A) WHERE p.etat = CASE WHEN $x THEN 'a' ELSE 'b' END RETURN p",
            "MATCH (p:A) WHERE p.id IN [1, 2] OR p.id IN $ids RETURN p",
            "MATCH (a)-[r]->(b) WHERE startNode(r) = a RETURN a",
            "MATCH (a), (b) WHERE a IN [b] RETURN a",
            // `startNode` et `endNode` rendent un identifiant (obrain#180) : comme avant.
            "MATCH (a)-[r]->(b) WHERE startNode(r) = 1 RETURN a",
            "MATCH (a)-[r]->(b) WHERE endNode(r) IN [1, 2] OR 1 = startNode(r) RETURN a",
            "MATCH (a)-[r]->(b) WHERE coalesce(startNode(r), a) = 1 RETURN a",
            // Un nom calculé à partir de valeurs en est une.
            "UNWIND $lignes AS ligne MATCH (p:A) WHERE p.id = ligne.id RETURN p",
            "UNWIND split($texte, ',') AS mot MATCH (p:A) WHERE p.nom = mot RETURN p",
            "MATCH (p:A) WITH coalesce(p.rang, 0) AS rang WHERE rang > 5 RETURN rang",
            "MATCH (p:A) WITH min(p.age) AS age WHERE age > 3 RETURN age",
            "MATCH (p:A) WITH collect(p.nom) AS noms WHERE 'x' IN noms RETURN noms",
            // La propriété d'un nœud renommé est une valeur.
            "MATCH (n:A) WITH n AS m WHERE m.id = 1 RETURN m",
        ] {
            assert!(!a_examiner(requete), "{requete}");
        }
        for requete in [
            // Un nœud contre un nombre, un paramètre, une liste.
            "MATCH (p:A) WHERE p = 1 RETURN p",
            "MATCH (p:A) WHERE $x = p RETURN p",
            "MATCH (p:A) WHERE p IN [1, 2] RETURN p",
            // Un nœud contre une relation, contre l'élément d'une liste.
            "MATCH (p)-[r]->(q) WHERE p = r RETURN p",
            "UNWIND [1, 2] AS x MATCH (p:A) WHERE p = x RETURN p",
            // Un nom dont la définition ne dit rien : renommé, sorti d'une liste de nœuds.
            "MATCH (n) WITH n AS m MATCH (p) WHERE p = m RETURN p",
            "MATCH (n) WITH collect(n) AS tous UNWIND tous AS m MATCH (p) WHERE p.id = m RETURN p",
            // Une propriété lue sur une carte peut être ce que la carte porte.
            "MATCH (n) WITH {a: n} AS carte WITH carte.a AS m MATCH (p) WHERE p.id = m RETURN p",
            "MATCH (n) WITH {a: n} AS carte WHERE carte.a = 1 RETURN carte",
            // Une expression qui rend un nœud, face à un nombre.
            "MATCH (a), (b) WHERE coalesce(a, b) = 1 RETURN a",
            "MATCH (n) WHERE CASE WHEN n.k THEN n END = 1 RETURN n",
            "MATCH (n) WITH collect(n) AS tous WHERE head(tous) = 1 RETURN tous",
            "MATCH (n) WITH collect(n) AS tous WHERE tous[0] = 1 RETURN tous",
            // Un nombre face à une liste qui porte des nœuds.
            "MATCH (n) WHERE 1 IN [n] RETURN n",
            "MATCH (n) WITH [n] + [n] AS l WHERE 1 IN l RETURN l",
            // Un nom lié par une création : aucun motif ne dit ce qu'il est.
            "CREATE (a:A) WITH a MATCH (b:A) WHERE a = b RETURN b",
        ] {
            assert!(a_examiner(requete), "{requete}");
        }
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
