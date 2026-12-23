//! D'où part un motif (obrain#189).
//!
//! Un motif se parcourt depuis n'importe lequel de ses nœuds, et rend les mêmes lignes. Le plan
//! partait du premier écrit. `MATCH (m:Function)-[:CALLS]->(f:Function {name: $nom})` lisait
//! toutes les fonctions et tous leurs appels, pour garder ceux qui arrivent à `f` ;
//! `MATCH (p:Project {id: $id})-[:CONTAINS]->(f:File {path: $chemin})`, tous les fichiers du
//! projet pour en garder un.
//!
//! Chaque départ possible dit ce qu'il ferait lire : les nœuds d'où il part, puis les relations
//! de chaque saut ([`Lecture`]). Un nœud que la requête désigne, par un identifiant ou par un
//! index, donne son degré exact, en temps constant ; d'un autre, on ne connaît que des bornes. Le
//! départ écrit n'est quitté que pour un départ qui lit nettement moins, ou qui ne peut pas
//! coûter cher quand lui le peut. La réponse ne change pas, seul le chemin pour l'obtenir.
//!
//! `OBRAIN_DEPART=0` garde le départ écrit ; `OBRAIN_DEPART=1` le quitte dès qu'un autre nœud est
//! fixé, quoi qu'il en coûte. Les tests s'en servent pour comparer les plans.

use std::collections::HashSet;

use obrain_common::types::{NodeId, Value};
use obrain_core::execution::operators::CibleDeSonde;

use super::genres::{Genre, Noms, noms_visibles};
use super::optionnel_correle::{lignes_d_ancrage, sens_inverse};
use crate::query::Optimizer;
use crate::query::plan::{
    BinaryOp, ExpandDirection, ExpandOp, FilterOp, JoinType, LogicalExpression as Ex,
    LogicalOperator as Lo, NodeScanOp, ReturnItem,
};
use crate::query::planner::common::expression_to_string;

/// Lire si peu de nœuds et de relations coûte moins qu'une erreur de choix.
const PEU: u128 = 256;

/// Les relations d'un nœud dont on ne sait rien.
const DEGRE_ATTENDU: u128 = 4;

/// Au-delà, on ne lit plus le degré de chaque nœud désigné.
const DEGRES_LUS: usize = 256;

/// Le réglage d'`OBRAIN_DEPART`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reglage {
    Ecrit,
    Autre,
    Choisir,
}

impl Reglage {
    fn lire() -> Self {
        match std::env::var("OBRAIN_DEPART").as_deref() {
            Ok("0") => Self::Ecrit,
            Ok("1") => Self::Autre,
            _ => Self::Choisir,
        }
    }
}

/// Ce que lit un départ, en nœuds et en relations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Lecture {
    au_moins: u128,
    attendue: u128,
    au_plus: u128,
}

impl Lecture {
    const fn exacte(n: u128) -> Self {
        Self {
            au_moins: n,
            attendue: n,
            au_plus: n,
        }
    }

    fn avec(self, autre: Self, f: impl Fn(u128, u128) -> u128) -> Self {
        Self {
            au_moins: f(self.au_moins, autre.au_moins),
            attendue: f(self.attendue, autre.attendue),
            au_plus: f(self.au_plus, autre.au_plus),
        }
    }

    fn fois(self, autre: Self) -> Self {
        self.avec(autre, u128::saturating_mul)
    }

    /// Faut-il lire `self` plutôt que `ecrite` ? Oui si l'attendu est loin sous ce que l'autre
    /// lit de toute façon, ou si le pire reste sous `supportable` quand celui de l'autre peut
    /// être grand.
    fn vaut_mieux_que(self, ecrite: Self, supportable: u128) -> bool {
        ecrite.au_plus > PEU
            && (self.attendue.saturating_mul(4) <= ecrite.au_moins || self.au_plus <= supportable)
    }
}

/// Ce que le `WHERE` garde des nœuds d'un balayage.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tri {
    /// Tous.
    Aucun,
    /// Peu : une égalité, qu'aucun index ne sert encore.
    Egalite,
    /// On ne sait pas.
    Autre,
}

/// Ce qui mène à un nœud du motif sans passer par le motif.
#[derive(Clone)]
enum Acces {
    /// Rien : il faut lire tous ceux de son étiquette.
    Balayage(Tri),
    /// Un identifiant écrit, ou un index, qui désigne ceux-là.
    Designes(Vec<NodeId>),
    /// La ligne d'avant, qui le porte ou porte sa clé. Un seul par ligne, sauf si `plusieurs` ;
    /// parmi ceux-là, si la requête les écrit.
    ParLigne {
        plusieurs: bool,
        parmi: Option<Vec<NodeId>>,
    },
}

struct Noeud {
    nom: String,
    label: Option<String>,
    acces: Acces,
}

/// Un plan `Filter`/`Expand` posé sur un scan.
struct Motif<'a> {
    scan: &'a NodeScanOp,
    /// Dans l'ordre où le plan les fait.
    sauts: Vec<&'a ExpandOp>,
    conjoints: Vec<Ex>,
}

impl<'a> Motif<'a> {
    /// `None` : le plan n'est pas un tel motif, ou un nœud y revient.
    fn lire(plan: &'a Lo) -> Option<Self> {
        let (mut sauts, mut filtres) = (Vec::new(), Vec::new());
        let mut dessous = plan;
        let scan = loop {
            match dessous {
                Lo::Expand(saut) => {
                    sauts.push(saut);
                    dessous = &saut.input;
                }
                Lo::Filter(filtre) => {
                    filtres.push(&filtre.predicate);
                    dessous = &filtre.input;
                }
                Lo::NodeScan(scan) => break scan,
                _ => return None,
            }
        };
        sauts.reverse();
        let mut conjoints = Vec::new();
        for filtre in filtres.into_iter().rev() {
            super::Planner::decouper_conjoints(filtre, &mut conjoints);
        }
        let motif = Self {
            scan,
            sauts,
            conjoints,
        };
        let mut vus = HashSet::new();
        let distincts = motif.noeuds().all(|nom| vus.insert(nom));
        distincts.then_some(motif)
    }

    /// Le départ écrit, puis les nœuds que les sauts atteignent.
    fn noeuds(&self) -> impl Iterator<Item = &'a String> {
        let atteints = self.sauts.iter().map(|saut| &saut.to_variable);
        std::iter::once(&self.scan.variable).chain(atteints)
    }

    /// Les noms que le motif donne, nœuds et relations.
    fn noms(&self) -> HashSet<&'a str> {
        let relations = (self.sauts.iter()).filter_map(|saut| saut.edge_variable.as_ref());
        self.noeuds().chain(relations).map(String::as_str).collect()
    }

    fn etiquette_de(&self, noeud: &str) -> Option<String> {
        let ecrite = (self.scan.variable == noeud).then(|| self.scan.label.clone());
        (ecrite.flatten()).or_else(|| self.conjoints.iter().find_map(|c| etiquette(c, noeud)))
    }

    /// Ce que les filtres posés sur `noeud` garderaient d'un balayage.
    fn tri_de(&self, noeud: &str, dehors: &Noms) -> Tri {
        let mut tri = Tri::Aucun;
        for conjoint in &self.conjoints {
            let mut noms = lues(conjoint);
            let seul = noms.remove(noeud) && noms.iter().all(|nom| dehors.contains_key(nom));
            if !seul || etiquette(conjoint, noeud).is_some() {
                continue;
            }
            if super::Planner::cle_de_propriete(conjoint, noeud).is_some()
                || valeurs_enumerees(conjoint, noeud).is_some()
            {
                return Tri::Egalite;
            }
            tri = Tri::Autre;
        }
        tri
    }

    /// Les sauts dans l'ordre où on les fait depuis `depart`. `true` : à rebours.
    fn depuis(&self, depart: &str) -> Vec<(&'a ExpandOp, bool)> {
        let mut rebours: Vec<(&ExpandOp, bool)> = Vec::new();
        let mut noeud = depart;
        while let Some(saut) = self.sauts.iter().find(|saut| saut.to_variable == noeud) {
            rebours.push((saut, true));
            noeud = &saut.from_variable;
        }
        let faits: HashSet<&str> = rebours.iter().map(|(s, _)| &*s.to_variable).collect();
        let autres = (self.sauts.iter()).filter(|saut| !faits.contains(&*saut.to_variable));
        let autres: Vec<_> = autres.map(|saut| (*saut, false)).collect();
        rebours.into_iter().chain(autres).collect()
    }
}

/// Ce qu'un sous-plan reçoit de la requête qui l'entoure.
#[derive(Default)]
struct Autour<'a> {
    /// Le plan dont il reçoit les lignes, une à une.
    entree: Option<&'a Lo>,
    /// Ce que désignent les noms qu'il en importe.
    noms: Noms,
}

/// Le motif lu avec ce que l'on sait de chacun de ses nœuds.
struct Situation<'a> {
    motif: Motif<'a>,
    noeuds: Vec<Noeud>,
}

/// D'où faire partir le côté droit d'une ligne : voir [`super::Planner::departs_sur_la_ligne`].
pub(super) struct Departs {
    /// Le nœud que la ligne porte, d'où il lit le moins.
    pub(super) ancre: String,
    /// Le motif relie-t-il deux nœuds de la ligne ?
    pub(super) relie: bool,
    /// Ce que lit chaque ligne depuis `ancre`.
    par_ligne: Lecture,
    /// Ce que lit le motif joué une fois, seul, s'il part alors d'un nœud désigné.
    seul: Option<Lecture>,
}

impl Departs {
    /// Le motif, joué seul, part d'un nœud désigné. Le jouer pour chacune des `lignes` lit-il
    /// moins ? `None` : il ne part pas d'un nœud désigné.
    pub(super) fn la_ligne_lit_moins(&self, lignes: u128) -> Option<bool> {
        let toutes = self.par_ligne.fois(Lecture::exacte(lignes));
        self.seul.map(|seul| toutes.vaut_mieux_que(seul, PEU))
    }
}

/// `hasLabel(noeud, 'L')` : l'étiquette que ce conjoint demande.
fn etiquette(conjoint: &Ex, noeud: &str) -> Option<String> {
    let Ex::FunctionCall { name, args, .. } = conjoint else {
        return None;
    };
    match args.as_slice() {
        [Ex::Variable(lu), Ex::Literal(Value::String(label))]
            if lu == noeud && name.eq_ignore_ascii_case("hasLabel") =>
        {
            Some(label.to_string())
        }
        _ => None,
    }
}

/// `noeud.p IN [v, w]` : la propriété, et les valeurs écrites.
pub(super) fn valeurs_enumerees<'a>(
    conjoint: &'a Ex,
    noeud: &str,
) -> Option<(&'a str, Vec<&'a Value>)> {
    let Ex::Binary {
        left,
        op: BinaryOp::In,
        right,
    } = conjoint
    else {
        return None;
    };
    let (Ex::Property { variable, property }, Ex::List(elements)) = (&**left, &**right) else {
        return None;
    };
    let valeurs = elements.iter().map(|element| match element {
        Ex::Literal(valeur) if !valeur.is_null() => Some(valeur),
        _ => None,
    });
    (variable == noeud)
        .then(|| valeurs.collect::<Option<Vec<_>>>())
        .flatten()
        .map(|valeurs| (&**property, valeurs))
}

/// `noeud = v`, où `v` est un nœud de la ligne : `v`.
fn meme_que<'a>(conjoint: &'a Ex, noeud: &str, dehors: &Noms) -> Option<&'a String> {
    let Ex::Binary {
        left,
        op: BinaryOp::Eq,
        right,
    } = conjoint
    else {
        return None;
    };
    let (Ex::Variable(gauche), Ex::Variable(droite)) = (&**left, &**right) else {
        return None;
    };
    let autre = match (gauche == noeud, droite == noeud) {
        (true, false) => droite,
        (false, true) => gauche,
        _ => return None,
    };
    matches!(dehors.get(autre), Some(Genre::Noeud)).then_some(autre)
}

fn identifiant(nom: &str) -> Ex {
    Ex::FunctionCall {
        name: "id".into(),
        args: vec![Ex::Variable(nom.to_string())],
        distinct: false,
    }
}

fn lues(e: &Ex) -> HashSet<String> {
    let mut noms = HashSet::new();
    super::Planner::collect_expression_variables(e, &mut noms);
    noms
}

/// Ce conjoint donne-t-il la même chose, où qu'on le lise ? Il ne tire rien au sort, et ne peut
/// pas échouer sur une ligne qu'un autre aurait écartée.
fn se_deplace(conjoint: &Ex) -> bool {
    Optimizer::sans_risque(conjoint, &["coalesce", "id", "type", "hasLabel"])
}

fn filtrer(conjoints: Vec<Ex>, input: Lo) -> Lo {
    match super::Planner::recoler_conjoints(conjoints) {
        None => input,
        Some(predicate) => Lo::Filter(FilterOp {
            predicate,
            input: Box::new(input),
            pushdown_hint: None,
        }),
    }
}

/// `plan`, une pile de sauts et de filtres, posé sur `feuille` au lieu de la sienne.
fn poser_sur(plan: Lo, feuille: Lo) -> Lo {
    match plan {
        Lo::Expand(mut saut) => {
            *saut.input = poser_sur(*saut.input, feuille);
            Lo::Expand(saut)
        }
        Lo::Filter(mut filtre) => {
            *filtre.input = poser_sur(*filtre.input, feuille);
            Lo::Filter(filtre)
        }
        _ => feuille,
    }
}

/// Les colonnes de `plan`, dans l'ordre où la requête les écrit. `None` : on ne le sait pas.
pub(super) fn colonnes_ecrites(plan: &Lo) -> Option<Vec<String>> {
    let (entree, nouvelles): (Option<&Lo>, Vec<&String>) = match plan {
        Lo::NodeScan(scan) => (scan.input.as_deref(), vec![&scan.variable]),
        Lo::Expand(saut) if saut.path_alias.is_none() => {
            let relation = saut.edge_variable.iter();
            (
                Some(&saut.input),
                relation.chain([&saut.to_variable]).collect(),
            )
        }
        Lo::Filter(filtre) => (Some(&filtre.input), Vec::new()),
        Lo::SetProperty(ecriture) => (Some(&ecriture.input), Vec::new()),
        Lo::Bind(liaison) => (Some(&liaison.input), vec![&liaison.variable]),
        Lo::Sort(tri) => (Some(&tri.input), Vec::new()),
        Lo::Limit(limite) => (Some(&limite.input), Vec::new()),
        Lo::Skip(saut) => (Some(&saut.input), Vec::new()),
        Lo::Distinct(distinct) => (Some(&distinct.input), Vec::new()),
        Lo::Unwind(u) if u.ordinality_var.is_none() && u.offset_var.is_none() => {
            (Some(&u.input), vec![&u.variable])
        }
        Lo::Empty => (None, Vec::new()),
        Lo::Project(projet) if !projet.pass_through_input => {
            let colonnes = projet.projections.iter();
            return Some(
                colonnes
                    .map(|c| {
                        (c.alias.clone()).unwrap_or_else(|| expression_to_string(&c.expression))
                    })
                    .collect(),
            );
        }
        // Le côté droit d'une semi-jointure ne donne pas de colonnes.
        Lo::Join(jointure) if matches!(jointure.join_type, JoinType::Semi | JoinType::Anti) => {
            return None;
        }
        Lo::Join(_) | Lo::LeftJoin(_) => {
            let mut colonnes: Vec<String> = Vec::new();
            for cote in plan.children() {
                for nom in colonnes_ecrites(cote)? {
                    if !colonnes.contains(&nom) {
                        colonnes.push(nom);
                    }
                }
            }
            return Some(colonnes);
        }
        _ => return None,
    };
    let mut colonnes = entree.map_or_else(|| Some(Vec::new()), colonnes_ecrites)?;
    for nom in nouvelles {
        if !colonnes.contains(nom) {
            colonnes.push(nom.clone());
        }
    }
    Some(colonnes)
}

impl super::Planner {
    /// `plan`, dont chaque motif part d'où il lit le moins. `None` : rien à changer.
    pub(super) fn partir_des_noeuds_fixes(&self, plan: &Lo) -> Option<Lo> {
        // La plupart des plans n'ont pas d'autre départ : ils ne sont pas copiés.
        if !fixe_une_arrivee(plan) {
            return None;
        }
        let mut copie = plan.clone();
        (self.repartir_dans(&mut copie, &Autour::default())).then_some(copie)
    }

    /// Fait partir chaque motif de `plan` d'où il lit le moins. Vrai si l'un d'eux a changé.
    fn repartir_dans(&self, plan: &mut Lo, autour: &Autour<'_>) -> bool {
        if let Some(motif) = Motif::lire(plan) {
            let repris = self.repartir(motif, autour);
            let change = repris.is_some();
            if let Some(repris) = repris {
                *plan = repris;
            }
            // Sous le scan, l'entrée peut porter un motif, elle aussi.
            let entree = entree_du_scan(plan);
            return entree.is_some_and(|entree| self.repartir_dans(entree, autour)) || change;
        }
        // `RETURN *` rend les colonnes dans l'ordre du plan. C'est celui de la requête qu'il
        // faut, d'où que parte le motif ; si on ne le connaît pas, rien ne change dessous.
        let mut etoile = None;
        if let Lo::Return(retour) = &*plan
            && let [seule] = retour.items.as_slice()
            && matches!(&seule.expression, Ex::Variable(nom) if nom == "*")
        {
            etoile = colonnes_ecrites(&retour.input);
            if etoile.is_none() {
                return false;
            }
        }
        // Un sous-plan reçoit les lignes du plan écrit avant lui.
        let par_ligne = matches!(plan, Lo::Apply(_) | Lo::LeftJoin(_));
        let mut change = false;
        let mut enfants = plan.children_mut();
        if par_ligne && let [entree, sous_plan] = enfants.as_mut_slice() {
            change |= self.repartir_dans(entree, autour);
            let dedans = Autour {
                noms: noms_visibles(entree, &autour.noms),
                entree: Some(&**entree),
            };
            change |= self.repartir_dans(sous_plan, &dedans);
        } else {
            for enfant in enfants {
                change |= self.repartir_dans(enfant, autour);
            }
        }
        if change
            && let Some(colonnes) = etoile
            && let Lo::Return(retour) = plan
        {
            let visible = |nom: &String| !nom.starts_with('_') && !self.est_colonne_interne(nom);
            retour.items = (colonnes.into_iter())
                .filter(visible)
                .map(|nom| ReturnItem {
                    expression: Ex::Variable(nom),
                    alias: None,
                })
                .collect();
        }
        change
    }

    /// `motif`, réécrit pour partir du nœud d'où il lit le moins.
    fn repartir(&self, motif: Motif<'_>, autour: &Autour<'_>) -> Option<Lo> {
        if motif.sauts.is_empty() {
            return None;
        }
        let entree = motif.scan.input.as_deref();
        let dehors = entree.map_or_else(Noms::new, |entree| noms_visibles(entree, &autour.noms));
        let depart = motif.scan.variable.clone();
        let depart_lie = dehors.contains_key(&depart);
        let repris = |nom: &&str| *nom != depart && dehors.contains_key(*nom);
        // Un motif qui en reprend un autre nœud, ou une relation, garde son plan.
        if motif.noms().iter().any(|nom| repris(nom)) {
            return None;
        }
        // Un nœud que rien ne désigne ne vaut pas la peine d'être pesé.
        let designe = |noeud: &&String| {
            let cle = |c: &Ex| {
                meme_que(c, noeud, &dehors).is_some()
                    || Self::cle_d_identifiant(c, noeud)
                        .or_else(|| Self::cle_de_propriete(c, noeud))
                        .is_some_and(|(_, valeur)| {
                            lues(valeur).iter().all(|nom| dehors.contains_key(nom))
                        })
                    || valeurs_enumerees(c, noeud).is_some()
            };
            **noeud != depart && motif.conjoints.iter().any(cle)
        };
        let mut candidats: Vec<String> = motif.noeuds().filter(designe).cloned().collect();
        let reglage = Reglage::lire();
        if reglage == Reglage::Autre {
            return self.partir_de(&motif, &candidats.pop()?, depart_lie, &dehors);
        }
        if candidats.is_empty() || reglage == Reglage::Ecrit {
            return None;
        }

        let noeuds = (motif.noeuds())
            .map(|nom| Noeud {
                nom: nom.clone(),
                label: motif.etiquette_de(nom),
                acces: Acces::Balayage(Tri::Aucun),
            })
            .collect();
        let mut situation = Situation { motif, noeuds };
        let motif = &situation.motif;
        let (acces, sue) = if depart_lie {
            let (parmi, sue) = entree.map_or((None, None), |e| self.connu(e, &depart, autour));
            let parmi = parmi.or_else(|| self.designes(&depart, &motif.conjoints, false));
            let plusieurs = false;
            (Acces::ParLigne { plusieurs, parmi }, sue)
        } else {
            (self.acces(&depart, motif, &dehors, autour, false), None)
        };
        let ecrit = &mut situation.noeuds[0];
        ecrit.acces = acces;
        ecrit.label = ecrit.label.take().or(sue);
        // Le départ écrit lit peu : rien d'autre à chercher, aucun index à demander.
        if self.lecture(&situation, &depart).au_plus <= PEU {
            return None;
        }
        for rang in 1..situation.noeuds.len() {
            let nom = &situation.noeuds[rang].nom;
            let acces = self.acces(nom, &situation.motif, &dehors, autour, true);
            situation.noeuds[rang].acces = acces;
        }

        // Combien de fois le motif se joue : une, ou une par ligne reçue.
        let fois = |plan: &Lo| match lignes_d_ancrage(plan) {
            Some(lignes) if recoit_des_lignes(plan) => {
                (autour.entree.and_then(lignes_d_ancrage)).map(|n| n.saturating_mul(lignes))
            }
            autre => autre,
        };
        let supportable = match entree.map_or(Some(1), fois) {
            Some(fois) => PEU / fois.max(1),
            None => 0,
        };
        let choisir = |situation: &Situation<'_>| {
            let ecrite = self.lecture(situation, &depart);
            let supportable = supportable.max(ecrite.attendue.min(PEU));
            (candidats.iter())
                .filter(|nom| !matches!(situation.noeud(nom).acces, Acces::Balayage(_)))
                .map(|nom| (self.lecture(situation, nom), nom))
                .filter(|(lecture, _)| lecture.vaut_mieux_que(ecrite, supportable))
                .min_by_key(|(lecture, _)| lecture.attendue)
                .map(|(_, nom)| nom)
        };
        let mut choisi = choisir(&situation)?;
        // Le départ écrit est cherché par une égalité qu'aucun index ne sert encore. Le quitter
        // sans demander cet index le ferait quitter pour toujours, même s'il lit moins ensuite.
        if matches!(situation.noeuds[0].acces, Acces::Balayage(Tri::Egalite)) {
            let acces = self.acces(&depart, &situation.motif, &dehors, autour, true);
            situation.noeuds[0].acces = acces;
            choisi = choisir(&situation)?;
        }
        self.partir_de(&situation.motif, choisi, depart_lie, &dehors)
    }

    /// Ce qui mène à `noeud` sans passer par `motif`. `batir` : demander l'index qui manque. Le
    /// magasin compte les demandes, et le bâtit à la deuxième ; le départ écrit pose la sienne
    /// quand on le planifie.
    fn acces(
        &self,
        noeud: &str,
        motif: &Motif<'_>,
        dehors: &Noms,
        autour: &Autour<'_>,
        batir: bool,
    ) -> Acces {
        if let Some(designes) = self.designes(noeud, &motif.conjoints, batir) {
            return Acces::Designes(designes);
        }
        let entree = motif.scan.input.as_deref();
        let mut acces = Acces::Balayage(motif.tri_de(noeud, dehors));
        for conjoint in &motif.conjoints {
            if let Some(autre) = meme_que(conjoint, noeud, dehors) {
                return Acces::ParLigne {
                    plusieurs: false,
                    parmi: entree.and_then(|e| self.connu(e, autre, autour).0),
                };
            }
            let cle = Self::cle_d_identifiant(conjoint, noeud)
                .filter(|_| self.session_context.base_registry.is_none())
                .or_else(|| Self::cle_de_propriete(conjoint, noeud));
            let Some((cible, valeur)) = cle else {
                continue;
            };
            let lues = lues(valeur);
            if lues.is_empty() || !lues.iter().all(|nom| dehors.contains_key(nom)) {
                continue;
            }
            match cible {
                CibleDeSonde::Identifiant => {
                    return Acces::ParLigne {
                        plusieurs: false,
                        parmi: None,
                    };
                }
                CibleDeSonde::Propriete(nom) if !self.indexee(&nom, batir) => {}
                _ => {
                    acces = Acces::ParLigne {
                        plusieurs: true,
                        parmi: None,
                    };
                }
            }
        }
        acces
    }

    fn indexee(&self, propriete: &str, batir: bool) -> bool {
        self.store.has_property_index(propriete)
            || (batir && self.store.peut_indexer_propriete(propriete))
    }

    /// Les nœuds que des valeurs écrites désignent, par leur identifiant ou par un index.
    fn designes(&self, noeud: &str, conjoints: &[Ex], batir: bool) -> Option<Vec<NodeId>> {
        for conjoint in conjoints {
            if let Some((_, id)) = Self::extract_id_equality(conjoint, noeud) {
                return Some(vec![id]);
            }
            if let Some((_, ids)) = Self::extract_id_in_list(conjoint, noeud) {
                return Some(ids);
            }
        }
        let egalites: Vec<(String, Value)> = (conjoints.iter())
            .flat_map(|conjoint| self.extract_equality_conditions(conjoint, noeud))
            .collect();
        let trouves = if egalites.iter().any(|(nom, _)| self.indexee(nom, batir)) {
            let egalites: Vec<(&str, Value)> = (egalites.iter())
                .map(|(nom, valeur)| (&**nom, valeur.clone()))
                .collect();
            self.store.find_nodes_by_properties(&egalites)
        } else {
            let (nom, valeurs) = (conjoints.iter())
                .filter_map(|conjoint| valeurs_enumerees(conjoint, noeud))
                .find(|(nom, _)| self.store.has_property_index(nom))?;
            (valeurs.into_iter())
                .flat_map(|valeur| self.store.find_nodes_by_property(nom, valeur))
                .collect()
        };
        let trop = super::filter::trop_de_candidats(
            trouves.len(),
            self.store.node_count(),
            "OBRAIN_EGALITE_CANDIDATS_MAX",
        );
        (!trop).then_some(trouves)
    }

    /// Les nœuds que `nom` peut désigner à la sortie de `plan`, si la requête les écrit, et
    /// l'étiquette qu'elle leur donne.
    fn connu(
        &self,
        plan: &Lo,
        nom: &str,
        autour: &Autour<'_>,
    ) -> (Option<Vec<NodeId>>, Option<String>) {
        match plan {
            Lo::Filter(filtre) => {
                let mut conjoints = Vec::new();
                Self::decouper_conjoints(&filtre.predicate, &mut conjoints);
                let label = conjoints.iter().find_map(|c| etiquette(c, nom));
                let designes = self.designes(nom, &conjoints, false);
                if designes.is_some() && label.is_some() {
                    return (designes, label);
                }
                let dessous = self.connu(&filtre.input, nom, autour);
                (designes.or(dessous.0), label.or(dessous.1))
            }
            Lo::NodeScan(scan) if scan.variable == nom && scan.input.is_none() => {
                (None, scan.label.clone())
            }
            Lo::ParameterScan(_) => match autour.entree {
                Some(entree) => self.connu(entree, nom, &Autour::default()),
                None => (None, None),
            },
            Lo::Project(projet) => {
                let source = projet.projections.iter().find_map(|colonne| {
                    let Ex::Variable(source) = &colonne.expression else {
                        return None;
                    };
                    (colonne.alias.as_ref().unwrap_or(source) == nom).then_some(&**source)
                });
                match source.or(projet.pass_through_input.then_some(nom)) {
                    Some(source) => self.connu(&projet.input, source, autour),
                    None => (None, None),
                }
            }
            Lo::Return(_) => (None, None),
            _ => {
                let mut connu = (None, None);
                for enfant in plan.children() {
                    let (noeuds, label) = self.connu(enfant, nom, autour);
                    connu = (connu.0.or(noeuds), connu.1.or(label));
                }
                connu
            }
        }
    }

    /// Ce que lit `situation` depuis `depart`.
    fn lecture(&self, situation: &Situation<'_>, depart: &str) -> Lecture {
        let premier = situation.noeud(depart);
        let mut lignes = self.combien(premier);
        // Un balayage lit tous les nœuds, même s'il en garde peu.
        let mut lues = match premier.acces {
            Acces::Balayage(_) => Lecture::exacte(lignes.au_plus),
            _ => lignes,
        };
        for (saut, a_rebours) in situation.motif.depuis(depart) {
            let (de, vers, sens) = if a_rebours {
                let sens = sens_inverse(saut.direction);
                (&saut.to_variable, &saut.from_variable, sens)
            } else {
                (&saut.from_variable, &saut.to_variable, saut.direction)
            };
            let mut atteintes = lignes.fois(self.degre(situation.noeud(de), sens));
            if (saut.min_hops, saut.max_hops) != (1, Some(1)) {
                let suivants = (0..saut.max_hops.unwrap_or(4).min(4)).map(|n| DEGRE_ATTENDU.pow(n));
                atteintes = atteintes.fois(Lecture {
                    au_moins: 1,
                    attendue: suivants.sum::<u128>().max(1),
                    au_plus: u128::MAX,
                });
            }
            lues = lues.avec(atteintes, u128::saturating_add);
            // Un nœud désigné n'est atteint qu'une fois par ligne, ou peu s'en faut.
            lignes = atteintes.avec(lignes.fois(self.combien(situation.noeud(vers))), u128::min);
        }
        // Sur tous les nœuds d'une étiquette, la moyenne tient lieu de minimum.
        if matches!(premier.acces, Acces::Balayage(Tri::Aucun)) {
            lues.au_moins = lues.attendue;
        }
        lues
    }

    /// Combien de nœuds donne l'accès à `noeud`.
    fn combien(&self, noeud: &Noeud) -> Lecture {
        let tous = || self.lignes_du_scan(noeud.label.as_deref());
        let peu = || Lecture {
            au_moins: 0,
            attendue: 1,
            au_plus: tous(),
        };
        match &noeud.acces {
            Acces::Balayage(Tri::Aucun) => Lecture::exacte(tous()),
            Acces::Balayage(Tri::Autre) => Lecture {
                au_moins: 0,
                ..Lecture::exacte(tous())
            },
            Acces::Designes(noeuds) => Lecture::exacte(noeuds.len() as u128),
            Acces::ParLigne {
                plusieurs: false, ..
            } => Lecture::exacte(1),
            Acces::Balayage(Tri::Egalite) | Acces::ParLigne { .. } => peu(),
        }
    }

    /// Combien de relations se lisent depuis un de ces nœuds, dans ce sens. Les lire les
    /// parcourt toutes, quel que soit leur type.
    fn degre(&self, noeud: &Noeud, sens: ExpandDirection) -> Lecture {
        let (noeuds, un_seul) = match &noeud.acces {
            Acces::Designes(noeuds) => (Some(noeuds), false),
            Acces::ParLigne { parmi, .. } => (parmi.as_ref(), true),
            Acces::Balayage(_) => (None, false),
        };
        if let Some(noeuds) = noeuds
            && noeuds.len() <= DEGRES_LUS
            && self.store.supports_typed_degree()
        {
            let degre = |noeud: &NodeId| {
                let sortant = || self.store.out_degree_by_type(*noeud, None) as u128;
                let entrant = || self.store.in_degree_by_type(*noeud, None) as u128;
                match sens {
                    ExpandDirection::Outgoing => sortant(),
                    ExpandDirection::Incoming => entrant(),
                    ExpandDirection::Both => sortant() + entrant(),
                }
            };
            let degres: Vec<u128> = noeuds.iter().map(degre).collect();
            let (somme, combien) = (degres.iter().sum::<u128>(), degres.len().max(1) as u128);
            let moindre = degres.iter().min().copied().unwrap_or(0);
            return Lecture {
                au_moins: if un_seul { moindre } else { somme / combien },
                attendue: somme.div_ceil(combien),
                au_plus: degres.into_iter().max().unwrap_or(0),
            };
        }
        let relations = self.store.edge_count() as u128;
        let porteurs = (noeud.label.as_ref()).map_or(1, |l| self.lignes_du_scan(Some(l)));
        Lecture {
            au_moins: 0,
            attendue: DEGRE_ATTENDU,
            au_plus: relations.div_ceil(porteurs).max(DEGRE_ATTENDU),
        }
    }

    /// `motif`, parcouru depuis `depart`.
    fn partir_de(
        &self,
        motif: &Motif<'_>,
        depart: &str,
        ecrit_lie: bool,
        dehors: &Noms,
    ) -> Option<Lo> {
        let du_motif = motif.noms();
        // Ce qui ne lit que ce nœud et la ligne le fixe. Ce qui lit le motif s'y pose dès que
        // possible. Le reste, une sous-requête, un tirage au sort ou un calcul qui peut échouer,
        // attend la fin, où tout est lié.
        let (mut fixent, mut dedans, mut a_la_fin) = (Vec::new(), Vec::new(), Vec::new());
        let mut label = None;
        for conjoint in &motif.conjoints {
            if let Some(autre) = meme_que(conjoint, depart, dehors) {
                fixent.push(Ex::Binary {
                    left: Box::new(identifiant(depart)),
                    op: BinaryOp::Eq,
                    right: Box::new(identifiant(autre)),
                });
                continue;
            }
            // L'étiquette va au scan, qui sait la vérifier sans expression.
            if label.is_none()
                && let Some(lue) = etiquette(conjoint, depart)
            {
                label = Some(lue);
                continue;
            }
            let cle = Self::cle_d_identifiant(conjoint, depart)
                .or_else(|| Self::cle_de_propriete(conjoint, depart));
            let lues = lues(conjoint);
            let de_ce_noeud = |nom: &String| nom == depart || dehors.contains_key(nom);
            let place = if lues.is_empty() || (cle.is_none() && !se_deplace(conjoint)) {
                &mut a_la_fin
            } else if lues.iter().all(de_ce_noeud) {
                &mut fixent
            } else if se_deplace(conjoint) && lues.iter().all(|nom| du_motif.contains(&**nom)) {
                &mut dedans
            } else {
                &mut a_la_fin
            };
            place.push(conjoint.clone());
        }

        let mut nu = Lo::NodeScan(NodeScanOp {
            variable: motif.scan.variable.clone(),
            label: motif.scan.label.clone(),
            input: None,
            pushdown_hint: motif.scan.pushdown_hint.clone(),
        });
        for saut in &motif.sauts {
            nu = Lo::Expand(ExpandOp {
                from_variable: saut.from_variable.clone(),
                to_variable: saut.to_variable.clone(),
                edge_variable: saut.edge_variable.clone(),
                direction: saut.direction,
                edge_types: saut.edge_types.clone(),
                min_hops: saut.min_hops,
                max_hops: saut.max_hops,
                input: Box::new(nu),
                path_alias: saut.path_alias.clone(),
                path_mode: saut.path_mode,
            });
        }
        for conjoint in dedans {
            nu = filtrer(vec![conjoint], nu);
        }
        let mut liees = vec![depart.to_string()];
        liees.extend(ecrit_lie.then(|| motif.scan.variable.clone()));
        // Refuse un chemin nommé, une liste de relations, un nœud répété.
        let repris = Self::reancrer(&nu, &liees, &HashSet::new(), Some(depart)).ok()?;
        // Demandé en dernier : la première fois, la réponse se construit.
        if !self.store.has_backward_adjacency() {
            return None;
        }
        let ancre = filtrer(
            fixent,
            Lo::NodeScan(NodeScanOp {
                variable: depart.to_string(),
                label,
                input: motif.scan.input.clone(),
                pushdown_hint: None,
            }),
        );
        Some(filtrer(a_la_fin, poser_sur(repris.sous_plan, ancre)))
    }

    /// D'où partir pour jouer `droite` à chaque ligne de `gauche`, et ce que lirait `droite`
    /// jouée une fois, seule. `None` : `droite` n'est pas un motif, ou la ligne n'en porte rien.
    pub(super) fn departs_sur_la_ligne(
        &self,
        gauche: &Lo,
        droite: &Lo,
        colonnes: &[String],
    ) -> Option<Departs> {
        let motif = Motif::lire(droite)?;
        let reglage = Reglage::lire();
        let depart = &motif.scan.variable;
        let liees: Vec<&String> = motif
            .noeuds()
            .filter(|nom| colonnes.contains(nom))
            .collect();
        // Le départ écrit, s'il est lié ; sinon le dernier nœud lié.
        let defaut = (*liees.iter().find(|nom| *nom == &depart).or(liees.last())?).clone();
        let relie = liees.len() > 1;
        let designes: Vec<_> = (motif.noeuds())
            .map(|nom| self.designes(nom, &motif.conjoints, nom != depart))
            .collect();
        // Le départ écrit est cherché par une égalité qu'aucun index ne sert encore : jouée
        // seule, `droite` le demande, et part ensuite de ce nœud.
        let cherche = designes[0].is_none()
            && !liees.contains(&depart)
            && motif.tri_de(depart, &Noms::new()) == Tri::Egalite;
        // Le plus souvent, il n'y a rien à comparer.
        if !relie && !cherche && designes.iter().all(Option::is_none) {
            return Some(Departs {
                ancre: defaut,
                relie,
                par_ligne: Lecture::exacte(0),
                seul: None,
            });
        }
        let autour = Autour::default();
        let (mut sur_la_ligne, mut seuls) = (Vec::new(), Vec::new());
        for (nom, designes) in motif.noeuds().zip(designes) {
            let noeud = |label: Option<String>, acces| Noeud {
                nom: nom.clone(),
                label,
                acces,
            };
            let label = motif.etiquette_de(nom);
            let tri = motif.tri_de(nom, &Noms::new());
            let seul = designes.map_or(Acces::Balayage(tri), Acces::Designes);
            if liees.contains(&nom) {
                let (parmi, sue) = self.connu(gauche, nom, &autour);
                let acces = Acces::ParLigne {
                    plusieurs: false,
                    parmi,
                };
                sur_la_ligne.push(noeud(label.clone().or(sue), acces));
            } else {
                sur_la_ligne.push(noeud(label.clone(), seul.clone()));
            }
            seuls.push(noeud(label, seul));
        }
        let mut situation = Situation {
            motif,
            noeuds: sur_la_ligne,
        };
        let mut ancre = defaut;
        let mut par_ligne = self.lecture(&situation, &ancre);
        for autre in liees.iter().copied() {
            let lecture = self.lecture(&situation, autre);
            let mieux = match reglage {
                Reglage::Ecrit => false,
                Reglage::Autre => true,
                Reglage::Choisir => lecture.vaut_mieux_que(par_ligne, par_ligne.attendue.min(PEU)),
            };
            if *autre != ancre && mieux {
                (ancre, par_ligne) = (autre.clone(), lecture);
            }
        }
        situation.noeuds = seuls;
        let seul = (situation.noeuds.iter())
            .filter(|noeud| matches!(noeud.acces, Acces::Designes(_)))
            .map(|noeud| self.lecture(&situation, &noeud.nom))
            .chain(cherche.then_some(Lecture::exacte(0)))
            .min_by_key(|lecture| lecture.attendue);
        Some(Departs {
            ancre,
            relie,
            par_ligne,
            seul,
        })
    }
}

impl Situation<'_> {
    fn noeud(&self, nom: &str) -> &Noeud {
        (self.noeuds.iter().find(|noeud| noeud.nom == nom)).unwrap_or(&self.noeuds[0])
    }
}

/// L'entrée du scan sur lequel est posé un motif.
fn entree_du_scan(plan: &mut Lo) -> Option<&mut Lo> {
    match plan {
        Lo::Expand(saut) => entree_du_scan(&mut saut.input),
        Lo::Filter(filtre) => entree_du_scan(&mut filtre.input),
        Lo::NodeScan(scan) => scan.input.as_deref_mut(),
        _ => None,
    }
}

/// Un motif de `plan` a-t-il, ailleurs qu'à son départ, un nœud qu'un filtre pourrait fixer ?
fn fixe_une_arrivee(plan: &Lo) -> bool {
    let Some(motif) = Motif::lire(plan) else {
        return plan.children().into_iter().any(fixe_une_arrivee);
    };
    let fixe = |saut: &&ExpandOp| {
        let noeud = &saut.to_variable;
        (motif.conjoints.iter()).any(|c| {
            super::Planner::cle_d_identifiant(c, noeud).is_some()
                || super::Planner::cle_de_propriete(c, noeud).is_some()
                || valeurs_enumerees(c, noeud).is_some()
                || compare_deux_variables(c)
        })
    };
    motif.sauts.iter().any(fixe) || motif.scan.input.as_deref().is_some_and(fixe_une_arrivee)
}

/// `x = y` : si `y` est un nœud de la ligne, `x` est le même.
fn compare_deux_variables(conjoint: &Ex) -> bool {
    matches!(
        conjoint,
        Ex::Binary { left, op: BinaryOp::Eq, right }
            if matches!((&**left, &**right), (Ex::Variable(_), Ex::Variable(_)))
    )
}

/// `plan` part-il d'une ligne que la requête englobante lui passe ?
fn recoit_des_lignes(plan: &Lo) -> bool {
    matches!(plan, Lo::ParameterScan(_)) || plan.children().into_iter().any(recoit_des_lignes)
}
