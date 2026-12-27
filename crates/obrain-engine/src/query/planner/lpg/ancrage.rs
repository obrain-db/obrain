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
//! `MATCH (a)-->(b), (c {k: 1})-->(b)` se traduit par une jointure, qui lit chaque côté en entier :
//! les deux n'en font qu'un quand il lit moins ([`super::Planner::fondre_les_jointures`]). Une
//! branche qui en rejoint une autre part de l'un ou l'autre de ses bouts, une fois celle-ci lue
//! ([`Motif::branche_fermee`]). Un nœud relié à tout se traverse en dernier : ce qui est au-delà
//! part du nœud que la requête y désigne, et le rejoint ([`super::Planner::finir_par_le_moyeu`]).
//!
//! Un chemin nommé et une liste de relations se rendent dans l'ordre écrit, d'où que parte le
//! motif : un saut retourné le dit (`ExpandOp::backwards`).
//!
//! `OBRAIN_DEPART=0` garde le départ écrit. Les tests comparent les plans par deux autres valeurs,
//! qui fondent chaque jointure et coupent chaque motif, quoi qu'il en coûte : `1` part toujours
//! d'un autre nœud fixé, `2` du départ écrit.

mod motif;

use std::borrow::Cow;
use std::collections::HashSet;

use obrain_common::types::{NodeId, Value};
use obrain_core::execution::operators::CibleDeSonde;
use obrain_core::graph::Direction;

use super::genres::{Genre, Noms, noms_visibles};
use super::optionnel_correle::{a_le_label, lignes_d_ancrage, meme_noeud, sens_inverse};
use crate::query::Optimizer;
use crate::query::plan::{
    ExpandDirection, ExpandOp, JoinOp, JoinType, LogicalExpression as Ex, LogicalOperator as Lo,
    NodeScanOp, ReturnItem,
};
use crate::query::translators::sous_requetes::variables_importees;
use motif::{
    Motif, Pas, a_reprendre, coupe_en_deux, etiqueter_le_scan, etiquette, filtrer,
    fixe_par_une_valeur, lues, meme_que, poser_sur, recoit_des_lignes, retirer_les_relectures,
    source_de, sous_le_motif, un_conjoint,
};
pub(super) use motif::{
    colonnes_ecrites, etiquette_sure, liste_ecrite, meme_noeud_que, valeurs_enumerees,
};

/// Lire si peu de nœuds et de relations coûte moins qu'une erreur de choix.
const PEU: u128 = 256;

/// Les relations d'un nœud, quand le magasin ne sait pas les compter par type.
const DEGRE_ATTENDU: u128 = 4;

/// Au-delà, on ne lit plus le degré de chaque nœud désigné.
const DEGRES_LUS: usize = 256;

/// Un index qui désigne plus de nœuds ne donne que leur nombre : les lire tous pour choisir
/// coûterait plus que bien des requêtes.
pub(super) const REGARDES: usize = 16;

/// Un nœud qui a plus de relations est un moyeu : on ne le traverse qu'à la fin.
const MOYEU: u128 = 64;

/// Le réglage d'`OBRAIN_DEPART`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reglage {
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

/// Des égalités sur un nœud d'une étiquette, et ce qu'elles désignent.
pub(super) type Designation = (Option<String>, Vec<(String, Value)>, Acces);

/// Ce qui mène à un nœud du motif sans passer par le motif.
#[derive(Clone)]
pub(super) enum Acces {
    /// Rien : il faut lire tous ceux de son étiquette. Peu en restent, si une égalité qu'aucun
    /// index ne sert encore les trie.
    Balayage { egalite: bool },
    /// Un identifiant écrit, ou un index, qui désigne ceux-là.
    Designes(Vec<NodeId>),
    /// Un index, qui en désigne autant : trop pour regarder chacun.
    Nombreux(u128),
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
        let reglage = self.reglage();
        let mut change = reglage != Reglage::Ecrit
            && self.fondre_les_jointures(plan, &autour.noms, &|jointure, departs, fondue| {
                if reglage.force() {
                    return Some(fondue);
                }
                self.fondue_si_elle_lit_moins(jointure, departs, fondue, autour)
            });
        change |= retirer_les_relectures(plan);
        change |= etiqueter_le_scan(plan);
        if let Some(motif) = Motif::lire(plan) {
            let branche = motif.branche_fermee();
            let branche = || Motif::lire_au_plus(plan, branche?);
            let repris =
                (self.repartir(motif, autour)).or_else(|| self.repartir(branche()?, autour));
            if let Some(repris) = repris {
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
        // Un motif optionnel attend son tour : s'il part de la ligne, ce qu'il lirait seul ne
        // compte pas (voir `plan_left_join`).
        if let Lo::LeftJoin(jointure) = plan
            && variables_importees(&jointure.right).is_none()
            && !self.pour_explain.get()
        {
            return self.repartir_dans(&mut jointure.left, autour) || change;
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

    /// Lu une fois par plan.
    fn reglage(&self) -> Reglage {
        *self.depart.get_or_init(Reglage::lire)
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
            let label = motif.etiquette_de(depart);
            let ecrits = || self.designes(depart, label.as_deref(), &motif.conjoints);
            let parmi = parmi.or_else(ecrits);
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
        let reglage = self.reglage();
        if reglage == Reglage::Ecrit {
            return None;
        }
        // Une condition du départ écrit, posée après un saut : le scan ne la lirait pas.
        let mut plus_haut = motif.conjoints[motif.au_depart..].iter();
        let sur_place = !depart_lie && plus_haut.any(|c| Self::le_fixe(c, depart, &dehors));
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
        let force = self.reglage().force();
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
        // Rien d'autre n'est à lire avant : c'est son départ qu'il faudrait quitter, et `choisir`
        // l'a pesé.
        let reste_apres = ordre.len() > rang + apres.len();
        if rang == 0 && !reste_apres && !force {
            return None;
        }

        let partie = |au_dela: bool| -> Vec<Pas<'_>> {
            let y_est = |pas: &&Pas<'_>| {
                let ici = |rang: &usize| std::ptr::eq(ordre[*rang].0, *pas);
                apres.iter().any(ici) == au_dela
            };
            (motif.pas.iter().filter(y_est).map(|pas| Pas { ..*pas })).collect()
        };
        let (en_deca, au_dela_du_moyeu) = (partie(false), partie(true));
        if Motif::nomme(&en_deca) && Motif::nomme(&au_dela_du_moyeu) {
            return None;
        }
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
            pas: en_deca,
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
            pas: au_dela_du_moyeu,
            conjoints: plus_tard,
            au_depart: 0,
        };
        // Il part du nœud qu'il désigne, s'il y lit moins que le moyeu.
        let mut situation = self.situer(reste, &dehors, autour);
        self.chercher(&mut situation, &dehors, autour, true);
        let ligne = Acces::ParLigne {
            plusieurs: false,
            parmi: self.connu(&dessous, moyeu, autour).0,
        };
        let rang = situation
            .noeuds
            .iter()
            .position(|noeud| noeud.nom == moyeu)?;
        situation.noeuds[rang].acces = ligne;
        let lit = |nom: &str| self.lecture(&situation, nom).attendue;
        let designes = situation.noeuds.iter().filter(|noeud| {
            let designe = matches!(noeud.acces, Acces::Designes(_) | Acces::ParLigne { .. });
            designe && noeud.nom != moyeu
        });
        let depuis = (designes.map(|noeud| &*noeud.nom).min_by_key(|nom| lit(nom)))
            .filter(|nom| force || lit(nom) < lit(moyeu));
        if depuis.is_none() && !reste_apres {
            return None;
        }
        self.partir_de(&situation.motif, depuis.unwrap_or(moyeu), &[moyeu], &dehors)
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
        let ancre = Some(&*departs.ancre);
        let correle = (self.reancrer_dans_ce_plan(droite, &noms, &valeurs, ancre)).ok()?;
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
    /// motifs partent d'où ils lisent le moins. Il n'est copié que s'il a un autre départ.
    pub(super) fn repartir_par_ligne<'a>(
        &self,
        sous_plan: Cow<'a, Lo>,
        entree: &Lo,
        noms: &Noms,
    ) -> Cow<'a, Lo> {
        if !a_reprendre(&sous_plan) {
            return sous_plan;
        }
        let autour = Autour {
            entree: Some(entree),
            noms: noms.clone(),
        };
        let mut repris = sous_plan.into_owned();
        self.repartir_dans(&mut repris, &autour);
        Cow::Owned(repris)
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
        let label = motif.etiquette_de(noeud);
        let mut acces = match self.designation(noeud, label.as_deref(), &motif.conjoints, batir) {
            Some(Acces::Designes(noeuds)) => return Acces::Designes(noeuds),
            Some(nombreux) => nombreux,
            None => Acces::Balayage {
                egalite: motif.cherche(noeud, dehors),
            },
        };
        let entree = motif.entree;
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
                CibleDeSonde::Propriete(nom) if !self.indexee(&nom, label.as_deref(), batir) => {}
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

    /// Un index sert-il une valeur écrite de cette propriété ? `batir` : quitte à le demander,
    /// plutôt que de lire tous les nœuds de `label`.
    pub(super) fn indexee(&self, propriete: &str, label: Option<&str>, batir: bool) -> bool {
        self.store.has_property_index(propriete)
            || (batir && self.vaut_son_index(propriete, label, self.lus_pour_une_valeur(label)))
    }

    /// Combien de nœuds de `label` ce plan lira pour trouver ceux qui portent une valeur écrite :
    /// une petite étiquette se filtre une fois, à la planification ; une grande à chaque rejeu.
    pub(super) fn lus_pour_une_valeur(&self, label: Option<&str>) -> u128 {
        let tous = self.lignes_du_scan(label);
        if tous <= u128::from(super::filter::plafond_materialisation()) {
            tous
        } else {
            self.lus_a_chaque_rejeu(label)
        }
    }

    /// Combien de nœuds de `label` ce plan lira, s'il les relit à chaque rejeu.
    pub(super) fn lus_a_chaque_rejeu(&self, label: Option<&str>) -> u128 {
        self.lignes_du_scan(label).saturating_mul(self.rejeux.get())
    }

    /// Faut-il bâtir l'index de `propriete`, sans lequel ce plan lira `lus` nœuds de `label` ?
    pub(super) fn vaut_son_index(&self, propriete: &str, label: Option<&str>, lus: u128) -> bool {
        let lus = u64::try_from(lus).unwrap_or(u64::MAX);
        let mut demandes = self.index_demandes.borrow_mut();
        let cle = (propriete.to_string(), label.map(str::to_string));
        let (dits, reponse) = demandes.entry(cle).or_insert((0, false));
        if lus > *dits {
            *reponse = self.store.peut_indexer_propriete(propriete, lus - *dits);
            *dits = lus;
        }
        *reponse
    }

    /// Ce que désignent des valeurs écrites, par un identifiant ou par un index : ces nœuds, ou
    /// leur nombre s'il y en a trop.
    fn designation(
        &self,
        noeud: &str,
        label: Option<&str>,
        conjoints: &[Ex],
        batir: bool,
    ) -> Option<Acces> {
        for conjoint in conjoints {
            if let Some((_, id)) = Self::extract_id_equality(conjoint, noeud) {
                return Some(Acces::Designes(vec![id]));
            }
            if let Some((_, ids)) = Self::extract_id_in_list(conjoint, noeud) {
                return Some(Acces::Designes(ids));
            }
        }
        let egalites: Vec<(String, Value)> = (conjoints.iter())
            .flat_map(|conjoint| self.extract_equality_conditions(conjoint, noeud))
            .collect();
        if self.une_indexee(&egalites, label, batir) {
            // Chaque clause qui part d'un nœud redemande ce qui le désigne.
            let connue = (self.designations.borrow().iter())
                .find(|(l, e, _)| l.as_deref() == label && *e == egalites)
                .map(|(_, _, acces)| acces.clone());
            if connue.is_some() {
                return connue;
            }
            let acces = self.peser(self.combien_egaux(&egalites, label, batir), label, || {
                let egalites: Vec<(&str, Value)> = (egalites.iter())
                    .map(|(nom, valeur)| (&**nom, valeur.clone()))
                    .collect();
                self.store.find_nodes_by_properties(&egalites)
            });
            let nouvelle = (label.map(str::to_string), egalites, acces.clone());
            self.designations.borrow_mut().push(nouvelle);
            return Some(acces);
        }
        let (propriete, valeurs) = (conjoints.iter())
            .filter_map(|conjoint| valeurs_enumerees(conjoint, noeud))
            .find(|(nom, _)| self.indexee(nom, label, batir))?;
        let combien = self.combien_enumeres(propriete, &valeurs);
        Some(self.peser(combien, label, || {
            (valeurs.into_iter())
                .flat_map(|valeur| self.store.find_nodes_by_property(propriete, valeur))
                .collect()
        }))
    }

    /// Les nœuds que rend `lire`, s'il y en a peu à porter `label`. `combien` : leur nombre, si
    /// l'index le sait sans les lire.
    fn peser(
        &self,
        combien: Option<u128>,
        label: Option<&str>,
        lire: impl FnOnce() -> Vec<NodeId>,
    ) -> Acces {
        let nombreux = |combien: u128| {
            let tous = label.map_or(combien, |label| self.lignes_du_scan(Some(label)));
            Acces::Nombreux(combien.min(tous))
        };
        if let Some(combien) = combien.filter(|n| *n > REGARDES as u128) {
            return nombreux(combien);
        }
        let mut noeuds = lire();
        if let Some(label) = label {
            noeuds.retain(|n| self.store.node_has_label(*n, label).unwrap_or(false));
        }
        if noeuds.len() > REGARDES {
            return nombreux(noeuds.len() as u128);
        }
        Acces::Designes(noeuds)
    }

    /// Ces nœuds, si l'on peut regarder chacun.
    fn designes(&self, noeud: &str, label: Option<&str>, conjoints: &[Ex]) -> Option<Vec<NodeId>> {
        match self.designation(noeud, label, conjoints, false) {
            Some(Acces::Designes(noeuds)) => Some(noeuds),
            _ => None,
        }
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
                let en_parle = |c: &Ex| etiquette(c, nom).is_some() || fixe_par_une_valeur(c, nom);
                if !un_conjoint(&filtre.predicate, &en_parle) {
                    return self.connu(&filtre.input, nom, autour);
                }
                let mut conjoints = Vec::new();
                Self::decouper_conjoints(&filtre.predicate, &mut conjoints);
                let label = conjoints.iter().find_map(|c| etiquette(c, nom));
                let designes = self.designes(nom, label.as_deref(), &conjoints);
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
            Lo::Project(projet) => match source_de(projet, nom) {
                Some(source) => self.connu(&projet.input, source, autour),
                None => (None, None),
            },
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
            let mut degre = self.degre(situation.noeud(de), sens, &saut.edge_types);
            // Rejoindre un nœud de la ligne se lit depuis celui des deux bouts qui en a le moins.
            let arrivee = situation.noeud(vers);
            let liee = matches!(
                arrivee.acces,
                Acces::ParLigne {
                    plusieurs: false,
                    ..
                }
            );
            if liee && saut.une_seule_relation() {
                let a_rebours = self.degre(arrivee, sens_inverse(sens), &saut.edge_types);
                degre = degre.avec(a_rebours, u128::min);
            }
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
            Acces::Nombreux(combien) => Lecture::exacte(*combien),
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
            Acces::Balayage { .. } | Acces::Nombreux(_) => None,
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
        let relations = self.store.edge_count_hint(None).unwrap_or(0) as u128;
        Lecture {
            attendue: moyenne,
            au_plus: relations.div_ceil(porteurs).max(moyenne).max(DEGRE_ATTENDU),
        }
    }

    /// Les relations de ces types que porte en moyenne un nœud de cette étiquette. Un projet qui
    /// contient tout en a beaucoup ; un fichier, peu. Le magasin en tient le compte ; sinon elles
    /// se comptent s'ils sont peu, ou l'on fait comme si tous leurs bouts avaient l'étiquette.
    pub(super) fn degre_moyen(
        &self,
        label: Option<&str>,
        sens: ExpandDirection,
        types: &[String],
    ) -> u128 {
        if let Some(label) = label {
            let porteurs = self.lignes_du_scan(Some(label));
            if let Some(relations) = self.relations_au_bout(label, sens, types) {
                // Au moins une : l'histogramme ignore ce qu'un autre processus vient d'écrire.
                return relations.div_ceil(porteurs).max(1);
            }
            if porteurs <= PEU
                && let Some(compte) = self.degre_compte(label, sens, types)
            {
                return compte;
            }
        }
        let relations = if types.is_empty() {
            self.store.edge_count_hint(None)
        } else {
            (types.iter())
                .map(|t| self.store.edge_count_hint(Some(t)))
                .sum()
        };
        let bouts = if sens == ExpandDirection::Both { 2 } else { 1 };
        relations.map_or(DEGRE_ATTENDU, |relations: usize| {
            (relations as u128 * bouts).div_ceil(self.lignes_du_scan(label))
        })
    }

    /// Les relations de ces types qui, dans ce sens, partent des nœuds de cette étiquette.
    fn relations_au_bout(
        &self,
        label: &str,
        sens: ExpandDirection,
        types: &[String],
    ) -> Option<u128> {
        let sens = match sens {
            ExpandDirection::Outgoing => Direction::Outgoing,
            ExpandDirection::Incoming => Direction::Incoming,
            ExpandDirection::Both => Direction::Both,
        };
        if types.is_empty() {
            return None;
        }
        (types.iter())
            .map(|t| self.store.labelled_edge_count_hint(t, label, sens))
            .sum::<Option<usize>>()
            .map(|relations| relations as u128)
    }

    /// Le degré moyen des quelques nœuds de cette étiquette, lu dans la colonne des degrés.
    fn degre_compte(&self, label: &str, sens: ExpandDirection, types: &[String]) -> Option<u128> {
        let store = &self.store;
        let connus = store.all_edge_types();
        let types: Vec<&String> = (connus.iter())
            .filter(|connu| types.iter().any(|t| t.eq_ignore_ascii_case(connu)))
            .collect();
        if types.is_empty()
            || !store.supports_typed_degree()
            || !types.iter().all(|t| store.typed_degree_reliable(t))
        {
            return None;
        }
        let noeuds = store.nodes_by_label(label);
        let degre = |noeud: &NodeId| -> usize {
            let sortant = |t: &&String| store.out_degree_by_type(*noeud, Some(t));
            let entrant = |t: &&String| store.in_degree_by_type(*noeud, Some(t));
            let (sortants, entrants) = match sens {
                ExpandDirection::Outgoing => (true, false),
                ExpandDirection::Incoming => (false, true),
                ExpandDirection::Both => (true, true),
            };
            let lus = |oui: bool, un: &dyn Fn(&&String) -> usize| -> usize {
                if oui { types.iter().map(un).sum() } else { 0 }
            };
            lus(sortants, &sortant) + lus(entrants, &entrant)
        };
        let total: usize = noeuds.iter().map(degre).sum();
        Some((total as u128).div_ceil((noeuds.len() as u128).max(1)))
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
            fixent.extend(label.take().map(|label| a_le_label(depart, &label)));
        }
        for conjoint in &motif.conjoints {
            if let Some(autre) = meme_que(conjoint, depart, dehors) {
                fixent.push(meme_noeud(depart, autre));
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
                repeated: saut.repeated,
                input: Box::new(nu),
                path_alias: saut.path_alias.clone(),
                path_mode: saut.path_mode,
                backwards: saut.backwards,
            });
        }
        for conjoint in dedans {
            nu = filtrer(vec![conjoint], nu);
        }
        let autres = lies.iter().filter(|lie| **lie != depart);
        let liees = std::iter::once(&depart).chain(autres);
        let liees: Vec<String> = liees.map(|nom| (*nom).to_string()).collect();
        // Refuse un chemin nommé, une liste de relations, un nœud répété.
        let repris =
            (self.reancrer_dans_ce_plan(&nu, &liees, &HashSet::new(), Some(depart))).ok()?;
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

    /// `droite`, à joindre aux lignes de `gauche` : son départ, s'il n'a pas d'étiquette et que
    /// la ligne le porte, prend celle qu'elle lui connaît. `None` : rien à restreindre.
    ///
    /// `(c:ChatSession) WHERE NOT EXISTS { (c)-[:SPAWNED_BY]->() }` lisait tous les nœuds du
    /// graphe pour écarter quelques sessions.
    pub(super) fn restreindre_a_la_ligne(droite: &Lo, gauche: &Lo) -> Option<Lo> {
        let label = Self::etiquette_apportee(droite, gauche)?;
        let depart = Lo::NodeScan(NodeScanOp {
            variable: Motif::lire(droite)?.depart.to_string(),
            label: Some(label),
            input: None,
            pushdown_hint: None,
        });
        Some(poser_sur(droite.clone(), depart))
    }

    /// L'étiquette que `gauche` connaît au départ de `droite`, qui n'en écrit pas.
    pub(super) fn etiquette_apportee(droite: &Lo, gauche: &Lo) -> Option<String> {
        let motif = Motif::lire(droite)?;
        let nu = motif.label.is_none() && motif.entree.is_none() && !motif.borne;
        (nu && !motif.sans_scan).then(|| etiquette_sure(gauche, motif.depart))?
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
        let reglage = self.reglage();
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
            let seul = self
                .designation(nom, label.as_deref(), &motif.conjoints, nom != depart)
                .unwrap_or_else(|| Acces::Balayage {
                    egalite: motif.cherche(nom, &Noms::new()),
                });
            let noeud = |label, acces| Noeud {
                nom: nom.to_string(),
                label,
                acces,
            };
            if liees.contains(&nom) {
                let (parmi, sue) = self.connu(gauche, nom, &autour);
                let plusieurs = false;
                let acces = Acces::ParLigne { plusieurs, parmi };
                // Joué seul, il se restreint aux nœuds que la ligne peut porter.
                let label = label.or(sue);
                sur_la_ligne.push(noeud(label.clone(), acces));
                seuls.push(noeud(label, seul));
            } else {
                sur_la_ligne.push(noeud(label.clone(), seul.clone()));
                seuls.push(noeud(label, seul));
            }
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
            let designe = matches!(noeud.acces, Acces::Designes(_) | Acces::Nombreux(_));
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use obrain_core::graph::GraphStoreMut;
    use obrain_substrate::SubstrateStore;

    use super::super::Planner;
    use super::*;
    use crate::query::plan::BinaryOp;

    fn compare(propriete: &str, op: BinaryOp, valeur: Value) -> Ex {
        Ex::Binary {
            left: Box::new(Ex::Property {
                variable: "n".into(),
                property: propriete.into(),
            }),
            op,
            right: Box::new(Ex::Literal(valeur)),
        }
    }

    /// Un projet de quarante nœuds, dont trois compétences. `etat` n'a pas d'index.
    fn projet() -> Planner {
        let store = SubstrateStore::open_tempfile().unwrap();
        for propriete in ["projet", "id"] {
            store.create_property_index(propriete);
        }
        for i in 0..40 {
            let noeud = store.create_node(&[if i < 3 { "Skill" } else { "File" }]);
            for (nom, valeur) in [("projet", 1), ("id", i), ("etat", i % 2)] {
                store.set_node_property(noeud, nom, Value::Int64(valeur));
            }
        }
        Planner::new(Arc::new(store))
    }

    /// Un index qui désigne peu de nœuds les donne ; s'il en désigne beaucoup, leur nombre
    /// suffit, borné par celui de l'étiquette.
    #[test]
    fn un_index_donne_ses_noeuds_ou_leur_nombre() {
        let planner = projet();
        let egale = |nom: &str, valeur| compare(nom, BinaryOp::Eq, Value::Int64(valeur));
        let parmi = |nom: &str, valeurs: std::ops::Range<i64>| {
            let valeurs: Vec<Value> = valeurs.map(Value::Int64).collect();
            compare(nom, BinaryOp::In, Value::List(valeurs.into()))
        };
        // `Ok` : ces nœuds ; `Err` : leur nombre.
        let designe = |label: Option<&str>, conjoints: &[Ex]| {
            let acces = planner.designation("n", label, conjoints, false)?;
            Some(match acces {
                Acces::Designes(noeuds) => Ok(noeuds.len()),
                Acces::Nombreux(combien) => Err(combien),
                _ => panic!("ni l'un ni l'autre"),
            })
        };
        // Deux fois : la seconde relit ce que ce plan a déjà demandé.
        for _ in 0..2 {
            assert_eq!(designe(None, &[egale("projet", 1)]), Some(Err(40)));
            assert_eq!(designe(Some("Skill"), &[egale("projet", 1)]), Some(Err(3)));
            assert_eq!(designe(Some("File"), &[egale("id", 7)]), Some(Ok(1)));
            assert_eq!(designe(Some("Skill"), &[egale("id", 7)]), Some(Ok(0)));
        }
        let deux = [egale("projet", 1), egale("id", 7)];
        assert_eq!(designe(None, &deux), Some(Ok(1)));
        assert_eq!(designe(None, &[parmi("id", 0..16)]), Some(Ok(16)));
        assert_eq!(designe(None, &[parmi("id", 0..17)]), Some(Err(17)));
        assert_eq!(designe(Some("Skill"), &[parmi("id", 0..17)]), Some(Err(3)));
        assert_eq!(designe(None, &[egale("etat", 1)]), None);
        assert_eq!(designe(None, &[parmi("etat", 0..2)]), None);
    }

    /// Le degré moyen est celui de l'étiquette, pas celui du type : un trait n'est contenu que par
    /// un fichier, même quand presque tout ce qui est contenu n'est pas un trait.
    #[test]
    fn le_degre_moyen_est_celui_de_l_etiquette() {
        let store = SubstrateStore::open_tempfile().unwrap();
        for f in 0..300 {
            let fichier = store.create_node(&["File"]);
            for k in 0..10 {
                let contenu = store.create_node(&[if k + f == 0 { "Trait" } else { "Function" }]);
                store.create_edge(fichier, contenu, "CONTAINS");
            }
        }
        let planner = Planner::new(Arc::new(store));
        let degre = |label: &str, sens, types: &[&str]| {
            let types: Vec<String> = types.iter().map(ToString::to_string).collect();
            planner.degre_moyen(Some(label), sens, &types)
        };
        let (sort, entre) = (ExpandDirection::Outgoing, ExpandDirection::Incoming);
        assert_eq!(degre("Trait", entre, &["CONTAINS"]), 1);
        assert_eq!(degre("Function", entre, &["CONTAINS"]), 1);
        assert_eq!(degre("File", sort, &["CONTAINS"]), 10);
        assert_eq!(degre("File", ExpandDirection::Both, &["CONTAINS"]), 10);
        // Au moins une, même si aucune n'est connue.
        assert_eq!(degre("Function", sort, &["CONTAINS", "ABSENT"]), 1);
    }

    /// Une étiquette se lit à la place d'un index qui désigne plus de nœuds qu'elle n'en porte.
    #[test]
    fn l_etiquette_se_lit_si_elle_porte_moins_que_l_index_ne_designe() {
        let planner = projet();
        let lit_moins = |egalites: &[(&str, i64)], label| {
            let egalites: Vec<(String, Value)> = (egalites.iter())
                .map(|(nom, valeur)| ((*nom).to_string(), Value::Int64(*valeur)))
                .collect();
            planner.l_etiquette_lit_moins(&egalites, label)
        };
        assert!(lit_moins(&[("projet", 1)], Some("Skill")));
        assert!(lit_moins(&[("projet", 1)], Some("Absente")));
        assert!(!lit_moins(&[("projet", 1)], None));
        // La plus sélective des égalités compte.
        assert!(!lit_moins(&[("projet", 1), ("id", 7)], Some("Skill")));
    }

    /// Un plan demande une fois l'index qui manque ; le deuxième, sur une petite base, l'a.
    #[test]
    fn un_index_se_batit_a_la_deuxieme_demande_d_une_petite_base() {
        let store = projet().store;
        let egalites = [("projet", 1), ("etat", 1)]
            .map(|(nom, valeur)| (nom.to_string(), Value::Int64(valeur)));
        let lit_l_etiquette = || {
            let planner = Planner::new(Arc::clone(&store));
            let une_fois = planner.l_etiquette_lit_moins(&egalites, Some("Skill"));
            assert_eq!(
                planner.l_etiquette_lit_moins(&egalites, Some("Skill")),
                une_fois
            );
            une_fois
        };
        assert!(lit_l_etiquette());
        // Il faut l'interroger pour qu'il se bâtisse : on ne choisit pas l'étiquette.
        assert!(!lit_l_etiquette());
        let etat = [("etat", Value::Int64(1))];
        assert_eq!(store.find_nodes_by_properties(&etat).len(), 20);
        // Il répond : l'étiquette lit de nouveau moins.
        assert!(lit_l_etiquette());
    }
}
