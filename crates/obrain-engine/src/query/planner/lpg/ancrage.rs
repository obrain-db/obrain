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
//! `OBRAIN_DEPART=0` garde le départ écrit. Les tests comparent les plans par deux autres valeurs,
//! qui fondent chaque jointure et coupent chaque motif, quoi qu'il en coûte : `1` part toujours
//! d'un autre nœud fixé, `2` du départ écrit.

use std::collections::HashSet;

use obrain_common::types::{NodeId, Value};
use obrain_core::execution::operators::CibleDeSonde;

use super::genres::{Genre, Noms, noms_visibles};
use super::optionnel_correle::{lignes_d_ancrage, sens_inverse};
use crate::query::Optimizer;
use crate::query::plan::{
    BinaryOp, ExpandDirection, ExpandOp, FilterOp, JoinOp, JoinType, LogicalExpression as Ex,
    LogicalOperator as Lo, NodeScanOp, ReturnItem,
};
use crate::query::planner::common::expression_to_string;

/// Lire si peu de nœuds et de relations coûte moins qu'une erreur de choix.
const PEU: u128 = 256;

/// Les relations d'un nœud, quand le magasin ne sait pas les compter par type.
const DEGRE_ATTENDU: u128 = 4;

/// Au-delà, on ne lit plus le degré de chaque nœud désigné.
const DEGRES_LUS: usize = 256;

/// Un nœud qui a plus de relations est un moyeu : on ne le traverse qu'à la fin.
const MOYEU: u128 = 64;

/// Le réglage d'`OBRAIN_DEPART`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reglage {
    Ecrit,
    Autre,
    Coupe,
    Choisir,
}

impl Reglage {
    fn lire() -> Self {
        match std::env::var("OBRAIN_DEPART").as_deref() {
            Ok("0") => Self::Ecrit,
            Ok("1") => Self::Autre,
            Ok("2") => Self::Coupe,
            _ => Self::Choisir,
        }
    }

    fn force(self) -> bool {
        matches!(self, Self::Autre | Self::Coupe)
    }
}

/// Ce que lit un départ, en nœuds et en relations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Lecture {
    attendue: u128,
    au_plus: u128,
}

impl Lecture {
    const fn exacte(n: u128) -> Self {
        Self {
            attendue: n,
            au_plus: n,
        }
    }

    fn avec(self, autre: Self, f: impl Fn(u128, u128) -> u128) -> Self {
        Self {
            attendue: f(self.attendue, autre.attendue),
            au_plus: f(self.au_plus, autre.au_plus),
        }
    }

    fn fois(self, autre: Self) -> Self {
        self.avec(autre, u128::saturating_mul)
    }

    /// Faut-il lire `self` plutôt que `ecrite` ? Oui s'il lit d'ordinaire bien moins, ou si le
    /// pire reste sous `supportable` quand celui de l'autre peut être grand.
    fn vaut_mieux_que(self, ecrite: Self, supportable: u128) -> bool {
        ecrite.au_plus > PEU
            && (self.attendue.saturating_mul(4) <= ecrite.attendue || self.au_plus <= supportable)
    }
}

/// Ce qui mène à un nœud du motif sans passer par le motif.
#[derive(Clone)]
enum Acces {
    /// Rien : il faut lire tous ceux de son étiquette. Peu en restent, si une égalité qu'aucun
    /// index ne sert encore les trie.
    Balayage { egalite: bool },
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

/// Un saut du motif, et celui de ses nœuds dont il part.
struct Pas<'a> {
    saut: &'a ExpandOp,
    de: &'a str,
}

/// Des sauts et des filtres empilés sur un scan, ou sur un plan qui donne leur départ.
struct Motif<'a> {
    /// Le départ écrit.
    depart: &'a str,
    label: Option<&'a String>,
    /// Un `LIMIT` borne déjà le scan.
    borne: bool,
    /// Le départ vient d'un plan qui n'est pas un scan.
    sans_scan: bool,
    /// Le plan dont le motif reçoit les lignes.
    entree: Option<&'a Lo>,
    /// Dans l'ordre où le plan les fait.
    pas: Vec<Pas<'a>>,
    conjoints: Vec<Ex>,
    /// Combien des premiers se lisent sous le premier saut.
    au_depart: usize,
}

impl<'a> Motif<'a> {
    /// `None` : le plan n'est pas un tel motif, ou un nœud y revient.
    fn lire(plan: &'a Lo) -> Option<Self> {
        let (mut sauts, mut filtres) = (Vec::new(), Vec::new());
        let mut dessous = plan;
        let mut sur_les_sauts = 0;
        let (depart, scan, entree) = loop {
            match dessous {
                Lo::Expand(saut) => {
                    sauts.push(saut);
                    sur_les_sauts = filtres.len();
                    dessous = &saut.input;
                }
                Lo::Filter(filtre) => {
                    filtres.push(&filtre.predicate);
                    dessous = &filtre.input;
                }
                Lo::NodeScan(scan) => break (&*scan.variable, Some(scan), scan.input.as_deref()),
                autre => break (&*sauts.last()?.from_variable, None, Some(autre)),
            }
        };
        sauts.reverse();
        let (mut conjoints, mut au_depart) = (Vec::new(), 0);
        for (rang, filtre) in filtres.into_iter().enumerate().rev() {
            super::Planner::decouper_conjoints(filtre, &mut conjoints);
            if rang >= sur_les_sauts {
                au_depart = conjoints.len();
            }
        }
        let mut noeuds = vec![depart];
        let mut pas = Vec::new();
        for saut in sauts {
            // Un saut part parfois du nœud de la ligne, que le motif vient d'égaler à l'un des
            // siens.
            let egal_a = |nom: &str| {
                let meme = |n: &&str| conjoints.iter().any(|c| egaux(c, n) == Some(nom));
                noeuds.iter().copied().find(meme)
            };
            let de = &*saut.from_variable;
            let de = if noeuds.contains(&de) {
                de
            } else {
                egal_a(de)?
            };
            pas.push(Pas { saut, de });
            if noeuds.contains(&&*saut.to_variable) {
                return None;
            }
            noeuds.push(&saut.to_variable);
        }
        Some(Self {
            depart,
            label: scan.and_then(|scan| scan.label.as_ref()),
            borne: scan.is_some_and(|scan| scan.pushdown_hint.is_some()),
            sans_scan: scan.is_none(),
            entree,
            pas,
            conjoints,
            au_depart,
        })
    }

    /// Le départ écrit, puis les nœuds que les sauts atteignent.
    fn noeuds(&self) -> impl Iterator<Item = &'a str> {
        let atteints = self.pas.iter().map(|pas| &*pas.saut.to_variable);
        std::iter::once(self.depart).chain(atteints)
    }

    /// Les noms que le motif donne, nœuds et relations.
    fn noms(&self) -> HashSet<&'a str> {
        let relations = (self.pas.iter()).filter_map(|pas| pas.saut.edge_variable.as_deref());
        self.noeuds().chain(relations).collect()
    }

    fn etiquette_de(&self, noeud: &str) -> Option<String> {
        let ecrite = (self.depart == noeud).then_some(self.label).flatten();
        ecrite
            .cloned()
            .or_else(|| self.conjoints.iter().find_map(|c| etiquette(c, noeud)))
    }

    /// Un balayage de `noeud`, et si le `WHERE` y cherche une valeur.
    fn balayage(&self, noeud: &str, dehors: &Noms) -> Acces {
        let egalite = self.conjoints.iter().any(|conjoint| {
            let connue = |valeur: &Ex| lues(valeur).iter().all(|nom| dehors.contains_key(nom));
            super::Planner::cle_de_propriete(conjoint, noeud).is_some_and(|(_, v)| connue(v))
                || valeurs_enumerees(conjoint, noeud).is_some()
        });
        Acces::Balayage { egalite }
    }

    /// Les sauts dans l'ordre où on les fait depuis `depart`. `true` : à rebours.
    fn depuis(&self, depart: &str) -> Vec<(&Pas<'a>, bool)> {
        let mut rebours: Vec<(&Pas<'a>, bool)> = Vec::new();
        let mut noeud = depart;
        while let Some(pas) = self.pas.iter().find(|pas| pas.saut.to_variable == noeud) {
            rebours.push((pas, true));
            noeud = pas.de;
        }
        let faits: HashSet<&str> = rebours.iter().map(|(p, _)| &*p.saut.to_variable).collect();
        let autres = (self.pas.iter()).filter(|pas| !faits.contains(&*pas.saut.to_variable));
        let autres: Vec<_> = autres.map(|pas| (pas, false)).collect();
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
    /// Ce qu'il lit depuis son départ écrit.
    ecrit: Lecture,
}

impl Departs {
    /// Le motif, joué seul, part d'un nœud désigné. Le jouer pour chacune des `lignes` lit-il
    /// moins ? `None` : il ne part pas d'un nœud désigné.
    pub(super) fn la_ligne_lit_moins(&self, lignes: u128) -> Option<bool> {
        let toutes = self.par_ligne.fois(Lecture::exacte(lignes));
        self.seul.map(|seul| toutes.vaut_mieux_que(seul, PEU))
    }

    /// Jouer le motif pour chacune des `lignes` lit-il nettement moins que de le jouer une fois
    /// depuis son départ écrit ? Un projet est seul de son étiquette, et relié à tout.
    pub(super) fn le_depart_ecrit_lit_plus(&self, lignes: u128) -> bool {
        let toutes = self.par_ligne.fois(Lecture::exacte(lignes));
        toutes.vaut_mieux_que(self.ecrit, PEU)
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

/// Les valeurs d'une liste écrite dans la requête, ou donnée en paramètre. `None` : l'une d'elles
/// se calcule.
pub(super) fn liste_ecrite(liste: &Ex) -> Option<Vec<&Value>> {
    match liste {
        Ex::List(elements) => (elements.iter())
            .map(|element| match element {
                Ex::Literal(valeur) => Some(valeur),
                _ => None,
            })
            .collect(),
        Ex::Literal(Value::List(valeurs)) => Some(valeurs.iter().collect()),
        _ => None,
    }
}

/// `noeud.p IN [v, w]` : la propriété et les valeurs, si un index peut les chercher toutes.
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
    let Ex::Property { variable, property } = &**left else {
        return None;
    };
    // Une autre valeur se cherche en balayant tout, et un NULL rend le prédicat inconnu.
    let cherchable = |valeur: &&Value| match valeur {
        Value::Bool(_) | Value::Int64(_) | Value::String(_) => true,
        Value::Float64(f) => f.fract() == 0.0,
        _ => false,
    };
    let valeurs = liste_ecrite(right).filter(|valeurs| valeurs.iter().all(cherchable))?;
    (variable == noeud).then_some((property, valeurs))
}

/// `noeud = v`, ou `v = noeud`, pour une variable `v` : `v`.
fn egaux<'a>(conjoint: &'a Ex, noeud: &str) -> Option<&'a str> {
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
    match (gauche == noeud, droite == noeud) {
        (true, false) => Some(droite),
        (false, true) => Some(gauche),
        _ => None,
    }
}

/// `noeud = v`, où `v` est un nœud de la ligne : `v`.
fn meme_que<'a>(conjoint: &'a Ex, noeud: &str, dehors: &Noms) -> Option<&'a str> {
    egaux(conjoint, noeud).filter(|autre| matches!(dehors.get(*autre), Some(Genre::Noeud)))
}

/// `hasLabel(noeud, 'L')`.
fn a_l_etiquette(noeud: &str, label: &str) -> Ex {
    Ex::FunctionCall {
        name: "hasLabel".into(),
        args: vec![
            Ex::Variable(noeud.to_string()),
            Ex::Literal(Value::from(label)),
        ],
        distinct: false,
    }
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
        if !a_reprendre(plan) {
            return None;
        }
        let mut copie = plan.clone();
        (self.repartir_dans(&mut copie, &Autour::default())).then_some(copie)
    }

    /// Fait partir chaque motif de `plan` d'où il lit le moins. Vrai si l'un d'eux a changé.
    fn repartir_dans(&self, plan: &mut Lo, autour: &Autour<'_>) -> bool {
        let reglage = Reglage::lire();
        let mut change = reglage != Reglage::Ecrit
            && self.fondre_les_jointures(plan, &autour.noms, &|jointure, departs, fondue| {
                if reglage.force() {
                    return Some(fondue);
                }
                self.fondue_si_elle_lit_moins(jointure, departs, fondue, autour)
            });
        change |= retirer_les_relectures(plan);
        if let Some(motif) = Motif::lire(plan) {
            if let Some(repris) = self.repartir(motif, autour) {
                *plan = repris;
                change = true;
            }
            // Le plan dont le motif reçoit ses lignes peut en porter un autre.
            let entree = sous_le_motif(plan);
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
                return change;
            }
        }
        // Un sous-plan reçoit les lignes du plan écrit avant lui.
        let par_ligne = matches!(plan, Lo::Apply(_) | Lo::LeftJoin(_));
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

    /// Ce que désignent les noms que `motif` reçoit. `None` : il ne peut partir que d'où il est
    /// écrit.
    fn dehors(motif: &Motif<'_>, autour: &Autour<'_>) -> Option<Noms> {
        let entree = motif.entree;
        let dehors = entree.map_or_else(Noms::new, |entree| noms_visibles(entree, &autour.noms));
        let depart = match dehors.get(motif.depart) {
            None => !motif.sans_scan,
            // Peut-être un nœud, peut-être une valeur : le plan reste comme il est écrit.
            Some(genre) => matches!(genre, Genre::Noeud),
        };
        // Un motif qui reprend un autre nœud de la ligne, ou une relation, garde son plan.
        let repris = |nom: &&str| *nom != motif.depart && dehors.contains_key(*nom);
        let libre = depart && !motif.borne && !motif.noms().iter().any(repris);
        libre.then_some(dehors)
    }

    /// Ce conjoint fixe-t-il `noeud` par une valeur écrite, ou par la ligne ?
    fn le_fixe(conjoint: &Ex, noeud: &str, dehors: &Noms) -> bool {
        let connue = |valeur: &Ex| lues(valeur).iter().all(|nom| dehors.contains_key(nom));
        meme_que(conjoint, noeud, dehors).is_some()
            || Self::cle_d_identifiant(conjoint, noeud)
                .or_else(|| Self::cle_de_propriete(conjoint, noeud))
                .is_some_and(|(_, valeur)| connue(valeur))
            || valeurs_enumerees(conjoint, noeud).is_some()
    }

    /// `motif` et ce que l'on sait de son départ écrit. Les autres nœuds restent à chercher.
    fn situer<'a>(&self, motif: Motif<'a>, dehors: &Noms, autour: &Autour<'_>) -> Situation<'a> {
        let depart = motif.depart;
        let (acces, sue) = if dehors.contains_key(depart) {
            let entree = motif.entree;
            let (parmi, sue) = entree.map_or((None, None), |e| self.connu(e, depart, autour));
            let parmi = parmi.or_else(|| self.designes(depart, &motif.conjoints, false));
            let plusieurs = false;
            (Acces::ParLigne { plusieurs, parmi }, sue)
        } else {
            (self.acces(depart, &motif, dehors, autour, false), None)
        };
        let mut noeuds: Vec<Noeud> = (motif.noeuds())
            .map(|nom| Noeud {
                nom: nom.to_string(),
                label: motif.etiquette_de(nom),
                acces: Acces::Balayage { egalite: false },
            })
            .collect();
        noeuds[0].acces = acces;
        noeuds[0].label = noeuds[0].label.take().or(sue);
        Situation { motif, noeuds }
    }

    /// Cherche ce qui mène aux autres nœuds. `batir` : en demandant les index qui manquent.
    fn chercher(
        &self,
        situation: &mut Situation<'_>,
        dehors: &Noms,
        autour: &Autour<'_>,
        batir: bool,
    ) {
        for rang in 1..situation.noeuds.len() {
            let nom = &situation.noeuds[rang].nom;
            let acces = self.acces(nom, &situation.motif, dehors, autour, batir);
            situation.noeuds[rang].acces = acces;
        }
    }

    /// `motif`, réécrit pour partir du nœud d'où il lit le moins.
    fn repartir(&self, motif: Motif<'_>, autour: &Autour<'_>) -> Option<Lo> {
        if motif.pas.is_empty() {
            return None;
        }
        let dehors = Self::dehors(&motif, autour)?;
        let depart = motif.depart;
        let depart_lie = dehors.contains_key(depart);
        // Un nœud que rien ne désigne ne vaut pas la peine d'être pesé.
        let designe = |noeud: &&str| {
            let fixe = |c| Self::le_fixe(c, noeud, &dehors);
            *noeud != depart && motif.conjoints.iter().any(fixe)
        };
        let candidats: Vec<&str> = motif.noeuds().filter(designe).collect();
        let lies = if depart_lie { &[depart][..] } else { &[] };
        let reglage = Reglage::lire();
        if reglage == Reglage::Ecrit {
            return None;
        }
        // Une condition du départ écrit, posée après un saut : le scan ne la lirait pas.
        let mut plus_haut = motif.conjoints[motif.au_depart..].iter();
        let sur_place = !depart_lie
            && plus_haut.any(|c| {
                Self::le_fixe(c, depart, &dehors)
                    || (motif.label.is_none() && etiquette(c, depart).is_some())
            });
        if candidats.is_empty() {
            return sur_place
                .then(|| self.partir_de(&motif, depart, lies, &dehors))
                .flatten();
        }
        let mut situation = self.situer(motif, &dehors, autour);
        // Le départ écrit lit peu : rien d'autre à chercher, aucun index à demander.
        let choisi = if self.lecture(&situation, depart).au_plus <= PEU && !reglage.force() {
            None
        } else {
            self.chercher(&mut situation, &dehors, autour, true);
            let choisi = match reglage {
                Reglage::Autre => candidats.last().copied(),
                Reglage::Coupe => None,
                _ => self.choisir(&mut situation, &candidats, &dehors, autour),
            };
            let depuis = choisi.unwrap_or(depart);
            let coupe = self.finir_par_le_moyeu(&situation, depuis, &dehors, autour);
            if coupe.is_some() {
                return coupe;
            }
            choisi
        };
        let choisi = choisi.or(sur_place.then_some(depart))?;
        self.partir_de(&situation.motif, choisi, lies, &dehors)
    }

    /// Le motif, parcouru depuis `depart`, passe-t-il par un moyeu ? Il se lit alors en deux
    /// fois : ce qui est en deçà, puis ce qui est au-delà, qui part à son tour du nœud qu'il
    /// désigne et rejoint le moyeu. `(a {path: 'x'})<--(p:Project)-->(b {path: 'y'})` lisait
    /// tout le projet pour trouver `b`.
    fn finir_par_le_moyeu(
        &self,
        situation: &Situation<'_>,
        depart: &str,
        dehors: &Noms,
        autour: &Autour<'_>,
    ) -> Option<Lo> {
        let motif = &situation.motif;
        let force = Reglage::lire().force();
        let ordre = motif.depuis(depart);
        // Chaque saut, dans le sens où on le fait.
        let bouts = |(pas, a_rebours): &(&Pas<'_>, bool)| {
            let (loin, sens) = (pas.saut.to_variable.as_str(), pas.saut.direction);
            if *a_rebours {
                (loin.to_string(), pas.de.to_string(), sens_inverse(sens))
            } else {
                (pas.de.to_string(), loin.to_string(), sens)
            }
        };
        let rang = ordre.iter().position(|saut| {
            let (de, _, sens) = bouts(saut);
            let degre = self.degre(situation.noeud(&de), sens, &saut.0.saut.edge_types);
            degre.attendue > MOYEU || force
        })?;
        let (moyeu, premier, _) = bouts(&ordre[rang]);
        // Les nœuds au-delà du moyeu, et les sauts qui y mènent.
        let mut au_dela = HashSet::from([premier]);
        let mut apres = vec![rang];
        for (autre, saut) in ordre.iter().enumerate().skip(rang + 1) {
            let (de, vers, _) = bouts(saut);
            if au_dela.contains(&de) {
                au_dela.insert(vers);
                apres.push(autre);
            }
        }
        let vers = |noeud: &&Noeud| {
            au_dela.contains(&noeud.nom) && !matches!(noeud.acces, Acces::Balayage { .. })
        };
        let designe = situation.noeuds.iter().find(vers).map(|noeud| &*noeud.nom);
        // Rien n'y est désigné, et rien d'autre n'est à lire avant : l'ordre est le bon.
        let reste_apres = ordre.len() > rang + apres.len();
        if designe.is_none() && !reste_apres {
            return None;
        }

        let partie = |au_dela: bool| -> Vec<Pas<'_>> {
            let y_est = |pas: &&Pas<'_>| {
                let ici = |rang: &usize| std::ptr::eq(ordre[*rang].0, *pas);
                apres.iter().any(ici) == au_dela
            };
            (motif.pas.iter().filter(y_est).map(|pas| Pas { ..*pas })).collect()
        };
        let ecrit_au_dela = au_dela.contains(motif.depart);
        // Ce que la ligne porte reste dessous : le départ écrit, s'il en vient, doit y être.
        if ecrit_au_dela && motif.entree.is_some() {
            return None;
        }
        let moyeu = motif.noeuds().find(|nom| *nom == moyeu)?;
        let mut deca = Motif {
            depart: if ecrit_au_dela { moyeu } else { motif.depart },
            label: motif.label.filter(|_| !ecrit_au_dela),
            borne: false,
            sans_scan: motif.sans_scan,
            entree: motif.entree,
            pas: partie(false),
            conjoints: Vec::new(),
            au_depart: 0,
        };
        let noms = deca.noms();
        let (tout_de_suite, plus_tard) = (motif.conjoints.iter().cloned()).partition(|conjoint| {
            Optimizer::conjoint_deplacable(conjoint)
                && (lues(conjoint).iter())
                    .all(|nom| noms.contains(&**nom) || dehors.contains_key(nom))
        });
        deca.conjoints = tout_de_suite;
        let lies = if dehors.contains_key(deca.depart) {
            &[deca.depart][..]
        } else {
            &[]
        };
        let ecrit = |motif: &Motif<'_>| self.partir_de(motif, motif.depart, lies, dehors);
        let dessous = ecrit(&deca)?;
        let dessous = self.repartir(deca, autour).unwrap_or(dessous);

        let dehors = noms_visibles(&dessous, &autour.noms);
        let reste = Motif {
            depart: if ecrit_au_dela { motif.depart } else { moyeu },
            label: motif.label.filter(|_| ecrit_au_dela),
            borne: false,
            sans_scan: !ecrit_au_dela,
            entree: Some(&dessous),
            pas: partie(true),
            conjoints: plus_tard,
            au_depart: 0,
        };
        self.partir_de(&reste, designe.unwrap_or(moyeu), &[moyeu], &dehors)
    }

    /// Celui des `candidats` d'où le motif lit nettement moins que de son départ écrit.
    fn choisir<'a>(
        &self,
        situation: &mut Situation<'a>,
        candidats: &[&'a str],
        dehors: &Noms,
        autour: &Autour<'_>,
    ) -> Option<&'a str> {
        let (depart, entree) = (situation.motif.depart, situation.motif.entree);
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
            let ecrite = self.lecture(situation, depart);
            let supportable = supportable.max(ecrite.attendue.min(PEU));
            (candidats.iter())
                .filter(|nom| !matches!(situation.noeud(nom).acces, Acces::Balayage { .. }))
                .map(|nom| (self.lecture(situation, nom), *nom))
                .filter(|(lecture, _)| lecture.vaut_mieux_que(ecrite, supportable))
                .min_by_key(|(lecture, _)| lecture.attendue)
                .map(|(_, nom)| nom)
        };
        let choisi = choisir(situation)?;
        // Le départ écrit est cherché par une égalité qu'aucun index ne sert encore. Le quitter
        // sans demander cet index le ferait quitter pour toujours, même s'il lit moins ensuite.
        if matches!(situation.noeuds[0].acces, Acces::Balayage { egalite: true }) {
            let acces = self.acces(depart, &situation.motif, dehors, autour, true);
            situation.noeuds[0].acces = acces;
            return choisir(situation);
        }
        Some(choisi)
    }

    /// Fond en un motif les deux côtés de chaque jointure interne sur laquelle `plan` empile ses
    /// sauts. `veut` rend le motif à poser, ou `None` si elle reste. Vrai s'il y en a eu un.
    ///
    /// `MATCH (a)-->(b), (c {k: 1})-->(b)` se traduit par une jointure sur `b` : chaque côté
    /// lisait tout ce qu'il peut du graphe, même si l'autre n'a qu'une ligne.
    fn fondre_les_jointures(
        &self,
        plan: &mut Lo,
        noms: &Noms,
        veut: &dyn Fn(&JoinOp, &Departs, Lo) -> Option<Lo>,
    ) -> bool {
        let jointure = match plan {
            Lo::Expand(saut) => return self.fondre_les_jointures(&mut saut.input, noms, veut),
            Lo::Filter(filtre) => return self.fondre_les_jointures(&mut filtre.input, noms, veut),
            Lo::Join(jointure) if jointure.join_type == JoinType::Inner => jointure,
            _ => return false,
        };
        let mut change = self.fondre_les_jointures(&mut jointure.left, noms, veut);
        change |= self.fondre_les_jointures(&mut jointure.right, noms, veut);
        let fondue = self.fondre(jointure, noms, veut);
        change |= fondue.is_some();
        if let Some(fondue) = fondue {
            *plan = fondue;
        }
        change
    }

    /// Les deux côtés de `jointure` en un seul motif. `None` : elle reste.
    fn fondre(
        &self,
        jointure: &JoinOp,
        importes: &Noms,
        veut: &dyn Fn(&JoinOp, &Departs, Lo) -> Option<Lo>,
    ) -> Option<Lo> {
        let (gauche, droite) = (&*jointure.left, &*jointure.right);
        // Elle apparie les deux côtés sur chaque nom qu'ils ont en commun, et sur rien d'autre.
        let apparies = jointure
            .conditions
            .iter()
            .map(|c| match (&c.left, &c.right) {
                (Ex::Variable(a), Ex::Variable(b)) if a == b => Some(&**a),
                _ => None,
            });
        let apparies: HashSet<&str> = apparies.collect::<Option<_>>()?;
        let (mut noms, mut valeurs) = (Vec::new(), HashSet::new());
        for (nom, genre) in noms_visibles(gauche, importes) {
            if !matches!(genre, Genre::Noeud) {
                valeurs.insert(nom.clone());
            }
            noms.push(nom);
        }
        let a_droite = Motif::lire(droite)?.noms();
        if (noms.iter()).any(|nom| a_droite.contains(&**nom) && !apparies.contains(&**nom)) {
            return None;
        }
        let departs = self.departs_sur_la_ligne(gauche, droite, &noms)?;
        let correle = Self::reancrer(droite, &noms, &valeurs, Some(&departs.ancre)).ok()?;
        let retourne = correle.retourne;
        let fondue = poser_sur(correle.sous_plan, gauche.clone());
        let fondue = veut(jointure, &departs, fondue)?;
        (!retourne || self.store.has_backward_adjacency()).then_some(fondue)
    }

    /// `fondue`, si elle lit moins que les deux côtés de `jointure`, lus chacun une fois.
    fn fondue_si_elle_lit_moins(
        &self,
        jointure: &JoinOp,
        departs: &Departs,
        fondue: Lo,
        autour: &Autour<'_>,
    ) -> Option<Lo> {
        let (gauche, droite) = (&*jointure.left, &*jointure.right);
        if Motif::lire(gauche).is_some_and(|motif| motif.entree.is_none()) {
            // Deux motifs : ils n'en font qu'un, s'il part alors d'un nœud désigné.
            let (a, _) = self.au_mieux(gauche, autour)?;
            let (b, _) = self.au_mieux(droite, autour)?;
            let (ensemble, depart) = self.au_mieux(&fondue, autour)?;
            let depart =
                depart.filter(|_| ensemble.attendue <= a.attendue.saturating_add(b.attendue))?;
            let motif = Motif::lire(&fondue)?;
            if depart == motif.depart {
                return Some(fondue);
            }
            let dehors = Self::dehors(&motif, autour)?;
            return self.partir_de(&motif, &depart, &[], &dehors);
        }
        // Des lignes, et un motif : la jointure le lit une fois en tout, et non par ligne.
        let lignes = lignes_d_ancrage(gauche)?.max(self.borne_inferieure(gauche));
        let moins = (departs.la_ligne_lit_moins(lignes))
            .unwrap_or_else(|| departs.le_depart_ecrit_lit_plus(lignes));
        moins.then_some(fondue)
    }

    /// `plan` en un seul motif, quoi qu'il en coûte de le jouer seul. `None` : il l'est déjà, ou
    /// ne peut pas l'être.
    pub(super) fn en_un_motif(&self, plan: &Lo) -> Option<Lo> {
        if !coupe_en_deux(plan) {
            return None;
        }
        let mut copie = plan.clone();
        let toujours = |_: &JoinOp, _: &Departs, fondue| Some(fondue);
        let mut change = self.fondre_les_jointures(&mut copie, &Noms::new(), &toujours);
        change |= retirer_les_relectures(&mut copie);
        change.then_some(copie)
    }

    /// `sous_plan`, joué pour chaque ligne d'`entree`, dont les noms désignent `noms` : ses
    /// motifs partent d'où ils lisent le moins.
    pub(super) fn repartir_par_ligne(&self, sous_plan: &Lo, entree: &Lo, noms: &Noms) -> Lo {
        let mut copie = sous_plan.clone();
        if a_reprendre(sous_plan) {
            let autour = Autour {
                entree: Some(entree),
                noms: noms.clone(),
            };
            self.repartir_dans(&mut copie, &autour);
        }
        copie
    }

    /// Ce que lit le motif `plan` depuis le meilleur de ses départs, et ce nœud, si la requête le
    /// désigne. Aucun index n'est demandé.
    fn au_mieux(&self, plan: &Lo, autour: &Autour<'_>) -> Option<(Lecture, Option<String>)> {
        let motif = Motif::lire(plan)?;
        let dehors = Self::dehors(&motif, autour)?;
        let mut situation = self.situer(motif, &dehors, autour);
        self.chercher(&mut situation, &dehors, autour, false);
        let designe = |noeud: &Noeud| !matches!(noeud.acces, Acces::Balayage { .. });
        (situation.noeuds.iter().enumerate())
            .filter(|(rang, noeud)| *rang == 0 || designe(noeud))
            .map(|(_, noeud)| {
                let nom = designe(noeud).then(|| noeud.nom.clone());
                (self.lecture(&situation, &noeud.nom), nom)
            })
            .min_by_key(|(lecture, _)| lecture.attendue)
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
        let entree = motif.entree;
        let mut acces = motif.balayage(noeud, dehors);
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

    pub(super) fn indexee(&self, propriete: &str, batir: bool) -> bool {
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
        let (trouves, combien_de_valeurs) =
            if egalites.iter().any(|(nom, _)| self.indexee(nom, batir)) {
                let egalites: Vec<(&str, Value)> = (egalites.iter())
                    .map(|(nom, valeur)| (&**nom, valeur.clone()))
                    .collect();
                (self.store.find_nodes_by_properties(&egalites), 1)
            } else {
                let (nom, valeurs) = (conjoints.iter())
                    .filter_map(|conjoint| valeurs_enumerees(conjoint, noeud))
                    .find(|(nom, _)| self.indexee(nom, batir))?;
                let combien = valeurs.len().max(1);
                let trouves = (valeurs.into_iter())
                    .flat_map(|valeur| self.store.find_nodes_by_property(nom, valeur))
                    .collect();
                (trouves, combien)
            };
        let trop = super::filter::trop_de_candidats(
            trouves.len() / combien_de_valeurs,
            self.lignes_du_scan(None) as usize,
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
            Acces::Balayage { .. } => Lecture::exacte(lignes.au_plus),
            _ => lignes,
        };
        for (pas, a_rebours) in situation.motif.depuis(depart) {
            let saut = pas.saut;
            let (de, vers, sens) = if a_rebours {
                (&*saut.to_variable, pas.de, sens_inverse(saut.direction))
            } else {
                (pas.de, &*saut.to_variable, saut.direction)
            };
            let degre = self.degre(situation.noeud(de), sens, &saut.edge_types);
            let mut atteintes = lignes.fois(degre);
            if (saut.min_hops, saut.max_hops) != (1, Some(1)) {
                let suivant = self.degre_moyen(None, sens, &saut.edge_types).max(1);
                let suivants = (0..saut.max_hops.unwrap_or(4).min(4)).map(|n| suivant.pow(n));
                atteintes = atteintes.fois(Lecture {
                    attendue: suivants.sum::<u128>().max(1),
                    au_plus: u128::MAX,
                });
            }
            lues = lues.avec(atteintes, u128::saturating_add);
            // Un nœud désigné n'est atteint qu'une fois par ligne, ou peu s'en faut.
            lignes = atteintes.avec(lignes.fois(self.combien(situation.noeud(vers))), u128::min);
        }
        lues
    }

    /// Combien de nœuds donne l'accès à `noeud`.
    fn combien(&self, noeud: &Noeud) -> Lecture {
        let tous = || self.lignes_du_scan(noeud.label.as_deref());
        match &noeud.acces {
            Acces::Balayage { egalite: false } => Lecture::exacte(tous()),
            Acces::Designes(noeuds) => Lecture::exacte(noeuds.len() as u128),
            Acces::ParLigne {
                plusieurs: false, ..
            } => Lecture::exacte(1),
            Acces::Balayage { .. } | Acces::ParLigne { .. } => Lecture {
                attendue: 1,
                au_plus: tous(),
            },
        }
    }

    /// Combien de relations se lisent depuis un de ces nœuds, dans ce sens. Les lire les
    /// parcourt toutes, quel que soit leur type.
    fn degre(&self, noeud: &Noeud, sens: ExpandDirection, types: &[String]) -> Lecture {
        let noeuds = match &noeud.acces {
            Acces::Designes(noeuds) => Some(noeuds),
            Acces::ParLigne { parmi, .. } => parmi.as_ref(),
            Acces::Balayage { .. } => None,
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
            return Lecture {
                attendue: (degres.iter().sum::<u128>()).div_ceil(degres.len().max(1) as u128),
                au_plus: degres.into_iter().max().unwrap_or(0),
            };
        }
        let moyenne = self.degre_moyen(noeud.label.as_deref(), sens, types);
        let porteurs = (noeud.label.as_ref()).map_or(1, |l| self.lignes_du_scan(Some(l)));
        let relations = self.store.edge_count() as u128;
        Lecture {
            attendue: moyenne,
            au_plus: relations.div_ceil(porteurs).max(moyenne).max(DEGRE_ATTENDU),
        }
    }

    /// Les relations de ces types que porte en moyenne un nœud de cette étiquette, si tous leurs
    /// départs l'ont. Un projet qui contient tout en a beaucoup ; un fichier, peu.
    fn degre_moyen(&self, label: Option<&str>, sens: ExpandDirection, types: &[String]) -> u128 {
        let compter = || self.store.edge_counts_by_type();
        let comptes = self.relations_par_type.get_or_init(compter);
        let relations = match comptes {
            None => return DEGRE_ATTENDU,
            Some(comptes) if types.is_empty() => comptes.values().sum::<usize>(),
            Some(comptes) => (types.iter()).filter_map(|t| comptes.get(t)).sum::<usize>(),
        };
        let bouts = if sens == ExpandDirection::Both { 2 } else { 1 };
        (relations as u128 * bouts).div_ceil(self.lignes_du_scan(label))
    }

    /// `motif`, parcouru depuis `depart`. `lies` : ceux de ses nœuds que la ligne porte déjà.
    fn partir_de(
        &self,
        motif: &Motif<'_>,
        depart: &str,
        lies: &[&str],
        dehors: &Noms,
    ) -> Option<Lo> {
        let du_motif = motif.noms();
        // Ce qui ne lit que ce nœud et la ligne le fixe. Ce qui lit le motif s'y pose dès que
        // possible. Le reste, une sous-requête, un tirage au sort ou un calcul qui peut échouer,
        // attend la fin, où tout est lié.
        let (mut fixent, mut dedans, mut a_la_fin) = (Vec::new(), Vec::new(), Vec::new());
        let sur_place = depart == motif.depart;
        let mut label = motif.label.filter(|_| sur_place).cloned();
        // Le scan d'un nœud que la ligne porte déjà ne lit rien, pas même son étiquette.
        let lie = lies.contains(&depart);
        if lie {
            fixent.extend(label.take().map(|label| a_l_etiquette(depart, &label)));
        }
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
            if !lie
                && label.is_none()
                && let Some(lue) = etiquette(conjoint, depart)
            {
                label = Some(lue);
                continue;
            }
            let cle = Self::cle_d_identifiant(conjoint, depart)
                .or_else(|| Self::cle_de_propriete(conjoint, depart));
            let lues = lues(conjoint);
            let de_ce_noeud = |nom: &String| nom == depart || dehors.contains_key(nom);
            let se_deplace = Optimizer::conjoint_deplacable(conjoint);
            let place = if lues.is_empty() || (cle.is_none() && !se_deplace) {
                &mut a_la_fin
            } else if lues.iter().all(de_ce_noeud) {
                &mut fixent
            } else if se_deplace && lues.iter().all(|nom| du_motif.contains(&**nom)) {
                &mut dedans
            } else {
                &mut a_la_fin
            };
            place.push(conjoint.clone());
        }

        let mut nu = Lo::NodeScan(NodeScanOp {
            variable: motif.depart.to_string(),
            label: motif.label.filter(|_| !sur_place).cloned(),
            input: None,
            pushdown_hint: None,
        });
        for Pas { saut, de } in &motif.pas {
            nu = Lo::Expand(ExpandOp {
                from_variable: (*de).to_string(),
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
        let autres = lies.iter().filter(|lie| **lie != depart);
        let liees = std::iter::once(&depart).chain(autres);
        let liees: Vec<String> = liees.map(|nom| (*nom).to_string()).collect();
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
                input: motif.entree.cloned().map(Box::new),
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
        let depart = motif.depart;
        let de_la_ligne = |nom: &&str| colonnes.iter().any(|colonne| colonne == nom);
        let liees: Vec<&str> = motif.noeuds().filter(de_la_ligne).collect();
        // Le départ écrit, s'il est lié ; sinon le dernier nœud lié.
        let mut ancre = *(liees.iter().find(|nom| **nom == depart)).or(liees.last())?;
        let relie = liees.len() > 1;
        let autour = Autour::default();
        let (mut sur_la_ligne, mut seuls) = (Vec::new(), Vec::new());
        for nom in motif.noeuds() {
            let label = motif.etiquette_de(nom);
            // Jouée seule, `droite` demande les index qui lui manquent quand on la planifie.
            let seul = match self.designes(nom, &motif.conjoints, nom != depart) {
                Some(designes) => Acces::Designes(designes),
                None => motif.balayage(nom, &Noms::new()),
            };
            let noeud = |label, acces| Noeud {
                nom: nom.to_string(),
                label,
                acces,
            };
            if liees.contains(&nom) {
                let (parmi, sue) = self.connu(gauche, nom, &autour);
                let plusieurs = false;
                let acces = Acces::ParLigne { plusieurs, parmi };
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
        let mut par_ligne = self.lecture(&situation, ancre);
        for autre in liees {
            let lecture = self.lecture(&situation, autre);
            let mieux = match reglage {
                Reglage::Ecrit => false,
                Reglage::Autre | Reglage::Coupe => true,
                Reglage::Choisir => lecture.vaut_mieux_que(par_ligne, par_ligne.attendue.min(PEU)),
            };
            if autre != ancre && mieux {
                (ancre, par_ligne) = (autre, lecture);
            }
        }
        situation.noeuds = seuls;
        let designes = situation.noeuds.iter().filter_map(|noeud| {
            let designe = matches!(noeud.acces, Acces::Designes(_));
            designe.then(|| self.lecture(&situation, &noeud.nom))
        });
        let designe = designes.min_by_key(|lecture| lecture.attendue);
        // Un départ cherché par une égalité qu'aucun index ne sert encore part ensuite de peu.
        let cherche = matches!(situation.noeuds[0].acces, Acces::Balayage { egalite: true });
        let seul = match designe {
            None if cherche => Some(Lecture::exacte(0)),
            autre => autre,
        };
        Some(Departs {
            ancre: ancre.to_string(),
            relie,
            par_ligne,
            seul,
            ecrit: self.lecture(&situation, depart),
        })
    }
}

impl Situation<'_> {
    fn noeud(&self, nom: &str) -> &Noeud {
        (self.noeuds.iter().find(|noeud| noeud.nom == nom)).unwrap_or(&self.noeuds[0])
    }
}

/// Le plan dont un motif reçoit ses lignes.
fn sous_le_motif(plan: &mut Lo) -> Option<&mut Lo> {
    match plan {
        Lo::Expand(saut) => sous_le_motif(&mut saut.input),
        Lo::Filter(filtre) => sous_le_motif(&mut filtre.input),
        Lo::NodeScan(scan) => scan.input.as_deref_mut(),
        autre => Some(autre),
    }
}

/// `plan` est-il un scan qui relit un nœud du motif posé sous lui ?
fn relit(plan: &Lo) -> bool {
    let Lo::NodeScan(scan) = plan else {
        return false;
    };
    let mut dessous = scan.input.as_deref();
    while let Some(plan) = dessous {
        let (nom, suite) = match plan {
            Lo::Expand(saut) => (Some(&saut.to_variable), Some(&*saut.input)),
            Lo::Filter(filtre) => (None, Some(&*filtre.input)),
            Lo::NodeScan(scan) => (Some(&scan.variable), scan.input.as_deref()),
            _ => (None, None),
        };
        if nom == Some(&scan.variable) {
            return true;
        }
        dessous = suite;
    }
    false
}

/// Retire d'un motif les scans qui relisent un nœud déjà lié : `MATCH (a)-->(b), (a)-->(c)` en
/// porte un. Ils ne lisent rien, mais coupent le motif en deux. Vrai s'il y en avait.
fn retirer_les_relectures(plan: &mut Lo) -> bool {
    if relit(plan)
        && let Lo::NodeScan(scan) = std::mem::replace(plan, Lo::Empty)
        && let Some(entree) = scan.input
    {
        let label = (scan.label).map(|label| a_l_etiquette(&scan.variable, &label));
        *plan = filtrer(label.into_iter().collect(), *entree);
        retirer_les_relectures(plan);
        return true;
    }
    match plan {
        Lo::Expand(saut) => retirer_les_relectures(&mut saut.input),
        Lo::Filter(filtre) => retirer_les_relectures(&mut filtre.input),
        _ => false,
    }
}

/// Le motif `plan` est-il coupé par une jointure interne, ou par une relecture ?
fn coupe_en_deux(plan: &Lo) -> bool {
    relit(plan)
        || match plan {
            Lo::Expand(saut) => coupe_en_deux(&saut.input),
            Lo::Filter(filtre) => coupe_en_deux(&filtre.input),
            Lo::Join(jointure) => jointure.join_type == JoinType::Inner,
            _ => false,
        }
}

/// `plan` porte-t-il un motif qui pourrait partir d'ailleurs, ou un scan de trop ?
fn a_reprendre(plan: &Lo) -> bool {
    fn arrivees<'a>(plan: &'a Lo, noms: &mut Vec<&'a str>) {
        if let Lo::Expand(saut) = plan {
            noms.push(&saut.to_variable);
        }
        for enfant in plan.children() {
            arrivees(enfant, noms);
        }
    }
    fn chercher(plan: &Lo, arrivees: &[&str]) -> bool {
        let fixe = |c: &Ex| {
            arrivees.iter().any(|noeud| {
                super::Planner::cle_d_identifiant(c, noeud).is_some()
                    || super::Planner::cle_de_propriete(c, noeud).is_some()
                    || valeurs_enumerees(c, noeud).is_some()
                    || egaux(c, noeud).is_some()
            })
        };
        matches!(plan, Lo::Filter(filtre) if un_conjoint(&filtre.predicate, &fixe))
            || relit(plan)
            || matches!(plan, Lo::Join(jointure) if jointure.join_type == JoinType::Inner)
            || plan
                .children()
                .into_iter()
                .any(|enfant| chercher(enfant, arrivees))
    }
    let mut noms = Vec::new();
    arrivees(plan, &mut noms);
    chercher(plan, &noms)
}

/// Un des conjoints de `e` est-il tel que le veut `garde` ?
fn un_conjoint(e: &Ex, garde: &dyn Fn(&Ex) -> bool) -> bool {
    match e {
        Ex::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => un_conjoint(left, garde) || un_conjoint(right, garde),
        autre => garde(autre),
    }
}

/// `plan` part-il d'une ligne que la requête englobante lui passe ?
fn recoit_des_lignes(plan: &Lo) -> bool {
    matches!(plan, Lo::ParameterScan(_)) || plan.children().into_iter().any(recoit_des_lignes)
}
