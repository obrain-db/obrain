//! Un motif tel que le plan le porte : des sauts et des filtres empilés sur un scan, et ce que ses
//! conditions disent de chacun de ses nœuds.

use std::collections::HashSet;

use obrain_common::types::Value;

use crate::query::plan::{
    BinaryOp, ExpandOp, FilterOp, JoinType, LogicalExpression as Ex, LogicalOperator as Lo,
    NodeScanOp, ProjectOp,
};
use crate::query::planner::common::expression_to_string;
use crate::query::planner::lpg::Planner;
use crate::query::planner::lpg::genres::{Genre, Noms};
use crate::query::planner::lpg::optionnel_correle::{a_le_label, donne};

/// Un saut du motif, et celui de ses nœuds dont il part.
pub(super) struct Pas<'a> {
    pub(super) saut: &'a ExpandOp,
    pub(super) de: &'a str,
}

/// Des sauts et des filtres empilés sur un scan, ou sur un plan qui donne leur départ.
pub(super) struct Motif<'a> {
    /// Le départ écrit.
    pub(super) depart: &'a str,
    pub(super) label: Option<&'a String>,
    /// Un `LIMIT` borne déjà le scan.
    pub(super) borne: bool,
    /// Le départ vient d'un plan qui n'est pas un scan.
    pub(super) sans_scan: bool,
    /// Le plan dont le motif reçoit les lignes.
    pub(super) entree: Option<&'a Lo>,
    /// Dans l'ordre où le plan les fait.
    pub(super) pas: Vec<Pas<'a>>,
    pub(super) conjoints: Vec<Ex>,
    /// Combien des premiers se lisent sous le premier saut.
    pub(super) au_depart: usize,
}

impl<'a> Motif<'a> {
    /// `None` : le plan n'est pas un tel motif, ou un nœud y revient.
    pub(super) fn lire(plan: &'a Lo) -> Option<Self> {
        Self::lire_au_plus(plan, usize::MAX)
    }

    /// Le motif que font les derniers sauts de `plan`, `combien` au plus, posé sur ce qui les
    /// précède.
    pub(super) fn lire_au_plus(plan: &'a Lo, combien: usize) -> Option<Self> {
        let (mut sauts, mut filtres) = (Vec::<&ExpandOp>::new(), Vec::new());
        let mut dessous = plan;
        let mut sur_les_sauts = 0;
        let (depart, scan, entree) = loop {
            match dessous {
                avant if sauts.len() == combien => {
                    break (&*sauts.last()?.from_variable, None, Some(avant));
                }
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
            Planner::decouper_conjoints(filtre, &mut conjoints);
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

    /// Ces sauts portent-ils un segment de chemin nommé ? Un chemin se prolonge par l'un de ses
    /// bouts : ses segments se suivent, et rien ne les sépare.
    pub(super) fn nomme(pas: &[Pas<'_>]) -> bool {
        pas.iter().any(|pas| pas.saut.path_alias.is_some())
    }

    /// Combien des derniers sauts forment une branche, qui part d'un nœud du reste et en rejoint un
    /// autre : `MATCH (p)-->(t)-->(d) MATCH (p)-->(q)-->(d)`. Au moins deux.
    pub(super) fn branche_fermee(&self) -> Option<usize> {
        (2..self.pas.len()).rev().find(|combien| {
            let (reste, branche) = self.pas.split_at(self.pas.len() - combien);
            if Self::nomme(reste) && Self::nomme(branche) {
                return false;
            }
            let arrive = |pas: &[Pas<'_>], nom: &str| pas.iter().any(|p| p.saut.to_variable == nom);
            let du_reste = |nom: &str| nom == self.depart || arrive(reste, nom);
            let depart = branche[0].de;
            let d_un_tenant = (branche.iter()).all(|p| p.de == depart || arrive(branche, p.de));
            let rejoint = |pas: &Pas<'_>| {
                let autre = |c| egaux(c, &pas.saut.to_variable);
                let ailleurs = |nom: &str| nom != depart && du_reste(nom);
                self.conjoints.iter().filter_map(autre).any(ailleurs)
            };
            d_un_tenant && branche.iter().any(rejoint)
        })
    }

    /// Le départ écrit, puis les nœuds que les sauts atteignent.
    pub(super) fn noeuds(&self) -> impl Iterator<Item = &'a str> {
        let atteints = self.pas.iter().map(|pas| &*pas.saut.to_variable);
        std::iter::once(self.depart).chain(atteints)
    }

    /// Les noms que le motif donne, nœuds et relations.
    pub(super) fn noms(&self) -> HashSet<&'a str> {
        let relations = (self.pas.iter()).filter_map(|pas| pas.saut.edge_variable.as_deref());
        self.noeuds().chain(relations).collect()
    }

    pub(super) fn etiquette_de(&self, noeud: &str) -> Option<String> {
        let ecrite = (self.depart == noeud).then_some(self.label).flatten();
        ecrite
            .cloned()
            .or_else(|| self.conjoints.iter().find_map(|c| etiquette(c, noeud)))
    }

    /// Une condition égale-t-elle une propriété de `noeud` à une valeur que l'on connaît ?
    pub(super) fn cherche(&self, noeud: &str, dehors: &Noms) -> bool {
        self.conjoints.iter().any(|conjoint| {
            let connue = |valeur: &Ex| lues(valeur).iter().all(|nom| dehors.contains_key(nom));
            Planner::cle_de_propriete(conjoint, noeud).is_some_and(|(_, v)| connue(v))
                || valeurs_enumerees(conjoint, noeud).is_some()
        })
    }

    /// Les sauts dans l'ordre où on les fait depuis `depart`. `true` : à rebours.
    pub(super) fn depuis(&self, depart: &str) -> Vec<(&Pas<'a>, bool)> {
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

/// `hasLabel(noeud, 'L')` : l'étiquette que ce conjoint demande.
pub(super) fn etiquette(conjoint: &Ex, noeud: &str) -> Option<String> {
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
pub(in crate::query::planner::lpg) fn liste_ecrite(liste: &Ex) -> Option<Vec<&Value>> {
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
pub(in crate::query::planner::lpg) fn valeurs_enumerees<'a>(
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

/// Ce conjoint cherche-t-il `noeud` par son identifiant, ou par la valeur d'une propriété ?
pub(super) fn fixe_par_une_valeur(conjoint: &Ex, noeud: &str) -> bool {
    Planner::cle_d_identifiant(conjoint, noeud).is_some()
        || Planner::cle_de_propriete(conjoint, noeud).is_some()
        || valeurs_enumerees(conjoint, noeud).is_some()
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

/// `noeud = v`, ou `id(noeud) = id(v)` : `v`.
pub(in crate::query::planner::lpg) fn meme_noeud_que<'a>(
    conjoint: &'a Ex,
    noeud: &str,
) -> Option<&'a str> {
    let par_l_identifiant = || match Planner::cle_d_identifiant(conjoint, noeud)?.1 {
        Ex::Id(autre) => Some(&**autre),
        Ex::FunctionCall { name, args, .. } if name.eq_ignore_ascii_case("id") => {
            match args.as_slice() {
                [Ex::Variable(autre)] => Some(&**autre),
                _ => None,
            }
        }
        _ => None,
    };
    egaux(conjoint, noeud).or_else(par_l_identifiant)
}

/// `noeud = v`, où `v` est un nœud de la ligne : `v`.
pub(super) fn meme_que<'a>(conjoint: &'a Ex, noeud: &str, dehors: &Noms) -> Option<&'a str> {
    egaux(conjoint, noeud).filter(|autre| matches!(dehors.get(*autre), Some(Genre::Noeud)))
}

pub(super) fn lues(e: &Ex) -> HashSet<String> {
    let mut noms = HashSet::new();
    Planner::collect_expression_variables(e, &mut noms);
    noms
}

pub(super) fn filtrer(conjoints: Vec<Ex>, input: Lo) -> Lo {
    match Planner::recoler_conjoints(conjoints) {
        None => input,
        Some(predicate) => Lo::Filter(FilterOp {
            predicate,
            input: Box::new(input),
            pushdown_hint: None,
        }),
    }
}

/// `plan`, une pile de sauts et de filtres, posé sur `feuille` au lieu de la sienne.
pub(super) fn poser_sur(plan: Lo, feuille: Lo) -> Lo {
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
pub(in crate::query::planner::lpg) fn colonnes_ecrites(plan: &Lo) -> Option<Vec<String>> {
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

/// L'étiquette de `nom` dans chaque ligne de `plan` où il désigne un nœud, si la requête la dit.
///
/// Une écriture peut la retirer, et les branches d'une union n'ont pas la même : on n'en dit rien.
pub(in crate::query::planner::lpg) fn etiquette_sure(plan: &Lo, nom: &str) -> Option<String> {
    ce_que_donne(plan, nom).etiquette()
}

/// Ce qu'un plan dit d'un nom.
enum Donne {
    /// Il ne le donne pas.
    Rien,
    /// Il le donne, et ne dit pas son étiquette.
    Nu,
    Etiquete(String),
}

impl Donne {
    fn etiquette(self) -> Option<String> {
        match self {
            Self::Etiquete(etiquette) => Some(etiquette),
            Self::Rien | Self::Nu => None,
        }
    }

    /// `autre`, si celui-ci ne donne pas le nom.
    fn ou(self, autre: impl FnOnce() -> Self) -> Self {
        match self {
            Self::Rien => autre(),
            donne => donne,
        }
    }
}

/// Que dit `plan` de `nom` ? S'il le donne et son étiquette se lisent du même parcours. Chercher
/// d'abord si la gauche d'un optionnel donne `nom`, puis redescendre y lire son étiquette,
/// relisait à chaque niveau tout ce qui le précède (obrain#635).
fn ce_que_donne(plan: &Lo, nom: &str) -> Donne {
    let dessous = |plan: &Lo| ce_que_donne(plan, nom);
    let si = |donne: bool| if donne { Donne::Nu } else { Donne::Rien };
    let releve = || si(donne(plan, nom));
    match plan {
        Lo::NodeScan(scan) => {
            if let (true, Some(etiquette)) = (scan.variable == nom, &scan.label) {
                return Donne::Etiquete(etiquette.clone());
            }
            let entree = scan.input.as_deref().map_or(Donne::Rien, dessous);
            entree.ou(|| si(scan.variable == nom))
        }
        Lo::Filter(filtre) => {
            let mut conjoints = Vec::new();
            Planner::decouper_conjoints(&filtre.predicate, &mut conjoints);
            match conjoints.iter().find_map(|c| etiquette(c, nom)) {
                Some(ici) => Donne::Etiquete(ici),
                None => dessous(&filtre.input),
            }
        }
        Lo::Expand(saut) => dessous(&saut.input).ou(|| {
            let lies = [&saut.edge_variable, &saut.path_alias];
            si(saut.to_variable == nom || lies.iter().any(|lie| lie.as_deref() == Some(nom)))
        }),
        Lo::Sort(tri) => dessous(&tri.input),
        Lo::Limit(limite) => dessous(&limite.input),
        Lo::Skip(saut) => dessous(&saut.input),
        Lo::Distinct(distinct) => dessous(&distinct.input),
        Lo::Unwind(u) if u.variable != nom => dessous(&u.input).ou(releve),
        Lo::Aggregate(a) => {
            let cle = |e: &Ex| matches!(e, Ex::Variable(v) if v == nom);
            if a.group_by.iter().any(cle) {
                dessous(&a.input)
            } else {
                releve()
            }
        }
        Lo::Project(projet) => match source_de(projet, nom) {
            Some(source) => ce_que_donne(&projet.input, source).ou(releve),
            None => releve(),
        },
        // Un nœud de gauche reste, que l'optionnel lui trouve ou non son étiquette. Un nœud que
        // seul l'optionnel apporte est NULL s'il ne trouve rien, et NULL ne se joint à rien.
        Lo::LeftJoin(j) => dessous(&j.left).ou(|| dessous(&j.right)),
        Lo::Join(j) if j.join_type == JoinType::Inner => match dessous(&j.left) {
            Donne::Nu => match dessous(&j.right) {
                Donne::Rien => Donne::Nu,
                droite => droite,
            },
            gauche => gauche.ou(|| dessous(&j.right)),
        },
        _ => releve(),
    }
}

/// Le nom que `projet` rend sous celui-ci, s'il n'en change pas la valeur.
pub(super) fn source_de<'a>(projet: &'a ProjectOp, nom: &'a str) -> Option<&'a str> {
    let ecrite = projet.projections.iter().find_map(|colonne| {
        let Ex::Variable(source) = &colonne.expression else {
            return None;
        };
        (colonne.alias.as_ref().unwrap_or(source) == nom).then_some(&**source)
    });
    ecrite.or(projet.pass_through_input.then_some(nom))
}

/// Le plan dont un motif reçoit ses lignes.
pub(super) fn sous_le_motif(plan: &mut Lo) -> Option<&mut Lo> {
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
pub(super) fn retirer_les_relectures(plan: &mut Lo) -> bool {
    if relit(plan)
        && let Lo::NodeScan(scan) = std::mem::replace(plan, Lo::Empty)
        && let Some(entree) = scan.input
    {
        let label = (scan.label).map(|label| a_le_label(&scan.variable, &label));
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

/// Donne au scan d'un motif l'étiquette que ses conditions demandent : `(c) WHERE c:Chat` lisait
/// tous les nœuds du graphe, et `(c:Chat)` ceux de l'étiquette. Vrai s'il n'en avait pas.
pub(super) fn etiqueter_le_scan(plan: &mut Lo) -> bool {
    fn descendre(plan: &mut Lo, conjoints: &mut Vec<Ex>) -> bool {
        match plan {
            Lo::Expand(saut) => descendre(&mut saut.input, conjoints),
            Lo::Filter(filtre) => {
                Planner::decouper_conjoints(&filtre.predicate, conjoints);
                descendre(&mut filtre.input, conjoints)
            }
            Lo::NodeScan(scan) if sans_etiquette(scan) => {
                scan.label = conjoints.iter().find_map(|c| etiquette(c, &scan.variable));
                scan.label.is_some()
            }
            _ => false,
        }
    }
    descendre(plan, &mut Vec::new())
}

/// Un scan qui lit tous les nœuds, sans que rien ne borne ce qu'il en rend.
fn sans_etiquette(scan: &NodeScanOp) -> bool {
    scan.label.is_none() && scan.pushdown_hint.is_none()
}

/// Le motif `plan` est-il coupé par une jointure interne, ou par une relecture ?
pub(super) fn coupe_en_deux(plan: &Lo) -> bool {
    relit(plan)
        || match plan {
            Lo::Expand(saut) => coupe_en_deux(&saut.input),
            Lo::Filter(filtre) => coupe_en_deux(&filtre.input),
            Lo::Join(jointure) => jointure.join_type == JoinType::Inner,
            _ => false,
        }
}

/// `plan` porte-t-il un motif qui pourrait partir d'ailleurs, un scan de trop, ou un scan sans
/// l'étiquette qu'une condition demande ?
pub(super) fn a_reprendre(plan: &Lo) -> bool {
    /// Les nœuds que des sauts atteignent, et ceux d'un scan sans étiquette.
    #[derive(Default)]
    struct Noeuds<'a> {
        arrivees: Vec<&'a str>,
        nus: Vec<&'a str>,
    }
    fn nommer<'a>(plan: &'a Lo, noeuds: &mut Noeuds<'a>) {
        match plan {
            Lo::Expand(saut) => noeuds.arrivees.push(&saut.to_variable),
            Lo::NodeScan(scan) if sans_etiquette(scan) => noeuds.nus.push(&scan.variable),
            _ => {}
        }
        for enfant in plan.children() {
            nommer(enfant, noeuds);
        }
    }
    fn chercher(plan: &Lo, noeuds: &Noeuds<'_>) -> bool {
        let dit = |c: &Ex| {
            // `r1 <> r2` ne fixe aucun nœud. Un motif de cent sauts en a cinq mille, à lire pour
            // chacun de ses nœuds (obrain#635).
            if matches!(
                c,
                Ex::Binary {
                    op: BinaryOp::Ne,
                    ..
                }
            ) {
                return false;
            }
            let par = |noeud: &&str| fixe_par_une_valeur(c, noeud) || egaux(c, noeud).is_some();
            let etiquete = |noeud: &&str| etiquette(c, noeud).is_some();
            noeuds.arrivees.iter().any(par) || noeuds.nus.iter().any(etiquete)
        };
        matches!(plan, Lo::Filter(filtre) if un_conjoint(&filtre.predicate, &dit))
            || relit(plan)
            || matches!(plan, Lo::Join(jointure) if jointure.join_type == JoinType::Inner)
            || plan
                .children()
                .into_iter()
                .any(|enfant| chercher(enfant, noeuds))
    }
    let mut noeuds = Noeuds::default();
    nommer(plan, &mut noeuds);
    chercher(plan, &noeuds)
}

/// Un des conjoints de `e` est-il tel que le veut `garde` ?
pub(super) fn un_conjoint(e: &Ex, garde: &dyn Fn(&Ex) -> bool) -> bool {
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
pub(super) fn recoit_des_lignes(plan: &Lo) -> bool {
    matches!(plan, Lo::ParameterScan(_)) || plan.children().into_iter().any(recoit_des_lignes)
}
