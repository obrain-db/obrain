//! ── CE QU'UNE TRANSACTION OUVERTE A CHANGÉ, POUR LES AUTRES (obrain#532) ─────
//!
//! Une transaction écrit EN PLACE : propriétés, étiquettes, relations et
//! suppressions sont dans les zones dès l'instruction, et un `ROLLBACK` les défait.
//! Sans ce registre, toute autre session les lisait aussitôt.
//!
//! Il garde, par entité touchée, l'état d'AVANT de chaque transaction qui l'a
//! touchée. `vue_validee` s'en sert pour rendre à une session ce que les autres ont
//! validé, plus ses propres écritures.
//!
//! ## L'ordre qui le rend exact
//!
//! L'écrivain inscrit l'état d'avant, sous le verrou d'écriture, AVANT d'écrire dans
//! les zones. Un lecteur lit les zones PUIS regarde si une autre transaction a
//! inscrit quelque chose : s'il a pu voir une écriture, il voit son inscription.
//!
//! ## Ne payer que ce qui est touché
//!
//! Une lecture ne se corrige que si une autre transaction a touché au DOMAINE
//! qu'elle lit : un `SET` en attente ne change ni un compte ni un parcours. Et une
//! recherche ne rejuge que les nœuds dont l'état d'avant peut répondre ([`Index`]) :
//! une clé reste une lecture ponctuelle à côté d'un import de 100 000 nœuds.
//!
//! ## Les transactions des autres processus
//!
//! Elles arrivent par le WAL ([`crate::suivi_pairs`], obrain#648) et s'inscrivent ici
//! comme les nôtres. Une différence : rien ne retient un pair pendant qu'on lit. Une
//! lecture corrigée se refait si l'un d'eux a déclaré quelque chose entre-temps
//! ([`Attentes::declarations`]).
//!
//! ## L'instant d'une requête
//!
//! Une requête qui ne fait que lire voit la base telle qu'elle était à son début
//! (obrain#750). Une transaction validée pendant qu'elle court garde donc ses états
//! d'avant ici, datés, jusqu'à la fin de la dernière requête qui a commencé avant elle.
//! Qui lit pose toujours la même question à chaque état d'avant : est-ce que je vois
//! cette transaction ([`Qui::voit`]) ?
//!
//! ## Verrous
//!
//! Les inscriptions se font au tout début des mutateurs versionnés, sans aucun autre
//! verrou du store tenu. Un lecteur peut donc tenir ce registre en lecture pendant
//! qu'il lit le store.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use obrain_common::types::{EdgeId, NodeId, PropertyKey, Value};
use obrain_common::utils::hash::{FxHashMap, FxHashSet};
use obrain_core::graph::lpg::{Edge, Node};
use parking_lot::{Mutex, RwLock, RwLockReadGuard};
use smallvec::SmallVec;

use crate::store::{EntityKind, IndexValueKey, cle_de_rangement, index_value_key};

/// Nœuds créés, supprimés ou réétiquetés.
pub(crate) const NOEUDS: u8 = 1;
/// Arêtes créées ou supprimées.
pub(crate) const ARETES: u8 = 1 << 1;
/// Propriétés de nœuds.
pub(crate) const PROPS_NOEUDS: u8 = 1 << 2;
/// Propriétés d'arêtes.
pub(crate) const PROPS_ARETES: u8 = 1 << 3;
pub(crate) const TOUT: u8 = NOEUDS | ARETES | PROPS_NOEUDS | PROPS_ARETES;

/// Qui lit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Lecteur {
    /// Sa transaction, 0 sans.
    pub(crate) tx: u64,
    /// Ce qui est validé après cet instant lui reste caché.
    pub(crate) instant: u64,
}

impl Lecteur {
    /// Celui qui voit tout ce qui est validé.
    pub(crate) fn du_present(tx: u64) -> Self {
        Self {
            tx,
            instant: u64::MAX,
        }
    }
}

/// Un [`Lecteur`] devant un [`Etat`].
#[derive(Clone, Copy)]
pub(crate) struct Qui<'e> {
    lecteur: Lecteur,
    instants: &'e FxHashMap<u64, u64>,
}

impl Qui<'_> {
    /// Voit-il ce que `tx` a écrit : c'est la sienne, ou elle était validée à son instant ?
    #[inline]
    pub(crate) fn voit(&self, tx: u64) -> bool {
        tx == self.lecteur.tx
            || (self.instants.get(&tx)).is_some_and(|validee| *validee <= self.lecteur.instant)
    }
}

/// Les états d'avant d'UNE donnée, dans l'ordre où des transactions l'ont écrite.
/// La valeur écrite par la transaction de rang `i` est l'état d'avant de rang
/// `i + 1`, ou ce que portent les zones si elle est la dernière.
#[derive(Debug)]
pub(crate) struct Pile<T>(SmallVec<[(u64, T); 1]>);

impl<T> Default for Pile<T> {
    fn default() -> Self {
        Self(SmallVec::new())
    }
}

impl<T: Clone> Pile<T> {
    pub(crate) fn porte(&self, tx: u64) -> bool {
        self.0.iter().any(|(t, _)| *t == tx)
    }

    /// Ce que voit ce lecteur. `None` : ce que portent les zones.
    pub(crate) fn vue(&self, qui: Qui<'_>) -> Option<&T> {
        let suivant = (self.0.iter())
            .rposition(|(t, _)| qui.voit(*t))
            .map_or(0, |rang| rang + 1);
        self.0.get(suivant).map(|(_, avant)| avant)
    }

    /// `tx` est validée. `ecrit` rend ce que portent les zones ; il n'est lu que si
    /// une autre transaction a écrit la même donnée avant elle.
    fn valider(&mut self, tx: u64, ecrit: impl FnOnce() -> T) {
        let Some(rang) = self.0.iter().position(|(t, _)| *t == tx) else {
            return;
        };
        if rang > 0 {
            let valide = match self.0.get(rang + 1) {
                Some((_, avant)) => avant.clone(),
                None => ecrit(),
            };
            for (_, avant) in &mut self.0[..rang] {
                *avant = valide.clone();
            }
        }
        self.0.remove(rang);
    }

    /// `tx` est annulée : la suivante a écrit par-dessus une valeur qui n'a jamais
    /// existé.
    fn annuler(&mut self, tx: u64) {
        let Some(rang) = self.0.iter().position(|(t, _)| *t == tx) else {
            return;
        };
        let (_, avant) = self.0.remove(rang);
        if let Some((_, suivante)) = self.0.get_mut(rang) {
            *suivante = avant;
        }
    }
}

/// Ce qui est en attente sur une entité. `E` : son état complet d'avant sa
/// suppression.
#[derive(Debug)]
pub(crate) struct Touchee<E> {
    /// Transaction qui l'a créée.
    pub(crate) creee_par: Option<u64>,
    /// Peu de clés par entité : une liste, sans table à allouer.
    pub(crate) proprietes: Vec<(PropertyKey, Pile<Option<Value>>)>,
    pub(crate) etiquettes: Pile<Vec<arcstr::ArcStr>>,
    pub(crate) suppression: Pile<Option<E>>,
    /// Celles qui la tiennent sans l'avoir encore changée (obrain#721).
    tenue_par: SmallVec<[u64; 1]>,
}

impl<E> Default for Touchee<E> {
    fn default() -> Self {
        Self {
            creee_par: None,
            proprietes: Vec::new(),
            etiquettes: Pile::default(),
            suppression: Pile::default(),
            tenue_par: SmallVec::new(),
        }
    }
}

impl<E: Clone> Touchee<E> {
    fn inutile(&self) -> bool {
        self.creee_par.is_none()
            && self.proprietes.is_empty()
            && self.etiquettes.0.is_empty()
            && self.suppression.0.is_empty()
            && self.tenue_par.is_empty()
    }

    pub(crate) fn propriete(&self, cle: &PropertyKey) -> Option<&Pile<Option<Value>>> {
        (self.proprietes.iter()).find_map(|(c, pile)| (c == cle).then_some(pile))
    }

    fn propriete_mut(&mut self, cle: &PropertyKey) -> Option<&mut Pile<Option<Value>>> {
        (self.proprietes.iter_mut()).find_map(|(c, pile)| (c == cle).then_some(pile))
    }

    /// Créée, supprimée ou réétiquetée ?
    fn structure(&self) -> bool {
        self.creee_par.is_some() || !self.etiquettes.0.is_empty() || !self.suppression.0.is_empty()
    }

    /// Les transactions qui l'ont touchée.
    fn ecrivains(&self) -> impl Iterator<Item = u64> + '_ {
        (self.creee_par.into_iter())
            .chain((self.proprietes.iter()).flat_map(|(_, p)| p.0.iter().map(|(tx, _)| *tx)))
            .chain(self.etiquettes.0.iter().map(|(tx, _)| *tx))
            .chain(self.suppression.0.iter().map(|(tx, _)| *tx))
            .chain(self.tenue_par.iter().copied())
    }

    /// `false` : `tx` la tenait déjà, ou vient de la créer, et nul autre ne la voit.
    fn tenir(&mut self, tx: u64) -> bool {
        let neuve = self.creee_par != Some(tx) && !self.tenue_par.contains(&tx);
        if neuve {
            self.tenue_par.push(tx);
        }
        neuve
    }

    /// Existe-t-elle pour ce lecteur ? `None` : comme dans les zones.
    pub(crate) fn existe(&self, qui: Qui<'_>) -> Option<bool> {
        if self.creee_par.is_some_and(|tx| !qui.voit(tx)) {
            return Some(false);
        }
        self.suppression.vue(qui).map(Option::is_some)
    }
}

/// Où chercher un nœud que les zones ne rendent plus pour ce qu'il était. Un
/// sur-ensemble : chaque candidat est rejugé.
#[derive(Debug, Default)]
pub(crate) struct Index {
    /// Par propriété, puis par valeur d'avant (`None` : elle était absente). Les
    /// propriétés des nœuds supprimés y sont toutes.
    cles: FxHashMap<PropertyKey, FxHashMap<Option<IndexValueKey>, FxHashSet<NodeId>>>,
    /// Par étiquette d'avant, les nœuds réétiquetés.
    reetiquetes: FxHashMap<arcstr::ArcStr, FxHashSet<NodeId>>,
    /// Par étiquette d'avant, les nœuds supprimés.
    supprimes: FxHashMap<arcstr::ArcStr, FxHashSet<NodeId>>,
    /// Nœuds créés, supprimés ou réétiquetés.
    pub(crate) noeuds: FxHashSet<NodeId>,
    /// Arêtes créées ou supprimées.
    pub(crate) aretes: FxHashSet<EdgeId>,
}

fn retirer_de<K: std::hash::Hash + Eq, T: std::hash::Hash + Eq>(
    carte: &mut FxHashMap<K, FxHashSet<T>>,
    cle: &K,
    id: &T,
) {
    if let Some(ids) = carte.get_mut(cle) {
        ids.remove(id);
        if ids.is_empty() {
            carte.remove(cle);
        }
    }
}

impl Index {
    fn ajouter_valeur(&mut self, cle: &PropertyKey, avant: Option<&Value>, id: NodeId) {
        let rang = avant.map(cle_de_rangement);
        if let Some(valeurs) = self.cles.get_mut(cle) {
            valeurs.entry(rang).or_default().insert(id);
        } else {
            let valeurs = self.cles.entry(cle.clone()).or_default();
            valeurs.entry(rang).or_default().insert(id);
        }
    }

    fn retirer_valeur(&mut self, cle: &PropertyKey, avant: Option<&Value>, id: NodeId) {
        if let Some(valeurs) = self.cles.get_mut(cle) {
            retirer_de(valeurs, &avant.map(cle_de_rangement), &id);
            if valeurs.is_empty() {
                self.cles.remove(cle);
            }
        }
    }

    fn ajouter_etiquettes(&mut self, avant: &[arcstr::ArcStr], id: NodeId) {
        for l in avant {
            self.reetiquetes.entry(l.clone()).or_default().insert(id);
        }
    }

    fn ajouter_supprime(&mut self, avant: &Node) {
        for (cle, v) in avant.properties.iter() {
            self.ajouter_valeur(cle, Some(v), avant.id);
        }
        for l in &avant.labels {
            (self.supprimes.entry(l.clone()).or_default()).insert(avant.id);
        }
    }

    /// Tout ce que `t` dit de `id`.
    fn ajouter(&mut self, id: NodeId, t: &Touchee<Node>) {
        for (cle, pile) in &t.proprietes {
            for (_, avant) in &pile.0 {
                self.ajouter_valeur(cle, avant.as_ref(), id);
            }
        }
        for (_, avant) in &t.etiquettes.0 {
            self.ajouter_etiquettes(avant, id);
        }
        for avant in t.suppression.0.iter().filter_map(|(_, a)| a.as_ref()) {
            self.ajouter_supprime(avant);
        }
        if t.structure() {
            self.noeuds.insert(id);
        }
    }

    fn retirer(&mut self, id: NodeId, t: &Touchee<Node>) {
        for (cle, pile) in &t.proprietes {
            for (_, avant) in &pile.0 {
                self.retirer_valeur(cle, avant.as_ref(), id);
            }
        }
        for l in t.etiquettes.0.iter().flat_map(|(_, avant)| avant) {
            retirer_de(&mut self.reetiquetes, l, &id);
        }
        for avant in t.suppression.0.iter().filter_map(|(_, a)| a.as_ref()) {
            for (cle, v) in avant.properties.iter() {
                self.retirer_valeur(cle, Some(v), id);
            }
            for l in &avant.labels {
                retirer_de(&mut self.supprimes, l, &id);
            }
        }
        self.noeuds.remove(&id);
    }

    /// La propriété `cle` d'un nœud est-elle en attente quelque part ?
    pub(crate) fn touche(&self, cle: &PropertyKey) -> bool {
        self.cles.contains_key(cle)
    }

    /// Les nœuds qui ont pu porter `cle` = `valeur`.
    pub(crate) fn par_valeur(&self, cle: &PropertyKey, valeur: &Value) -> Vec<NodeId> {
        let Some(valeurs) = self.cles.get(cle) else {
            return Vec::new();
        };
        match index_value_key(valeur) {
            Some(rang) => [Some(rang), Some(IndexValueKey::Autre)]
                .iter()
                .filter_map(|r| valeurs.get(r))
                .flatten()
                .copied()
                .collect(),
            None => self.par_cle(cle),
        }
    }

    /// Les nœuds dont `cle` est en attente, supprimés compris.
    pub(crate) fn par_cle(&self, cle: &PropertyKey) -> Vec<NodeId> {
        (self.cles.get(cle).into_iter())
            .flat_map(FxHashMap::values)
            .flatten()
            .copied()
            .collect()
    }

    pub(crate) fn reetiquetes(&self, etiquette: &str) -> impl Iterator<Item = NodeId> + '_ {
        self.reetiquetes
            .get(etiquette)
            .into_iter()
            .flatten()
            .copied()
    }

    pub(crate) fn supprimes(&self, etiquette: &str) -> impl Iterator<Item = NodeId> + '_ {
        self.supprimes.get(etiquette).into_iter().flatten().copied()
    }
}

#[derive(Debug, Default)]
pub(crate) struct Etat {
    pub(crate) noeuds: FxHashMap<NodeId, Touchee<Node>>,
    pub(crate) aretes: FxHashMap<EdgeId, Touchee<Edge>>,
    /// Arêtes supprimées en attente, par extrémité : elles ne sont plus dans les
    /// listes d'adjacence.
    pub(crate) coupees: FxHashMap<NodeId, FxHashSet<EdgeId>>,
    pub(crate) index: Index,
    par_tx: FxHashMap<u64, Entites>,
    /// Les transactions validées dont une requête en cours ne doit rien voir, par instant.
    validees: BTreeMap<u64, (u64, Entites)>,
    /// L'instant de chacune.
    instants: FxHashMap<u64, u64>,
    /// Combien d'entités elles ont touchées en tout.
    gardees: usize,
}

/// D'où vient une transaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Origine {
    /// De ce processus.
    #[default]
    Ici,
    /// D'un autre écrivain, lue dans le WAL.
    Pair,
}

#[derive(Debug, Default)]
struct Entites {
    origine: Origine,
    /// Avec des répétitions : clore deux fois la même ne fait rien.
    noeuds: Vec<NodeId>,
    aretes: Vec<EdgeId>,
    /// Les domaines où elle a écrit.
    domaines: u8,
}

impl Entites {
    fn combien(&self) -> usize {
        self.noeuds.len() + self.aretes.len()
    }
}

impl Etat {
    /// Les nœuds et les relations que `tx` a créés et n'a pas supprimés.
    pub(crate) fn creations_de(&self, tx: u64) -> (usize, usize) {
        fn compter<K: std::hash::Hash + Eq + Copy, E>(
            ids: &[K],
            touchees: &FxHashMap<K, Touchee<E>>,
            tx: u64,
        ) -> usize {
            let creees: FxHashSet<K> = (ids.iter().copied())
                .filter(|id| {
                    (touchees.get(id)).is_some_and(|t| {
                        t.creee_par == Some(tx) && !t.suppression.0.iter().any(|(s, _)| *s == tx)
                    })
                })
                .collect();
            creees.len()
        }
        let Some(entites) = self.par_tx.get(&tx) else {
            return (0, 0);
        };
        (
            compter(&entites.noeuds, &self.noeuds, tx),
            compter(&entites.aretes, &self.aretes, tx),
        )
    }

    /// `tx` est validée depuis `instant`, et ses états d'avant servent encore.
    fn garder(&mut self, instant: u64, tx: u64, entites: Entites) {
        for id in &entites.noeuds {
            if let Some(t) = self.noeuds.get_mut(id) {
                t.tenue_par.retain(|autre| *autre != tx);
            }
        }
        for id in &entites.aretes {
            if let Some(t) = self.aretes.get_mut(id) {
                t.tenue_par.retain(|autre| *autre != tx);
            }
        }
        self.gardees += entites.combien();
        self.instants.insert(tx, instant);
        self.validees.insert(instant, (tx, entites));
    }

    pub(crate) fn qui(&self, lecteur: Lecteur) -> Qui<'_> {
        Qui {
            lecteur,
            instants: &self.instants,
        }
    }

    /// Cette transaction est-elle de ce processus ?
    pub(crate) fn d_ici(&self, tx: u64) -> bool {
        (self.par_tx.get(&tx)).is_some_and(|e| e.origine == Origine::Ici)
    }
}

/// Ce que l'écrivain a écrit, relu dans les zones à la validation.
pub(crate) trait Zones {
    fn propriete_noeud(&self, id: NodeId, cle: &PropertyKey) -> Option<Value>;
    fn propriete_arete(&self, id: EdgeId, cle: &PropertyKey) -> Option<Value>;
    fn etiquettes(&self, id: NodeId) -> Vec<arcstr::ArcStr>;
    fn noeud(&self, id: NodeId) -> Option<Node>;
    fn arete(&self, id: EdgeId) -> Option<Edge>;
}

/// Qui a quelque chose en attente dans un domaine.
#[derive(Debug, Default)]
struct Ecrivains {
    combien: AtomicUsize,
    /// Le seul, s'il n'y en a qu'un ; 0 sinon.
    seul: AtomicU64,
    /// L'instant de la dernière validée qui y a écrit et que l'on garde ; 0 sans.
    validee: AtomicU64,
}

/// Une entité qu'un pair déclare ou rend. Qui lit longtemps y trouve ce qu'il doit relire,
/// au lieu de tout recommencer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Entite {
    Noeud(NodeId),
    Arete(EdgeId),
}

impl Entite {
    /// Celle que désigne une trame.
    pub(crate) fn de(nature: u8, id: u64) -> Option<Self> {
        EntityKind::from_u8(nature).map(|nature| match nature {
            EntityKind::Node => Self::Noeud(NodeId(id)),
            EntityKind::Edge => Self::Arete(EdgeId(id)),
        })
    }
}

#[derive(Debug, Default)]
struct Journal {
    /// Combien d'entrées ont été oubliées.
    oubliees: u64,
    entrees: VecDeque<Entite>,
    /// Où en était le journal quand un pair a validé une écriture sur chacune.
    validees: FxHashMap<Entite, u64>,
    /// Celles d'avant cette position sont oubliées.
    validees_depuis: u64,
}

/// Au-delà, les plus anciennes s'oublient : une lecture qui les attendait se refait.
const JOURNAL_MAX: usize = 1 << 16;

impl Journal {
    fn position(&self) -> u64 {
        self.oubliees + self.entrees.len() as u64
    }

    fn noter(&mut self, entite: Entite) {
        if self.entrees.len() == JOURNAL_MAX {
            self.entrees.pop_front();
            self.oubliees += 1;
        }
        self.entrees.push_back(entite);
    }

    fn noter_validee(&mut self, entite: Entite) {
        self.noter(entite);
        if self.validees.len() == JOURNAL_MAX {
            self.oublier_les_validees();
        }
        self.validees.insert(entite, self.position());
    }

    fn oublier_les_validees(&mut self) {
        self.validees.clear();
        self.validees_depuis = self.position();
    }
}

#[derive(Debug, Default)]
pub(crate) struct Attentes {
    /// Transactions qui ont inscrit quelque chose.
    transactions: AtomicUsize,
    /// Les mêmes, par domaine, dans l'ordre des bits.
    domaines: [Ecrivains; 4],
    /// Déclarations de pairs, par domaine.
    declarations: [AtomicU64; 4],
    /// Annulations closes. Une lecture des zones faite pendant qu'une transaction
    /// s'annule a pu voir ce qu'elle retire, alors que plus rien n'est en attente
    /// quand elle le vérifie.
    annulations: AtomicU64,
    /// Les entités que des pairs viennent de toucher.
    journal: Mutex<Journal>,
    /// Tenu en lecture par chaque création, suppression, étiquetage ou annulation d'une
    /// transaction. Un nœud supprimé est marqué avant que le compteur baisse : qui
    /// corrige un compteur doit attendre qu'aucune ne soit à mi-chemin.
    operations: RwLock<()>,
    etat: RwLock<Etat>,
    /// Combien de validées `etat` garde.
    gardees: AtomicUsize,
    /// L'instant de la plus ancienne ; `u64::MAX` sans.
    plus_ancienne_gardee: AtomicU64,
    /// Se prend APRÈS `etat`.
    instants: Mutex<Instants>,
}

/// L'heure, comptée en validations, et les requêtes qui lisent à un instant.
#[derive(Debug, Default)]
struct Instants {
    present: u64,
    /// Combien de requêtes, par instant.
    en_cours: BTreeMap<u64, usize>,
}

/// Au-delà de tant d'entités, une requête qui dure ferait garder trop de choses : elle verra ce
/// qui est validé, comme sans instant.
const GARDEES_MAX: usize = 1_000_000;

impl Attentes {
    /// Y a-t-il, dans l'un de ces domaines, quelque chose que ce lecteur ne doit pas voir :
    /// écrit par une autre transaction qui court encore, ou validé après son instant ?
    #[inline]
    pub(crate) fn etrangeres(&self, lecteur: Lecteur, domaines: u8) -> bool {
        // D'abord ce qui court : une transaction qui se valide passe de là aux gardées, qui se
        // publient les premières.
        let concernes =
            || (self.domaines.iter().enumerate()).filter(|(rang, _)| domaines & (1 << rang) != 0);
        self.transactions.load(Ordering::Acquire) != 0
            && concernes().any(|(_, d)| {
                d.combien.load(Ordering::Acquire) != 0
                    && (lecteur.tx == 0 || d.seul.load(Ordering::Acquire) != lecteur.tx)
            })
            || self.gardees.load(Ordering::Acquire) != 0
                && concernes().any(|(_, d)| d.validee.load(Ordering::Acquire) > lecteur.instant)
    }

    /// Les nœuds où une transaction que ce lecteur ne voit pas a écrit.
    pub(crate) fn noeuds_des_autres(&self, lecteur: Lecteur) -> Vec<NodeId> {
        if self.vides() && self.gardees.load(Ordering::Acquire) == 0 {
            return Vec::new();
        }
        let etat = self.lire();
        let qui = etat.qui(lecteur);
        (etat.noeuds.iter())
            .filter(|(_, touchee)| touchee.ecrivains().any(|tx| !qui.voit(tx)))
            .map(|(id, _)| *id)
            .collect()
    }

    /// Avance quand un pair déclare dans l'un de ces domaines.
    pub(crate) fn declarations(&self, domaines: u8) -> u64 {
        (self.declarations.iter().enumerate())
            .filter(|(rang, _)| domaines & (1 << rang) != 0)
            .map(|(_, n)| n.load(Ordering::Acquire))
            .sum()
    }

    #[inline]
    pub(crate) fn annulations(&self) -> u64 {
        self.annulations.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn vides(&self) -> bool {
        self.transactions.load(Ordering::Acquire) == 0
    }

    /// Où en est le journal des entités touchées par des pairs.
    pub(crate) fn position(&self) -> u64 {
        self.journal.lock().position()
    }

    /// Celles touchées depuis `position`, et la position présente. `None` : oubliées.
    pub(crate) fn touchees_depuis(&self, position: u64) -> Option<(Vec<Entite>, u64)> {
        let journal = self.journal.lock();
        let rang = usize::try_from(position.checked_sub(journal.oubliees)?).ok()?;
        Some((
            journal.entrees.range(rang..).copied().collect(),
            journal.position(),
        ))
    }

    /// Un pair a-t-il validé une écriture sur `entite` depuis que le journal en était à
    /// `position` ? Vrai aussi quand c'est oublié.
    pub(crate) fn validee_depuis(&self, entite: Entite, position: u64) -> bool {
        let journal = self.journal.lock();
        position < journal.validees_depuis
            || (journal.validees.get(&entite)).is_some_and(|validee| *validee > position)
    }

    /// Un pair l'a écrite hors transaction : c'est validé.
    pub(crate) fn validee_hors_transaction(&self, entite: Entite) {
        self.journal.lock().noter_validee(entite);
    }

    /// `read_recursive` : une lecture de la vue peut en appeler une autre pendant
    /// qu'un écrivain attend.
    pub(crate) fn lire(&self) -> RwLockReadGuard<'_, Etat> {
        self.etat.read_recursive()
    }

    /// À tenir le temps d'une création, d'une suppression, d'un étiquetage ou d'une
    /// annulation.
    pub(crate) fn operation(&self) -> RwLockReadGuard<'_, ()> {
        self.operations.read_recursive()
    }

    /// Attend la fin des opérations en cours et retient les suivantes. À prendre
    /// AVANT [`Self::lire`].
    pub(crate) fn repos(&self) -> parking_lot::RwLockWriteGuard<'_, ()> {
        self.operations.write()
    }

    fn publier(&self, etat: &Etat) {
        for (rang, d) in self.domaines.iter().enumerate() {
            let mut ecrivains = (etat.par_tx.iter())
                .filter(|(_, e)| e.domaines & (1 << rang) != 0)
                .map(|(tx, _)| *tx);
            let premier = ecrivains.next();
            let autres = ecrivains.count();
            // Vers « plusieurs » : `seul` d'abord, qu'aucun lecteur ne se croie seul.
            let seul = premier.filter(|_| autres == 0).unwrap_or(0);
            d.seul.store(seul, Ordering::Release);
            let combien = autres + usize::from(premier.is_some());
            d.combien.store(combien, Ordering::Release);
        }
        self.transactions
            .store(etat.par_tx.len(), Ordering::Release);
    }

    /// Avant [`Self::publier`] quand une transaction se valide : [`Self::etrangeres`] les lit
    /// dans l'autre ordre.
    fn publier_les_gardees(&self, etat: &Etat) {
        for (rang, d) in self.domaines.iter().enumerate() {
            let derniere = (etat.validees.iter().rev())
                .find(|(_, (_, e))| e.domaines & (1 << rang) != 0)
                .map_or(0, |(instant, _)| *instant);
            d.validee.store(derniere, Ordering::Release);
        }
        let premiere = etat.validees.keys().next().copied();
        self.plus_ancienne_gardee
            .store(premiere.unwrap_or(u64::MAX), Ordering::Release);
        self.gardees.store(etat.validees.len(), Ordering::Release);
    }

    /// Une requête commence : rien de ce qui se validera d'ici [`Self::finir`] ne lui sera
    /// montré. Rend son instant.
    pub(crate) fn commencer(&self) -> u64 {
        let mut instants = self.instants.lock();
        let present = instants.present;
        *instants.en_cours.entry(present).or_default() += 1;
        present
    }

    /// Celle qui avait commencé à `instant` est finie. Ce qu'elle seule faisait garder part.
    pub(crate) fn finir(&self, instant: u64, zones: &impl Zones) {
        let plus_ancienne = |instants: &Instants| instants.en_cours.keys().next().copied();
        let reste = {
            let mut instants = self.instants.lock();
            if let Some(n) = instants.en_cours.get_mut(&instant) {
                *n -= 1;
                if *n == 0 {
                    instants.en_cours.remove(&instant);
                }
            }
            plus_ancienne(&instants)
        };
        // Une autre a encore besoin de tout.
        if self.gardees.load(Ordering::Acquire) == 0
            || reste.is_some_and(|r| r < self.plus_ancienne_gardee.load(Ordering::Acquire))
        {
            return;
        }
        let mut etat = self.etat.write();
        let reste = plus_ancienne(&self.instants.lock());
        self.oublier_les_validees(&mut etat, reste, zones);
    }

    /// Celles que plus personne n'a à ignorer : la plus ancienne requête en cours a commencé
    /// à `plus_ancienne`.
    fn oublier_les_validees(
        &self,
        etat: &mut Etat,
        plus_ancienne: Option<u64>,
        zones: &impl Zones,
    ) {
        let mut oubliees = false;
        while let Some(premiere) = etat.validees.first_entry()
            && plus_ancienne.is_none_or(|p| *premiere.key() <= p)
        {
            let (tx, entites) = premiere.remove();
            etat.instants.remove(&tx);
            etat.gardees -= entites.combien();
            fermer(etat, tx, entites, true, zones);
            oubliees = true;
        }
        if oubliees {
            self.publier_les_gardees(etat);
        }
    }

    /// `f` inscrit dans l'état et dit s'il y avait de quoi ; `domaine` se publie avant
    /// que le verrou se rende. Rend ce que `f` a dit.
    fn inscrire(
        &self,
        origine: Origine,
        tx: u64,
        domaine: u8,
        f: impl FnOnce(&mut Etat) -> bool,
        entite: Entite,
    ) -> bool {
        let mut etat = self.etat.write();
        if !f(&mut etat) {
            return false;
        }
        let neuve = !etat.par_tx.contains_key(&tx);
        let entites = etat.par_tx.entry(tx).or_default();
        entites.origine = origine;
        match entite {
            Entite::Noeud(id) => entites.noeuds.push(id),
            Entite::Arete(id) => entites.aretes.push(id),
        }
        if neuve || entites.domaines & domaine != domaine {
            entites.domaines |= domaine;
            self.publier(&etat);
        }
        if origine == Origine::Pair {
            self.journal.lock().noter(entite);
            for (rang, n) in self.declarations.iter().enumerate() {
                n.fetch_add(u64::from(domaine >> rang & 1), Ordering::AcqRel);
            }
        }
        true
    }

    // Les inscriptions rendent `true` la première fois : c'est là que l'écrivain
    // partagé prévient ses pairs (obrain#648).

    /// `tx` va écrire cette entité. Rien n'est à cacher : aucun domaine.
    pub(crate) fn tenue(&self, origine: Origine, tx: u64, entite: Entite) -> bool {
        let f = |e: &mut Etat| match entite {
            Entite::Noeud(id) => e.noeuds.entry(id).or_default().tenir(tx),
            Entite::Arete(id) => e.aretes.entry(id).or_default().tenir(tx),
        };
        self.inscrire(origine, tx, 0, f, entite)
    }

    /// `tx` la tient-elle déjà ?
    pub(crate) fn tenue_par(&self, tx: u64, entite: Entite) -> bool {
        let etat = self.lire();
        match entite {
            Entite::Noeud(id) => (etat.noeuds.get(&id)).is_some_and(|t| t.tenue_par.contains(&tx)),
            Entite::Arete(id) => (etat.aretes.get(&id)).is_some_and(|t| t.tenue_par.contains(&tx)),
        }
    }

    pub(crate) fn noeud_cree(&self, origine: Origine, tx: u64, id: NodeId) -> bool {
        let f = |e: &mut Etat| {
            e.noeuds.entry(id).or_default().creee_par = Some(tx);
            e.index.noeuds.insert(id);
            true
        };
        self.inscrire(origine, tx, NOEUDS, f, Entite::Noeud(id))
    }

    pub(crate) fn arete_creee(&self, origine: Origine, tx: u64, id: EdgeId) -> bool {
        let f = |e: &mut Etat| {
            e.aretes.entry(id).or_default().creee_par = Some(tx);
            e.index.aretes.insert(id);
            true
        };
        self.inscrire(origine, tx, ARETES, f, Entite::Arete(id))
    }

    pub(crate) fn propriete_noeud(
        &self,
        origine: Origine,
        tx: u64,
        id: NodeId,
        cle: &PropertyKey,
        avant: impl FnOnce() -> Option<Value>,
    ) -> bool {
        let f = |e: &mut Etat| {
            let t = e.noeuds.entry(id).or_default();
            let Some(avant) = inscrire_propriete(t, tx, cle, avant) else {
                return false;
            };
            e.index.ajouter_valeur(cle, avant, id);
            true
        };
        self.inscrire(origine, tx, PROPS_NOEUDS, f, Entite::Noeud(id))
    }

    pub(crate) fn propriete_arete(
        &self,
        origine: Origine,
        tx: u64,
        id: EdgeId,
        cle: &PropertyKey,
        avant: impl FnOnce() -> Option<Value>,
    ) -> bool {
        let f = |e: &mut Etat| {
            let t = e.aretes.entry(id).or_default();
            inscrire_propriete(t, tx, cle, avant).is_some()
        };
        self.inscrire(origine, tx, PROPS_ARETES, f, Entite::Arete(id))
    }

    pub(crate) fn etiquettes(
        &self,
        origine: Origine,
        tx: u64,
        id: NodeId,
        avant: impl FnOnce() -> Vec<arcstr::ArcStr>,
    ) -> bool {
        let f = |e: &mut Etat| {
            let t = e.noeuds.entry(id).or_default();
            if t.creee_par == Some(tx) || t.etiquettes.porte(tx) {
                return false;
            }
            let avant = avant();
            e.index.ajouter_etiquettes(&avant, id);
            e.index.noeuds.insert(id);
            t.etiquettes.0.push((tx, avant));
            true
        };
        self.inscrire(origine, tx, NOEUDS, f, Entite::Noeud(id))
    }

    pub(crate) fn noeud_supprime(
        &self,
        origine: Origine,
        tx: u64,
        id: NodeId,
        avant: impl FnOnce() -> Option<Node>,
    ) -> bool {
        let f = |e: &mut Etat| {
            let t = e.noeuds.entry(id).or_default();
            if t.creee_par == Some(tx) || t.suppression.porte(tx) {
                return false;
            }
            let avant = avant();
            if let Some(n) = &avant {
                e.index.ajouter_supprime(n);
            }
            e.index.noeuds.insert(id);
            t.suppression.0.push((tx, avant));
            true
        };
        self.inscrire(origine, tx, NOEUDS, f, Entite::Noeud(id))
    }

    pub(crate) fn arete_supprimee(
        &self,
        origine: Origine,
        tx: u64,
        id: EdgeId,
        avant: impl FnOnce() -> Option<Edge>,
    ) -> bool {
        let f = |e: &mut Etat| {
            let t = e.aretes.entry(id).or_default();
            if t.creee_par == Some(tx) || t.suppression.porte(tx) {
                return false;
            }
            let arete = avant();
            if let Some(a) = &arete {
                for bout in [a.src, a.dst] {
                    e.coupees.entry(bout).or_default().insert(id);
                }
            }
            t.suppression.0.push((tx, arete));
            e.index.aretes.insert(id);
            true
        };
        self.inscrire(origine, tx, ARETES, f, Entite::Arete(id))
    }

    /// Une écriture HORS transaction sur une propriété en attente est validée à
    /// l'instant : c'est elle que les autres doivent lire.
    pub(crate) fn ecrite_hors_transaction_noeud(
        &self,
        id: NodeId,
        cle: &PropertyKey,
        valeur: Option<&Value>,
    ) {
        if self.vides() {
            return;
        }
        let mut etat = self.etat.write();
        let Etat {
            noeuds,
            index,
            instants,
            ..
        } = &mut *etat;
        if let Some(p) = (noeuds.get_mut(&id)).and_then(|t| t.propriete_mut(cle)) {
            // Ce qu'une validée gardée a remplacé reste ce qu'on lisait avant elle.
            for (tx, avant) in &mut p.0 {
                if !instants.contains_key(tx) {
                    index.retirer_valeur(cle, avant.as_ref(), id);
                    *avant = valeur.cloned();
                }
            }
            for (_, avant) in &p.0 {
                index.ajouter_valeur(cle, avant.as_ref(), id);
            }
        }
    }

    /// Pendant de [`Self::ecrite_hors_transaction_noeud`] pour une arête.
    pub(crate) fn ecrite_hors_transaction_arete(
        &self,
        id: EdgeId,
        cle: &PropertyKey,
        valeur: Option<&Value>,
    ) {
        if self.vides() {
            return;
        }
        let mut etat = self.etat.write();
        let Etat {
            aretes, instants, ..
        } = &mut *etat;
        if let Some(p) = (aretes.get_mut(&id)).and_then(|t| t.propriete_mut(cle)) {
            for (_, avant) in p.0.iter_mut().filter(|(tx, _)| !instants.contains_key(tx)) {
                *avant = valeur.cloned();
            }
        }
    }

    pub(crate) fn d_un_pair(&self, tx: u64) -> bool {
        (self.lire().par_tx.get(&tx)).is_some_and(|e| e.origine == Origine::Pair)
    }

    /// Les transactions de pairs en attente sur cette entité.
    pub(crate) fn pairs_sur(&self, nature: EntityKind, id: u64) -> Vec<u64> {
        if self.vides() {
            return Vec::new();
        }
        let etat = self.lire();
        let d_un_pair =
            |tx: &u64| (etat.par_tx.get(tx)).is_some_and(|e| e.origine == Origine::Pair);
        match nature {
            EntityKind::Node => (etat.noeuds.get(&NodeId(id)).into_iter())
                .flat_map(Touchee::ecrivains)
                .filter(d_un_pair)
                .collect(),
            EntityKind::Edge => (etat.aretes.get(&EdgeId(id)).into_iter())
                .flat_map(Touchee::ecrivains)
                .filter(d_un_pair)
                .collect(),
        }
    }

    /// Une transaction autre que `lecteur` a-t-elle écrit, ou tient-elle, quelque chose ?
    pub(crate) fn d_autres_que(&self, lecteur: u64) -> bool {
        !self.vides() && self.lire().par_tx.keys().any(|tx| *tx != lecteur)
    }

    pub(crate) fn a_des_pairs(&self) -> bool {
        (self.lire().par_tx.values()).any(|e| e.origine == Origine::Pair)
    }

    /// Le segment du WAL a changé : aucune transaction n'était ouverte à cet instant.
    /// Celles des pairs sont closes, et les zones disent comment.
    pub(crate) fn clore_les_pairs(&self, zones: &impl Zones) {
        let pairs: Vec<u64> = (self.lire().par_tx.iter())
            .filter(|(_, e)| e.origine == Origine::Pair)
            .map(|(tx, _)| *tx)
            .collect();
        // D'autres ont pu commencer et finir sans être lues : une lecture en cours, qui a
        // pu voir ce qu'elles retiraient, est à refaire.
        self.annulations.fetch_add(1, Ordering::AcqRel);
        for n in &self.declarations {
            n.fetch_add(1, Ordering::AcqRel);
        }
        {
            let mut journal = self.journal.lock();
            journal.oubliees = journal.position() + 1;
            journal.entrees.clear();
            journal.oublier_les_validees();
        }
        for tx in pairs {
            self.clore(tx, true, zones);
        }
    }

    /// Fin de `tx`, d'un seul tenant : aucun lecteur ne la voit à moitié validée.
    pub(crate) fn clore(&self, tx: u64, validee: bool, zones: &impl Zones) {
        if self.vides() {
            return;
        }
        let mut etat = self.etat.write();
        let Some(entites) = etat.par_tx.remove(&tx) else {
            return;
        };
        if entites.origine == Origine::Pair {
            let mut journal = self.journal.lock();
            let touchees = (entites.noeuds.iter().copied().map(Entite::Noeud))
                .chain(entites.aretes.iter().copied().map(Entite::Arete));
            for entite in touchees {
                if validee {
                    journal.noter_validee(entite);
                } else {
                    journal.noter(entite);
                }
            }
        }
        if validee && let Some(instant) = self.a_garder() {
            etat.garder(instant, tx, entites);
            if etat.gardees > GARDEES_MAX {
                self.oublier_les_validees(&mut etat, None, zones);
            }
            self.publier_les_gardees(&etat);
            self.publier(&etat);
            return;
        }
        if etat.par_tx.is_empty() && etat.validees.is_empty() {
            // Elle était seule : rien de ce registre ne lui survit.
            let ancien = std::mem::take(&mut *etat);
            if !validee {
                self.annulations.fetch_add(1, Ordering::AcqRel);
            }
            self.publier(&etat);
            drop(etat);
            drop(ancien);
            return;
        }
        fermer(&mut etat, tx, entites, validee, zones);
        if !validee {
            self.annulations.fetch_add(1, Ordering::AcqRel);
        }
        self.publier(&etat);
    }

    /// Une transaction se valide. L'instant où elle l'est, si une requête en cours ne doit rien
    /// en voir.
    fn a_garder(&self) -> Option<u64> {
        let mut instants = self.instants.lock();
        instants.present += 1;
        (!instants.en_cours.is_empty()).then_some(instants.present)
    }
}

/// Retire de `etat` ce que `tx` y a inscrit.
fn fermer(etat: &mut Etat, tx: u64, entites: Entites, validee: bool, zones: &impl Zones) {
    let Etat {
        noeuds,
        aretes,
        coupees,
        index,
        ..
    } = etat;
    for id in entites.noeuds {
        let Some(t) = noeuds.get_mut(&id) else {
            continue;
        };
        index.retirer(id, t);
        t.tenue_par.retain(|autre| *autre != tx);
        clore_proprietes(t, tx, validee, |cle| zones.propriete_noeud(id, cle));
        if validee {
            t.etiquettes.valider(tx, || zones.etiquettes(id));
            t.suppression.valider(tx, || zones.noeud(id));
        } else {
            t.etiquettes.annuler(tx);
            t.suppression.annuler(tx);
        }
        if t.inutile() {
            noeuds.remove(&id);
        } else {
            index.ajouter(id, t);
        }
    }
    for id in entites.aretes {
        let Some(t) = aretes.get_mut(&id) else {
            continue;
        };
        let bouts: Vec<NodeId> = (t.suppression.0.iter())
            .filter_map(|(_, avant)| avant.as_ref())
            .flat_map(|a| [a.src, a.dst])
            .collect();
        t.tenue_par.retain(|autre| *autre != tx);
        clore_proprietes(t, tx, validee, |cle| zones.propriete_arete(id, cle));
        if validee {
            t.suppression.valider(tx, || zones.arete(id));
        } else {
            t.suppression.annuler(tx);
        }
        if t.suppression.0.is_empty() {
            for bout in &bouts {
                retirer_de(coupees, bout, &id);
            }
        }
        if !t.structure() {
            index.aretes.remove(&id);
        }
        if t.inutile() {
            aretes.remove(&id);
        }
    }
}

/// Rend la valeur d'avant si elle vient d'être inscrite.
fn inscrire_propriete<'t, E: Clone>(
    t: &'t mut Touchee<E>,
    tx: u64,
    cle: &PropertyKey,
    avant: impl FnOnce() -> Option<Value>,
) -> Option<Option<&'t Value>> {
    // Une entité que la transaction a créée n'existe pour personne d'autre.
    if t.creee_par == Some(tx) {
        return None;
    }
    let rang = match t.proprietes.iter().position(|(c, _)| c == cle) {
        Some(rang) => rang,
        None => {
            t.proprietes.push((cle.clone(), Pile::default()));
            t.proprietes.len() - 1
        }
    };
    let pile = &mut t.proprietes[rang].1;
    if pile.porte(tx) {
        return None;
    }
    pile.0.push((tx, avant()));
    pile.0.last().map(|(_, avant)| avant.as_ref())
}

fn clore_proprietes<E>(
    t: &mut Touchee<E>,
    tx: u64,
    validee: bool,
    ecrit: impl Fn(&PropertyKey) -> Option<Value>,
) {
    if t.creee_par == Some(tx) {
        t.creee_par = None;
    }
    t.proprietes.retain_mut(|(cle, pile)| {
        if validee {
            pile.valider(tx, || ecrit(cle));
        } else {
            pile.annuler(tx);
        }
        !pile.0.is_empty()
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pile(entrees: &[(u64, i32)]) -> Pile<i32> {
        Pile(entrees.iter().copied().collect())
    }

    fn vue(pile: &Pile<i32>, tx: u64) -> Option<&i32> {
        pile.vue(Qui {
            lecteur: Lecteur::du_present(tx),
            instants: &FxHashMap::default(),
        })
    }

    /// Deux transactions écrivent la même donnée : 0 validé, 7 écrit 1, 8 écrit 2.
    #[test]
    fn chacun_voit_le_valide_et_le_sien() {
        let p = pile(&[(7, 0), (8, 1)]);
        assert_eq!(vue(&p, 0), Some(&0));
        assert_eq!(vue(&p, 9), Some(&0));
        assert_eq!(vue(&p, 7), Some(&1));
        assert_eq!(vue(&p, 8), None, "ce que portent les zones");
    }

    #[test]
    fn valider_ou_annuler_dans_chaque_ordre() {
        let mut p = pile(&[(7, 0), (8, 1)]);
        p.valider(7, || unreachable!("8 garde ce que 7 a écrit"));
        assert_eq!(vue(&p, 0), Some(&1));

        let mut p = pile(&[(7, 0), (8, 1)]);
        p.valider(8, || 2);
        assert_eq!(vue(&p, 0), Some(&2));

        let mut p = pile(&[(7, 0), (8, 1)]);
        p.annuler(7);
        assert_eq!(vue(&p, 0), Some(&0), "le 1 de 7 n'a jamais existé");

        let mut p = pile(&[(7, 0), (8, 1)]);
        p.annuler(8);
        assert_eq!(vue(&p, 0), Some(&0));
        assert_eq!(vue(&p, 7), None);
    }

    struct Vide;
    impl Zones for Vide {
        fn propriete_noeud(&self, _: NodeId, _: &PropertyKey) -> Option<Value> {
            Some(Value::Int64(3))
        }
        fn propriete_arete(&self, _: EdgeId, _: &PropertyKey) -> Option<Value> {
            None
        }
        fn etiquettes(&self, _: NodeId) -> Vec<arcstr::ArcStr> {
            Vec::new()
        }
        fn noeud(&self, _: NodeId) -> Option<Node> {
            None
        }
        fn arete(&self, _: EdgeId) -> Option<Edge> {
            None
        }
    }

    /// Un `SET` en attente ne concerne que qui lit des propriétés, et seulement les autres.
    #[test]
    fn chaque_domaine_a_ses_ecrivains() {
        let a = Attentes::default();
        let cle = PropertyKey::new("v");
        a.propriete_noeud(Origine::Ici, 7, NodeId(1), &cle, || Some(Value::Int64(1)));
        assert!(
            a.etrangeres(Lecteur::du_present(0), PROPS_NOEUDS)
                && a.etrangeres(Lecteur::du_present(8), TOUT)
        );
        assert!(!a.etrangeres(Lecteur::du_present(0), NOEUDS | ARETES | PROPS_ARETES));
        assert!(!a.etrangeres(Lecteur::du_present(7), TOUT));
        a.noeud_cree(Origine::Ici, 8, NodeId(2));
        assert!(
            a.etrangeres(Lecteur::du_present(7), NOEUDS)
                && !a.etrangeres(Lecteur::du_present(7), PROPS_NOEUDS)
        );
        a.clore(7, true, &Vide);
        assert!(
            !a.etrangeres(Lecteur::du_present(8), TOUT)
                && a.etrangeres(Lecteur::du_present(0), NOEUDS)
        );
        a.clore(8, false, &Vide);
        assert!(a.vides() && !a.etrangeres(Lecteur::du_present(0), TOUT));
    }

    /// L'index suit les états d'avant : ni oubli, ni reste.
    #[test]
    fn l_index_suit_les_etats_d_avant() {
        let a = Attentes::default();
        let (v, id) = (PropertyKey::new("v"), NodeId(1));
        let ou = |n: i64| a.lire().index.par_valeur(&v, &Value::Int64(n));
        a.noeud_cree(Origine::Ici, 9, NodeId(5));
        a.propriete_noeud(Origine::Ici, 7, id, &v, || Some(Value::Int64(1)));
        a.propriete_noeud(Origine::Ici, 8, id, &v, || Some(Value::Int64(2)));
        assert_eq!((ou(1), ou(2)), (vec![id], vec![id]));
        // 7 est validée : l'état d'avant de 8 devient ce que 7 a écrit.
        a.clore(7, true, &Vide);
        assert_eq!((ou(1), ou(2)), (vec![], vec![id]));
        // Une écriture hors transaction remplace l'état d'avant.
        a.ecrite_hors_transaction_noeud(id, &v, Some(&Value::Int64(4)));
        assert_eq!((ou(2), ou(4)), (vec![], vec![id]));
        let mut n = Node::new(NodeId(3));
        n.labels.push("L".into());
        n.properties.insert(v.clone(), Value::Int64(1));
        a.noeud_supprime(Origine::Ici, 8, n.id, || Some(n));
        a.etiquettes(Origine::Ici, 8, id, || vec!["M".into()]);
        assert_eq!(ou(1), [NodeId(3)]);
        assert_eq!(
            a.lire().index.supprimes("L").collect::<Vec<_>>(),
            [NodeId(3)]
        );
        assert_eq!(a.lire().index.reetiquetes("M").collect::<Vec<_>>(), [id]);
        a.clore(8, false, &Vide);
        {
            let etat = a.lire();
            assert!(etat.index.cles.is_empty() && etat.index.reetiquetes.is_empty());
            assert!(etat.index.supprimes.is_empty());
            assert_eq!(etat.index.noeuds.len(), 1, "le nœud créé par 9");
            assert_eq!(etat.noeuds.len(), 1);
        }
        a.clore(9, true, &Vide);
        assert!(a.lire().noeuds.is_empty());
    }

    /// Une requête garde l'état de son début pendant que d'autres valident, et rien ne reste
    /// quand elle finit.
    #[test]
    fn une_requete_garde_l_instant_de_son_debut() {
        let a = Attentes::default();
        let (v, id, neuf) = (PropertyKey::new("v"), NodeId(1), NodeId(2));
        let lire = |instant: u64| {
            let lecteur = Lecteur { tx: 0, instant };
            let etat = a.lire();
            let vue = (etat.noeuds.get(&id).and_then(|t| t.propriete(&v)))
                .and_then(|p| p.vue(etat.qui(lecteur)).cloned());
            let existe = (etat.noeuds.get(&neuf)).and_then(|t| t.existe(etat.qui(lecteur)));
            (vue, existe, a.etrangeres(lecteur, TOUT))
        };
        let ecrire = |tx: u64, avant: i64| {
            a.propriete_noeud(Origine::Ici, tx, id, &v, || Some(Value::Int64(avant)));
        };
        let des_zones = (None, None, false);

        // Sans requête en cours, une validation ne laisse rien.
        ecrire(7, 1);
        a.clore(7, true, &Vide);
        assert!(a.lire().noeuds.is_empty());

        let premiere = a.commencer();
        ecrire(8, 10);
        a.noeud_cree(Origine::Ici, 8, neuf);
        assert_eq!(
            lire(premiere),
            (Some(Some(Value::Int64(10))), Some(false), true)
        );
        a.clore(8, true, &Vide);
        assert!(a.vides(), "validée, elle ne retient plus aucun écrivain");
        let seconde = a.commencer();
        ecrire(9, 20);
        a.clore(9, true, &Vide);
        // Chacune voit ce qui était validé à son début ; le présent, ce que portent les zones.
        assert_eq!(
            lire(premiere),
            (Some(Some(Value::Int64(10))), Some(false), true)
        );
        assert_eq!(lire(seconde), (Some(Some(Value::Int64(20))), None, true));
        assert_eq!(lire(u64::MAX), des_zones);
        assert_eq!(a.noeuds_des_autres(Lecteur::du_present(0)), []);

        // Une annulée ne compte pas, et une écriture hors transaction ne change pas le passé.
        ecrire(10, 30);
        a.clore(10, false, &Vide);
        ecrire(11, 30);
        a.ecrite_hors_transaction_noeud(id, &v, Some(&Value::Int64(31)));
        assert_eq!(lire(u64::MAX).0, Some(Some(Value::Int64(31))));
        assert_eq!(lire(seconde).0, Some(Some(Value::Int64(20))));
        a.clore(11, false, &Vide);

        a.finir(premiere, &Vide);
        assert_eq!(lire(seconde), (Some(Some(Value::Int64(20))), None, true));
        a.finir(seconde, &Vide);
        assert_eq!(lire(seconde), des_zones);
        let etat = a.lire();
        assert!(etat.noeuds.is_empty() && etat.validees.is_empty() && etat.instants.is_empty());
        assert!(etat.index.cles.is_empty() && etat.index.noeuds.is_empty());
        assert_eq!(etat.gardees, 0);
    }
}
