//! ── LE LECTEUR NE SERT QUE LE VALIDÉ (obrain#599) ───────────────────────────
//!
//! Une zone qu'un lecteur n'a pas écrite est projetée en PARTAGÉ (voir
//! `file::ZonePrivee`) : ce qu'un écrivain partagé vivant y pose, le lecteur le
//! voit aussitôt, transaction validée ou non. L'information « cette entité est en
//! attente » ne vit que dans la mémoire de l'écrivain et dans son WAL. Ce module
//! la relit là où elle est partagée : dans le WAL.
//!
//! ## Pourquoi c'est exact, et pas une course réduite
//!
//! L'écrivain déclare l'entité (`TxNoeudEnAttente`, `TxAreteEnAttente`) AVANT de
//! l'écrire dans la zone, et publie la fin du WAL (`fin_publiee`, registre
//! d'append) entre les deux. Le lecteur fait l'inverse : il lit l'enregistrement
//! PUIS compare la fin publiée à celle qu'il a déjà parcourue. S'il a vu
//! l'enregistrement, la déclaration est donc publiée, et il l'a lue avant de
//! rendre quoi que ce soit.
//!
//! ## Ce que ça coûte
//!
//! Rien pour un écrivain : il ne construit pas ce suivi. Pour un lecteur, deux
//! lectures atomiques par enregistrement lu, ou par bloc de 64 dans un balayage,
//! tant que rien n'a bougé ; quand le WAL a avancé, la lecture de ce qui a été
//! ajouté, une fois.
//!
//! ## Ce que ça ne couvre pas
//!
//! Les PROPRIÉTÉS, les étiquettes et les suppressions qu'une transaction ouverte
//! pose sur des entités déjà validées : c'est `suivi_pairs` (obrain#648). Un
//! écrivain au « group commit » armé (`OBRAIN_GROUP_COMMIT=1`, levier de mesure)
//! écrit la zone avant que sa déclaration ne quitte son tampon : elle n'est pas
//! lisible ici.

#![allow(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering, fence};
use std::time::{Duration, Instant};

use memmap2::{Mmap, MmapOptions};
use parking_lot::{Mutex, RwLock};

use crate::record::{EdgeRecord, NodeRecord, edge_flags, node_flags};
use crate::registres_partages::{Espace, RegistresPartages};
use crate::wal::WalPayload;
use crate::wal_io::WalReader;

/// Une page d'un fichier partagé, projetée en LECTURE SEULE : le lecteur n'a pas
/// le droit d'écrire dans la base, ni d'en créer un fichier.
struct PagePartagee(Mmap);

impl PagePartagee {
    fn ouvrir(chemin: &Path, taille: usize) -> Option<Self> {
        let fichier = File::open(chemin).ok()?;
        if fichier.metadata().ok()?.len() < taille as u64 {
            return None;
        }
        // SAFETY: ces fichiers (registre d'append, borne d'allocation) ont une
        // taille constante pour la vie de la base : aucun `set_len` ne les
        // raccourcit sous la projection.
        let page = unsafe { MmapOptions::new().len(taille).map(&fichier).ok()? };
        Some(Self(page))
    }

    fn mot(&self, decalage: usize) -> &AtomicU64 {
        assert!(decalage.is_multiple_of(8) && decalage + 8 <= self.0.len());
        // SAFETY: base alignée sur une page, décalage multiple de 8 et dans la
        // projection (vérifié ci-dessus). Le mot est écrit par d'AUTRES
        // projections, toujours atomiquement ; celle-ci ne fait que lire.
        unsafe { &*self.0.as_ptr().add(decalage).cast::<AtomicU64>() }
    }
}

/// Une entité que ce lecteur ne sert pas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cachee {
    /// Transaction qui l'a déclarée, tant qu'elle n'est pas close.
    tx: Option<u64>,
    /// Supprimée depuis (annulation, ou `DELETE` dans la même transaction). Elle
    /// reste cachée : la suppression est journalisée AVANT d'atteindre la zone, et
    /// une page que ce lecteur a figée ne la recevra jamais.
    supprimee: bool,
}

/// Les entités cachées d'une nature (nœuds ou arêtes).
struct Cachees<K> {
    par_id: HashMap<K, Cachee>,
    par_tx: HashMap<u64, Vec<K>>,
}

impl<K> Default for Cachees<K> {
    fn default() -> Self {
        Self {
            par_id: HashMap::new(),
            par_tx: HashMap::new(),
        }
    }
}

impl<K: Copy + Eq + Hash> Cachees<K> {
    fn declarer(&mut self, id: K, tx: u64) {
        self.par_id.insert(
            id,
            Cachee {
                tx: Some(tx),
                supprimee: false,
            },
        );
        self.par_tx.entry(tx).or_default().push(id);
    }

    fn supprimer(&mut self, id: K) {
        if let Some(c) = self.par_id.get_mut(&id) {
            c.supprimee = true;
        }
    }

    /// Une INSERTION est journalisée pour `id`. Celle d'une entité en attente suit
    /// sa déclaration et ne la découvre pas ; sur une entité supprimée, c'est un
    /// emplacement réutilisé par une création qui n'attend rien.
    fn inserer(&mut self, id: K) {
        if self.par_id.get(&id).is_some_and(|c| c.supprimee) {
            self.par_id.remove(&id);
        }
    }

    /// Une entité supprimée est réanimée : par la transaction qui l'a créée, elle
    /// redevient en attente ; après elle, elle est à tout le monde.
    fn reanimer(&mut self, id: K) {
        if let Some(c) = self.par_id.get_mut(&id)
            && c.supprimee
        {
            if c.tx.is_some() {
                c.supprimee = false;
            } else {
                self.par_id.remove(&id);
            }
        }
    }

    /// Fin de `tx`. Validée : ses entités encore vivantes se montrent. Les autres
    /// restent cachées et n'appartiennent plus à personne ; une annulation est
    /// close AVANT que ses créations soient supprimées.
    fn clore(&mut self, tx: u64, validee: bool) {
        for id in self.par_tx.remove(&tx).unwrap_or_default() {
            let Some(c) = self.par_id.get_mut(&id) else {
                continue;
            };
            if c.tx != Some(tx) {
                continue;
            }
            if validee && !c.supprimee {
                self.par_id.remove(&id);
            } else {
                c.tx = None;
            }
        }
    }
}

#[derive(Default)]
struct Etat {
    noeuds: Cachees<u32>,
    aretes: Cachees<u64>,
    /// Ajoutés pendant que les zones sont figées : un enregistrement à cheval sur
    /// une page figée et une page qui suit l'écrivain serait lu à moitié. Tus
    /// jusqu'au dégel.
    noeuds_sous_gel: HashSet<u32>,
    aretes_sous_gel: HashSet<u64>,
}

/// Au-delà, une file d'arêtes que personne ne vide est remplacée par un balayage.
const FILE_ARETES_MAX: usize = 1 << 20;

/// Au-delà, les trames qu'aucun décompte n'a vérifiées sont triées par âge.
const FILE_POSES_MAX: usize = 1 << 16;

/// Ce que les caches EN MÉMOIRE du lecteur ont à apprendre des écrivains. Ils sont
/// construits une fois (noms, têtes d'adjacence entrante) ; les zones, elles,
/// avancent sans eux.
#[derive(Default)]
struct Nouveautes {
    noms: [Vec<(u16, String)>; 3],
    /// `(destination, arête)`.
    aretes: Vec<(u32, u64)>,
    /// Un segment de WAL est parti sans avoir été lu : la file est incomplète.
    aretes_perdues: bool,
    poses_noeuds: HashMap<u32, Pose>,
    poses_aretes: HashMap<u64, Pose>,
}

/// Les arêtes que le cache des têtes entrantes doit prendre en compte.
pub(crate) enum AretesNouvelles {
    Liste(Vec<(u32, u64)>),
    /// La liste est incomplète : relire toute la zone.
    Toutes,
}

fn rang_noms(e: Espace) -> usize {
    match e {
        Espace::Labels => 0,
        Espace::Types => 1,
        Espace::Cles => 2,
    }
}

impl Etat {
    fn nombre(&self) -> usize {
        self.noeuds.par_id.len()
            + self.aretes.par_id.len()
            + self.noeuds_sous_gel.len()
            + self.aretes_sous_gel.len()
    }

    fn cache_noeud(&self, id: u32) -> bool {
        self.noeuds.par_id.contains_key(&id) || self.noeuds_sous_gel.contains(&id)
    }

    fn cache_arete(&self, id: u64) -> bool {
        self.aretes.par_id.contains_key(&id) || self.aretes_sous_gel.contains(&id)
    }

    fn sous_gel(&mut self, trame: &WalPayload) {
        match trame {
            WalPayload::NodeInsert { node_id, .. } | WalPayload::NodeInsertV3 { node_id, .. } => {
                self.noeuds_sous_gel.insert(*node_id);
            }
            WalPayload::EdgeInsert { edge_id, .. } => {
                self.aretes_sous_gel.insert(*edge_id);
            }
            _ => {}
        }
    }

    /// Applique une trame ; rend `true` si elle peut changer un COMPTE.
    fn appliquer(&mut self, trame: &WalPayload) -> bool {
        match trame {
            WalPayload::TxNoeudEnAttente { tx, node_id } => self.noeuds.declarer(*node_id, *tx),
            WalPayload::TxAreteEnAttente { tx, edge_id } => self.aretes.declarer(*edge_id, *tx),
            WalPayload::TxCommit { tx } => {
                self.noeuds.clore(*tx, true);
                self.aretes.clore(*tx, true);
            }
            WalPayload::TxAnnulee { tx } => {
                self.noeuds.clore(*tx, false);
                self.aretes.clore(*tx, false);
            }
            WalPayload::NodeDelete { node_id } => self.noeuds.supprimer(*node_id),
            WalPayload::EdgeDelete { edge_id } => self.aretes.supprimer(*edge_id),
            WalPayload::NodeInsert { node_id, .. } | WalPayload::NodeInsertV3 { node_id, .. } => {
                self.noeuds.inserer(*node_id);
            }
            WalPayload::NodeUpdate { node_id, flags, .. }
            | WalPayload::NodeUpdateV3 { node_id, flags, .. } => {
                if flags & node_flags::TOMBSTONED == 0 {
                    self.noeuds.reanimer(*node_id);
                }
            }
            WalPayload::EdgeInsert { edge_id, .. } => self.aretes.inserer(*edge_id),
            WalPayload::EdgeUpdate { edge_id, flags, .. } => {
                if flags & edge_flags::TOMBSTONED == 0 {
                    self.aretes.reanimer(*edge_id);
                }
            }
            _ => return false,
        }
        true
    }
}

/// Ce que l'ouverture a lu du WAL : le point d'où le suivi continue.
#[derive(Default)]
pub(crate) struct Amorce {
    /// Décalage qui suit la dernière trame entière lue.
    pub fin: u64,
    etat: Etat,
}

impl Amorce {
    pub(crate) fn de(en_vol: &crate::replay::EnVol) -> Self {
        let mut amorce = Self::default();
        for (tx, (noeuds, aretes)) in en_vol {
            for id in noeuds {
                amorce.etat.noeuds.declarer(*id, *tx);
            }
            for id in aretes {
                amorce.etat.aretes.declarer(*id, *tx);
            }
        }
        amorce
    }

    /// Une trame de plus, au même automate que le suivi : une création annulée reste
    /// cachée, sa suppression est journalisée AVANT d'atteindre la zone.
    pub(crate) fn lire(&mut self, trame: &WalPayload, fin: u64) {
        self.etat.appliquer(trame);
        self.fin = fin;
    }
}

/// Ce que les zones doivent finir par porter d'une trame.
#[derive(Clone, Copy, Debug)]
struct Pose {
    vivant: bool,
    /// Nœud : ses étiquettes, quand la trame les donne.
    etiquettes: Option<u64>,
    /// (obrain#594) Et l'ensemble de celles qui n'ont pas de bit.
    ensemble: Option<u32>,
    depuis: Instant,
}

/// Une trame dont l'écriture ne vient jamais (écrivain tué entre les deux) cesse
/// d'être attendue.
const ATTENTE_POSE: Duration = Duration::from_secs(1);

/// Les zones ne sont pas figées, le rejeu n'a rien écrit en privé.
const GEL_AUCUN: u8 = 0;
/// Figées : à rendre au fichier dès qu'un pair écrit.
const GEL_PROVISOIRE: u8 = 1;
/// Figées pour de bon : l'ouverture y a remis les valeurs d'avant d'une
/// transaction ouverte (obrain#164), que le fichier n'a pas.
const GEL_DEFINITIF: u8 = 2;

/// Où l'on en est dans un WAL que d'autres écrivent, et ce qui dit s'il a avancé.
pub(crate) struct CurseurWal {
    wal: PathBuf,
    /// Le registre d'append, dès qu'un écrivain partagé l'a créé.
    registre: OnceLock<PagePartagee>,
    /// La borne d'allocation : tout écrivain y publie à son ouverture. C'est ce
    /// qui dit, sans appel système, qu'un registre a pu apparaître.
    borne: Option<PagePartagee>,
    publications_vues: AtomicU64,
    generation_vue: AtomicU64,
    fin_vue: AtomicU64,
    /// Ce que le registre disait à la construction : `(génération, fin publiée)`.
    dit_au_depart: Option<(u64, u64)>,
    /// Jusqu'où l'ouverture d'un lecteur a lu le FICHIER, quand personne n'écrivait. Ce que dit
    /// le registre est alors ce qu'un mort en a laissé : sa dernière trame peut manquer, et un
    /// écrivain exclusif écrit sans le tenir, ou le retire. Fait foi tant que rien n'y change.
    fichier_lu: AtomicU64,
}

/// `fichier_lu` ne dit rien.
const RIEN_LU: u64 = u64::MAX;

/// Ce qui s'est ajouté depuis la dernière lecture.
pub(crate) struct Suite {
    /// `lecteur` part du début du segment, et ce qui le précédait n'a pas été lu en entier.
    pub(crate) neuf: bool,
    pub(crate) lecteur: WalReader,
    pub(crate) generation: u64,
    pub(crate) fin: u64,
}

impl CurseurWal {
    /// Au début du segment courant.
    pub(crate) fn nouveau(wal: PathBuf, borne: &Path) -> Self {
        let borne = PagePartagee::ouvrir(borne, crate::borne_allocation::TAILLE as usize);
        // Les publications AVANT le registre : un écrivain qui s'ouvre entre les
        // deux lectures sera vu au premier contrôle.
        let publications = borne.as_ref().map_or(0, Self::publications);
        let mut curseur = Self {
            wal,
            registre: OnceLock::new(),
            borne,
            publications_vues: AtomicU64::new(publications),
            generation_vue: AtomicU64::new(0),
            fin_vue: AtomicU64::new(0),
            dit_au_depart: None,
            fichier_lu: AtomicU64::new(RIEN_LU),
        };
        if let Some(r) = curseur.ouvrir_registre() {
            let generation = Self::generation(&r);
            curseur.generation_vue.store(generation, Ordering::Release);
            curseur.dit_au_depart = Some((generation, Self::fin(&r)));
            let _ = curseur.registre.set(r);
        }
        curseur
    }

    fn publications(borne: &PagePartagee) -> u64 {
        borne
            .mot(crate::borne_allocation::OFF_PUBLICATIONS)
            .load(Ordering::Acquire)
    }

    fn generation(registre: &PagePartagee) -> u64 {
        registre
            .mot(crate::wal_registre::OFF_GENERATION)
            .load(Ordering::Acquire)
    }

    fn fin(registre: &PagePartagee) -> u64 {
        registre
            .mot(crate::wal_registre::OFF_FIN_PUBLIEE)
            .load(Ordering::Acquire)
    }

    fn ouvrir_registre(&self) -> Option<PagePartagee> {
        let page = PagePartagee::ouvrir(
            &crate::wal_registre::chemin_registre(&self.wal),
            crate::wal_registre::TAILLE,
        )?;
        (page
            .mot(crate::wal_registre::OFF_MAGIE)
            .load(Ordering::Acquire)
            == crate::wal_registre::MAGIE)
            .then_some(page)
    }

    /// L'ouverture a lu le fichier jusqu'à `fin`, et aucun écrivain ne vivait.
    pub(crate) fn fichier_lu(&self, fin: u64) {
        self.fichier_lu.store(fin, Ordering::Release);
    }

    /// Jusqu'où lire : la fin publiée, ou celle du fichier si personne n'écrit depuis l'ouverture.
    #[inline]
    fn fin_a_lire(&self, registre: &PagePartagee) -> u64 {
        let lu = self.fichier_lu.load(Ordering::Acquire);
        if lu == RIEN_LU {
            return Self::fin(registre);
        }
        self.fin_depuis_l_ouverture(registre, lu)
    }

    #[cold]
    fn fin_depuis_l_ouverture(&self, registre: &PagePartagee, lu: u64) -> u64 {
        let dit = (Self::generation(registre), Self::fin(registre));
        if self.dit_au_depart == Some(dit) {
            return lu;
        }
        // Quelqu'un écrit : ce qu'il publie fait foi désormais.
        self.fichier_lu.store(RIEN_LU, Ordering::Release);
        dit.1
    }

    #[inline]
    pub(crate) fn a_jour(&self) -> bool {
        let vue = self.fin_vue.load(Ordering::Acquire);
        if let Some(r) = self.registre.get() {
            Self::generation(r) == self.generation_vue.load(Ordering::Acquire)
                && self.fin_a_lire(r) == vue
        } else {
            self.reste_du_fichier(vue).is_none()
                && self.borne.as_ref().is_none_or(|b| {
                    Self::publications(b) == self.publications_vues.load(Ordering::Acquire)
                })
        }
    }

    /// Sans registre, ce que l'ouverture a lu du fichier et que ce curseur n'a pas encore vu.
    #[inline]
    fn reste_du_fichier(&self, vue: u64) -> Option<u64> {
        let lu = self.fichier_lu.load(Ordering::Acquire);
        (lu != RIEN_LU && lu > vue).then_some(lu)
    }

    /// Ce qui s'est ajouté, ou `None` si rien. Une seule lecture à la fois :
    /// l'appelant tient son verrou, applique, puis appelle [`Self::avancer`].
    pub(crate) fn lire(&self) -> Option<Suite> {
        if self.a_jour() {
            return None;
        }
        let registre = if let Some(r) = self.registre.get() {
            r
        } else {
            let publications = self.borne.as_ref().map_or(0, Self::publications);
            let Some(r) = self.ouvrir_registre() else {
                self.publications_vues
                    .store(publications, Ordering::Release);
                let debut = self.fin_vue.load(Ordering::Acquire);
                return self.reste_du_fichier(debut).map(|fin| Suite {
                    neuf: false,
                    lecteur: WalReader::depuis_octets(lire_plage(&self.wal, debut, fin)),
                    generation: self.generation_vue.load(Ordering::Acquire),
                    fin,
                });
            };
            self.registre.get_or_init(|| r)
        };
        let mut essais = 0;
        loop {
            let generation = Self::generation(registre);
            let fin = self.fin_a_lire(registre);
            let debut = self.fin_vue.load(Ordering::Acquire);
            let change = generation != self.generation_vue.load(Ordering::Acquire);
            let neuf = if change {
                // Lu jusqu'au bout, le segment vidé n'a rien emporté.
                registre
                    .mot(crate::wal_registre::OFF_SEGMENT_VIDE)
                    .load(Ordering::Acquire)
                    != crate::wal_registre::segment_vide(generation, debut)
                    || generation != self.generation_vue.load(Ordering::Acquire) + 1
            } else {
                fin < debut
            };
            let debut = if change || neuf { 0 } else { debut };
            let octets = lire_plage(&self.wal, debut, fin);
            let complet = octets.len() as u64 == fin - debut;
            if essais >= ESSAIS_LECTURE {
                // Le fichier est plus court que ce qui est publié : une troncature est en
                // cours, ou un écrivain exclusif a tronqué depuis, sans tenir le registre.
                // Ce qui manque est perdu, et c'est dit. Mais c'est lu : une troncature qui
                // s'achève change la génération, et tout sera relu ; l'écrivain exclusif,
                // lui, ne changera plus rien, et chaque lecture attendrait ici.
                return Some(Suite {
                    neuf: true,
                    lecteur: WalReader::depuis_octets(Vec::new()),
                    generation,
                    fin,
                });
            }
            if complet && Self::generation(registre) == generation {
                return Some(Suite {
                    neuf,
                    lecteur: WalReader::depuis_octets(octets),
                    generation,
                    fin,
                });
            }
            essais += 1;
            std::thread::sleep(Duration::from_micros(50));
        }
    }

    /// Ce qu'une [`Suite`] portait est appliqué.
    pub(crate) fn avancer(&self, generation: u64, fin: u64) {
        self.generation_vue.store(generation, Ordering::Release);
        self.fin_vue.store(fin, Ordering::Release);
    }

    pub(crate) fn fin_publiee(&self) -> Option<u64> {
        self.registre.get().map(Self::fin)
    }

    /// Ce processus vient d'écrire `[debut, fin)` : rien à y apprendre. Sans effet si
    /// un pair a écrit entre-temps, tout sera relu dans l'ordre.
    pub(crate) fn passer_les_notres(&self, debut: u64, fin: u64) {
        let _ = self
            .fin_vue
            .compare_exchange(debut, fin, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// Suivi du WAL d'un écrivain partagé, par un lecteur.
pub(crate) struct SuiviLecteur {
    curseur: CurseurWal,
    zone_noeuds: PathBuf,
    zone_aretes: PathBuf,
    /// La génération relevée avant de lire le WAL à l'ouverture.
    generation_ouverture: AtomicU64,
    etat: RwLock<Etat>,
    /// `true` dès qu'il y a une entité cachée : évite le verrou de `etat`.
    cachees: AtomicUsize,
    parcours: Mutex<()>,
    comptes_perimes: AtomicBool,
    nouveautes: Mutex<Nouveautes>,
    noms: OnceLock<RegistresPartages>,
    noms_a_prendre: [AtomicBool; 3],
    aretes_a_prendre: AtomicBool,
    /// Bornes de balayage journalisées par les écrivains (exclusives).
    borne_noeuds: AtomicU64,
    borne_aretes: AtomicU64,
    /// Un pair a écrit depuis l'ouverture, ou des arêtes sont en attente : les
    /// colonnes de degrés, que l'écrivain tient à jour EN PLACE pour lui, ne
    /// disent plus ce que ce lecteur sert.
    degres_incertains: AtomicBool,
    gel: AtomicU8,
    restauration: AtomicBool,
    /// Le WAL a avancé depuis l'ouverture.
    a_bouge: AtomicBool,
}

impl std::fmt::Debug for SuiviLecteur {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SuiviLecteur")
            .field("wal", &self.curseur.wal)
            .field("fin_vue", &self.curseur.fin_vue)
            .field("cachees", &self.cachees)
            .finish_non_exhaustive()
    }
}

/// Combien de fois relire un WAL dont le fichier et le registre se contredisent
/// (troncature en cours) avant de s'en tenir à ce qui est lisible. Un écrivain
/// tué au milieu de sa troncature ne doit pas bloquer le lecteur.
const ESSAIS_LECTURE: u32 = 200;

impl SuiviLecteur {
    /// À construire AVANT de lire le WAL : la génération relevée ici dit si une
    /// troncature est passée pendant l'ouverture ([`Self::troncature_depuis_l_ouverture`]).
    pub(crate) fn nouveau(
        wal: PathBuf,
        zone_noeuds: PathBuf,
        zone_aretes: PathBuf,
        borne: &Path,
    ) -> Self {
        let curseur = CurseurWal::nouveau(wal, borne);
        let generation = curseur.generation_vue.load(Ordering::Acquire);
        Self {
            curseur,
            zone_noeuds,
            zone_aretes,
            generation_ouverture: AtomicU64::new(generation),
            etat: RwLock::new(Etat::default()),
            cachees: AtomicUsize::new(0),
            parcours: Mutex::new(()),
            comptes_perimes: AtomicBool::new(false),
            nouveautes: Mutex::new(Nouveautes::default()),
            noms: OnceLock::new(),
            noms_a_prendre: Default::default(),
            aretes_a_prendre: AtomicBool::new(false),
            borne_noeuds: AtomicU64::new(0),
            borne_aretes: AtomicU64::new(0),
            degres_incertains: AtomicBool::new(false),
            gel: AtomicU8::new(GEL_AUCUN),
            restauration: AtomicBool::new(false),
            a_bouge: AtomicBool::new(false),
        }
    }

    /// Reprend où le rejeu de l'ouverture s'est arrêté.
    ///
    /// L'ouverture lit déjà des zones, donc suit déjà le WAL : ce qu'elle en a retenu
    /// est REMPLACÉ. L'amorce peut s'arrêter plus loin, après la validation d'un nœud
    /// dont seule la déclaration avait été lue ; gardée, celle-ci le cacherait pour
    /// toujours.
    pub(crate) fn amorcer(&self, amorce: Amorce) {
        let _seul = self.parcours.lock();
        let mut etat = self.etat.write();
        *etat = amorce.etat;
        self.cachees.store(etat.nombre(), Ordering::Release);
        self.degres_incertains
            .fetch_or(!etat.aretes.par_id.is_empty(), Ordering::AcqRel);
        self.comptes_perimes.store(true, Ordering::Release);
        // L'amorce est du segment d'ouverture. S'il a été tronqué depuis, le prochain
        // parcours repart du début.
        self.curseur.generation_vue.store(
            self.generation_ouverture.load(Ordering::Acquire),
            Ordering::Release,
        );
        self.curseur.fin_vue.store(amorce.fin, Ordering::Release);
        // L'ouverture a suivi le WAL avant de le rejouer : ce qu'elle y a vu bouger est dans ce
        // que le rejeu vient de figer. Rendre ces zones au fichier perdrait ce qu'il n'a pas.
        self.a_bouge.store(false, Ordering::Release);
    }

    /// Le rejeu de l'ouverture a lu le fichier jusqu'à `fin` : ce suivi du WAL et `autre`,
    /// celui des transactions, ne s'arrêtent pas avant.
    pub(crate) fn fichier_lu(&self, fin: u64, autre: Option<&CurseurWal>) {
        for curseur in std::iter::once(&self.curseur).chain(autre) {
            curseur.fichier_lu(fin);
        }
    }

    /// La fin que les écrivains ont publiée. Sans registre, personne ne publie : tout.
    pub(crate) fn fin_publiee(&self) -> u64 {
        self.curseur.fin_publiee().unwrap_or(u64::MAX)
    }

    /// Le WAL a-t-il été tronqué depuis la construction de ce suivi ? Un registre
    /// apparu depuis part de la génération 0, celle que l'on suppose sans lui.
    pub(crate) fn troncature_depuis_l_ouverture(&self) -> bool {
        self.synchroniser();
        self.curseur.registre.get().is_some_and(|r| {
            CurseurWal::generation(r) != self.generation_ouverture.load(Ordering::Acquire)
        })
    }

    /// Prend connaissance de ce que les écrivains ont journalisé.
    #[inline]
    pub(crate) fn synchroniser(&self) {
        if !self.curseur.a_jour() {
            self.parcourir();
        }
    }

    /// Les comptes ont-ils pu changer depuis le dernier appel ?
    pub(crate) fn comptes_perimes(&self) -> bool {
        self.synchroniser();
        self.comptes_perimes.load(Ordering::Acquire)
    }

    /// À appeler AVANT de recompter : ce qui arrive pendant le décompte le
    /// périmera de nouveau.
    pub(crate) fn recomptage_commence(&self) {
        self.comptes_perimes.store(false, Ordering::Release);
    }

    pub(crate) fn recomptage_echoue(&self) {
        self.comptes_perimes.store(true, Ordering::Release);
    }

    #[cold]
    fn parcourir(&self) {
        let _seul = self.parcours.lock();
        let Some(suite) = self.curseur.lire() else {
            return;
        };
        let neuf = suite.neuf;
        let mut etat = self.etat.write();
        let anciennes = neuf.then(|| std::mem::take(&mut *etat));
        let gel = self.gel.load(Ordering::Acquire);
        let mut change = neuf;
        let mut nouveautes = self.nouveautes.lock();
        if neuf {
            self.segment_perdu(&mut nouveautes);
        }
        for trame in suite.lecteur.iter_from(0) {
            let Ok((rec, _, _)) = trame else { break };
            change |= etat.appliquer(&rec.payload);
            if gel != GEL_AUCUN {
                etat.sous_gel(&rec.payload);
            }
            attendre_pose(&rec.payload, &mut nouveautes);
            self.retenir(&rec.payload, &mut nouveautes);
        }
        if let Some(anciennes) = anciennes {
            self.reprendre_cachees(anciennes, &mut etat);
        }
        self.cachees.store(etat.nombre(), Ordering::Release);
        if change {
            self.comptes_perimes.store(true, Ordering::Release);
        }
        // Personne ne demande de compte : les trames posées depuis longtemps
        // n'ont pas à s'accumuler.
        if nouveautes.poses_noeuds.len() + nouveautes.poses_aretes.len() > FILE_POSES_MAX {
            let recente = |p: &Pose| p.depuis.elapsed() < ATTENTE_POSE;
            nouveautes.poses_noeuds.retain(|_, p| recente(p));
            nouveautes.poses_aretes.retain(|_, p| recente(p));
        }
        drop(nouveautes);
        drop(etat);
        self.a_bouge.store(true, Ordering::Release);
        self.curseur.avancer(suite.generation, suite.fin);
    }

    /// Un écrivain partagé tient-il cette base ouverte ? Chacun prend un
    /// emplacement du registre à son ouverture. `false` si rien ne le prouve
    /// (table pleine, plateforme sans preuve de vie).
    pub(crate) fn ecrivain_vivant(&self) -> bool {
        use crate::wal_presence::{EtatProcessus, etat_processus};
        use crate::wal_registre::{
            EMP_DEMARRAGE, EMP_PID, NB_EMPLACEMENTS, OFF_EMPLACEMENTS, TAILLE_EMPLACEMENT,
        };
        let Some(r) = self.curseur.registre.get() else {
            return false;
        };
        (0..NB_EMPLACEMENTS).any(|i| {
            let mot = |champ| {
                r.mot(OFF_EMPLACEMENTS + i * TAILLE_EMPLACEMENT + champ)
                    .load(Ordering::Acquire)
            };
            let pid = mot(EMP_PID);
            pid != 0 && etat_processus(pid, mot(EMP_DEMARRAGE)) == EtatProcessus::Vivant
        })
    }

    /// L'ouverture a remis en privé les valeurs d'avant d'une transaction ouverte.
    pub(crate) fn noter_restauration(&self) {
        self.restauration.store(true, Ordering::Release);
    }

    pub(crate) fn noter_gel(&self, figees: bool) {
        let gel = match (figees, self.restauration.load(Ordering::Acquire)) {
            (false, _) => GEL_AUCUN,
            (true, false) => GEL_PROVISOIRE,
            (true, true) => GEL_DEFINITIF,
        };
        self.gel.store(gel, Ordering::Release);
    }

    /// Un pair écrit-il alors que des zones sont figées ? Le WAL n'avance que sous
    /// un écrivain vivant.
    #[inline]
    pub(crate) fn a_degeler(&self) -> bool {
        if self.gel.load(Ordering::Acquire) != GEL_PROVISOIRE {
            return false;
        }
        self.synchroniser();
        self.a_bouge.load(Ordering::Acquire)
    }

    /// `rendues` : les zones suivent le fichier. Sinon elles restent figées, et ce
    /// qui s'ajoute reste tu.
    pub(crate) fn degel(&self, rendues: bool) {
        if !rendues {
            self.gel.store(GEL_DEFINITIF, Ordering::Release);
            return;
        }
        let mut etat = self.etat.write();
        self.gel.store(GEL_AUCUN, Ordering::Release);
        etat.noeuds_sous_gel.clear();
        etat.aretes_sous_gel.clear();
        self.cachees.store(etat.nombre(), Ordering::Release);
        self.comptes_perimes.store(true, Ordering::Release);
    }

    /// Les trames retenues sont-elles dans les zones ? `lire_*` rend
    /// l'enregistrement brut. Oublie celles qui y sont, et celles qu'on n'attend plus.
    pub(crate) fn verifier_poses(
        &self,
        lire_noeud: impl Fn(u32) -> Option<NodeRecord>,
        lire_arete: impl Fn(u64) -> Option<EdgeRecord>,
    ) -> bool {
        let (noeuds, aretes) = {
            let mut n = self.nouveautes.lock();
            (
                std::mem::take(&mut n.poses_noeuds),
                std::mem::take(&mut n.poses_aretes),
            )
        };
        let attendue = |p: &Pose| p.depuis.elapsed() < ATTENTE_POSE;
        let noeuds: Vec<_> = (noeuds.into_iter())
            .filter(|(id, p)| {
                let posee = lire_noeud(*id).is_some_and(|r| {
                    r.is_live() == p.vivant
                        && p.etiquettes.is_none_or(|e| e == r.label_bitset)
                        && p.ensemble.is_none_or(|e| e == r.ensemble)
                });
                !posee && attendue(p)
            })
            .collect();
        let aretes: Vec<_> = (aretes.into_iter())
            .filter(|(id, p)| {
                let posee = lire_arete(*id).is_some_and(|r| {
                    (r.src != 0 && r.flags & edge_flags::TOMBSTONED == 0) == p.vivant
                });
                !posee && attendue(p)
            })
            .collect();
        let toutes = noeuds.is_empty() && aretes.is_empty();
        let mut n = self.nouveautes.lock();
        // Une trame plus récente sur le même emplacement a le dernier mot.
        for (id, p) in noeuds {
            let pose = n.poses_noeuds.entry(id).or_insert(p);
            pose.ensemble = pose.ensemble.or(p.ensemble);
        }
        for (id, p) in aretes {
            n.poses_aretes.entry(id).or_insert(p);
        }
        toutes
    }

    /// Range ce qu'une trame apprend aux caches en mémoire.
    fn retenir(&self, trame: &WalPayload, nouveautes: &mut Nouveautes) {
        let (espace, indice, nom) = match trame {
            WalPayload::NodeInsert { node_id, .. } | WalPayload::NodeInsertV3 { node_id, .. } => {
                self.borne_noeuds
                    .fetch_max(u64::from(*node_id) + 1, Ordering::AcqRel);
                return;
            }
            WalPayload::EdgeInsert { edge_id, dst, .. } => {
                self.borne_aretes.fetch_max(edge_id + 1, Ordering::AcqRel);
                self.degres_incertains.store(true, Ordering::Release);
                if nouveautes.aretes.len() < FILE_ARETES_MAX {
                    nouveautes.aretes.push((*dst, *edge_id));
                } else {
                    nouveautes.aretes_perdues = true;
                }
                self.aretes_a_prendre.store(true, Ordering::Release);
                return;
            }
            WalPayload::EdgeDelete { .. } | WalPayload::NodeDelete { .. } => {
                self.degres_incertains.store(true, Ordering::Release);
                return;
            }
            WalPayload::LabelIntern { label_id, name } => (Espace::Labels, *label_id, name),
            WalPayload::EdgeTypeIntern { type_id, name } => (Espace::Types, *type_id, name),
            WalPayload::KeyIntern { key_id, name } => (Espace::Cles, *key_id, name),
            _ => return,
        };
        let rang = rang_noms(espace);
        nouveautes.noms[rang].push((indice, nom.clone()));
        self.noms_a_prendre[rang].store(true, Ordering::Release);
    }

    /// Un segment est parti sans avoir été lu jusqu'au bout. Ce qu'il apprenait se
    /// relit ailleurs : les bornes dans la borne d'allocation, les noms dans la
    /// table partagée, les arêtes dans leur zone.
    fn segment_perdu(&self, nouveautes: &mut Nouveautes) {
        if let Some(b) = &self.curseur.borne {
            // La borne est RÉSERVÉE, en avance sur l'écrit : le fichier la plafonne.
            let releve = |decalage, zone: &Path, taille: usize| {
                let couverts = std::fs::metadata(zone).map_or(0, |m| m.len() / taille as u64);
                b.mot(decalage).load(Ordering::Acquire).min(couverts)
            };
            self.borne_noeuds.fetch_max(
                releve(
                    crate::borne_allocation::OFF_NOEUD,
                    &self.zone_noeuds,
                    NodeRecord::SIZE,
                ),
                Ordering::AcqRel,
            );
            self.borne_aretes.fetch_max(
                releve(
                    crate::borne_allocation::OFF_ARETE,
                    &self.zone_aretes,
                    EdgeRecord::SIZE,
                ),
                Ordering::AcqRel,
            );
        }
        for a in &self.noms_a_prendre {
            a.store(true, Ordering::Release);
        }
        nouveautes.aretes_perdues = true;
        self.aretes_a_prendre.store(true, Ordering::Release);
        self.degres_incertains.store(true, Ordering::Release);
    }

    pub(crate) fn borne_noeuds(&self) -> u64 {
        self.borne_noeuds.load(Ordering::Acquire)
    }

    pub(crate) fn borne_aretes(&self) -> u64 {
        self.borne_aretes.load(Ordering::Acquire)
    }

    /// Les degrés se comptent en parcourant, jusqu'à la fermeture.
    pub(crate) fn douter_des_degres(&self) {
        self.degres_incertains.store(true, Ordering::Release);
    }

    /// Les colonnes de degrés sont-elles hors d'usage pour ce lecteur ?
    pub(crate) fn degres_incertains(&self) -> bool {
        self.synchroniser();
        self.degres_incertains.load(Ordering::Acquire)
    }

    /// Des noms ont-ils été internés par un pair depuis le dernier appel à
    /// [`Self::prendre_noms`] ?
    #[inline]
    pub(crate) fn noms_a_prendre(&self, e: Espace) -> bool {
        self.synchroniser();
        self.noms_a_prendre[rang_noms(e)].load(Ordering::Acquire)
    }

    /// Les noms lus dans le WAL. La table partagée, elle, se relit à côté : elle
    /// porte aussi ceux d'un segment perdu.
    pub(crate) fn prendre_noms(&self, e: Espace) -> Vec<(u16, String)> {
        let rang = rang_noms(e);
        let mut n = self.nouveautes.lock();
        self.noms_a_prendre[rang].store(false, Ordering::Release);
        std::mem::take(&mut n.noms[rang])
    }

    /// La table de noms que les écrivains partagent, si elle existe.
    pub(crate) fn table_des_noms(&self) -> Option<&RegistresPartages> {
        if let Some(t) = self.noms.get() {
            return Some(t);
        }
        let table = RegistresPartages::ouvrir_lecture(self.curseur.wal.parent()?)?;
        Some(self.noms.get_or_init(|| table))
    }

    #[inline]
    pub(crate) fn aretes_a_prendre(&self) -> bool {
        self.synchroniser();
        self.aretes_a_prendre.load(Ordering::Acquire)
    }

    pub(crate) fn prendre_aretes(&self) -> AretesNouvelles {
        let mut n = self.nouveautes.lock();
        self.aretes_a_prendre.store(false, Ordering::Release);
        let liste = std::mem::take(&mut n.aretes);
        if std::mem::take(&mut n.aretes_perdues) {
            AretesNouvelles::Toutes
        } else {
            AretesNouvelles::Liste(liste)
        }
    }

    /// Rend des arêtes dont l'enregistrement n'est pas encore dans la zone.
    pub(crate) fn rendre_aretes(&self, liste: Vec<(u32, u64)>) {
        if liste.is_empty() {
            return;
        }
        let mut n = self.nouveautes.lock();
        n.aretes.extend(liste);
        self.aretes_a_prendre.store(true, Ordering::Release);
    }

    /// Le WAL a été tronqué : aucune transaction n'était en vol à cet instant
    /// (`checkpoint` refuse sinon), et ce qui a clos les nôtres est parti avec
    /// lui. Le FICHIER de zone tranche : vivante, l'entité a été validée ;
    /// supprimée, elle l'a été, et reste cachée au cas où ce lecteur en
    /// garderait une page figée.
    fn reprendre_cachees(&self, anciennes: Etat, etat: &mut Etat) {
        etat.noeuds_sous_gel.extend(anciennes.noeuds_sous_gel);
        etat.aretes_sous_gel.extend(anciennes.aretes_sous_gel);
        let supprimee = Cachee {
            tx: None,
            supprimee: true,
        };
        for id in anciennes.noeuds.par_id.into_keys() {
            let vivante = lire_enregistrement::<NodeRecord>(&self.zone_noeuds, u64::from(id))
                .is_some_and(|r| r.is_live());
            if !vivante {
                etat.noeuds.par_id.entry(id).or_insert(supprimee);
            }
        }
        for id in anciennes.aretes.par_id.into_keys() {
            let vivante = lire_enregistrement::<EdgeRecord>(&self.zone_aretes, id)
                .is_some_and(|r| r.flags & edge_flags::TOMBSTONED == 0);
            if !vivante {
                etat.aretes.par_id.entry(id).or_insert(supprimee);
            }
        }
    }

    /// Des enregistrements VIENNENT d'être copiés : sont-ils tous à servir ? `true`
    /// évite la question par enregistrement ; `false` ne dit rien de chacun.
    #[inline]
    pub(crate) fn rien_a_taire(&self) -> bool {
        fence(Ordering::Acquire);
        self.synchroniser();
        self.cachees.load(Ordering::Acquire) == 0
    }

    /// Ce nœud, dont l'enregistrement VIENT d'être lu, est-il à taire ?
    #[inline]
    pub(crate) fn tait_noeud(&self, id: u32) -> bool {
        // La lecture de l'enregistrement précède celle de la fin publiée : c'est
        // l'ordre dont dépend la preuve (voir l'en-tête du module).
        fence(Ordering::Acquire);
        self.synchroniser();
        self.cachees.load(Ordering::Acquire) != 0 && self.etat.read().cache_noeud(id)
    }

    /// Pendant de [`Self::tait_noeud`] pour une arête.
    #[inline]
    pub(crate) fn tait_arete(&self, id: u64) -> bool {
        fence(Ordering::Acquire);
        self.synchroniser();
        self.cachees.load(Ordering::Acquire) != 0 && self.etat.read().cache_arete(id)
    }
}

/// Retient ce qu'une trame écrira dans une zone (voir [`SuiviLecteur::verifier_poses`]).
fn attendre_pose(trame: &WalPayload, nouveautes: &mut Nouveautes) {
    let noeud = |flags: u16| flags & node_flags::TOMBSTONED == 0;
    let depuis = Instant::now();
    let (id, vivant, etiquettes) = match trame {
        WalPayload::NodeInsert {
            node_id,
            label_bitset,
        }
        | WalPayload::NodeInsertV3 {
            node_id,
            label_bitset,
            ..
        } => (*node_id, true, Some(*label_bitset)),
        WalPayload::NodeUpdate {
            node_id,
            label_bitset,
            flags,
            ..
        }
        | WalPayload::NodeUpdateV3 {
            node_id,
            label_bitset,
            flags,
            ..
        } => (*node_id, noeud(*flags), Some(*label_bitset)),
        // Suit la trame du nœud, dans le même lot.
        WalPayload::EnsembleNoeud { node_id, ensemble } => {
            if let Some(pose) = nouveautes.poses_noeuds.get_mut(node_id) {
                pose.ensemble = Some(*ensemble);
            }
            return;
        }
        WalPayload::NodeDelete { node_id } => (*node_id, false, None),
        WalPayload::EdgeInsert { edge_id, .. } | WalPayload::EdgeDelete { edge_id } => {
            let pose = Pose {
                vivant: matches!(trame, WalPayload::EdgeInsert { .. }),
                etiquettes: None,
                ensemble: None,
                depuis,
            };
            nouveautes.poses_aretes.insert(*edge_id, pose);
            return;
        }
        _ => return,
    };
    let pose = Pose {
        vivant,
        etiquettes,
        // Ce que la trame ne dit pas n'a pas changé.
        ensemble: (nouveautes.poses_noeuds.get(&id)).and_then(|p| p.ensemble),
        depuis,
    };
    nouveautes.poses_noeuds.insert(id, pose);
}

/// Les octets `[debut, fin)` du fichier, ou moins s'il est plus court.
fn lire_plage(chemin: &Path, debut: u64, fin: u64) -> Vec<u8> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut octets = Vec::new();
    if fin <= debut {
        return octets;
    }
    if let Ok(mut f) = File::open(chemin)
        && f.seek(SeekFrom::Start(debut)).is_ok()
    {
        let _ = f.take(fin - debut).read_to_end(&mut octets);
    }
    octets
}

/// L'enregistrement `slot` tel que le FICHIER le porte (le cache de pages, donc
/// l'écrivain), et non la projection de ce lecteur.
fn lire_enregistrement<T: bytemuck::Pod>(zone: &Path, slot: u64) -> Option<T> {
    let taille = std::mem::size_of::<T>() as u64;
    let debut = slot.checked_mul(taille)?;
    let octets = lire_plage(zone, debut, debut + taille);
    bytemuck::try_pod_read_unaligned(&octets).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Un WAL plus court que ce que le registre publie : la troncature est en cours. Ce
    /// qui manque est perdu, et le curseur ne doit pas faire comme s'il l'avait lu.
    #[test]
    fn un_segment_ampute_est_dit_perdu() {
        use crate::wal_registre::RegistreAppend;
        let td = tempfile::tempdir().unwrap();
        let wal = td.path().join("substrate.wal");
        std::fs::write(&wal, vec![0u8; 100]).unwrap();
        let registre = RegistreAppend::ouvrir(&wal, 100, 0).unwrap();
        let borne = crate::borne_allocation::BorneAllocation::chemin_pour(td.path());
        let curseur = CurseurWal::nouveau(wal.clone(), &borne);
        let suite = curseur.lire().expect("cent octets à lire");
        assert!(suite.neuf || suite.fin == 100);
        curseur.avancer(suite.generation, suite.fin);
        assert!(curseur.a_jour());
        registre.publier_la_fin(200);
        let suite = curseur.lire().expect("cent de plus, absents du fichier");
        assert!(suite.neuf, "ce qui manque est perdu");
        curseur.avancer(suite.generation, suite.fin);
        assert!(curseur.a_jour(), "rien de plus à attendre de cet état");
        registre.fin_publiee().store(50, Ordering::Release);
        let suite = curseur.lire().expect("le segment suivant");
        assert!(suite.neuf && suite.fin == 50);
    }

    /// Personne n'écrit : le fichier dit où finit le WAL, pas le registre qu'un mort a laissé en
    /// deçà ou au-delà, ni son absence. Dès que quelqu'un écrit, ce qu'il publie fait foi.
    #[test]
    fn le_fichier_fait_foi_tant_que_personne_n_ecrit() {
        use crate::wal_registre::RegistreAppend;
        for publiee in [100, 200] {
            let td = tempfile::tempdir().unwrap();
            let wal = td.path().join("substrate.wal");
            std::fs::write(&wal, vec![0u8; 140]).unwrap();
            let registre = RegistreAppend::ouvrir(&wal, publiee, 0).unwrap();
            let borne = crate::borne_allocation::BorneAllocation::chemin_pour(td.path());
            let curseur = CurseurWal::nouveau(wal.clone(), &borne);
            curseur.fichier_lu(140);
            let suite = curseur.lire().expect("tout le fichier");
            assert_eq!((suite.neuf, suite.fin), (false, 140), "publiée {publiee}");
            curseur.avancer(suite.generation, suite.fin);
            assert!(curseur.a_jour(), "publiée {publiee}");
            std::fs::write(&wal, vec![0u8; 180]).unwrap();
            registre.ouvrir_une_generation(None);
            registre.fin_publiee().store(180, Ordering::Release);
            let suite = curseur.lire().expect("un écrivain est passé");
            assert_eq!((suite.neuf, suite.fin), (true, 180), "publiée {publiee}");
        }
        let td = tempfile::tempdir().unwrap();
        let wal = td.path().join("substrate.wal");
        std::fs::write(&wal, vec![0u8; 140]).unwrap();
        let borne = crate::borne_allocation::BorneAllocation::chemin_pour(td.path());
        let curseur = CurseurWal::nouveau(wal, &borne);
        assert!(curseur.a_jour());
        curseur.fichier_lu(140);
        let suite = curseur.lire().expect("sans registre, le fichier");
        assert_eq!((suite.neuf, suite.fin), (false, 140));
        curseur.avancer(suite.generation, suite.fin);
        assert!(curseur.a_jour() && curseur.lire().is_none());
    }

    fn noeud_en_attente(tx: u64, node_id: u32) -> WalPayload {
        WalPayload::TxNoeudEnAttente { tx, node_id }
    }

    fn insertion(node_id: u32) -> WalPayload {
        WalPayload::NodeInsertV3 {
            node_id,
            label_bitset: 1,
            tenant_id: 0,
        }
    }

    fn mise_a_jour(node_id: u32, flags: u16) -> WalPayload {
        WalPayload::NodeUpdate {
            node_id,
            label_bitset: 1,
            energy: 0,
            scar_util_affinity: 0,
            centrality_cached: 0,
            flags,
            community_id: 0,
        }
    }

    /// Les nœuds cachés après chaque trame.
    fn derouler(trames: &[(WalPayload, &[u32])]) {
        let mut etat = Etat::default();
        for (rang, (trame, attendus)) in trames.iter().enumerate() {
            etat.appliquer(trame);
            let mut caches: Vec<u32> = etat.noeuds.par_id.keys().copied().collect();
            caches.sort_unstable();
            assert_eq!(caches, *attendus, "après la trame {rang} : {trame:?}");
        }
    }

    /// L'ouverture a lu la déclaration du nœud 1, puis le rejeu a vu sa validation : le
    /// parcours suivant part après elle, plus rien ne le découvrirait.
    #[test]
    fn l_amorce_remplace_ce_que_l_ouverture_avait_retenu() {
        let td = tempfile::tempdir().unwrap();
        let rien = td.path().join("absent");
        let suivi = SuiviLecteur::nouveau(rien.clone(), rien.clone(), rien.clone(), &rien);
        suivi.etat.write().appliquer(&noeud_en_attente(7, 1));
        suivi.curseur.generation_vue.store(3, Ordering::Release);
        let mut amorce = Amorce::default();
        for trame in [
            noeud_en_attente(7, 1),
            WalPayload::TxCommit { tx: 7 },
            noeud_en_attente(8, 2),
            // Annulée : la zone porte peut-être encore le nœud 3.
            noeud_en_attente(9, 3),
            WalPayload::NodeDelete { node_id: 3 },
        ] {
            amorce.lire(&trame, 645);
        }
        suivi.amorcer(amorce);
        let etat = suivi.etat.read();
        assert!(!etat.cache_noeud(1) && etat.cache_noeud(2) && etat.cache_noeud(3));
        assert_eq!(suivi.cachees.load(Ordering::Acquire), 2);
        assert_eq!(suivi.curseur.fin_vue.load(Ordering::Acquire), 645);
        assert_eq!(suivi.curseur.generation_vue.load(Ordering::Acquire), 0);
        assert!(suivi.comptes_perimes.load(Ordering::Acquire));
    }

    #[test]
    fn valide_annule_et_deux_transactions_melees() {
        let suppression = |node_id| WalPayload::NodeDelete { node_id };
        derouler(&[
            (noeud_en_attente(7, 1), &[1]),
            (insertion(1), &[1]),
            (noeud_en_attente(8, 2), &[1, 2]),
            (insertion(2), &[1, 2]),
            // Une écriture dans la transaction ne découvre pas son nœud.
            (mise_a_jour(1, node_flags::ALLOCATED), &[1, 2]),
            (WalPayload::TxCommit { tx: 7 }, &[2]),
            // Annulation : close d'abord, supprimée ensuite, cachée toujours.
            (WalPayload::TxAnnulee { tx: 8 }, &[2]),
            (suppression(2), &[2]),
            (WalPayload::TxCommit { tx: 8 }, &[2]),
            // Un nœud validé puis supprimé n'est pas l'affaire de ce module.
            (suppression(1), &[2]),
        ]);
    }

    #[test]
    fn un_emplacement_supprime_est_reutilise() {
        let suppression = |node_id| WalPayload::NodeDelete { node_id };
        // Par une création sans transaction, l'annulation étant dite ou non.
        for fin in [Some(WalPayload::TxAnnulee { tx: 7 }), None] {
            let mut trames = vec![(noeud_en_attente(7, 1), &[1][..]), (insertion(1), &[1])];
            trames.extend(fin.map(|f| (f, &[1][..])));
            trames.push((suppression(1), &[1]));
            trames.push((insertion(1), &[]));
            derouler(&trames);
        }
        // Par une autre transaction : cachée jusqu'à SA validation.
        derouler(&[
            (noeud_en_attente(7, 1), &[1]),
            (insertion(1), &[1]),
            (suppression(1), &[1]),
            (noeud_en_attente(9, 1), &[1]),
            (insertion(1), &[1]),
            (WalPayload::TxCommit { tx: 7 }, &[1]),
            (WalPayload::TxCommit { tx: 9 }, &[]),
        ]);
    }

    /// `DELETE` puis retour à un point de sauvegarde, dans la transaction qui a créé
    /// le nœud : réanimé, il est de nouveau en attente, pas validé.
    #[test]
    fn un_noeud_reanime_reste_a_sa_transaction() {
        derouler(&[
            (noeud_en_attente(7, 1), &[1]),
            (insertion(1), &[1]),
            (WalPayload::NodeDelete { node_id: 1 }, &[1]),
            (
                mise_a_jour(1, node_flags::ALLOCATED | node_flags::TOMBSTONED),
                &[1],
            ),
            (mise_a_jour(1, node_flags::ALLOCATED), &[1]),
            (WalPayload::TxCommit { tx: 7 }, &[]),
        ]);
    }
}
