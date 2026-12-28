//! ── REGISTRE D'APPEND MMAPÉ PARTAGÉ — `substrate.wal.reg` ───────────────────
//!
//! ## Le défaut mesuré qu'il ferme
//!
//! En coordination partagée (`CoordinationAppend::OAppend`), chaque append payait
//! **trois appels système** : un `statx` AVANT le `write` (pour connaître la
//! position : la garde relit la taille RÉELLE, `wal_io::WriterInner::taille_reelle`)
//! et un `statx` APRÈS (pour vérifier qu'aucun pair ne s'est glissé dans la
//! fenêtre). Mesuré le 2026-10-06 : `statx(2)` = **802 ns** (contre `fstat` = 571),
//! OAppend = **2 735 ns**/record contre **942 ns** pour le mono-écrivain prouvé —
//! soit Δ = 2 × 802 ns, exactement les deux `statx`. `VerrouExact` en payait cinq
//! (les deux mêmes plus deux `flock` par record + un aller-retour).
//!
//! ## Le choix : un registre partagé, et un TOUR à prendre
//!
//! Un `AtomicU64` dans une page `MAP_SHARED` est lisible et modifiable par tous les
//! processus du store sans appel système. Il porte ce que le `statx` allait chercher :
//! **où écrire**.
//!
//! | mot              | qui l'écrit                                   | ce qu'il dit |
//! |------------------|-----------------------------------------------|--------------|
//! | `tour`           | tout append et toute troncature               | qui a le droit de toucher au fichier |
//! | `tete_reservee`  | celui qui a le tour, AVANT son `write`        | jusqu'où il va écrire |
//! | `fin_publiee`    | celui qui a le tour, APRÈS un `write` complet | fin de ce qui EXISTE dans le fichier |
//! | `generation`     | la troncature                                 | « le fichier a été tronqué, l'ancre a changé » |
//! | `ancre_partagee` | la troncature, et tout pair qui en sait plus  | base des LSN (`lsn = ancre + position`) |
//!
//! `O_APPEND` place chaque `write` à la fin RÉELLE du fichier : pour que
//! `lsn = ancre + position` soit vrai, il faut être seul entre la lecture de la fin et
//! sa publication. Le tour le garantit, pour deux opérations atomiques et aucun appel
//! système (`verrou_partage`).
//!
//! ## Pourquoi un tour, et plus une chaîne de réservations
//!
//! Jusqu'au 28/12/2026, chacun réservait sa plage par un `compare_exchange` sur
//! `tete_reservee`, puis attendait que `fin_publiee` l'atteigne. L'attente rendait déjà
//! les écritures successives : la chaîne n'apportait aucun parallélisme. Et elle ne se
//! réparait pas : quand un écrivain mourait entre sa réservation et son `write`, celui
//! qui s'en apercevait ramenait les deux têtes à la taille du fichier SOUS les
//! réservations des autres, vivants. Deux écrivains obtenaient la même plage, l'un des
//! deux publiait, et `fin_publiee` tombait au milieu d'une trame. Les pairs qui suivent
//! le WAL perdaient la suite, commits compris (mesuré : avec des `kill -9` en plein
//! trafic, 5 tirages sur 100 laissaient des processus qui ne lisaient plus les mêmes
//! valeurs).
//!
//! Avec un tour, personne d'autre n'a rien réservé : celui qui reprend le tour d'un mort
//! est seul, et finit ou défait ce que le mort avait commencé.
//!
//! ## La porte
//!
//! Une troncature emporte les déclarations du segment : elle est refusée tant qu'une
//! transaction est ouverte. Quand plusieurs processus écrivent sans relâche, il y en a
//! toujours une, et le WAL grossirait sans fin. Celui qui veut tronquer ferme donc la
//! porte : les transactions ouvertes finissent, les suivantes attendent, un temps borné,
//! avant leur première écriture. Ce n'est qu'une demande : seules les déclarations du
//! WAL, relues à notre tour, disent si l'on peut tronquer.
//!
//! ## Ce que laisse un mort
//!
//! `tete_reservee != fin_publiee`, ou un tour à son nom. Le suivant mesure le fichier :
//! les trames entières sont publiées, une trame coupée (un `write` interrompu entre deux
//! pages) est retirée, une troncature commencée est annoncée. Voir
//! `WalWriter::remettre_d_aplomb`.
//!
//! ## Le `flock`
//!
//! Il n'est pris qu'à la CRÉATION du fichier, pour que deux processus qui créent le
//! registre en même temps ne s'écrasent pas l'un l'autre.

#![allow(unsafe_code)]

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use memmap2::{MmapMut, MmapOptions};

use crate::borne_allocation::{jeton_du_processus, processus_mort};
use crate::error::SubstrateResult;
use crate::verrou_partage::{self, Prise};
use crate::wal_presence::{EtatProcessus, etat_processus};

/// Suffixe du registre, ajouté au chemin du WAL : `substrate.wal` →
/// `substrate.wal.reg`.
///
/// ── POURQUOI CE N'EST PAS LE MÊME FICHIER QUE LE SIDE-CAR D'ANCRE ───────────
/// `<wal>.lsn` est publié par `rename` ATOMIQUE : son inode change à chaque
/// publication. Un mapping `MAP_SHARED` sur un fichier renommé pointerait sur
/// l'ANCIEN inode — c'est-à-dire sur un fichier que plus personne ne met à jour.
/// Le registre doit donc être un fichier à inode STABLE, jamais renommé, écrit en
/// place : c'est la même raison qui fait que le verrou d'append se prenait sur le
/// WAL et non sur le side-car.
pub const SUFFIXE_REGISTRE_APPEND: &str = ".reg";

/// Magie du registre — « OBRA WAL REGistre ». Un fichier dont la magie diffère
/// n'est pas un registre d'append : on le réinitialise (il n'est pas la source de
/// vérité, le WAL et son ancre le sont).
pub(crate) const MAGIE: u64 = u64::from_le_bytes(*b"OBRAWREG");

/// Version du LAYOUT. Un incrément = les décalages changent : on réinitialise
/// plutôt que de lire des octets qui ne veulent plus rien dire.
const VERSION_LAYOUT: u64 = 1;

/// Taille du mapping : UNE page. La page entière est mappée (l'unité de `mmap`),
/// et les QUATRE mots sont placés sur des lignes de cache DIFFÉRENTES : un append
/// ne charge que les lignes de `tete_reservee` et de `fin_publiee` (deux lectures
/// par record), il ne dispute donc pas la ligne de `generation` (changée une fois
/// par checkpoint) ni celle de `ancre_partagee` (changée encore plus rarement).
pub(crate) const TAILLE: usize = 4096;

pub(crate) const OFF_MAGIE: usize = 0;
const OFF_VERSION: usize = 8;
/// Fin de la chaîne des RÉSERVATIONS (le CAS des appends). Ligne de cache 1.
const OFF_TETE_RESERVEE: usize = 64;
/// Fin de ce qui EXISTE dans le fichier (publié après un `write` complet).
/// Ligne de cache 2.
pub(crate) const OFF_FIN_PUBLIEE: usize = 128;
/// Génération : incrémentée par le checkpoint ÉLU quand il publie l'ancre et
/// tronque. Ligne de cache 3.
pub(crate) const OFF_GENERATION: usize = 192;
/// Base des LSN du segment courant. Ligne de cache 4.
const OFF_ANCRE: usize = 256;
/// Où finissait le segment que la dernière troncature a vidé, et la génération qu'elle a
/// ouverte. Voir [`RegistreAppend::ouvrir_une_generation`].
pub(crate) const OFF_SEGMENT_VIDE: usize = 320;
/// Le tour d'écrire (`crate::verrou_partage`). Sur sa propre ligne de cache.
const OFF_TOUR: usize = 384;
/// Celui qui va tronquer demande qu'aucune transaction ne commence. Voir
/// [`RegistreAppend::fermer_la_porte`].
const OFF_PORTE: usize = 448;

// ── LES EMPLACEMENTS DE PRÉSENCE (preuve de vie, V1-T2B) ────────────────────
//
// Zone AJOUTÉE dans les octets inutilisés de la même page, après `OFF_ANCRE`
// (qui se termine à 264). Aucun décalage existant ne bouge, et `VERSION_LAYOUT`
// reste 1 : un registre écrit avant cette zone a des zéros, lus comme « aucun
// emplacement » (aucune preuve, donc le comportement d'avant). Un registre
// écrit par un binaire antérieur est lu sans erreur ; un binaire antérieur ignore
// la zone. C'est une extension ADDITIVE, pas un changement de layout.
//
// Chaque emplacement (32 octets, 64 emplacements) porte :
//   · pid du détenteur (0 = libre) ;
//   · heure de démarrage du détenteur (voir `wal_presence`) ;
//   · un mot qui n'est plus lu (le début de la plage réservée, du temps de la chaîne) ;
//   · 1 quand le détenteur a fini de rejouer le WAL (0 : pas encore, ou binaire
//     antérieur). Voir `un_autre_a_rejoue`.
pub(crate) const OFF_EMPLACEMENTS: usize = 512;
/// Nombre d'écrivains (`WalWriter`) identifiables à la fois dans un même registre.
/// Un écrivain sans emplacement reste correct : il n'est simplement pas une preuve.
pub const NB_EMPLACEMENTS: usize = 64;
pub(crate) const TAILLE_EMPLACEMENT: usize = 32;
pub(crate) const EMP_PID: usize = 0;
pub(crate) const EMP_DEMARRAGE: usize = 8;
const EMP_REJOUE: usize = 24;

/// Chemin du registre d'append d'un WAL.
#[must_use]
pub fn chemin_registre(wal: &Path) -> PathBuf {
    let mut s = wal.as_os_str().to_os_string();
    s.push(SUFFIXE_REGISTRE_APPEND);
    PathBuf::from(s)
}

/// Un écrivain exclusif écrit le WAL sans tenir le registre : celui que des écrivains partagés
/// ont laissé en dirait la fin d'avant. Un lecteur qui s'y fierait s'arrêterait au milieu d'une
/// transaction, et cacherait ce qu'elle a validé. Le prochain écrivain partagé le recrée.
///
/// À appeler sous le verrou exclusif du répertoire : personne ne le projette.
pub(crate) fn retirer(wal: &Path) {
    let chemin = chemin_registre(wal);
    if let Err(e) = std::fs::remove_file(&chemin)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(chemin = %chemin.display(), erreur = %e, "registre du WAL non retiré");
    }
}

/// ── UNE VUE ATOMIQUE SUR UN MOT DU MAPPING ──────────────────────────────────
///
/// SAFETY (le seul `unsafe` du module, même contrat que `registres_partages.rs`
/// et `borne_allocation.rs`) : les trois décalages sont des multiples de 8 et la
/// base d'un mapping `mmap` est alignée sur la page — l'adresse est donc alignée
/// pour un `AtomicU64`. Le mapping est `MAP_SHARED` et vit aussi longtemps que
/// `map`, lui-même emprunté par `self` : la référence rendue ne peut pas survivre
/// aux octets qu'elle désigne.
fn mot(map: &MmapMut, offset: usize) -> &AtomicU64 {
    debug_assert_eq!(offset % 8, 0, "un AtomicU64 exige un offset aligné");
    debug_assert!(offset + 8 <= map.len(), "offset hors du mapping");
    // SAFETY: voir la doc ci-dessus — alignement et durée de vie garantis par la
    // construction de `RegistreAppend`.
    unsafe { &*(map.as_ptr().add(offset) as *const AtomicU64) }
}

/// Le mot de [`OFF_SEGMENT_VIDE`] : seize bits de la génération, la fin, et jamais zéro.
pub(crate) fn segment_vide(generation: u64, fin: u64) -> u64 {
    (generation << 48) | ((fin + 1) & ((1 << 48) - 1))
}

/// ── LE REGISTRE D'APPEND D'UN WAL ──────────────────────────────────────────
#[derive(Debug)]
pub struct RegistreAppend {
    chemin: PathBuf,
    map: MmapMut,
    /// Gardé pour la durée de vie du mapping (fermer le descripteur ne détruit
    /// pas un mapping sur Linux, mais le garder rend la structure lisible — et
    /// c'est ce descripteur qui porte le `flock` de création).
    _fichier: File,
}

/// Le tour d'écrire. Rendu en tombant, y compris sur panique ; un `SIGKILL` le laisse au
/// nom du mort, à qui il est repris.
pub(crate) struct Tour<'a> {
    mot: &'a AtomicU64,
    pub(crate) prise: Prise,
}

/// La porte fermée. Rouverte en tombant.
pub(crate) struct Porte<'a> {
    mot: &'a AtomicU64,
}

impl Drop for Porte<'_> {
    fn drop(&mut self) {
        verrou_partage::rendre(self.mot);
    }
}

impl Drop for Tour<'_> {
    fn drop(&mut self) {
        verrou_partage::rendre(self.mot);
    }
}

impl RegistreAppend {
    /// Ouvre (ou crée) le registre d'append du WAL `wal`.
    ///
    /// `fin_initiale` est la taille RÉELLE du WAL au moment de l'ouverture. Elle
    /// sert à la CRÉATION (un registre neuf posé à côté d'un WAL déjà écrit ne
    /// doit pas faire repartir la chaîne de zéro — ce qui ferait écrire la
    /// prochaine frame à un offset déjà occupé), et au RECALAGE d'un registre
    /// existant mais EN RETARD sur le fichier (voir ci-dessous) — et à rien
    /// d'autre.
    ///
    /// ── POURQUOI LE RECALAGE EST CONDITIONNEL (défaut MESURÉ, MP-1, 2026-11-07)
    /// L'ouverture d'un processus n'est PAS un point de synchronisation : un pair
    /// peut être en train d'appender. La version précédente faisait
    /// `fetch_max(fin_initiale)` sur les DEUX têtes, inconditionnellement, au
    /// motif que « `fetch_max` ne recule jamais ». C'est vrai, mais il AVANCE : un
    /// pair A qui a RÉSERVÉ [0, l_A), ÉCRIT (le fichier fait l_A) et n'a pas
    /// encore PUBLIÉ voyait sa plage publiée à sa place par l'ouverture d'un pair
    /// B (qui avait mesuré l_A). B écrivait alors au-dessus — à la bonne place,
    /// les octets de A existent — puis A, à sa publication, trouvait
    /// `fin_publiee != position` et comptait une course (`courses_suspectees`)
    /// sur une frame dont le LSN était EXACT. Mesuré : `mw_interprocess_append::t2b`,
    /// 2 échecs sur 40 sous charge, tous les LSN exacts ; reproduit à volonté
    /// par `wal_chaine_cas::la_creation_du_registre_ne_devance_pas_une_publication`.
    ///
    /// Le recalage n'a donc lieu que si la chaîne est QUIESCENTE
    /// (`tete_reservee == fin_publiee` : aucune plage en vol) ET EN RETARD sur la
    /// taille mesurée. Une plage en vol se reconnaît à `tete > fin`, et c'est le
    /// premier append qui l'attendra (ou la récupérera par le chemin froid si son
    /// détenteur est mort : preuve de vie, puis ré-ancrage sur une MESURE prise
    /// dans ce chemin-là). Le recalage lui-même est un `compare_exchange` depuis
    /// les valeurs LUES : si la chaîne a bougé entre la lecture et le CAS, il est
    /// REFUSÉ au lieu d'écraser la réservation d'un pair.
    ///
    /// ── CE QUE LE RECALAGE CONDITIONNEL CONSERVE ─────────────────────────────
    /// Le cas qui justifiait l'ancien `fetch_max` — un registre existant mais
    /// PÉRIMÉ (le WAL a été écrit HORS chaîne : mono-écrivain prouvé, fichier
    /// restauré) — est exactement « quiescent et en retard », et il est toujours
    /// recalé. Le cas « écrivain mort entre son `write` et sa publication » n'est
    /// pas recalé ICI (sa plage est en vol : `tete > fin`) : il l'est par le prochain
    /// qui prend le tour.
    ///
    /// La mesure `fin_initiale` doit être prise AVANT la lecture des têtes (c'est
    /// le cas : l'appelant mesure puis appelle) : la chaîne n'avance jamais à
    /// reculons, donc une fin publiée lue APRÈS la mesure et pourtant inférieure
    /// à elle ne peut venir que d'octets écrits hors chaîne.
    pub fn ouvrir(wal: &Path, fin_initiale: u64, ancre: u64) -> SubstrateResult<Self> {
        let reg = Self::mapper(wal, true)?;
        if reg.mot(OFF_MAGIE).load(Ordering::Acquire) != MAGIE
            || reg.mot(OFF_VERSION).load(Ordering::Acquire) != VERSION_LAYOUT
        {
            reg.creer(fin_initiale, ancre);
        }
        // ── RECALAGE : SEULEMENT SI LA CHAÎNE EST QUIESCENTE ET EN RETARD ───
        // (voir la doc de la fonction). L'ordre des deux CAS suit l'invariant
        // `tete_reservee >= fin_publiee` lu par les pairs : la fin d'abord, puis
        // la tête.
        let tete = reg.mot(OFF_TETE_RESERVEE).load(Ordering::Acquire);
        let fin = reg.mot(OFF_FIN_PUBLIEE).load(Ordering::Acquire);
        if tete == fin && fin < fin_initiale {
            let _ = reg.mot(OFF_FIN_PUBLIEE).compare_exchange(
                fin,
                fin_initiale,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            let _ = reg.mot(OFF_TETE_RESERVEE).compare_exchange(
                tete,
                fin_initiale,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        Ok(reg)
    }

    /// Ouvre un registre EXISTANT sans rien y recaler (2026-11-07, MP-1).
    ///
    /// Pour les OBSERVATEURS (tests, diagnostic) qui veulent lire la chaîne sans
    /// y prendre part : [`RegistreAppend::ouvrir`] peut recaler les têtes, ce qui
    /// est un acte d'ÉCRIVAIN. Rend une erreur si le fichier n'existe pas ou
    /// n'est pas un registre valide (magie ou layout inconnus) : un observateur
    /// n'a rien à créer.
    pub fn ouvrir_sans_recaler(wal: &Path) -> SubstrateResult<Self> {
        let reg = Self::mapper(wal, false)?;
        if reg.mot(OFF_MAGIE).load(Ordering::Acquire) != MAGIE
            || reg.mot(OFF_VERSION).load(Ordering::Acquire) != VERSION_LAYOUT
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "{} : pas un registre d'append valide (magie ou layout inconnus)",
                    reg.chemin.display()
                ),
            )
            .into());
        }
        Ok(reg)
    }

    /// Le mapping commun aux deux ouvertures : ouvre le fichier (le crée si
    /// `creer_si_absent`), le dimensionne à TAILLE, et le mappe en partagé.
    fn mapper(wal: &Path, creer_si_absent: bool) -> SubstrateResult<Self> {
        let chemin = chemin_registre(wal);
        let fichier = OpenOptions::new()
            .read(true)
            .write(true)
            .create(creer_si_absent)
            .truncate(false)
            .open(&chemin)?;
        if fichier.metadata()?.len() != TAILLE as u64 {
            // Taille inattendue (fichier neuf = 0, ou tronqué par un pair) : on la
            // remet à TAILLE. Aucun `set_len` plus PETIT n'arrive ici (TAILLE est
            // une constante), donc on n'ampute jamais un registre existant.
            fichier.set_len(TAILLE as u64)?;
        }
        // SAFETY: le fichier vient d'être dimensionné à TAILLE octets, et cette
        // taille ne bouge plus pour toute la vie de l'objet (aucun `set_len`
        // postérieur) : l'adresse des trois atomes est donc stable, ce qui est la
        // condition du partage entre processus (un remap la changerait sous les
        // pieds d'un pair).
        let map = unsafe { MmapOptions::new().len(TAILLE).map_mut(&fichier)? };
        Ok(Self {
            chemin,
            map,
            _fichier: fichier,
        })
    }

    fn mot(&self, offset: usize) -> &AtomicU64 {
        mot(&self.map, offset)
    }

    /// Chemin du fichier.
    #[must_use]
    pub fn chemin(&self) -> &Path {
        &self.chemin
    }

    /// Jusqu'où va écrire celui qui a le tour. Égale à [`Self::fin_publiee`] quand
    /// personne n'écrit.
    #[must_use]
    pub fn tete_reservee(&self) -> &AtomicU64 {
        self.mot(OFF_TETE_RESERVEE)
    }

    /// Fin de ce qui EXISTE dans le fichier : publiée par chaque écrivain APRÈS
    /// un `write` complet. C'est ce mot que suivent les pairs et les lecteurs.
    #[must_use]
    pub fn fin_publiee(&self) -> &AtomicU64 {
        self.mot(OFF_FIN_PUBLIEE)
    }

    /// Publie une fin ÉCRITE, qui ne recule jamais.
    pub fn publier_la_fin(&self, fin: u64) {
        self.fin_publiee().fetch_max(fin, Ordering::Release);
    }

    /// Génération du registre : incrémentée par qui tronque. Un pair qui la voit changer
    /// relit l'ancre, et le WAL depuis son début.
    #[must_use]
    pub fn generation(&self) -> &AtomicU64 {
        self.mot(OFF_GENERATION)
    }

    /// Base des LSN du segment courant (`lsn = ancre_partagee + position`).
    #[must_use]
    pub fn ancre_partagee(&self) -> &AtomicU64 {
        self.mot(OFF_ANCRE)
    }

    fn mot_emplacement(&self, i: usize, champ: usize) -> &AtomicU64 {
        self.mot(OFF_EMPLACEMENTS + i * TAILLE_EMPLACEMENT + champ)
    }

    /// Prend un emplacement pour cet écrivain et y écrit son identité. Rend son
    /// indice, ou `None` si la table est pleine de détenteurs VIVANTS.
    ///
    /// Un emplacement dont le détenteur est MORT est repris. La prise (CAS) précède
    /// l'effacement : un autre écrivain peut avoir pris l'emplacement entre-temps.
    pub(crate) fn reclamer_emplacement(&self, pid: u64, demarrage: u64) -> Option<usize> {
        for i in 0..NB_EMPLACEMENTS {
            let proprietaire = self.mot_emplacement(i, EMP_PID);
            let actuel = proprietaire.load(Ordering::Acquire);
            if actuel != 0 {
                let demarrage_actuel = self
                    .mot_emplacement(i, EMP_DEMARRAGE)
                    .load(Ordering::Acquire);
                if etat_processus(actuel, demarrage_actuel) == EtatProcessus::Vivant {
                    continue;
                }
            }
            if proprietaire
                .compare_exchange(actuel, pid, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.mot_emplacement(i, EMP_REJOUE)
                    .store(0, Ordering::Release);
                self.mot_emplacement(i, EMP_DEMARRAGE)
                    .store(demarrage, Ordering::Release);
                return Some(i);
            }
        }
        None
    }

    /// Libère l'emplacement `i`.
    pub(crate) fn liberer_emplacement(&self, i: usize) {
        self.mot_emplacement(i, EMP_REJOUE)
            .store(0, Ordering::Release);
        self.mot_emplacement(i, EMP_PID).store(0, Ordering::Release);
    }

    /// L'écrivain `i` a rejoué le WAL, ou n'avait pas à le faire : à partir d'ici il
    /// écrit dans les zones.
    pub(crate) fn annoncer_rejoue(&self, i: usize) {
        self.mot_emplacement(i, EMP_REJOUE)
            .store(1, Ordering::Release);
    }

    /// Un écrivain VIVANT autre que `moi` a-t-il fini son rejeu ? Les zones, que tous
    /// projettent, portent alors tout ce que le WAL décrit, et il y écrit.
    pub(crate) fn un_autre_a_rejoue(&self, moi: Option<usize>) -> bool {
        (0..NB_EMPLACEMENTS).filter(|i| Some(*i) != moi).any(|i| {
            let lire = |champ| self.mot_emplacement(i, champ).load(Ordering::Acquire);
            let pid = lire(EMP_PID);
            pid != 0
                && lire(EMP_REJOUE) == 1
                && etat_processus(pid, lire(EMP_DEMARRAGE)) == EtatProcessus::Vivant
        })
    }

    /// Le WAL repart de son début. `vide` : le segment finissait là, et personne n'en perd
    /// rien qu'il aurait lu jusqu'au bout. `None` : il a pu perdre des trames, tout est à
    /// relire. Les têtes suivent, une fois ceci dit : à n'appeler qu'en ayant le tour.
    pub(crate) fn ouvrir_une_generation(&self, vide: Option<u64>) -> u64 {
        let generation = self.generation().load(Ordering::Acquire) + 1;
        self.mot(OFF_SEGMENT_VIDE).store(
            vide.map_or(0, |fin| segment_vide(generation, fin)),
            Ordering::Release,
        );
        self.generation().store(generation, Ordering::Release);
        generation
    }

    /// Attend son tour. Tant que le garde vit, personne d'autre n'écrit ni ne tronque.
    pub(crate) fn prendre_le_tour(&self) -> Tour<'_> {
        let mot = self.mot(OFF_TOUR);
        let prise = verrou_partage::prendre(mot);
        Tour { mot, prise }
    }

    /// Un seul la ferme à la fois : le checkpointeur élu. Celle d'un mort s'écrase.
    pub(crate) fn fermer_la_porte(&self) -> Porte<'_> {
        let mot = self.mot(OFF_PORTE);
        mot.store(jeton_du_processus(), Ordering::Release);
        Porte { mot }
    }

    #[inline]
    pub(crate) fn porte_fermee(&self) -> bool {
        self.mot(OFF_PORTE).load(Ordering::Acquire) != 0
    }

    /// Un mort ne la rouvrira pas : on le fait pour lui.
    pub(crate) fn ouvrir_la_porte_d_un_mort(&self) {
        let mot = self.mot(OFF_PORTE);
        let courant = mot.load(Ordering::Acquire);
        if courant != 0 && processus_mort(courant) {
            let _ = mot.compare_exchange(courant, 0, Ordering::AcqRel, Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    pub(crate) fn tour_libre(&self) -> bool {
        self.mot(OFF_TOUR).load(Ordering::Acquire) == 0
    }

    #[cfg(test)]
    pub(crate) fn tour_au_nom_de(&self, pid: u64) {
        self.mot(OFF_TOUR).store(pid, Ordering::Release);
    }

    /// Première création (fichier neuf, d'une autre magie, ou d'un autre layout).
    ///
    /// ── LE `flock` ICI N'EST PAS UN VERROU CHAUD ────────────────────────────
    /// Il n'est pris que si la magie/layout ne sont PAS les nôtres, c'est-à-dire à
    /// la CRÉATION du registre : une fois par vie de base, pas par append. Sans
    /// lui, deux processus qui ouvrent un WAL neuf en même temps pourraient
    /// initialiser ensemble et l'un des deux reculerait la tête de l'autre (une
    /// fenêtre de quelques nanosecondes, mais un offset réservé deux fois). Le
    /// noyau arbitre, et rend le verrou à la mort du processus (même `kill -9`) :
    /// aucun état résiduel à nettoyer.
    fn creer(&self, fin_initiale: u64, ancre: u64) {
        // `lock_exclusive` ne rend pas de garde : sans le `unlock` explicite, le verrou
        // vivait autant que ce registre, donc que l'écrivain, et un pair arrivé
        // pendant la création l'attendait jusqu'à notre fermeture.
        #[cfg(not(target_arch = "wasm32"))]
        let verrouille = fs2::FileExt::lock_exclusive(&self._fichier).is_ok();
        self.initialiser_sous_verrou(fin_initiale, ancre);
        #[cfg(not(target_arch = "wasm32"))]
        if verrouille {
            let _ = fs2::FileExt::unlock(&self._fichier);
        }
    }

    fn initialiser_sous_verrou(&self, fin_initiale: u64, ancre: u64) {
        // Relecture SOUS le verrou : si un pair a initialisé entre notre test et
        // notre prise de verrou, il n'y a plus rien à faire — et c'est le cas
        // NOMINAL quand six processus ouvrent un WAL vide en même temps.
        if self.mot(OFF_MAGIE).load(Ordering::Acquire) == MAGIE
            && self.mot(OFF_VERSION).load(Ordering::Acquire) == VERSION_LAYOUT
        {
            return;
        }
        // `fetch_max` : un pair peut avoir déjà publié (il a le même fichier
        // mappé). La GÉNÉRATION, elle, n'est JAMAIS remise à zéro : un pair a pu
        // l'incrémenter (troncature), et l'écraser ferait rater l'annonce à un
        // troisième processus — qui conclurait que rien n'a bougé.
        self.mot(OFF_TETE_RESERVEE)
            .fetch_max(fin_initiale, Ordering::AcqRel);
        self.mot(OFF_FIN_PUBLIEE)
            .fetch_max(fin_initiale, Ordering::AcqRel);
        self.mot(OFF_ANCRE).fetch_max(ancre, Ordering::AcqRel);
        // La MAGIE en DERNIER (`Release`) : aucun pair ne peut voir un registre
        // à demi initialisé comme valide.
        self.mot(OFF_VERSION)
            .store(VERSION_LAYOUT, Ordering::Release);
        self.mot(OFF_MAGIE).store(MAGIE, Ordering::Release);
    }
}

#[cfg(all(test, unix))]
mod tests_presence {
    use super::*;
    use crate::wal_presence::identite_du_processus_courant;

    fn registre_neuf() -> (tempfile::TempDir, RegistreAppend) {
        let td = tempfile::tempdir().unwrap();
        let wal = td.path().join("substrate.wal");
        std::fs::write(&wal, b"").unwrap();
        let reg = RegistreAppend::ouvrir(&wal, 0, 0).unwrap();
        (td, reg)
    }

    /// Un pair qui a ouvert le fichier avant que la magie y soit passe par `creer` : il
    /// ne doit pas attendre que le créateur ferme sa base.
    #[test]
    fn le_createur_rend_le_verrou_du_registre() {
        let (_td, reg) = registre_neuf();
        let pair = File::open(reg.chemin()).unwrap();
        fs2::FileExt::try_lock_exclusive(&pair).expect("verrou gardé par le créateur");
    }

    #[test]
    fn un_emplacement_de_pair_mort_est_repris() {
        let (_td, reg) = registre_neuf();
        let mut enfant = std::process::Command::new("true").spawn().unwrap();
        let pid_mort = u64::from(enfant.id());
        enfant.wait().unwrap();
        let i_mort = reg.reclamer_emplacement(pid_mort, 0).unwrap();
        let (pid, demarrage) = identite_du_processus_courant();
        let i = reg.reclamer_emplacement(pid, demarrage).expect("repris");
        assert_eq!(i, i_mort, "le pair mort cède son emplacement");
    }

    /// Deux écrivains du même processus ne se confondent pas : le jeton est le même, mais
    /// un mot tenu par un vivant ne se reprend pas.
    #[test]
    fn le_tour_n_a_qu_un_detenteur() {
        let (_td, reg) = registre_neuf();
        let compte = AtomicU64::new(0);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..2_000 {
                        let _tour = reg.prendre_le_tour();
                        let lu = compte.load(Ordering::Relaxed);
                        compte.store(lu + 1, Ordering::Relaxed);
                    }
                });
            }
        });
        assert_eq!(compte.load(Ordering::Relaxed), 8_000);
        assert!(reg.tour_libre());
    }

    #[test]
    fn le_tour_d_un_mort_est_repris_et_le_dit() {
        let (_td, reg) = registre_neuf();
        let mut enfant = std::process::Command::new("true").spawn().unwrap();
        let mort = u64::from(enfant.id());
        enfant.wait().unwrap();
        reg.tour_au_nom_de(mort);
        let tour = reg.prendre_le_tour();
        assert_eq!(tour.prise, Prise::Reprise);
        drop(tour);
        assert_eq!(reg.prendre_le_tour().prise, Prise::Libre);
    }
}
