//! `SubstrateFile` — directory-based on-disk representation of a substrate.
//!
//! A substrate is a **directory** containing a fixed set of files, each mapping
//! one logical zone (see `docs/rfc/substrate/format-spec.md` §1):
//!
//! ```text
//!  <path>/
//!    substrate.meta          # 4 KiB — magic, version, counters
//!    substrate.nodes         # array of NodeRecord (32 B each)
//!    substrate.edges         # array of EdgeRecord (32 B each)
//!    substrate.props         # array of PropertyPage (4 KiB each)
//!    substrate.strings       # array of HeapPage (4 KiB each)
//!    substrate.tier0         # 16 B per node
//!    substrate.tier1         # 64 B per node
//!    substrate.tier2         # 768 B per node
//!    substrate.hilbert       # u32 × node_count
//!    substrate.community     # u32 × node_count
//!    substrate.wal           # append-only WAL (see wal-spec.md)
//!    substrate.checkpoint    # latest checkpoint marker
//! ```
//!
//! Every file except `substrate.wal` and `substrate.checkpoint` is memory-mapped
//! directly. Writers use a write-through path: mutate the mmap, then fsync via
//! `msync`. Durability is owned by the WAL.
//!
//! ## Safety
//!
//! `memmap2::Mmap::map()` and friends are `unsafe`: the OS guarantees memory
//! safety only if the backing file is not concurrently mutated by another
//! process or truncated in a way that shrinks the mapped region. We enforce
//! this by holding an exclusive file lock on `substrate.dirlock` for the
//! lifetime of the `SubstrateFile` — un verrou de PROCESSUS (`fcntl(F_SETLK)`
//! sur unix, voir `verrouiller_fichier`), so other processes cannot open the
//! same directory.
//!
//! (2026-08-21) Ce paragraphe a decrit pendant longtemps un verrou qui
//! N'EXISTAIT PAS : `fs2` n'etait meme pas une dependance de ce crate, et le
//! commentaire SAFETY d'`open_inner` disait le contraire de celui-ci — « the
//! directory is not locked against other processes yet ». La promesse etait en
//! tete de fichier, son dementi 433 lignes plus bas, et c'est cette promesse qui
//! justifiait le `#![allow(unsafe_code)]`. Le verrou est desormais reellement
//! pose ; les deux commentaires disent la meme chose.
//!
//! Within this process, we never truncate a mapped file — growth is always
//! append + remap. The `#[allow(unsafe_code)]` block is therefore scoped to
//! the `mmap_*` helpers, which document the invariants they require.

#![allow(unsafe_code)]

use crate::error::{SubstrateError, SubstrateResult};
use crate::meta::{META_FILE_SIZE, MetaHeader, SUBSTRATE_FORMAT_VERSION};
#[cfg(not(target_arch = "wasm32"))]
use memmap2::Advice;
use memmap2::{Mmap, MmapMut, MmapOptions};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

// ═══════════════════════════════════════════════════════════════════════════
//  VERROU DE RÉPERTOIRE — inter-processus dehors, partagé dedans
// ═══════════════════════════════════════════════════════════════════════════

/// Part du verrou d'un répertoire de substrat (exclusif ou partagé).
///
/// Le verrou OS (`flock` via `fs2`) vit aussi longtemps que le fichier qui le
/// porte ; ce fichier vit aussi longtemps que la dernière part. Un processus
/// tué rend tout : le noyau ferme les descripteurs, le `flock` part avec eux,
/// et aucun fichier de verrou résiduel n'est à nettoyer.
#[derive(Debug)]
pub(crate) struct VerrouRepertoire {
    chemin: PathBuf,
    /// `true` = verrou exclusif (écriture autorisée) ; `false` = verrou
    /// partagé (lecture seule). Le mode pilote aussi le partage intra-processus
    /// via le registre : une part partagée existante ne peut PAS être réutilisée
    /// par une demande exclusive (elle autoriserait un écrivain là où des
    /// lecteurs partagent déjà le répertoire).
    exclusif: bool,
    /// Porte le verrou. Jamais lu — c'est sa DURÉE DE VIE qui compte. `Option`
    /// pour que `Drop` puisse le fermer EXPLICITEMENT sous le mutex du registre
    /// (voir `Drop for VerrouRepertoire`) ; `None` seulement après ce `take`.
    fichier: Option<File>,
    /// Coordination des slots « en vol », PARTAGÉE par toutes les poignées de ce
    /// répertoire canonique dans ce processus (voir [`CoordinationSlots`]). Elle vit
    /// ici parce que cette part est l'unique objet que deux `open` du même chemin
    /// partagent, alors que chacun crée son propre `Writer` et son propre store.
    slots: std::sync::Arc<CoordinationSlots>,
}

pub(crate) use coordination_slots::{Activite, CoordinationSlots, JetonEcrivain};

/// Coordination native des slots « en vol » (`CreationPreparee`).
mod coordination_slots {
    use super::{SubstrateError, SubstrateResult};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// État partagé par TOUTES les poignées d'un même répertoire canonique, dans ce
    /// processus. Il porte trois choses, et rien d'autre : une barrière, un
    /// compte d'écrivains, un compte d'activités. Aucun registre métier, aucun
    /// format.
    ///
    /// * `barriere` : exclut une repermutation de slots (ÉCRITURE) des sections qui
    ///   allouent, déclarent, publient ou abandonnent un slot en vol (LECTURE). Jamais
    ///   tenue pendant l'attente de l'hôte ni pendant un callback.
    /// * `ecrivains` : poignées ÉCRIVAINES (`open`, `create`, `open_shared_write`)
    ///   vivantes. Les lecteurs (`open_read_only`) n'y comptent pas.
    /// * `activites` : créations préparées VIVANTES, de leur admission à la fin de
    ///   `publier` (callbacks et retour compris), à leur abandon ou à leur `Drop`.
    ///   Un remap la lit et REFUSE si elle est non nulle. C'est un compteur : aucun
    ///   mutex n'est tenu pendant le journal hôte ni pendant les callbacks.
    ///
    /// `admission` ne sert qu'à rendre ATOMIQUES deux décisions croisées : « une
    /// nouvelle poignée écrivaine entre » (refusée si une activité existe) et « une
    /// activité naît » (refusée s'il n'y a pas exactement un écrivain). Sans lui, un
    /// `open` concurrent pourrait passer entre le contrôle et l'incrément et rejouer
    /// l'attente d'une préparation. Il est pris brièvement, jamais pendant une E/S.
    #[derive(Debug, Default)]
    pub(crate) struct CoordinationSlots {
        barriere: parking_lot::RwLock<()>,
        admission: parking_lot::Mutex<()>,
        ecrivains: AtomicUsize,
        // Une admission suivie d'un départ pendant un msync doit rester visible.
        admissions: AtomicUsize,
        activites: AtomicUsize,
        /// Fils bloqués devant la barrière : rend l'attente OBSERVABLE, pour qu'un
        /// témoin sache déterministiquement qu'un fil est arrêté sur elle.
        en_attente: AtomicUsize,
    }

    impl CoordinationSlots {
        /// Barrière en LECTURE (section locale). Se compte en attente tant qu'elle
        /// n'est pas acquise.
        pub(crate) fn lire(&self) -> parking_lot::RwLockReadGuard<'_, ()> {
            self.en_attente.fetch_add(1, Ordering::AcqRel);
            let garde = self.barriere.read();
            self.en_attente.fetch_sub(1, Ordering::AcqRel);
            garde
        }

        /// Barrière en ÉCRITURE (remap). Se compte en attente tant qu'elle n'est
        /// pas acquise.
        pub(crate) fn ecrire(&self) -> parking_lot::RwLockWriteGuard<'_, ()> {
            self.en_attente.fetch_add(1, Ordering::AcqRel);
            let garde = self.barriere.write();
            self.en_attente.fetch_sub(1, Ordering::AcqRel);
            garde
        }

        /// Créations préparées vivantes (de l'admission à la fin de `publier`).
        pub(crate) fn activites(&self) -> usize {
            self.activites.load(Ordering::Acquire)
        }

        /// Admet une poignée ÉCRIVAINE. Refusée tant qu'une activité existe : une
        /// nouvelle ouverture rejouerait la déclaration d'une préparation en vol.
        /// Rend un jeton dont la destruction retire l'écrivain.
        pub(crate) fn admettre_ecrivain(this: &Arc<Self>) -> SubstrateResult<JetonEcrivain> {
            let _a = this.admission.lock();
            if this.activites.load(Ordering::Acquire) > 0 {
                return Err(SubstrateError::Io(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "ouverture en écriture refusée : une création préparée est en vol sur ce \
                     répertoire dans ce processus (son rejeu rejouerait sa déclaration). \
                     Publier ou abandonner la préparation d'abord.",
                )));
            }
            this.ecrivains.fetch_add(1, Ordering::AcqRel);
            this.admissions.fetch_add(1, Ordering::AcqRel);
            Ok(JetonEcrivain(Arc::clone(this)))
        }

        /// Admet une activité (création préparée). Refusée sauf s'il y a EXACTEMENT
        /// une poignée écrivaine sur ce répertoire : une autre poignée a son propre
        /// `Writer` et pourrait remapper ou rejouer le slot de la préparation.
        pub(crate) fn admettre_activite(this: &Arc<Self>) -> SubstrateResult<Activite> {
            let _a = this.admission.lock();
            let n = this.ecrivains.load(Ordering::Acquire);
            if n != 1 {
                return Err(SubstrateError::Internal(format!(
                    "création préparée refusée : {n} poignée(s) écrivaine(s) ouverte(s) sur ce \
                     répertoire dans ce processus (une seule est admise : une autre poignée \
                     pourrait remapper ou rejouer le slot en vol)"
                )));
            }
            this.activites.fetch_add(1, Ordering::AcqRel);
            this.admissions.fetch_add(1, Ordering::AcqRel);
            Ok(Activite(Arc::clone(this)))
        }

        /// (test) Fils actuellement bloqués devant la barrière.
        #[cfg(test)]
        pub(crate) fn en_attente(&self) -> usize {
            self.en_attente.load(Ordering::Acquire)
        }

        /// Un échantillon avant et après le msync évite de tenir un verrou
        /// d'admission pendant une E/S ou de bloquer une ouverture.
        pub(crate) fn generation_au_repos(&self) -> Option<usize> {
            let _a = self.admission.lock();
            (self.ecrivains() == 1 && self.activites() == 0)
                .then(|| self.admissions.load(Ordering::Acquire))
        }

        /// Poignées écrivaines vivantes.
        pub(crate) fn ecrivains(&self) -> usize {
            self.ecrivains.load(Ordering::Acquire)
        }

        /// (test) Barrière en lecture, sans attendre.
        #[cfg(test)]
        pub(crate) fn try_lire(&self) -> Option<parking_lot::RwLockReadGuard<'_, ()>> {
            self.barriere.try_read()
        }

        /// (test) Barrière en écriture, sans attendre.
        #[cfg(test)]
        pub(crate) fn try_ecrire(&self) -> Option<parking_lot::RwLockWriteGuard<'_, ()>> {
            self.barriere.try_write()
        }
    }

    /// Une poignée écrivaine vivante. Détenue par le `SubstrateFile` écrivain.
    #[derive(Debug)]
    pub(crate) struct JetonEcrivain(Arc<CoordinationSlots>);

    impl Drop for JetonEcrivain {
        fn drop(&mut self) {
            self.0.ecrivains.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Une création préparée vivante. Détenue par la `CreationPreparee`, donc
    /// libérée APRÈS `publier` (callbacks et retour compris), l'abandon ou le `Drop`.
    #[derive(Debug)]
    pub(crate) struct Activite(Arc<CoordinationSlots>);

    impl Drop for Activite {
        fn drop(&mut self) {
            self.0.activites.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Verrou OS inter-processus — NATIFS SEULEMENT.
///
/// ── POURQUOI `fcntl(F_SETLK)` ET PLUS `flock` SUR UNIX (2026-10-31) ────────
///
/// `flock` porte sur la DESCRIPTION DE FICHIER OUVERTE. Or une description est
/// COPIÉE dans tout enfant engendré par ce processus (`fork`/`clone`, y compris
/// le `posix_spawn` de `std::process::Command`) et n'en disparaît qu'à son
/// `execve` (`O_CLOEXEC`). Pendant cette fenêtre, fermer NOTRE descripteur ne
/// rend PAS le verrou : l'enfant le tient encore. Un `open` qui suit
/// immédiatement un `drop` reçoit alors `EWOULDBLOCK` — sans détenteur
/// nommable, l'enfant ayant déjà exécuté quand `detecter_detenteur` lit `/proc`.
///
/// C'est ce que la CI voyait sur `simplex_durability` : trois tests « drop puis
/// réouverture » tombaient au hasard parce qu'un test voisin du même binaire
/// engendre des processus (`kill_9_pendant_ecriture_reouverture_saine`).
/// Mesuré le 2026-10-31 (n3, Linux) avec un programme minimal — un thread
/// verrouille/ferme/reverrouille, un autre engendre des enfants en boucle :
/// en `flock`, refus dès le premier reverrouillage ; en `fcntl`, 0 refus sur
/// 1,5 million de cycles et 8 000 enfants.
///
/// Un verrou `fcntl` (POSIX record lock) appartient au PROCESSUS : jamais
/// hérité par un enfant, rendu par le noyau quand le processus meurt (comme
/// avant). Sa contrepartie, absorbée par le registre : il tombe dès que le
/// processus ferme N'IMPORTE QUEL descripteur du fichier. D'où deux règles,
/// toutes deux tenues ici : un seul descripteur par répertoire et par
/// processus (`acquerir_verrou_repertoire`), fermé SOUS le mutex du registre
/// (`Drop for VerrouRepertoire`) pour qu'aucune nouvelle part ne pose son
/// verrou avant que l'ancien descripteur soit clos.
///
/// Sur wasm32 (navigateur/edge workers), il n'y a ni multi-process ni verrou
/// de fichier : le store est mono-instance en mémoire, et les ouvertures de
/// fichiers échouent de toute façon sans filesystem. Le no-op est donc
/// sémantiquement correct. Hors unix et wasm32 (Windows), `fs2` (`LockFileEx`).
/// (obrain#171) Verrou `flock` EXCLUSIF BLOQUANT, pour la restauration d'un
/// écrivain partagé (`substrate.restauration.lock`). Unix seulement : sur les
/// autres cibles le verrou de restauration est inter-processus sans effet, et le
/// mutex intra-processus reste en place.
#[cfg(unix)]
pub(crate) fn verrouiller_fichier_bloquant(fichier: &File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `flock` reçoit un descripteur ouvert par l'appelant et ne conserve
    // aucun pointeur.
    let rc = unsafe { libc::flock(fichier.as_raw_fd(), libc::LOCK_EX) };
    if rc == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn verrouiller_fichier(fichier: &File, exclusif: bool) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `libc::flock` est un POD, rempli ici avant usage ; `F_SETLK` lit
    // la structure pendant l'appel et n'en conserve aucun pointeur.
    let mut verrou: libc::flock = unsafe { std::mem::zeroed() };
    verrou.l_type = if exclusif {
        libc::F_WRLCK
    } else {
        libc::F_RDLCK
    } as libc::c_short;
    verrou.l_whence = libc::SEEK_SET as libc::c_short;
    verrou.l_start = 0;
    verrou.l_len = 0; // 0 = jusqu'à la fin du fichier, quelle que soit sa taille
    let rc = unsafe {
        libc::fcntl(
            fichier.as_raw_fd(),
            libc::F_SETLK,
            &verrou as *const libc::flock,
        )
    };
    if rc == -1 {
        // `EACCES` ou `EAGAIN` selon le système : un seul contrat pour
        // l'appelant, `WouldBlock` (celui de `acquerir_verrou_repertoire`).
        let e = std::io::Error::last_os_error();
        return Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            e.to_string(),
        ));
    }
    Ok(())
}

#[cfg(all(not(unix), not(target_arch = "wasm32")))]
pub(crate) fn verrouiller_fichier(fichier: &File, exclusif: bool) -> std::io::Result<()> {
    use fs2::FileExt;
    // fs2 0.4 : les variantes try_* rendent des types d'erreur différents
    // (`Error` vs `std::fs::TryLockError`) — on normalise chaque branche
    // en `io::Error::WouldBlock` (le contrat de `acquerir_verrou_repertoire`).
    if exclusif {
        fichier
            .try_lock_exclusive()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::WouldBlock, e.to_string()))
    } else {
        fichier
            .try_lock_shared()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::WouldBlock, e.to_string()))
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn verrouiller_fichier(_fichier: &File, _exclusif: bool) -> std::io::Result<()> {
    Ok(())
}

/// Verrou de REJEU, tenu pendant le rejeu du WAL et la vérification des
/// compteurs d'ouverture (2026-11-23).
///
/// Pourquoi un verrou À PART, et pas le verrou du répertoire : celui-ci est
/// tenu à vie par le store, et le monter en exclusif en cours de route
/// contredirait les règles de non-cohabitation de `acquerir_verrou_repertoire`.
/// Ce verrou-ci est une feuille : il ne protège que la fenêtre « rejouer puis
/// recompter », il est pris en bloquant, et il est relâché au `drop`.
///
/// Défaut qu'il ferme : deux écrivains qui rouvrent la même base rejouent
/// chacun leurs tombstones dans les zones PARTAGÉES ; un troisième qui compte
/// pendant ce temps voit un état transitoire. Mesuré sur
/// `ecriture_multi_processus` : deux scans du même `hw` rendant 456 et 451,
/// puis `count(RoleD) = 95` au lieu de 90.
///
/// Coût : nul quand le WAL n'a rien à rejouer (l'appelant ne le prend pas).
/// Répertoires dont CE processus tient déjà le verrou de rejeu.
///
/// Avec le fil qui le tient : lui seul y rentre à nouveau. Un autre fil qui ouvre la
/// même base attend, comme le ferait un autre processus.
type RejeuTenus = std::collections::HashMap<std::path::PathBuf, std::thread::ThreadId>;

fn rejeu_tenus() -> &'static std::sync::Mutex<RejeuTenus> {
    static TENUS: std::sync::OnceLock<std::sync::Mutex<RejeuTenus>> = std::sync::OnceLock::new();
    TENUS.get_or_init(Default::default)
}

pub(crate) fn verrou_rejeu_bloquant(repertoire: &Path) -> std::io::Result<VerrouRejeu> {
    let tenus = rejeu_tenus();

    let cle = std::fs::canonicalize(repertoire).unwrap_or_else(|_| repertoire.to_path_buf());
    let moi = std::thread::current().id();
    if tenus.lock().unwrap_or_else(|e| e.into_inner()).get(&cle) == Some(&moi) {
        // `flock` n'est pas réentrant entre descripteurs d'un même processus.
        return Ok(VerrouRejeu { fichier: None, cle });
    }
    let chemin = repertoire.join(zone::REJEU_LOCK);
    let fichier = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&chemin)?;
    verrouiller_bloquant_exclusif(&fichier)?;
    (tenus.lock().unwrap_or_else(|e| e.into_inner())).insert(cle.clone(), moi);
    Ok(VerrouRejeu {
        fichier: Some(fichier),
        cle,
    })
}

/// Garde du verrou de rejeu : relâche le `flock` au `drop`, et oublie la clé
/// pour qu'une ouverture ultérieure du MÊME processus puisse le reprendre.
pub(crate) struct VerrouRejeu {
    fichier: Option<File>,
    cle: std::path::PathBuf,
}

impl Drop for VerrouRejeu {
    fn drop(&mut self) {
        if let Some(fichier) = self.fichier.take() {
            // La clé d'abord : le suivant l'inscrit dès que le `flock` tombe.
            if let Ok(mut pris) = rejeu_tenus().lock() {
                pris.remove(&self.cle);
            }
            drop(fichier); // relâche le flock
        }
    }
}

#[cfg(unix)]
fn verrouiller_bloquant_exclusif(fichier: &File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `flock` est un appel système sans effet sur la mémoire du
    // processus ; le descripteur est valide tant que `fichier` vit.
    let rc = unsafe { libc::flock(fichier.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(all(not(unix), not(target_arch = "wasm32")))]
fn verrouiller_bloquant_exclusif(fichier: &File) -> std::io::Result<()> {
    use fs2::FileExt;
    fichier.lock_exclusive()
}

#[cfg(target_arch = "wasm32")]
fn verrouiller_bloquant_exclusif(_fichier: &File) -> std::io::Result<()> {
    Ok(())
}

/// Rend le verrou exclusif tenu par la garde de croissance.
///
/// UNE seule fonction, les plateformes en `cfg` INTERNE : le portillon de
/// couverture du code neuf exige que TOUTE fonction ajoutée apparaisse dans le
/// rapport de mesure, et une fonction dont tout le corps est `cfg`-é hors de la
/// plateforme mesurée n'y apparaît pas.
///
/// L'ÉCHEC EST IGNORÉ, volontairement : le verrou est de toute façon rendu à la
/// fermeture du descripteur, et `LOCK_UN` sur un descripteur valide n'échoue pas
/// en pratique. Une branche d'erreur serait du code qu'aucun test n'atteint.
fn deverrouiller_bloquant_exclusif(fichier: &File) {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        // SAFETY: voir `verrouiller_bloquant_exclusif` (même descripteur).
        unsafe {
            libc::flock(fichier.as_raw_fd(), libc::LOCK_UN);
        }
    }
    #[cfg(all(not(unix), not(target_arch = "wasm32")))]
    {
        use fs2::FileExt;
        let _ = fichier.unlock();
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = fichier;
    }
}

/// Garde d'un verrou EXCLUSIF inter-processus sur le descripteur d'une zone,
/// tenu le temps d'une croissance (`grow_to`). Relâche le verrou au `drop`,
/// sur TOUT chemin — y compris d'erreur : sans cela, une erreur de `set_len`
/// ou de `map_mut` laisserait la zone verrouillée tant qu'elle vit.
///
/// (obrain#388) Le `flock` est posé sur le DESCRIPTEUR DE LA ZONE elle-même,
/// pas sur un fichier dédié : c'est le seul objet que deux écrivains partagés
/// tiennent déjà en commun pour une même zone, et sa croissance est RARE (une
/// fois par palier), donc un appel système y est indifférent. Aucun autre
/// `flock` du dépôt ne porte sur les fichiers de zone (le verrou du store vit
/// sur `substrate.dirlock`, celui du rejeu sur `substrate.rejeulock`, celui de
/// restauration sur `substrate.restauration.lock`) : pas de collision. Le
/// noyau rend le `flock` à la mort du processus : aucun verrou orphelin.
struct VerrouCroissanceZone<'a> {
    fichier: &'a File,
}

impl<'a> VerrouCroissanceZone<'a> {
    fn prendre(fichier: &'a File) -> std::io::Result<Self> {
        verrouiller_bloquant_exclusif(fichier)?;
        Ok(Self { fichier })
    }
}

impl<'a> Drop for VerrouCroissanceZone<'a> {
    fn drop(&mut self) {
        // Au mieux : relâcher explicitement. Le noyau rend de toute façon le
        // `flock` à la fermeture du descripteur, mais on ne veut pas que la
        // zone le garde tant qu'elle vit.
        deverrouiller_bloquant_exclusif(self.fichier);
    }
}

#[cfg(unix)]
pub(crate) fn deverrouiller_fichier(fichier: &File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: voir `verrouiller_fichier`.
    let mut verrou: libc::flock = unsafe { std::mem::zeroed() };
    verrou.l_type = libc::F_UNLCK as libc::c_short;
    verrou.l_whence = libc::SEEK_SET as libc::c_short;
    let rc = unsafe {
        libc::fcntl(
            fichier.as_raw_fd(),
            libc::F_SETLK,
            &verrou as *const libc::flock,
        )
    };
    if rc == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(all(not(unix), not(target_arch = "wasm32")))]
pub(crate) fn deverrouiller_fichier(fichier: &File) -> std::io::Result<()> {
    use fs2::FileExt;
    fichier.unlock()
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn deverrouiller_fichier(_fichier: &File) -> std::io::Result<()> {
    Ok(())
}

impl Drop for VerrouRepertoire {
    fn drop(&mut self) {
        // Fenêtre de test : le compte d'Arc est TOMBÉ à zéro (`Weak::upgrade` rend
        // `None`) mais ni l'entrée n'est retirée ni le descripteur fermé.
        point("drop_verrou_avant_mutex");
        let mut table = registre_verrous()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        table.remove(&self.chemin);
        // Fermeture SOUS le mutex, pas après : un verrou de processus (`fcntl`)
        // tombe à la fermeture de N'IMPORTE QUEL descripteur du fichier. Si une
        // nouvelle part posait son verrou entre notre retrait de la table et
        // la fermeture de ce descripteur, cette fermeture lui rendrait le sien
        // — un écrivain qui se croit exclusif sans l'être. Avec le registre
        // tenu jusqu'ici, la nouvelle part n'ouvre son descripteur qu'après.
        drop(self.fichier.take());
    }
}

/// Cherche, dans `/proc`, les processus qui tiennent un descripteur sur ce
/// fichier — et le DIT dans l'erreur de verrou.
///
/// Rend une chaîne vide si rien n'est trouvé (ou si `/proc` n'est pas lisible,
/// ou sur une plateforme sans `/proc`) : ce diagnostic ne doit jamais faire
/// échouer l'ouverture, il ne fait que rendre un refus instruisible.
///
/// Forme rendue : ` (detenteur : pid 1234 (obrain))` — le nom du binaire en
/// clair, sans espace ni guillemet, pour rester lisible dans un journal.
#[cfg(target_os = "linux")]
fn detecter_detenteur(fichier: &Path) -> String {
    let cible = std::fs::canonicalize(fichier).unwrap_or_else(|_| fichier.to_path_buf());
    let Ok(procfs) = std::fs::read_dir("/proc") else {
        return String::new();
    };
    let mut trouves: Vec<String> = Vec::new();
    for entree in procfs.flatten() {
        let nom = entree.file_name();
        let Some(pid) = nom
            .to_str()
            .filter(|p| p.chars().all(|c| c.is_ascii_digit()))
        else {
            continue;
        };
        if pid == crate::wal_io::pid_portable().to_string() {
            continue; // nous-mêmes : c'est le cas « déjà ouvert ici », traité ailleurs
        }
        let fd_dir = entree.path().join("fd");
        let Ok(fds) = std::fs::read_dir(&fd_dir) else {
            continue;
        };
        let tient = fds.flatten().any(|fd| {
            std::fs::read_link(fd.path())
                .map(|c| c == cible)
                .unwrap_or(false)
        });
        if !tient {
            continue;
        }
        let commande = std::fs::read_to_string(entree.path().join("comm"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "?".to_string());
        trouves.push(format!("pid {pid} ({commande})"));
        if trouves.len() >= 4 {
            break; // au-delà, c'est du bruit : on nomme les premiers et on s'arrête
        }
    }
    if trouves.is_empty() {
        String::new()
    } else {
        format!(" (detenteur : {})", trouves.join(", "))
    }
}

/// macOS n'a pas de `/proc` : on demande à `lsof` (présent sur toute
/// installation, `/usr/sbin/lsof`) les PID qui tiennent le fichier. Chemin
/// d'ERREUR seulement — un refus de verrou est déjà un échec, le coût d'un
/// processus de plus n'y change rien, et nommer le détenteur est ce qui rend
/// le refus instruisible (mesuré le 01/11/2026 : `verrou_apres_drop` rouge
/// sur macOS parce que ce stub rendait une chaîne vide).
#[cfg(target_os = "macos")]
fn detecter_detenteur(fichier: &Path) -> String {
    let sortie = match std::process::Command::new("/usr/sbin/lsof")
        .args(["-F", "pc", "--"])
        .arg(fichier)
        .stderr(std::process::Stdio::null())
        .output()
    {
        Ok(o) => o,
        Err(_) => return String::new(),
    };
    // `-F pc` : une ligne `p<pid>` puis une ligne `c<commande>` par processus
    // (`-t` est incompatible avec `-F`, mesuré avec lsof 4.91).
    let texte = String::from_utf8_lossy(&sortie.stdout);
    let moi = crate::wal_io::pid_portable().to_string();
    let mut trouves: Vec<String> = Vec::new();
    let mut pid: Option<String> = None;
    for ligne in texte.lines() {
        if let Some(p) = ligne.strip_prefix('p') {
            pid = (p != moi).then(|| p.to_string());
        } else if let (Some(p), Some(c)) = (pid.take(), ligne.strip_prefix('c')) {
            trouves.push(format!("pid {p} ({c})"));
            if trouves.len() >= 4 {
                break;
            }
        }
    }
    if trouves.is_empty() {
        String::new()
    } else {
        format!(" (detenteur : {})", trouves.join(", "))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn detecter_detenteur(_fichier: &Path) -> String {
    String::new()
}

type TableVerrous = std::sync::Mutex<HashMap<PathBuf, std::sync::Weak<VerrouRepertoire>>>;

// POINTS D'ARRÊT DE TEST. Un témoin y installe une action qui s'exécute UNE fois, sur
// le fil qui atteint le point, pour interleaver deux fils de façon déterministe, sans
// course au hasard. Compilés seulement sous `cfg(test)` : en production `point` est
// vide et inlinée.
#[cfg(test)]
type PointsDeTest = std::cell::RefCell<std::collections::HashMap<&'static str, Box<dyn FnOnce()>>>;

#[cfg(test)]
thread_local! {
    static POINTS_DE_TEST: PointsDeTest =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Le refus `AlreadyExists` de `create` : même erreur pour le contrôle précoce et pour
/// `create_new`, afin que l'appelant ne distingue pas les deux chemins.
fn base_deja_initialisee(meta_path: &Path) -> SubstrateError {
    SubstrateError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("substrate already initialized: {}", meta_path.display()),
    ))
}

/// Arme `action` au point `nom`, pour le fil courant (consommée au premier passage).
#[cfg(test)]
pub(crate) fn armer_point(nom: &'static str, action: Box<dyn FnOnce()>) {
    POINTS_DE_TEST.with(|p| p.borrow_mut().insert(nom, action));
}

#[cfg(test)]
fn point(nom: &'static str) {
    // L'action est RETIRÉE avant d'être exécutée : elle peut elle-même repasser par ce
    // point (un `create` imbriqué) sans se redéclencher, et sans tenir l'emprunt.
    let action = POINTS_DE_TEST.with(|p| p.borrow_mut().remove(nom));
    if let Some(action) = action {
        action();
    }
}

#[cfg(not(test))]
#[inline(always)]
fn point(_nom: &'static str) {}

fn registre_verrous() -> &'static TableVerrous {
    static TABLE: std::sync::OnceLock<TableVerrous> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Acquiert — ou PARTAGE — le verrou du répertoire `chemin`.
///
/// ── POURQUOI UN REGISTRE, ET PAS UN `flock` NU ──
///
/// La section Safety de ce module a longtemps promis un verrou exclusif qui
/// n'existait pas : `fs2` n'était même pas une dépendance du crate, et le
/// commentaire SAFETY d'`open_inner` disait le contraire — « the directory is
/// not locked against other processes yet ». C'est pourtant cette promesse qui
/// justifiait le `allow(unsafe_code)` : memmap2 ne garantit la sûreté mémoire
/// que si le fichier n'est pas muté concurremment par un AUTRE processus.
///
/// Un `flock` nu a été posé le 2026-08-21. Il cassait la production, et le
/// test l'a montré tout de suite. `flock` porte sur la DESCRIPTION DE FICHIER
/// OUVERTE, pas sur le processus : deux ouvertures du même répertoire dans le
/// MÊME processus se refusaient l'une l'autre. Or le pool d'`obrain-tmn` en
/// fait, délibérément — il ouvre HORS du verrou de sa table pour ne pas
/// sérialiser les ouvertures, puis résout la collision en jetant le perdant
/// (« course bénigne », `obrain_db_pool.rs:714`). Le test de non-régression de
/// la famine du 2026-07-23 tombait immédiatement.
///
/// D'où ce registre : la première ouverture d'un répertoire dans ce processus
/// prend le `flock` ; les suivantes PARTAGENT la même part. Les autres
/// processus restent dehors — ce qui est le seul objet de l'invariant.
///
/// (2026-08-31) MODE PARTAGÉ READ-ONLY : `exclusif=false` pose un `flock`
/// partagé (`LOCK_SH`) au lieu d'exclusif — plusieurs processus peuvent lire
/// le même store simultanément (le contrat de `Config::read_only`, qui était
/// promis mais non tenu). Le registre refuse de réutiliser une part partagée
/// pour une demande exclusive : un écrivain ne doit jamais coexister avec des
/// lecteurs partageant déjà le répertoire dans CE processus.
///
/// Le chemin est CANONISÉ avant indexation : deux écritures différentes du
/// même répertoire (lien symbolique, `..`, chemin relatif) doivent tomber sur
/// la même entrée, sinon le registre croirait à deux répertoires distincts et
/// le second `flock` échouerait sur le premier.
///
/// ── CE QUE LE VERROU GARANTIT, EXACTEMENT ──────────────────────────────────
/// C'est un verrou CONSULTATIF de PROCESSUS sur `substrate.dirlock` :
///
/// * exclusif (`open`) contre partagé (`open_read_only`, `open_shared_write`) :
///   exclusion mutuelle ENTRE PROCESSUS. Un lecteur seul ne s'ouvre pas tant
///   qu'un écrivain exclusif vit, et inversement — l'écrivain exclusif étant le
///   seul à tronquer une zone ou à migrer un format, c'est ce qui rend la
///   projection d'un lecteur sûre ;
/// * partagé contre partagé : AUCUNE exclusion. Un lecteur seul coexiste avec
///   un ou plusieurs écrivains partagés VIVANTS et avec d'autres lecteurs. Le
///   verrou partagé ne garantit donc PAS l'absence d'écrivain ;
/// * dans un même processus, les ouvertures PARTAGENT la part : rien n'y est
///   exclu, sauf une demande exclusive sur une part partagée.
///
/// `creer = false` exige un verrou déjà présent. Le lecteur l'ouvre en lecture
/// seule et l'écrivain exclusif en lecture/écriture, exigé par `F_WRLCK`.
pub(crate) fn acquerir_verrou_repertoire(
    chemin: &Path,
    verrou_path: &Path,
    exclusif: bool,
    creer: bool,
) -> SubstrateResult<std::sync::Arc<VerrouRepertoire>> {
    // R7 (revue indépendante) : une ouverture qui croise la fermeture du dernier
    // `Arc` d'un AUTRE fil — micro-fenêtre entre `Arc::drop` (compteur à 0) et le
    // `Drop` qui, sous le mutex du registre, retire l'entrée ET ferme le
    // descripteur — reçoit un `WouldBlock` TRANSITOIRE. On réessaie BORNÉ ici, le
    // temps que ce `Drop` retire l'entrée : ainsi les appelants (moteur, PO,
    // this-rs, tests) n'ont pas à gérer ce cas chacun de leur côté. Les conflits
    // PERMANENTS (exclusif/partagé déjà ouvert) portent un message différent et ne
    // sont PAS réessayés : ils échouent comme avant, immédiatement.
    const ESSAIS: u32 = 1000; // × 1 ms ⇒ 1 s au plus, le `Drop` aboutit en µs
    let mut essai = 0u32;
    loop {
        match acquerir_verrou_repertoire_tentative(chemin, verrou_path, exclusif, creer) {
            Ok(part) => return Ok(part),
            Err(e) => {
                let transitoire = matches!(
                    &e,
                    SubstrateError::Io(io)
                        if io.kind() == std::io::ErrorKind::WouldBlock
                            && io.to_string().contains("is being closed")
                );
                if !transitoire || essai + 1 >= ESSAIS {
                    return Err(e);
                }
                essai += 1;
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }
}

fn acquerir_verrou_repertoire_tentative(
    chemin: &Path,
    verrou_path: &Path,
    exclusif: bool,
    creer: bool,
) -> SubstrateResult<std::sync::Arc<VerrouRepertoire>> {
    let cle = std::fs::canonicalize(chemin).unwrap_or_else(|_| chemin.to_path_buf());
    let mut table = registre_verrous()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    if let Some(faible) = table.get(&cle) {
        let Some(part) = faible.upgrade() else {
            // Entrée PRÉSENTE mais part EXPIRÉE : le dernier `Arc` est tombé, son `Drop`
            // a commencé, mais il attend CE mutex pour retirer l'entrée ET fermer le
            // descripteur. La remplacer ici (ancien comportement) laisserait ce `Drop`
            // retirer l'entrée d'une AUTRE part, puis fermer son descripteur : un
            // verrou de processus (`fcntl`) tombe à la fermeture de N'IMPORTE QUEL
            // descripteur du fichier, la nouvelle part perdrait donc son verrou, et une
            // troisième ouverture obtiendrait une coordination neuve qui contournerait
            // l'activité de la précédente. Seul `Drop` retire l'entrée et ferme, sous
            // ce mutex ; ici on REFUSE cette tentative. Le wrapper
            // `acquerir_verrou_repertoire` réessaie BORNÉ (1 s max) le temps que ce
            // `Drop` retire l'entrée, puis crée une coordination fraîche.
            return Err(SubstrateError::Io(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!(
                    "substrate {} is being closed in this process (its directory lock is \
                     still being released) — retry once the closing handle has finished.",
                    chemin.display()
                ),
            )));
        };
        // Même processus : on partage — SAUF demande exclusive sur une part partagée
        // existante (un écrivain à côté de lecteurs = viol).
        //
        // (obrain#171) Un ÉCRIVAIN PARTAGÉ ne rejoint pas une part EXCLUSIVE vivante
        // du même processus : le verrou inter-processus l'interdit déjà (`flock`
        // exclusif contre partagé), et sans cette règle le partagé lirait les écritures
        // en vol de l'exclusif (mesuré : `sonde_meme_processus.rs`) et pourrait
        // restaurer ses déclarations. Les lecteurs (`creer = false`) restent permis.
        let decision: SubstrateResult<()> = if !exclusif || part.exclusif {
            if !exclusif && creer && part.exclusif {
                Err(SubstrateError::Io(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    format!(
                        "substrate {} is already open for writing (exclusive) in this \
                         process — a shared-write handle cannot join it. Close the \
                         exclusive handle first.",
                        chemin.display()
                    ),
                )))
            } else {
                Ok(())
            }
        } else {
            Err(SubstrateError::Io(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!(
                    "substrate {} is already open read-only in this process — cannot \
                     upgrade to an exclusive (write) lock. Close the read-only holders \
                     first.",
                    chemin.display()
                ),
            )))
        };
        // Le mutex du registre est RELÂCHÉ AVANT de rendre la part OU d'échouer : `part`
        // peut être le DERNIER `Arc` (les autres détenteurs ont pu disparaître depuis
        // l'`upgrade`), et son `Drop` reprend ce même mutex, non réentrant. Détruite
        // sous le mutex, elle s'interbloquerait elle-même.
        drop(table);
        point("acquerir_apres_upgrade");
        return decision.map(|()| part);
    }

    // `.create(true)` : les stores antérieurs à ce verrou dédié n'ont pas encore
    // `substrate.dirlock` — on le crée au premier accès (fichier vide, contenu
    // jamais lu : seule sa durée de vie compte, pour porter le `flock`).
    let fichier = if creer {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(verrou_path)
            .map_err(SubstrateError::Io)?
    } else if exclusif {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(verrou_path)?
    } else {
        match File::open(verrou_path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(SubstrateError::LectureSeuleRefusee {
                    raison: format!(
                        "{} n'a pas de fichier de verrou `{}` (base antérieure au verrou \
                         dédié) et une ouverture en lecture seule ne le crée pas ; ouvrez \
                         la base une fois en écriture, puis rouvrez en lecture seule",
                        chemin.display(),
                        zone::DIR_LOCK
                    ),
                });
            }
            Err(e) => return Err(SubstrateError::Io(e)),
        }
    };
    let res = verrouiller_fichier(&fichier, exclusif);
    res.map_err(|e| {
        SubstrateError::Io(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            format!(
                "substrate {} is already open by another process ({} lock on {} \
                 refused: {e}). Close the other holder first{}.{}",
                chemin.display(),
                if exclusif { "exclusive" } else { "shared" },
                verrou_path.display(),
                if exclusif {
                    " — note: read-only opens use a shared lock and can coexist"
                } else {
                    ""
                },
                // ── QUI TIENT LE VERROU, NOMMÉ DANS L'ERREUR ────────────────
                // Un refus de verrou sans détenteur nommé est un échec qu'on ne
                // peut pas instruire : deux exécutions d'une suite complète sont
                // tombées ici (`simplex_durability`) sans qu'on puisse dire QUI
                // tenait le `flock` — ni même si c'était un autre processus ou
                // une trace du précédent. Le système sait répondre (`/proc`) :
                // on le lui demande au moment du refus, et seulement là.
                detecter_detenteur(verrou_path)
            ),
        ))
    })?;

    let part = std::sync::Arc::new(VerrouRepertoire {
        chemin: cle.clone(),
        exclusif,
        fichier: Some(fichier),
        slots: std::sync::Arc::new(CoordinationSlots::default()),
    });
    table.insert(cle, std::sync::Arc::downgrade(&part));
    Ok(part)
}

/// Threshold below which `advise_huge_pages` refuses to apply the THP hint:
/// mappings smaller than this are too small to benefit from a 2 MB huge
/// page (they would waste TLB entries and fragment the address space).
/// 8 MB covers typical zone files on bootstrap while still letting growing
/// zones acquire huge-page backing as soon as they cross this threshold.
const HUGE_PAGE_MIN_BYTES: u64 = 8 * 1024 * 1024;

/// Cross-platform huge-page / Transparent-Huge-Pages hint for a mmap region.
///
/// * **Linux**: issues `madvise(MADV_HUGEPAGE)`. The kernel tries to back
///   the region with 2 MB pages where possible. Requires
///   `CONFIG_TRANSPARENT_HUGEPAGE=y`. If THP is disabled the call returns
///   `EINVAL` and we silently ignore it — the hint is advisory.
/// * **macOS / Windows / other**: no-op. Darwin's superpages require
///   allocation-time flags (`VM_FLAGS_SUPERPAGE_SIZE_2MB`) that memmap2
///   does not expose, and Windows large pages require a privileged token.
///   Both platforms fall back to default 4-16 KB pages without error.
///
/// The hint lives on the VMA, not the file descriptor, so this helper must
/// be invoked after every `map_mut` / remap. Zones smaller than
/// `HUGE_PAGE_MIN_BYTES` are skipped — they can't fill a single huge page.
///
/// ## Pilotage : `OBRAIN_TMN_HUGEPAGE` (défaut ON)
///
/// Poser `MADV_HUGEPAGE` inconditionnellement sur toute zone ≥ 8 Mio, re-posé à
/// chaque remap, fait exploser `FilePmdMapped` (les gros mappings des bases
/// live sont backés par des huge pages 2 Mo) : le reclaim/refault du noyau
/// travaille alors par blocs de 2 Mo au lieu de 4 Ko, ce qui AMPLIFIE le thrash
/// quand le processus vit collé à son plafond mémoire. Les huge pages restent
/// pourtant bénéfiques aux **balayages séquentiels** (hilbert/tiers, scan
/// complet) via le TLB. Ce compromis est donc rendu PILOTABLE au lieu d'être
/// gravé :
///
/// * absente / toute valeur autre que `0` ⇒ **ON** — le comportement d'origine,
///   INCHANGÉ par défaut ; une valeur inattendue retombe sur ON (le côté SÛR :
///   jamais de régression perf séquentielle silencieuse) ;
/// * `0` ⇒ **OFF** — aucune zone ne reçoit `MADV_HUGEPAGE`, on reste sur des
///   pages 4 Ko (idiome `OBRAIN_PROPS_INDEX_ORDONNE`, `map_or(true, v != "0")`).
///
/// Le défaut ON garantit qu'aucun déploiement ne change de comportement sans un
/// geste explicite : le gain (FilePmdMapped ↓ quand OFF) se MESURE au banc
/// (ON vs OFF) avec porte de non-régression (recall/query en ms) AVANT de
/// figer OFF. Suites possibles si le flag global s'avère trop grossier :
/// (b) conditionner par TYPE de zone (huge pages seulement sur les zones à accès
/// séquentiel — hilbert/veccol scanné en entier — pas sur props.v2 lu par clé) ;
/// (c) `MADV_NOHUGEPAGE` explicite sur les zones dispersées.
/// Vrai si le NOM de fichier est une zone props v2 (`substrate.props.v2` ou
/// `substrate.props.heap.v2`) : écrites par petits appends, lues par clé —
/// le THP n'y apporte rien et coûte à l'écriture (RFC multi-writer Levier 2,
/// 2026-09-06). Sans suffixe de séparateur : le nom est comparé tel quel.
fn est_zone_props_v2_nom(nom: &str) -> bool {
    nom == crate::props_zone::PROPS_V2_FILENAME || nom == crate::props_zone::PROPS_HEAP_V2_FILENAME
}

/// Cette zone gagne-t-elle à être projetée en pages de 2 Mio ?
///
/// Une colonne par clé ou par type, seulement si elle est à moitié remplie au moins. La plupart
/// n'ont de valeur que pour quelques nœuds, loin les uns des autres, et une écriture isolée y
/// donnait 2 Mio de disque et de mémoire à des zéros : 358 écritures réparties sur 1 Gio en
/// prenaient 733 Mo au lieu de 1,4 (Linux 6.18, ext4). Pleine, elle se balaie un tiers plus vite
/// en grandes pages.
fn en_grandes_pages(chemin: &Path, fichier: &File, longueur: u64) -> bool {
    let nom = chemin.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if est_zone_props_v2_nom(nom) {
        return false;
    }
    if !est_zone_par_nom(chemin) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        (fichier.metadata()).is_ok_and(|m| m.blocks().saturating_mul(1024) >= longueur)
    }
    #[cfg(not(unix))]
    {
        let _ = (fichier, longueur);
        false
    }
}

fn advise_huge_pages(map: &MmapMut, len: u64) {
    if !should_advise_huge_pages(len, huge_pages_enabled()) {
        // Sous le seuil, ou THP désactivé via OBRAIN_TMN_HUGEPAGE : on laisse le
        // mapping sur des pages 4 Ko (le comportement pré-hint). `let _ = map`
        // garde la liaison utilisée sur toutes les plateformes.
        let _ = map;
        return;
    }
    #[cfg(target_os = "linux")]
    {
        // Ignore the result: THP is a hint. Kernels without CONFIG_TRANSPARENT_HUGEPAGE
        // return EINVAL; we treat that as "no huge pages, back with regular 4K" which is
        // exactly the pre-hint behaviour.
        let _ = map.advise(Advice::HugePage);
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Keep the binding to silence the unused-var warning without cfg-annotating
        // the call site.
        let _ = map;
    }
}

/// Décision PURE : faut-il poser `MADV_HUGEPAGE` sur un mapping de `len` octets,
/// étant donné le flag `enabled` ? Les deux seuls leviers sont le seuil de
/// taille (`HUGE_PAGE_MIN_BYTES`) et le flag `OBRAIN_TMN_HUGEPAGE`. Isoler cette
/// décision de tout effet de bord la rend directement falsifiable au test.
fn should_advise_huge_pages(len: u64, enabled: bool) -> bool {
    enabled && len >= HUGE_PAGE_MIN_BYTES
}

/// Lit le flag `OBRAIN_TMN_HUGEPAGE`. Défaut **ON** : absente ou toute valeur
/// autre que `"0"` conserve le comportement d'origine ; une valeur inattendue
/// retombe donc sur ON, le côté SÛR (jamais de régression perf séquentielle
/// silencieuse). Seul `"0"` coupe les huge pages. Même idiome que
/// `OBRAIN_PROPS_INDEX_ORDONNE` (`store.rs`), défaut ON assumé.
///
/// NB : comme les autres flags du crate, il est lu au moment de l'advise (donc
/// à chaque `open_or_create`/`grow_to`+remap), pas via un cache à chaud ; en
/// pratique son effet se constate au PROCHAIN BOOT du service — on ne redémarre
/// pas le service vivant pour le mesurer.
fn huge_pages_enabled() -> bool {
    std::env::var("OBRAIN_TMN_HUGEPAGE").map_or(true, |v| v != "0")
}

/// Canonical names for the per-zone files inside a substrate directory.
pub mod zone {
    pub const META: &str = "substrate.meta";
    pub const NODES: &str = "substrate.nodes";
    pub const EDGES: &str = "substrate.edges";
    pub const PROPS: &str = "substrate.props";
    pub const STRINGS: &str = "substrate.strings";
    pub const TIER0: &str = "substrate.tier0";
    pub const TIER1: &str = "substrate.tier1";
    pub const TIER2: &str = "substrate.tier2";

    /// Le nom de fichier que donnaient les versions antérieures à un nom libre : caractères
    /// ordinaires tels quels, le reste en `%xx`. `Doc` et `doc` s'y confondent là où le
    /// système de fichiers ignore la casse. Sert à retirer ces fichiers.
    pub fn ancien_nom(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for b in s.bytes() {
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02x}"));
            }
        }
        out
    }

    /// Le fichier d'un index `(label, propriété)` : `<préfixe><label>.<propriété>`, un seul
    /// par couple.
    pub fn nom_d_index(prefixe: &str, label: &str, propriete: &str) -> String {
        let [l, p] = [label, propriete].map(|n| nom_distinct(n, Casse::Basse));
        format!("{prefixe}{l}.{p}")
    }

    /// Retire de `dossier` le fichier d'un index à son ancien nom, s'il en a changé. Son nom
    /// est comparé à la lettre : sans casse, ce serait le fichier d'un autre index.
    pub fn retirer_ancien_index(
        dossier: &std::path::Path,
        prefixe: &str,
        label: &str,
        propriete: &str,
    ) {
        let ancien = format!("{prefixe}{}.{}", ancien_nom(label), ancien_nom(propriete));
        if ancien == nom_d_index(prefixe, label, propriete) || !dossier.join(&ancien).is_file() {
            return;
        }
        let Ok(entrees) = std::fs::read_dir(dossier) else {
            return;
        };
        if entrees.flatten().any(|e| e.file_name() == ancien.as_str()) {
            let _ = std::fs::remove_file(dossier.join(ancien));
        }
    }

    /// La casse où s'écrit d'habitude une famille de noms.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Casse {
        /// Types de relation : `HAS_FILE`.
        Haute,
        /// Propriétés : `qualified_name`.
        Basse,
    }

    /// Le nom de fichier d'un nom libre. Un nom usuel (au plus 64 octets : lettres sans
    /// accent dans sa casse, chiffres, `_`, `-`) reste tel quel. Tout autre devient un début
    /// lisible, `~`, puis 32 chiffres de son SHA-256.
    ///
    /// Deux noms différents ont donc deux fichiers, y compris là où le système de fichiers
    /// ignore la casse (macOS, Windows), et aucun nom n'est trop long pour lui.
    pub fn nom_distinct(nom: &str, casse: Casse) -> String {
        use sha2::Digest as _;
        use std::fmt::Write as _;
        let usuel = |o: u8| match casse {
            Casse::Haute => o.is_ascii_uppercase(),
            Casse::Basse => o.is_ascii_lowercase(),
        };
        let neutre = |o: u8| o.is_ascii_digit() || o == b'_' || o == b'-';
        if (1..=64).contains(&nom.len()) && nom.bytes().all(|o| usuel(o) || neutre(o)) {
            return nom.to_string();
        }
        let mut sortie: String = (nom.chars().take(32))
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        sortie.push('~');
        for octet in &sha2::Sha256::digest(nom.as_bytes())[..16] {
            let _ = write!(sortie, "{octet:02x}");
        }
        sortie
    }

    /// Ce qui précède le couple dans le fichier d'un index texte.
    pub const PREFIXE_INDEX_TEXTE: &str = "substrate.textidx.";

    /// Ce qui précède le couple dans la zone d'un palier d'index vectoriel, `niveau` ∈
    /// {0, 1, 2}. Les zones non nommées [`TIER0`]..[`TIER2`] restent celles de l'index
    /// unique historique de la base (`SubstrateStore::load_tier_index`,
    /// `examples/rebuild_tiers.rs`).
    pub fn prefixe_de_palier(niveau: u8) -> String {
        format!("substrate.tier{niveau}.")
    }

    pub const HILBERT: &str = "substrate.hilbert";
    pub const COMMUNITY: &str = "substrate.community";
    /// Side-column Z-order (Morton) — clé logique u32/slot sur le même plan
    /// (centrality × degree) que la colonne Hilbert (superposition « ordre Z »).
    pub const ZORDER: &str = "substrate.zorder";
    /// Grille de tri persistée `(order, max_degree)` du dernier bulk sort —
    /// interprétation des colonnes Hilbert/Zorder (RFC zorder-superposition).
    /// Fichier 12 o, hint : absent ⇒ pas d'accélération zruns (le compactage
    /// efface HILBERT_SORTED et ne met donc pas ce fichier à jour).
    pub const ZGRID: &str = "substrate.zgrid";
    pub const ENGRAM_MEMBERS: &str = "substrate.engram_members";
    /// Poids par membre d'engramme (f32, même ordre que engram_members).
    pub const ENGRAM_WEIGHTS: &str = "substrate.engram_weights";
    pub const ENGRAM_BITSET: &str = "substrate.engram_bitset";
    /// Répertoire des simplexes — records fixes 32 B (T4, décision 2d461b89).
    pub const SIMPLEX_DIR: &str = "substrate.simplex_dir";
    /// Incidence sommet→simplexes — répertoire plat 16 B par slot de nœud.
    pub const SIMPLEX_INCIDENCE: &str = "substrate.simplex_incidence";
    pub const WAL: &str = "substrate.wal";
    pub const CHECKPOINT: &str = "substrate.checkpoint";
    /// Verrou de répertoire inter-processus. Fichier dédié STABLE, jamais
    /// renommé ni tronqué : le `flock` (exclusif = écriture, partagé = lecture)
    /// y est posé pour la vie du processus. C'est le point d'ancrage du verrou
    /// d'écrivain — SANS lui, poser le verrou sur `substrate.meta` le faisait
    /// porter sur un inode que `checkpoint::atomically_write_meta` REMPLACE
    /// (tmp + rename) à chaque checkpoint : après le rename, l'ancien détenteur
    /// tenait son `flock` sur un inode « deleted » tandis qu'un nouvel écrivain
    /// prenait un `flock` frais sur le nouvel inode → deux écrivains coexistants
    /// → WAL corrompu → messages perdus au replay (invariant mono-écrivain violé).
    pub const DIR_LOCK: &str = "substrate.dirlock";
    /// Verrou de REJEU (voir `verrou_rejeu_bloquant`). Nommé dans la
    /// famille des verrous pour être exclu des énumérations de zones.
    pub const REJEU_LOCK: &str = "substrate.rejeulock";

    /// (obrain#171) Verrou de RESTAURATION des déclarations orphelines par un
    /// écrivain PARTAGÉ (`open_shared_write`), tenu entre le relevé du WAL et
    /// l'écriture de sa clôture. Deux partagés qui ouvrent ensemble ne doivent
    /// pas restaurer deux fois : le second écraserait une écriture du premier.
    /// Fichier créé au premier usage (écrivain partagé seulement).
    pub const RESTAURATION_LOCK: &str = "substrate.restauration.lock";

    pub const ALL_MMAPPED: &[&str] = &[
        NODES,
        EDGES,
        PROPS,
        STRINGS,
        TIER0,
        TIER1,
        TIER2,
        HILBERT,
        COMMUNITY,
        ZORDER,
        ENGRAM_MEMBERS,
        ENGRAM_BITSET,
        SIMPLEX_DIR,
        SIMPLEX_INCIDENCE,
    ];
}

/// Enumeration of zones exposed as typed handles.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Zone {
    Nodes,
    Edges,
    Props,
    Strings,
    Tier0,
    Tier1,
    Tier2,
    Hilbert,
    Community,
    /// Z-order (Morton) side-column — u32/slot, clé logique par préfixe sur
    /// le même plan (centrality × degree) que `Zone::Hilbert`. Remplie dans
    /// les mêmes passes (bulk sort, compactage) ; sémantique « hint »
    /// identique à Hilbert (cf. RFC zorder-superposition).
    Zorder,
    /// Engram-membership side-table (T7). Maps `engram_id: u16 → Vec<u32>`
    /// node slot IDs via an in-place directory + append-only payload.
    EngramMembers,
    /// Per-node 64-bit engram signature (T7 Step 1). One u64 per node slot,
    /// used as a Bloom-filter-like candidate prune for Hopfield recall.
    EngramBitset,
    /// Poids par membre d'engramme (f32), même ordre et même géométrie que
    /// `EngramMembers` — l'état dynamique du membre, pas son identité.
    EngramWeights,
    /// Répertoire des simplexes (T4, décision 2d461b89 option B) :
    /// `SimplexRecord` fixes 32 B, `simplex_id` = index. Les membres et
    /// propriétés des hyperarêtes vivent dans le side-car nommé
    /// `substrate.simplex_heap` (voir `crate::simplex_zone`).
    SimplexDir,
    /// Incidence sommet→simplexes (T4) : répertoire plat 16 B par slot de
    /// nœud (tête/queue U48 + compteur), pages de postings 4 KiB dans le
    /// side-car nommé `substrate.simplex_postings` (voir
    /// `crate::simplex_incidence`). Lecture en O(degré simplicial).
    SimplexIncidence,
}

impl Zone {
    pub fn filename(self) -> &'static str {
        match self {
            Zone::Nodes => zone::NODES,
            Zone::Edges => zone::EDGES,
            Zone::Props => zone::PROPS,
            Zone::Strings => zone::STRINGS,
            Zone::Tier0 => zone::TIER0,
            Zone::Tier1 => zone::TIER1,
            Zone::Tier2 => zone::TIER2,
            Zone::Hilbert => zone::HILBERT,
            Zone::Community => zone::COMMUNITY,
            Zone::Zorder => zone::ZORDER,
            Zone::EngramMembers => zone::ENGRAM_MEMBERS,
            Zone::EngramBitset => zone::ENGRAM_BITSET,
            Zone::EngramWeights => zone::ENGRAM_WEIGHTS,
            Zone::SimplexDir => zone::SIMPLEX_DIR,
            Zone::SimplexIncidence => zone::SIMPLEX_INCIDENCE,
        }
    }
}

// ---------------------------------------------------------------------------
// Mode MÉMOIRE — le substrat sans système de fichiers
// ---------------------------------------------------------------------------

/// Nom de répertoire SYNTHÉTIQUE du mode mémoire.
///
/// Il n'existe aucun répertoire de ce nom : toute E/S qui s'y risquerait échoue
/// proprement (`NotFound`), plutôt que d'écrire par accident dans le dépôt.
/// Sur wasm32, les E/S échouent de toute façon sans trapper.
const MEMORY_DIR: &str = "<memoire:obrain>";

/// Une zone qui vit en RAM, PARTAGÉE par toutes les poignées qui l'ouvrent.
///
/// POURQUOI CE TYPE EXISTE. `wasm32-unknown-unknown` n'a pas de système de
/// fichiers : `std::fs` y échoue et `std::env::temp_dir()` y panique. Le « mode
/// mémoire » du moteur était pourtant un substrat FICHIER dans un répertoire
/// temporaire (`SubstrateFile::open_tempfile`), donc aucune base ne pouvait
/// naître dans un navigateur — mesuré : `new Database()` trappait.
///
/// INVARIANT DE PARTAGE — le cœur de la décision. Deux poignées ouvertes sur la
/// MÊME zone voient les MÊMES octets : c'est ce que le mmap assure gratuitement
/// (cache de pages), et le code s'y appuie déjà — `blob_column` garde `idx`/
/// `dat`, `degree_column` garde `zf`, le `Writer` a un cache de zones. Des
/// tampons possédés par poignée divergeraient EN SILENCE : corruption, pas
/// erreur. D'où l'`Arc` ici et le registre de [`RamDir`].
#[derive(Debug)]
pub(crate) struct RamZone {
    /// Octets de la zone. `UnsafeCell` parce que les vues sont rendues depuis
    /// `&self`, comme `as_slice` sur un mmap, alors que plusieurs poignées
    /// partagent la même allocation.
    data: std::cell::UnsafeCell<Vec<u8>>,
}

// SAFETY: contrat identique à celui d'un mmap partagé entre poignées, que ce
// code pratique déjà — la sérialisation vient des verrous du substrat (un seul
// écrivain), et `wasm32-unknown-unknown` n'a aucun thread OS. Le mode mémoire
// n'est construit par le moteur QUE sur wasm ; sur natif il n'est atteint que
// par les tests unitaires qui en font leur objet.
unsafe impl Send for RamZone {}
unsafe impl Sync for RamZone {}

impl RamZone {
    fn with_len(len: usize) -> Self {
        Self {
            data: std::cell::UnsafeCell::new(vec![0u8; len]),
        }
    }

    fn len_u64(&self) -> u64 {
        // SAFETY: lire la longueur pendant qu'une autre poignée écrit serait
        // déjà un viol du contrat du substrat (voir `as_slice_mut`).
        unsafe { (*self.data.get()).len() as u64 }
    }

    /// Vue lecture.
    ///
    /// # Safety
    /// Même contrat qu'un mmap : l'appelant garantit qu'aucune vue MUTABLE
    /// n'est vivante sur cette zone en même temps.
    unsafe fn as_slice(&self) -> &[u8] {
        // SAFETY: délégué à l'appelant (cf. `# Safety`).
        unsafe { &*self.data.get() }
    }

    /// Vue écriture.
    ///
    /// # Safety
    /// Même contrat qu'un mmap : aucune autre vue (lecture ou écriture) ne doit
    /// être vivante sur cette zone pendant la durée de celle-ci.
    // Accès mmap : le contrat est dans `# Safety`, comme pour `memmap2`. Rendre
    // un `&mut` depuis un `&self` est le geste même d une vue écriture sur une
    // zone mappée ; l interdiction est ici explicite plutôt que silencieuse.
    #[allow(clippy::mut_from_ref)]
    unsafe fn as_slice_mut(&self) -> &mut [u8] {
        // SAFETY: délégué à l'appelant (cf. `# Safety`).
        unsafe { &mut *self.data.get() }
    }

    /// Croissance (ou rétrécissement) zéro-rempli — l'équivalent de
    /// `set_len` + remap.
    ///
    /// # Safety
    /// La réallocation DÉPLACE les octets : aucune vue ne doit être vivante.
    /// C'est exactement ce qu'exige déjà `ZoneFile::grow_to` en mode mmap, où le
    /// remap change l'adresse — le contrat n'est donc pas assoupli.
    unsafe fn resize(&self, new_len: u64) {
        // SAFETY: délégué à l'appelant (cf. `# Safety`).
        let v = unsafe { &mut *self.data.get() };
        v.resize(new_len as usize, 0);
    }
}

/// Le « répertoire » d'un substrat en mémoire : le registre des zones.
///
/// Il tient le rôle du répertoire du mode fichier, et surtout il rend à chaque
/// appel la MÊME `Arc<RamZone>` pour un même nom — sans quoi l'invariant de
/// partage décrit sur [`RamZone`] serait perdu.
#[derive(Debug, Default)]
struct RamDir {
    zones: std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<RamZone>>>,
}

impl RamDir {
    /// Rend la zone `nom`, en la créant à `len_initial` si elle n'existe pas
    /// encore. Une zone déjà présente n'est JAMAIS redimensionnée ici : sa
    /// longueur appartient à ses poignées.
    fn zone(&self, nom: &str, len_initial: usize) -> std::sync::Arc<RamZone> {
        let mut garde = self
            .zones
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        garde
            .entry(nom.to_string())
            .or_insert_with(|| std::sync::Arc::new(RamZone::with_len(len_initial)))
            .clone()
    }

    /// Noms des zones enregistrées — l'équivalent, en mémoire, d'un `read_dir`.
    /// Sert à l'instantané (`crate::instantane`), qui doit emporter TOUTES les
    /// zones, y compris les colonnes latérales créées à la volée.
    fn noms(&self) -> Vec<String> {
        let garde = self
            .zones
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        garde.keys().cloned().collect()
    }

    /// Rend la zone `nom` SEULEMENT si elle existe déjà (ouverture en lecture).
    fn zone_existante(&self, nom: &str) -> Option<std::sync::Arc<RamZone>> {
        let garde = self
            .zones
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        garde.get(nom).cloned()
    }
}

/// Le fichier d'une zone projetée. Une projection vit sans lui : il ne sert qu'à grandir, à
/// rétrécir et à synchroniser.
#[derive(Debug)]
enum Descripteur {
    Tenu(File),
    /// Rendu au système, rouvert par son chemin le temps d'un appel. Pour les zones qui se
    /// comptent par centaines (une par type de relation, une ou deux par clé) : un processus
    /// n'a droit qu'à 256 fichiers ouverts sur macOS, 1 024 sur Linux, et les épuiser fait
    /// échouer tout le reste. Porte l'identité du fichier projeté : un `rename` a pu mettre
    /// un autre fichier à sa place.
    Rendu {
        projete: Identite,
        ecriture: bool,
    },
}

/// Une zone par type de relation ou par clé : voir [`Descripteur::Rendu`].
fn est_zone_par_nom(chemin: &Path) -> bool {
    let nom = chemin.file_name().and_then(|n| n.to_str()).unwrap_or("");
    [
        crate::typed_degree::TYPED_DEGREE_FILENAME_PREFIX,
        "substrate.veccol.",
        "substrate.blobcol.",
    ]
    .iter()
    .any(|p| nom.starts_with(p))
}

/// Volume et numéro du fichier. Rien hors d'Unix, où un fichier projeté ne se remplace pas.
type Identite = Option<(u64, u64)>;

fn identite(m: &std::fs::Metadata) -> Identite {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        None
    }
}

/// Le fichier, tenu ou rouvert.
enum FichierDeZone<'a> {
    Tenu(&'a File),
    Rouvert(File),
}

impl std::ops::Deref for FichierDeZone<'_> {
    type Target = File;
    fn deref(&self) -> &File {
        match self {
            Self::Tenu(f) => f,
            Self::Rouvert(f) => f,
        }
    }
}

impl Descripteur {
    fn pour(chemin: &Path, fichier: File, ecriture: bool) -> std::io::Result<Self> {
        Ok(if est_zone_par_nom(chemin) {
            Self::Rendu {
                projete: identite(&fichier.metadata()?),
                ecriture,
            }
        } else {
            Self::Tenu(fichier)
        })
    }

    fn fichier(&self, chemin: &Path) -> std::io::Result<FichierDeZone<'_>> {
        match self {
            Self::Tenu(f) => Ok(FichierDeZone::Tenu(f)),
            Self::Rendu { projete, ecriture } => {
                let f = (OpenOptions::new().read(true).write(*ecriture)).open(chemin)?;
                if identite(&f.metadata()?) != *projete {
                    return Err(std::io::Error::other(format!(
                        "{} a été remplacé depuis sa projection",
                        chemin.display()
                    )));
                }
                Ok(FichierDeZone::Rouvert(f))
            }
        }
    }

    /// Taille du fichier projeté ; `None` s'il n'est plus à ce chemin.
    fn longueur(&self, chemin: &Path) -> std::io::Result<Option<u64>> {
        match self {
            Self::Tenu(f) => Ok(Some(f.metadata()?.len())),
            Self::Rendu { projete, .. } => {
                let m = std::fs::metadata(chemin)?;
                Ok((identite(&m) == *projete).then_some(m.len()))
            }
        }
    }
}

/// Ce que le système de fichiers dit de ses trous.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod trous {
    use std::fs::File;
    use std::ops::Range;
    use std::os::fd::AsRawFd as _;

    /// Les premiers octets que `fichier` porte à partir de `position`. Voir
    /// [`super::ZoneFile::fin_du_trou`]. `None` : il ne le dit pas, ou on ne s'y fie pas.
    pub(super) fn suite(fichier: &File, position: u64) -> Option<Range<u64>> {
        if !fiable(fichier) {
            return None;
        }
        let chercher = |quoi, depuis: u64| {
            let depuis = libc::off_t::try_from(depuis).ok()?;
            // SAFETY: un descripteur ouvert, et un appel qui ne lit que lui.
            let lu = unsafe { libc::lseek(fichier.as_raw_fd(), depuis, quoi) };
            if lu >= 0 {
                return u64::try_from(lu).ok();
            }
            // Plus rien jusqu'au bout.
            let erreur = std::io::Error::last_os_error().raw_os_error();
            (erreur == Some(libc::ENXIO)).then_some(u64::MAX)
        };
        let debut = chercher(libc::SEEK_DATA, position)?;
        let fin = if debut == u64::MAX {
            debut
        } else {
            chercher(libc::SEEK_HOLE, debut)?
        };
        Some(debut..fin)
    }

    /// Tous les trous de `fichier` jusqu'à `longueur`, dans l'ordre. `None` : on ne sait pas.
    ///
    /// Tant qu'une projection peut écrire dans un fichier, APFS répond à `SEEK_DATA` qu'il n'a
    /// aucun trou. `F_LOG2PHYS_EXT` les dit, mais aussi là où une page écrite n'a pas encore sa
    /// place sur le disque : `msync` la lui donne d'abord. `fsync` n'y suffit pas : mesuré, 8
    /// pages écrites sur 40 passaient encore pour des trous.
    #[cfg(target_os = "macos")]
    pub(super) fn tous(fichier: &File, longueur: u64) -> Option<Vec<Range<u64>>> {
        /// Au-delà, ce qui suit n'est pas relevé, et se lira.
        const MAX: usize = 1 << 20;
        if !fiable(fichier) {
            return None;
        }
        let taille = usize::try_from(longueur).ok()?;
        // SAFETY: une projection partagée en lecture, rendue avant la fin de l'appel, sur un
        // fichier que personne ne raccourcit pendant qu'il est projeté.
        let ecrit = unsafe {
            let map = memmap2::MmapOptions::new().len(taille).map(fichier).ok()?;
            libc::msync(map.as_ptr().cast_mut().cast(), taille, libc::MS_SYNC) == 0
        };
        if !ecrit {
            return None;
        }
        let (mut trous, mut position) = (Vec::new(), 0);
        while position < longueur && trous.len() < MAX {
            // SAFETY: des entiers, que l'appel remplit ; `packed`, donc lus par copie.
            let mut ou: libc::log2phys = unsafe { std::mem::zeroed() };
            ou.l2p_contigbytes = libc::off_t::try_from(longueur - position).ok()?;
            ou.l2p_devoffset = libc::off_t::try_from(position).ok()?;
            // SAFETY: un descripteur ouvert, et la structure que l'appel attend.
            let r = unsafe {
                libc::fcntl(
                    fichier.as_raw_fd(),
                    libc::F_LOG2PHYS_EXT,
                    std::ptr::from_mut(&mut ou),
                )
            };
            let (combien, sur_disque) = (ou.l2p_contigbytes, ou.l2p_devoffset);
            if r != 0 || combien <= 0 {
                return None;
            }
            let fin = position + u64::try_from(combien).ok()?;
            if sur_disque == -1 {
                trous.push(position..fin);
            }
            position = fin;
        }
        Some(trous)
    }

    /// Fait un trou dans `fichier` : ces octets se lisent à zéro et ne prennent plus de disque.
    /// Le début et la longueur sont des multiples de la page.
    pub(super) fn percer(fichier: &File, debut: u64, longueur: u64) -> std::io::Result<()> {
        let octets = |n: u64| libc::off_t::try_from(n).map_err(std::io::Error::other);
        let (debut, longueur) = (octets(debut)?, octets(longueur)?);
        #[cfg(target_os = "linux")]
        // SAFETY: un descripteur ouvert, et un appel qui ne lit que lui.
        let r = unsafe {
            libc::fallocate(
                fichier.as_raw_fd(),
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                debut,
                longueur,
            )
        };
        #[cfg(target_os = "macos")]
        // SAFETY: un descripteur ouvert, et une structure que l'appel ne fait que lire.
        let r = unsafe {
            let trou = libc::fpunchhole_t {
                fp_flags: 0,
                reserved: 0,
                fp_offset: debut,
                fp_length: longueur,
            };
            libc::fcntl(
                fichier.as_raw_fd(),
                libc::F_PUNCHHOLE,
                std::ptr::from_ref(&trou),
            )
        };
        if r == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    fn fiable(fichier: &File) -> bool {
        let mut etat = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: un descripteur ouvert, et la place que l'appel remplit.
        if unsafe { libc::fstatfs(fichier.as_raw_fd(), etat.as_mut_ptr()) } != 0 {
            return false;
        }
        // SAFETY: remplie, l'appel ayant réussi.
        let etat = unsafe { etat.assume_init() };
        #[cfg(target_os = "linux")]
        {
            const EXT: i64 = 0xEF53;
            const XFS: i64 = 0x5846_5342;
            const BTRFS: i64 = 0x9123_683E;
            const TMPFS: i64 = 0x0102_1994;
            #[allow(clippy::unnecessary_cast)] // `f_type` change de largeur avec la libc.
            let genre = etat.f_type as i64 & 0xFFFF_FFFF;
            [EXT, XFS, BTRFS, TMPFS].contains(&genre)
        }
        #[cfg(target_os = "macos")]
        {
            let nom = etat.f_fstypename.iter().take_while(|c| **c != 0);
            nom.map(|c| *c as u8).eq(*b"apfs")
        }
    }
}

/// De quoi une `ZoneFile` est faite : un fichier mmapé (mode natif), ou des
/// octets en mémoire (mode sans système de fichiers).
#[derive(Debug)]
enum ZoneBacking {
    /// Fichier mmapé — comportement natif, strictement inchangé.
    Mmap {
        file: Descripteur,
        map: Option<MmapMut>,
    },
    /// Zone en mémoire, partagée par le registre de [`RamDir`].
    Ram(std::sync::Arc<RamZone>),
    /// Zone d'une ouverture en LECTURE SEULE : fichier ouvert sans droit
    /// d'écriture, projeté en privé (copy-on-write), partagée par le registre
    /// de [`RegistrePrive`]. Rien de ce qui s'y écrit n'atteint le disque.
    Privee(std::sync::Arc<ZonePrivee>),
}

// ═══════════════════════════════════════════════════════════════════════════
//  ZONES D'UNE OUVERTURE EN LECTURE SEULE — privées, jamais écrites sur disque
// ═══════════════════════════════════════════════════════════════════════════

/// Au-delà de cette taille, une zone ADOSSÉE À UN FICHIER n'est pas recopiée en
/// mémoire pour grandir : l'ouverture en lecture seule est refusée (voir
/// [`ZonePrivee::grandir`]).
const PLAFOND_COPIE_PRIVEE: usize = 1 << 30;

/// Réserve d'adresses minimale d'une zone née en mémoire : des pages anonymes
/// jamais touchées ne coûtent ni RAM ni disque, et tant que la zone grandit
/// dans sa réserve elle ne DÉMÉNAGE pas.
const RESERVE_MEMOIRE_MIN: usize = 16 << 20;

/// Les octets d'une [`ZonePrivee`].
#[derive(Debug)]
enum OctetsPrives {
    /// Fichier absent ou vide : aucune projection.
    Vide,
    /// Projection PARTAGÉE en lecture seule (`MAP_SHARED`, `PROT_READ`) d'un
    /// fichier que ce lecteur n'a pas encore écrit : elle suit le cache de
    /// pages, donc les écritures d'un écrivain partagé vivant. Toute écriture
    /// la remplace d'abord par une projection [`Self::Fichier`] (voir
    /// [`ZonePrivee::as_slice_mut`]).
    ///
    /// (2026-11-13, #157) Mesuré sous macOS (XNU, Darwin 25.5) : une
    /// projection `MAP_PRIVATE` est un INSTANTANÉ pris au `mmap`, même pour
    /// les pages jamais touchées — un `pwrite` ou une écriture `MAP_SHARED`
    /// faite ensuite par un autre descripteur n'y apparaît jamais. Sous
    /// Linux, les pages privées non écrites suivent le cache de pages ;
    /// POSIX laisse ce point non spécifié. Un lecteur projeté en privé ne
    /// voyait donc, sous macOS, aucune valeur écrite après son ouverture.
    FichierPartage(MmapMut),
    /// Projection PRIVÉE (`MAP_PRIVATE`, copy-on-write) d'un fichier ouvert en
    /// lecture seule. Une écriture ne modifie que la copie de la page dans CE
    /// processus ; le fichier et les autres processus ne la voient jamais.
    Fichier(MmapMut),
    /// Octets nés en mémoire (fichier absent, ou zone qui a dû grandir au-delà
    /// de son fichier) : pages anonymes, réservées plus large que `len`.
    Memoire(MmapMut),
}

#[derive(Debug)]
struct EtatPrive {
    octets: OctetsPrives,
    /// Longueur LOGIQUE de la zone (≤ taille de la projection).
    len: usize,
    /// Projections remplacées (croissance, reprojection). Elles ne sont
    /// détruites qu'avec la zone : une vue rendue par une AUTRE poignée avant le
    /// remplacement reste donc valide. Leur nombre est logarithmique (les
    /// fichiers grandissent ×1,5, les réserves doublent).
    retraites: Vec<MmapMut>,
}

/// Une zone vue par une ouverture en LECTURE SEULE.
///
/// LE CONTRAT, ET QUI LE TIENT. Ouvrir une base en lecture seule ne doit
/// modifier aucun octet d'aucun fichier. Ce n'est pas une discipline demandée
/// au code appelant : le fichier est ouvert SANS droit d'écriture, et il est
/// projeté en PRIVÉ. Le rejeu du WAL, la reconstruction d'une colonne de
/// degrés, le restampage d'une chaîne — tout ce que l'ouverture écrivait
/// autrefois dans les zones — écrit désormais dans des pages copiées à la
/// première écriture, propres à ce processus. `set_len`, `pwrite` et `fsync`
/// ne sont jamais appelés ; s'ils l'étaient, le descripteur les refuserait.
///
/// CE QUE VOIT LE LECTEUR. Tant qu'il n'a rien écrit dans une zone, elle est
/// projetée en PARTAGÉ et en lecture seule : si un écrivain partagé vivant la
/// modifie, le lecteur le voit, sur toutes les plateformes. À la première
/// écriture (rejeu), la zone passe à une projection privée prise à cet
/// instant : sous Linux, seules les pages écrites sont alors figées ; sous
/// macOS, une projection privée est un instantané entier (voir
/// [`OctetsPrives::FichierPartage`]).
/// Les octets, eux, ne disent pas si l'écrivain les a VALIDÉS : c'est
/// `suivi_lecteur` qui l'apprend du WAL, et le `Writer` du lecteur rend supprimé
/// un nœud ou une arête en attente (obrain#599).
///
/// PARTAGE ENTRE POIGNÉES. Le code s'appuie sur le fait que deux poignées de
/// la même zone voient les mêmes octets (le rejeu écrit par les siennes, le
/// `Writer` relit par les siennes). Un `MAP_SHARED` l'offrait gratuitement ;
/// deux projections privées divergeraient. D'où le [`RegistrePrive`] : une
/// seule `ZonePrivee` par fichier et par ouverture, partagée par `Arc`.
pub(crate) struct ZonePrivee {
    chemin: PathBuf,
    /// Descripteur en LECTURE SEULE ; `None` si le fichier n'existait pas à
    /// l'ouverture (il n'est pas créé : la zone vit alors en mémoire).
    fichier: Option<Descripteur>,
    etat: std::cell::UnsafeCell<EtatPrive>,
}

// SAFETY: même contrat que `RamZone` et qu'un mmap partagé entre poignées — la
// sérialisation des écritures vient des verrous du substrat.
unsafe impl Send for ZonePrivee {}
unsafe impl Sync for ZonePrivee {}

impl std::fmt::Debug for ZonePrivee {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZonePrivee")
            .field("chemin", &self.chemin)
            .field("fichier", &self.fichier.is_some())
            .finish_non_exhaustive()
    }
}

impl ZonePrivee {
    /// Ouvre `chemin` SANS droit d'écriture et SANS le créer.
    fn ouvrir(chemin: &Path) -> SubstrateResult<Self> {
        let fichier = match File::open(chemin) {
            Ok(f) => Some(f),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(SubstrateError::Io(e)),
        };
        let (octets, len) = match &fichier {
            Some(f) => {
                let len = f.metadata()?.len() as usize;
                if len == 0 {
                    (OctetsPrives::Vide, 0)
                } else {
                    // SAFETY: le verrou partagé du répertoire exclut l'écrivain
                    // exclusif (le seul à pouvoir tronquer une zone).
                    let m = unsafe { projeter_partage_lecture_seule(f, len)? };
                    (OctetsPrives::FichierPartage(m), len)
                }
            }
            None => (OctetsPrives::Vide, 0),
        };
        Ok(Self {
            chemin: chemin.to_path_buf(),
            fichier: fichier
                .map(|f| Descripteur::pour(chemin, f, false))
                .transpose()?,
            etat: std::cell::UnsafeCell::new(EtatPrive {
                octets,
                len,
                retraites: Vec::new(),
            }),
        })
    }

    fn len(&self) -> usize {
        // SAFETY: lecture d'un entier ; aucune croissance concurrente (contrat).
        unsafe { (*self.etat.get()).len }
    }

    fn projeter_en_prive(&self, len: usize) -> std::io::Result<MmapMut> {
        let f = self
            .fichier
            .as_ref()
            .expect("une projection de fichier a un descripteur")
            .fichier(&self.chemin)?;
        // SAFETY: voir `ouvrir` ; le fichier ne raccourcit jamais sous un
        // verrou partagé, `len` y tient donc toujours.
        //
        // Sans réserver de mémoire pour toute la zone : seules les pages écrites en
        // prendront, et Linux refuserait une zone plus grande que la mémoire de la machine.
        unsafe { MmapOptions::new().no_reserve_swap().len(len).map_copy(&*f) }
    }

    fn longueur_disque(&self) -> u64 {
        match &self.fichier {
            Some(f) => (f.longueur(&self.chemin).ok().flatten()).unwrap_or(self.len() as u64),
            None => self.len() as u64,
        }
    }

    /// # Safety
    /// Aucune vue MUTABLE vivante sur la zone (contrat d'un mmap partagé).
    unsafe fn as_slice(&self) -> &[u8] {
        // SAFETY: délégué à l'appelant.
        let e = unsafe { &*self.etat.get() };
        match &e.octets {
            OctetsPrives::Vide => &[],
            OctetsPrives::FichierPartage(m)
            | OctetsPrives::Fichier(m)
            | OctetsPrives::Memoire(m) => &m[..e.len],
        }
    }

    /// # Safety
    /// Aucune autre vue vivante sur la zone pendant la durée de celle-ci.
    #[allow(clippy::mut_from_ref)]
    unsafe fn as_slice_mut(&self) -> &mut [u8] {
        // SAFETY: délégué à l'appelant.
        let e = unsafe { &mut *self.etat.get() };
        let len = e.len;
        if matches!(e.octets, OctetsPrives::FichierPartage(_)) {
            // Première écriture : la projection partagée est en lecture seule
            // (y écrire serait une faute de segmentation). On la remplace par
            // une projection PRIVÉE prise maintenant — elle porte donc tout ce
            // que l'écrivain a posé jusqu'ici. L'ancienne est RETIRÉE, pas
            // détruite : une vue tenue par une autre poignée reste valide.
            let prive = self
                .projeter_en_prive(len)
                .map(OctetsPrives::Fichier)
                .or_else(|_| {
                    // Le fichier ne se rouvre pas : une copie en mémoire vaut la projection.
                    let OctetsPrives::FichierPartage(ancien) = &e.octets else {
                        unreachable!("vérifié ci-dessus")
                    };
                    let mut copie = MmapOptions::new().len(len).map_anon()?;
                    copie.copy_from_slice(&ancien[..len]);
                    Ok::<_, std::io::Error>(OctetsPrives::Memoire(copie))
                })
                .unwrap_or_else(|err| {
                    panic!(
                        "zone {} : {len} octets impossibles à copier avant écriture : {err}",
                        self.chemin.display()
                    )
                });
            if let OctetsPrives::FichierPartage(ancien) = std::mem::replace(&mut e.octets, prive) {
                e.retraites.push(ancien);
            }
        }
        match &mut e.octets {
            OctetsPrives::Vide => &mut [],
            OctetsPrives::FichierPartage(_) => unreachable!("remplacée ci-dessus"),
            OctetsPrives::Fichier(m) | OctetsPrives::Memoire(m) => &mut m[..len],
        }
    }

    /// La projection du FICHIER, si la zone en est encore une (conseils noyau).
    ///
    /// # Safety
    /// Aucune vue mutable vivante.
    unsafe fn projection_fichier(&self) -> Option<&MmapMut> {
        // SAFETY: délégué à l'appelant.
        match unsafe { &(*self.etat.get()).octets } {
            OctetsPrives::FichierPartage(m) | OctetsPrives::Fichier(m) => Some(m),
            _ => None,
        }
    }

    /// Fait grandir la zone EN MÉMOIRE (zéro-remplie), sans toucher au fichier.
    ///
    /// * zone née en mémoire, croissance dans la réserve : un entier change ;
    /// * réserve épuisée : nouvelle réserve double, recopie, ancienne retirée ;
    /// * zone adossée à un fichier : elle doit quitter son fichier, donc être
    ///   recopiée. C'est le cas RARE où le rejeu étend une zone au-delà de ce
    ///   que le disque porte (écrivain tué entre l'append WAL et l'allongement
    ///   du fichier). Au-delà de [`PLAFOND_COPIE_PRIVEE`] on REFUSE plutôt que
    ///   de recopier des Go en mémoire anonyme : un écrivain doit consolider.
    ///
    /// # Safety
    /// Aucune vue rendue par la poignée APPELANTE ne survit (elle tient
    /// `&mut self`). Les vues d'autres poignées restent valides : l'ancienne
    /// projection est retirée, pas détruite.
    unsafe fn grandir(&self, new_len: usize) -> SubstrateResult<()> {
        // SAFETY: délégué à l'appelant.
        unsafe { self.grandir_avec_plafond(new_len, PLAFOND_COPIE_PRIVEE) }
    }

    /// [`Self::grandir`] avec un plafond explicite (testable sans fichier de 1 Gio).
    ///
    /// # Safety
    /// Même contrat que [`Self::grandir`].
    unsafe fn grandir_avec_plafond(&self, new_len: usize, plafond: usize) -> SubstrateResult<()> {
        // SAFETY: délégué à l'appelant.
        let e = unsafe { &mut *self.etat.get() };
        if new_len <= e.len {
            return Ok(());
        }
        if let OctetsPrives::Memoire(m) = &e.octets
            && new_len <= m.len()
        {
            e.len = new_len;
            return Ok(());
        }
        if matches!(
            e.octets,
            OctetsPrives::FichierPartage(_) | OctetsPrives::Fichier(_)
        ) && e.len > plafond
        {
            return Err(SubstrateError::LectureSeuleRefusee {
                raison: format!(
                    "la zone {} ({} octets) devrait grandir à {} octets pour rejouer le \
                     WAL, ce qu'une ouverture en lecture seule ne peut faire qu'en la \
                     recopiant en mémoire ; ouvrez la base une fois en écriture \
                     (`obrain data compact` ou toute ouverture inscriptible) pour \
                     consolider, puis rouvrez en lecture seule",
                    self.chemin.display(),
                    e.len,
                    new_len
                ),
            });
        }
        let reserve = new_len
            .saturating_mul(2)
            .max(RESERVE_MEMOIRE_MIN)
            .next_multiple_of(4096);
        let mut neuf = MmapOptions::new().len(reserve).map_anon()?;
        let ancien = std::mem::replace(&mut e.octets, OctetsPrives::Vide);
        match ancien {
            OctetsPrives::Vide => {}
            OctetsPrives::FichierPartage(m)
            | OctetsPrives::Fichier(m)
            | OctetsPrives::Memoire(m) => {
                neuf[..e.len].copy_from_slice(&m[..e.len]);
                e.retraites.push(m);
            }
        }
        e.octets = OctetsPrives::Memoire(neuf);
        e.len = new_len;
        Ok(())
    }

    /// Reprojette EN PRIVÉ un fichier qu'un écrivain a allongé. Rend `true` si
    /// la zone a grandi.
    ///
    /// La nouvelle projection est NEUVE : les pages que ce lecteur avait écrites
    /// (rejeu de l'ouverture) redeviennent celles du fichier. C'est correct : un
    /// fichier qui grandit a un écrivain vivant, et cet écrivain a lui-même posé
    /// dans les zones tout ce que son WAL portait (écriture directe, ou rejeu à
    /// sa propre ouverture). Une zone qui a quitté son fichier ([`Self::grandir`])
    /// n'est plus reprojetée.
    ///
    /// # Safety
    /// Même contrat que [`Self::grandir`].
    unsafe fn rafraichir(&self) -> SubstrateResult<bool> {
        // SAFETY: délégué à l'appelant.
        let e = unsafe { &mut *self.etat.get() };
        let Some(f) = &self.fichier else {
            return Ok(false);
        };
        if matches!(e.octets, OctetsPrives::Memoire(_)) {
            return Ok(false);
        }
        let disque = (f.longueur(&self.chemin)?).map_or(e.len, |l| l as usize);
        if disque <= e.len {
            return Ok(false);
        }
        let f = f.fichier(&self.chemin)?;
        // SAFETY: voir `ouvrir`. Projection neuve, donc PARTAGÉE : elle suit à
        // nouveau l'écrivain (voir `OctetsPrives::FichierPartage`).
        let m = unsafe { projeter_partage_lecture_seule(&f, disque)? };
        match std::mem::replace(&mut e.octets, OctetsPrives::FichierPartage(m)) {
            OctetsPrives::FichierPartage(ancien) | OctetsPrives::Fichier(ancien) => {
                e.retraites.push(ancien);
            }
            OctetsPrives::Vide | OctetsPrives::Memoire(_) => {}
        }
        e.len = disque;
        Ok(true)
    }

    /// Rend au FICHIER une zone que ce lecteur a écrite en privé : elle suit de
    /// nouveau l'écrivain. Rend `true` si elle suit le fichier au retour.
    ///
    /// Même justification que [`Self::rafraichir`] : un WAL qui avance a un
    /// écrivain vivant, qui a posé lui-même dans les zones tout ce que son WAL
    /// porte. Une zone que le rejeu a étendue au-delà de son fichier y reste.
    ///
    /// # Safety
    /// Même contrat que [`Self::grandir`].
    unsafe fn degeler(&self) -> SubstrateResult<bool> {
        // SAFETY: délégué à l'appelant.
        let e = unsafe { &mut *self.etat.get() };
        if matches!(e.octets, OctetsPrives::FichierPartage(_)) {
            return Ok(true);
        }
        let Some(f) = &self.fichier else {
            return Ok(false);
        };
        let disque = (f.longueur(&self.chemin)?).map_or(0, |l| l as usize);
        if disque < e.len || disque == 0 {
            return Ok(false);
        }
        let f = f.fichier(&self.chemin)?;
        // SAFETY: voir `ouvrir`.
        let m = unsafe { projeter_partage_lecture_seule(&f, disque)? };
        match std::mem::replace(&mut e.octets, OctetsPrives::FichierPartage(m)) {
            OctetsPrives::Fichier(ancien) | OctetsPrives::Memoire(ancien) => {
                e.retraites.push(ancien);
            }
            OctetsPrives::Vide | OctetsPrives::FichierPartage(_) => {}
        }
        e.len = disque;
        Ok(true)
    }

    fn est_figee(&self) -> bool {
        // SAFETY: lecture d'un discriminant ; aucune mutation concurrente (contrat).
        matches!(
            unsafe { &(*self.etat.get()).octets },
            OctetsPrives::Fichier(_) | OctetsPrives::Memoire(_)
        )
    }
}

/// Projette `len` octets de `f` en PARTAGÉ et en LECTURE SEULE (voir
/// [`OctetsPrives::FichierPartage`]). Le type rendu est mutable pour loger dans
/// [`OctetsPrives`] ; la projection n'est jamais écrite.
///
/// # Safety
/// Contrat de `memmap2` : le fichier ne doit pas raccourcir sous la projection.
unsafe fn projeter_partage_lecture_seule(f: &File, len: usize) -> SubstrateResult<MmapMut> {
    // SAFETY: délégué à l'appelant ; même transmutation que
    // `ZoneFile::rafraichir` en lecture seule — projection immuable, jamais
    // écrite (`ZonePrivee::as_slice_mut` la remplace avant toute écriture).
    let m: Mmap = unsafe { MmapOptions::new().len(len).map(f)? };
    Ok(unsafe { std::mem::transmute::<Mmap, MmapMut>(m) })
}

/// Le registre des zones d'une ouverture en lecture seule : UNE [`ZonePrivee`]
/// par fichier, rendue à toutes les poignées (voir « PARTAGE ENTRE POIGNÉES »).
///
/// Les entrées sont FORTES et vivent autant que l'ouverture : une zone écrite
/// en privé par le rejeu puis relâchée doit être retrouvée telle quelle par la
/// poignée suivante.
#[derive(Debug, Default)]
struct RegistrePrive {
    zones: std::sync::Mutex<HashMap<String, std::sync::Arc<ZonePrivee>>>,
}

impl RegistrePrive {
    fn zone(&self, dir: &Path, nom: &str) -> SubstrateResult<std::sync::Arc<ZonePrivee>> {
        let mut garde = self
            .zones
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(z) = garde.get(nom) {
            return Ok(z.clone());
        }
        let z = std::sync::Arc::new(ZonePrivee::ouvrir(&dir.join(nom))?);
        garde.insert(nom.to_string(), z.clone());
        Ok(z)
    }
}

/// A read/write memory-mapped file for one zone.
#[derive(Debug)]
pub struct ZoneFile {
    path: PathBuf,
    /// Current logical length (may exceed mmap length if the file was just grown).
    len: u64,
    /// Le support des octets : fichier mmapé ou mémoire.
    backing: ZoneBacking,
    /// Number of times `grow_to` actually performed a resize+remap. Exposed for
    /// tests and observability; should grow at O(log N) under exponential
    /// pre-alloc policy.
    remap_count: u64,
    /// Projection en lecture seule (ouverte par `open_read_only_zone`) : une
    /// reprojection doit garder ce mode.
    lecture_seule: bool,
    /// Voir [`Self::fin_du_trou`].
    portee: Portee,
    /// Ce que le fichier prenait sur le disque à l'ouverture.
    disque: u64,
    #[cfg(target_os = "macos")]
    releve: Releve,
}

/// Les trous du fichier, relevés une fois, et la longueur qu'il avait alors. Voir
/// [`ZoneFile::fin_du_trou_releve`].
#[cfg(target_os = "macos")]
type Releve = parking_lot::Mutex<Option<(u64, Vec<std::ops::Range<u64>>)>>;

/// Ce que le fichier prend sur le disque, trous exclus. 0 où on ne le sait pas.
fn sur_le_disque(etat: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    return std::os::unix::fs::MetadataExt::blocks(etat) * 512;
    #[cfg(not(unix))]
    {
        let _ = etat;
        0
    }
}

/// Une étendue que le fichier porte, d'après le système : on n'y cherche pas de trou. Deux fils
/// peuvent en mêler deux : au pire, on lit des zéros qu'un trou annonçait.
#[derive(Debug, Default)]
struct Portee {
    debut: std::sync::atomic::AtomicU64,
    fin: std::sync::atomic::AtomicU64,
}

#[cfg(test)]
thread_local! {
    /// Combien de fois le système a été interrogé sur les trous d'un fichier.
    pub(crate) static TROUS_DEMANDES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Portee {
    fn contient(&self, position: u64) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        (self.debut.load(Relaxed)..self.fin.load(Relaxed)).contains(&position)
    }

    fn retenir(&self, etendue: &std::ops::Range<u64>) {
        use std::sync::atomic::Ordering::Relaxed;
        self.debut.store(etendue.start, Relaxed);
        self.fin.store(etendue.end, Relaxed);
    }
}

impl ZoneFile {
    /// Ouvre une zone existante en lecture seule (mmap read-only). Utilisé
    /// par le bridge RO partagé (zones journal) — aucune écriture possible.
    pub(crate) fn open_read_only_zone(path: &Path) -> SubstrateResult<Self> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        let map = if len == 0 {
            None
        } else {
            // SAFETY: lecture seule sur un fichier existant (mmap MAP_SHARED,
            // mapping immuable — le support mmap est Option<MmapMut>, mais un
            // Mmap immuable est casté en MmapMut sans droit d'écriture réel ;
            // la lecture seule (as_slice) est sûre, grow_to échouera (le RO
            // n'écrit jamais).
            let m: Mmap = unsafe { MmapOptions::new().len(len as usize).map(&file)? };
            Some(unsafe { std::mem::transmute::<Mmap, MmapMut>(m) })
        };
        Ok(ZoneFile {
            path: path.to_path_buf(),
            len,
            backing: ZoneBacking::Mmap {
                file: Descripteur::Tenu(file),
                map,
            },
            remap_count: 0,
            portee: Portee::default(),
            #[cfg(target_os = "macos")]
            releve: Releve::default(),
            disque: 0,
            lecture_seule: true,
        })
    }

    /// Open or create the file at `path`. If the file is non-empty, memory-map it
    /// read/write; if empty, the mmap is deferred until the first grow.
    pub(crate) fn open_or_create(path: &Path) -> SubstrateResult<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            // Open-or-create semantics: existing contents must be kept.
            .truncate(false)
            .open(path)?;
        Self::depuis_fichier_ouvert(file, path)
    }

    /// Ouvre le fichier de zone à `path` S'IL EXISTE, sans jamais le créer :
    /// `NotFound` rend `Ok(None)`. Un fichier présent (vide compris : mmap
    /// différé) est projeté exactement comme par [`Self::open_or_create`].
    /// Pour les LECTURES, qui ne doivent modifier ni le contenu ni l'inventaire
    /// du répertoire ; toute autre erreur d'ouverture reste une erreur.
    pub(crate) fn open_existing(path: &Path) -> SubstrateResult<Option<Self>> {
        match OpenOptions::new().read(true).write(true).open(path) {
            Ok(file) => Self::depuis_fichier_ouvert(file, path).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Projection commune de [`Self::open_or_create`] et [`Self::open_existing`].
    fn depuis_fichier_ouvert(file: File, path: &Path) -> SubstrateResult<Self> {
        let etat = file.metadata()?;
        let len = etat.len();
        let map = if len == 0 {
            None
        } else {
            // SAFETY: we just opened `file` with read+write, the substrate
            // directory is exclusively locked (see SubstrateFile::open), and we
            // never truncate while a mmap is live.
            let m = unsafe { MmapOptions::new().len(len as usize).map_mut(&file)? };
            if en_grandes_pages(path, &file, len) {
                advise_huge_pages(&m, len);
            }
            Some(m)
        };
        Ok(Self {
            path: path.to_path_buf(),
            len,
            backing: ZoneBacking::Mmap {
                file: Descripteur::pour(path, file, true)?,
                map,
            },
            remap_count: 0,
            portee: Portee::default(),
            #[cfg(target_os = "macos")]
            releve: Releve::default(),
            disque: sur_le_disque(&etat),
            lecture_seule: false,
        })
    }

    /// Ouvre une zone EN MÉMOIRE : aucune E/S, aucun mmap.
    ///
    /// `nom` sert de chemin LOGIQUE (diagnostics, décision THP
    /// `est_zone_props_v2_nom`) et n'est jamais ouvert comme fichier.
    pub(crate) fn open_ram(nom: &str, zone: std::sync::Arc<RamZone>) -> Self {
        let len = zone.len_u64();
        Self {
            path: PathBuf::from(MEMORY_DIR).join(nom),
            len,
            backing: ZoneBacking::Ram(zone),
            remap_count: 0,
            portee: Portee::default(),
            #[cfg(target_os = "macos")]
            releve: Releve::default(),
            disque: 0,
            // Une zone EN MÉMOIRE n'a pas de projection en lecture seule :
            // `open_ram` est le mode « sans système de fichiers ».
            lecture_seule: false,
        }
    }

    /// Poignée sur une zone d'une ouverture en LECTURE SEULE (voir
    /// [`ZonePrivee`]) : aucune E/S d'écriture, jamais.
    pub(crate) fn open_privee(zone: std::sync::Arc<ZonePrivee>) -> Self {
        Self {
            path: zone.chemin.clone(),
            len: zone.len() as u64,
            backing: ZoneBacking::Privee(zone),
            remap_count: 0,
            portee: Portee::default(),
            #[cfg(target_os = "macos")]
            releve: Releve::default(),
            disque: 0,
            lecture_seule: true,
        }
    }

    /// Number of resize+remap operations performed on this zone since it was
    /// opened. Useful for observability and for verifying the grow policy is
    /// O(log N) in stress tests.
    pub fn remap_count(&self) -> u64 {
        self.remap_count
    }

    /// Taille ACTUELLE du fichier sur disque (un autre processus peut l'avoir
    /// agrandi depuis notre projection).
    pub fn longueur_disque(&self) -> u64 {
        match &self.backing {
            ZoneBacking::Mmap { file, .. } => {
                let vue = file.longueur(&self.path).ok().flatten();
                vue.unwrap_or(self.len)
            }
            // En mémoire il n'y a pas de « disque plus récent que nous » : la
            // `RamZone` EST l'état, et elle est partagée par le registre de
            // `RamDir` — `self.len` en est donc déjà la taille vraie.
            ZoneBacking::Ram(_) => self.len,
            ZoneBacking::Privee(z) => z.longueur_disque(),
        }
    }

    /// (2026-09-16) REPROJETER UNE ZONE QU'UN AUTRE PROCESSUS A AGRANDIE.
    ///
    /// Mesuré sur runtime-dev : les lecteurs au long cours (viz, harness)
    /// gardaient la projection de leur ouverture ; l'écrivain, lui, agrandit
    /// le fichier. Une référence vers une page plus récente tombait « hors
    /// limites » et la propriété disparaissait de la vue (12 269 fois pour le
    /// seul viz 8432), alors que la donnée était bien sur disque.
    ///
    /// Ne fait QUE projeter plus grand — jamais `set_len` : entre la lecture de
    /// la taille et l'appel, l'écrivain peut avoir allongé encore le fichier,
    /// et un `set_len` le tronquerait. Le mode (lecture seule ou non) est
    /// conservé. Rend `true` si la projection a grandi.
    pub fn rafraichir(&mut self) -> SubstrateResult<bool> {
        match &mut self.backing {
            ZoneBacking::Mmap { file, map } => {
                let disque = file.longueur(&self.path)?.unwrap_or(self.len);
                if disque <= self.len {
                    return Ok(false);
                }
                let file = file.fichier(&self.path)?;
                let m = if self.lecture_seule {
                    // SAFETY: même contrat que `open_read_only_zone` — projection
                    // immuable, jamais écrite.
                    let m: Mmap = unsafe { MmapOptions::new().len(disque as usize).map(&*file)? };
                    unsafe { std::mem::transmute::<Mmap, MmapMut>(m) }
                } else {
                    // SAFETY: fichier ouvert en lecture-écriture, on ne tronque jamais.
                    unsafe { MmapOptions::new().len(disque as usize).map_mut(&*file)? }
                };
                *map = Some(m);
                self.len = disque;
                self.remap_count += 1;
                Ok(true)
            }
            // En mémoire, il n'y a pas de pair qui agrandirait le support :
            // rien à reprojeter. (Le mode RAM est celui du wasm, sans E/S.)
            ZoneBacking::Ram(_) => Ok(false),
            // Lecture seule : on reprojette EN PRIVÉ la taille que le fichier a
            // prise chez l'écrivain — sans jamais écrire (voir `ZonePrivee`).
            ZoneBacking::Privee(z) => {
                // SAFETY: `&mut self` — aucune vue rendue par cette poignée ne
                // survit ; l'ancienne projection est RETIRÉE, pas détruite, donc
                // une vue tenue par une autre poignée reste valide.
                let grandi = unsafe { z.rafraichir()? };
                if grandi {
                    self.len = z.len() as u64;
                    self.remap_count += 1;
                }
                Ok(grandi)
            }
        }
    }

    /// Un mot de la zone que plusieurs processus se partagent, à `position` (multiple de 8).
    /// Tous doivent n'y accéder que par cet atomique.
    pub(crate) fn mot_atomique(&mut self, position: usize) -> &std::sync::atomic::AtomicU64 {
        let mot = &mut self.as_slice_mut()[position..position + 8];
        assert_eq!(mot.as_ptr().align_offset(8), 0, "mot partagé non aligné");
        // SAFETY: huit octets de la projection, alignés ; le contrat ci-dessus exclut tout
        // accès non atomique.
        unsafe { std::sync::atomic::AtomicU64::from_ptr(mot.as_mut_ptr().cast()) }
    }

    /// Lecture seule : rend la zone au fichier si ce lecteur l'a écrite en privé
    /// (voir [`ZonePrivee::degeler`]). `true` si elle suit le fichier au retour.
    pub(crate) fn degeler(&mut self) -> SubstrateResult<bool> {
        let ZoneBacking::Privee(z) = &self.backing else {
            return Ok(true);
        };
        // SAFETY: `&mut self`, comme pour `rafraichir` ; l'ancienne projection est
        // retirée, pas détruite.
        let suit = unsafe { z.degeler()? };
        self.len = z.len() as u64;
        self.remap_count += 1;
        Ok(suit)
    }

    /// Ce lecteur a-t-il écrit cette zone en privé ?
    pub(crate) fn est_figee(&self) -> bool {
        matches!(&self.backing, ZoneBacking::Privee(z) if z.est_figee())
    }

    /// Une zone sans fichier : aucun autre processus ne la voit, et elle meurt avec celui-ci.
    pub(crate) fn en_memoire(&self) -> bool {
        matches!(&self.backing, ZoneBacking::Ram(_))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> u64 {
        match &self.backing {
            // La longueur d'une zone privée est PARTAGÉE entre ses poignées :
            // une croissance faite par l'une (rejeu) est vue par les autres.
            ZoneBacking::Privee(z) => z.len() as u64,
            _ => self.len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Borrow the mapped bytes (read-only view).
    pub fn as_slice(&self) -> &[u8] {
        match &self.backing {
            ZoneBacking::Mmap { map, .. } => match map.as_ref() {
                Some(m) => &m[..],
                None => &[],
            },
            ZoneBacking::Ram(z) => {
                if self.len == 0 {
                    &[]
                } else {
                    // SAFETY: aucune vue mutable vivante — le substrat sérialise
                    // les écritures (contrat identique au mmap, cf. `RamZone`).
                    unsafe { z.as_slice() }
                }
            }
            // SAFETY: même contrat qu'un mmap partagé entre poignées — aucune
            // vue mutable vivante pendant une lecture (le substrat sérialise).
            ZoneBacking::Privee(z) => unsafe { z.as_slice() },
        }
    }

    /// Borrow the mapped bytes mutably.
    pub fn as_slice_mut(&mut self) -> &mut [u8] {
        obrain_common::utils::panne::pas();
        match &mut self.backing {
            ZoneBacking::Mmap { map, .. } => match map.as_mut() {
                Some(m) => &mut m[..],
                None => &mut [],
            },
            ZoneBacking::Ram(z) => {
                if self.len == 0 {
                    &mut []
                } else {
                    // SAFETY: `&mut self` garantit l'unicité de CETTE poignée ;
                    // le substrat interdit une vue concurrente sur une autre
                    // poignée de la même zone (contrat identique au mmap).
                    unsafe { z.as_slice_mut() }
                }
            }
            // SAFETY: `&mut self` garantit l'unicité de CETTE poignée ; les
            // octets sont PRIVÉS (copy-on-write ou mémoire) : rien n'atteint le
            // fichier, quoi qu'on écrive ici.
            ZoneBacking::Privee(z) => unsafe { z.as_slice_mut() },
        }
    }

    /// Grow the file to `new_len` bytes (zero-padded) and remap.
    ///
    /// This is the low-level primitive; higher-level pre-allocation policies
    /// (exponential ×1.5) live in `SubstrateFile`.
    pub fn grow_to(&mut self, new_len: u64) -> SubstrateResult<()> {
        let actuelle = self.len();
        if new_len < actuelle {
            return Err(SubstrateError::WalBadFrame(format!(
                "grow_to: refuses to shrink ({} → {})",
                actuelle, new_len
            )));
        }
        if new_len == actuelle {
            return Ok(());
        }
        // Drop the previous map before resizing (some platforms disallow resize
        // while a mapping is live).
        match &mut self.backing {
            ZoneBacking::Mmap { file, map } => {
                let file = &*file.fichier(&self.path)?;
                map.take();
                // ── NE JAMAIS RÉTRÉCIR UN FICHIER QUE D'AUTRES ONT FAIT GRANDIR ───
                //
                // (Phase B, 2026-10-…) `set_len(new_len)` RÉTRÉCIT quand la cible
                // est plus petite que la taille RÉELLE du fichier. En mono-écrivain
                // cela ne pouvait pas arriver (`self.len` était la taille du
                // fichier, et `new_len > self.len`). En écriture partagée, un PAIR
                // peut avoir fait grandir le fichier au-delà de NOTRE mapping : le
                // slot que la borne partagée vient de nous donner peut alors être
                // au-delà de notre `self.len`, et la croissance calculée par
                // `ensure_room` (`max(self.len × 1,5, besoin + marge)`) peut rester
                // SOUS la taille réelle. `set_len` aurait tronqué le fichier du
                // pair — effaçant ses nœuds, ses arêtes et ses colonnes — et
                // remappé par-dessus. C'est un effacement silencieux d'un autre
                // écrivain, exactement la famille de défauts que cette phase ferme.
                //
                // On adopte donc la taille RÉELLE quand elle dépasse la cible : on
                // mappe plus, jamais moins. Mono-écrivain : `reelle == self.len`, et
                // comme `new_len > self.len`, `cible == new_len` — comportement
                // INCHANGÉ (les tests de politique de croissance le verrouillent).
                //
                // (obrain#388) VERROU EXCLUSIF INTER-PROCESSUS AUTOUR DE [relire
                // la longueur → set_len → remap]. Le `max` ci-dessus protège déjà
                // contre un pair qui a grandi AVANT notre lecture de la taille ;
                // il ne protège PAS contre un pair qui grandit ENTRE cette
                // lecture et notre `set_len` : notre `set_len(cible)` tronquerait
                // alors ses pages (SIGBUS s'il y écrit, chaînes de propriétés
                // inatteignables sinon). Le `flock` sérialise la croissance de
                // deux écrivains partagés sur la même zone.
                let _verrou = VerrouCroissanceZone::prendre(file)?;
                // Longueur RELUE sous le verrou : entre cette lecture et notre
                // `set_len`, aucun pair ne peut plus faire grandir le fichier.
                let reelle = file.metadata()?.len();
                let cible = new_len.max(reelle);
                // `set_len` ne descend JAMAIS sous une longueur observée sous le
                // verrou : si un pair avait déjà grandi au-delà de `new_len`, on
                // mappe SA taille au lieu de tronquer. (Quand `new_len <= reelle`,
                // `set_len` serait de toute façon un no-op — on le saute.)
                if new_len > reelle {
                    file.set_len(cible)?;
                }
                // SAFETY: same invariants as `open_or_create`.
                let m = unsafe { MmapOptions::new().len(cible as usize).map_mut(file)? };
                // `madvise(MADV_HUGEPAGE)` must be re-applied after every remap — the
                // hint lives on the VMA, not on the file. A zone that crossed the
                // HUGE_PAGE_MIN_BYTES threshold during this grow will now be eligible
                // for THP backing.
                //
                // (2026-09-06, RFC multi-writer Levier 2) EXCEPTION props v2 : les
                // zones `substrate.props.v2` / `substrate.props.heap.v2` sont écrites
                // par PETITS appends (4-64 B par prop) et lues par chaîne (clé), pas
                // par balayage séquentiel — le THP n'y apporte rien et coûte à
                // l'écriture : chaque append dans une page THP fraîche déclenche une
                // allocation/split 2 Mio (mesuré : prop page neuve 8,09 µs THP ON vs
                // 6,89 µs OFF, −15 %). C'est la suite (b) documentée du pilotage
                // `OBRAIN_TMN_HUGEPAGE` : conditionner par type de zone.
                if en_grandes_pages(&self.path, file, cible) {
                    advise_huge_pages(&m, cible);
                }
                *map = Some(m);
                self.len = cible;
            }
            ZoneBacking::Ram(z) => {
                // SAFETY: `grow_to` prend `&mut self` — aucune vue rendue par
                // CETTE poignée ne survit à l'appel. Le contrat du substrat
                // interdit de même une vue vivante sur une AUTRE poignée de la
                // même zone : c'est déjà l'exigence d'un remap mmap, qui change
                // l'adresse. Rien n'est donc assoupli en mode mémoire.
                unsafe { z.resize(new_len) };
                self.len = new_len;
            }
            ZoneBacking::Privee(z) => {
                // SAFETY: `&mut self` ; croissance EN MÉMOIRE seulement — le
                // fichier n'est ni allongé ni touché (descripteur sans droit
                // d'écriture). Voir `ZonePrivee::grandir`.
                unsafe { z.grandir(new_len as usize)? };
                self.len = new_len;
            }
        }
        self.remap_count += 1;
        Ok(())
    }

    /// Shrink the file to `new_len` bytes (truncate) and remap.
    ///
    /// The inverse of [`grow_to`](Self::grow_to), added for the zone shrink
    /// at `compact` time (chantier « meilleure en tout », 2026-08-31). The
    /// caller guarantees `new_len` stays at or above the last LIVE slot —
    /// the pages above it are zero-init padding produced by the exponential
    /// ×1.5 pre-allocation, so truncating them reclaims disk without touching
    /// live data. Same mmap-drop-then-resize discipline as `grow_to`.
    pub fn shrink_to(&mut self, new_len: u64) -> SubstrateResult<()> {
        if matches!(self.backing, ZoneBacking::Privee(_)) {
            return Err(SubstrateError::LectureSeule {
                operation: format!("rétrécir la zone {}", self.path.display()),
            });
        }
        if new_len > self.len {
            return Err(SubstrateError::WalBadFrame(format!(
                "shrink_to: refuses to grow ({} → {}) — use grow_to",
                self.len, new_len
            )));
        }
        if new_len == self.len {
            return Ok(());
        }
        match &mut self.backing {
            ZoneBacking::Mmap { file, map } => {
                let file = file.fichier(&self.path)?;
                map.take();
                file.set_len(new_len)?;
                // SAFETY: same invariants as `open_or_create`.
                let m = unsafe { MmapOptions::new().len(new_len as usize).map_mut(&*file)? };
                advise_huge_pages(&m, new_len);
                *map = Some(m);
            }
            ZoneBacking::Ram(z) => {
                // SAFETY: même raisonnement que `grow_to` (cf. commentaire).
                unsafe { z.resize(new_len) };
            }
            ZoneBacking::Privee(_) => unreachable!("refusé en tête de fonction"),
        }
        self.len = new_len;
        self.remap_count += 1;
        Ok(())
    }

    /// Flush dirty pages to disk (`msync`). Call after write-through mutations
    /// when durability is required *beyond* the WAL (for example at checkpoint).
    /// (T27) Écrit `octets` à `offset` par l'APPEL SYSTÈME, sans passer par la
    /// projection. Une écriture en lot de plusieurs Go à travers la projection
    /// paie un défaut de page par page de 4 Ko à la première écriture (mesuré :
    /// 7,5 M défauts mineurs sur l'indexation du noyau Linux) ; `pwrite` de
    /// blocs de dizaines de Mo n'en paie aucun. La projection partagée voit le
    /// résultat par le cache de pages, et `flush()` le rend durable (msync +
    /// fsync) comme le reste. L'appelant doit avoir agrandi la zone au
    /// préalable (`grow_to`) : on n'écrit jamais au-delà de `len`.
    pub fn ecrire_a(&self, offset: u64, octets: &[u8]) -> SubstrateResult<()> {
        let fin = offset + octets.len() as u64;
        if fin > self.len() {
            return Err(SubstrateError::WalBadFrame(format!(
                "ecrire_a : {fin} au-delà de la zone ({})",
                self.len()
            )));
        }
        match &self.backing {
            ZoneBacking::Mmap { file, .. } => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    use std::os::unix::fs::FileExt;
                    file.fichier(&self.path)?.write_all_at(octets, offset)?;
                }
                // ── wasm32 : LA BRANCHE DOIT COMPILER, PAS FORCÉMENT SERVIR ──
                // `std::os::unix` n'existe pas sur wasm32 ; la lignée servie
                // importait `FileExt` sans garde, ce qui cassait le build wasm
                // (`verify-wasm.sh`, ajouté par le multi-écrivain, est la porte
                // qui l'attrape). Sur wasm le support est TOUJOURS `Ram`
                // (`open_ram`, pas de système de fichiers) : cette branche n'est
                // jamais atteinte, mais elle doit compiler — et si elle l'était,
                // elle le dit au lieu de ne rien faire en silence.
                #[cfg(target_arch = "wasm32")]
                {
                    let _ = file;
                    return Err(SubstrateError::WalBadFrame(
                        "ecrire_a : aucune écriture fichier sur wasm32 (support RAM)".to_string(),
                    ));
                }
            }
            // En mémoire, il n'y a pas d'appel système à économiser : on copie
            // directement, avec le MÊME contrat (jamais au-delà de `self.len`).
            ZoneBacking::Ram(z) => {
                // SAFETY: `ecrire_a` borne déjà l'écriture à `self.len` (garde
                // ci-dessus) et le contrat du substrat interdit une vue vivante
                // sur la même zone pendant une écriture (cf. `grow_to`).
                let mem = unsafe { z.as_slice_mut() };
                let (debut, arrondi) = (offset as usize, fin as usize);
                if arrondi > mem.len() {
                    return Err(SubstrateError::WalBadFrame(format!(
                        "ecrire_a : {fin} au-delà de la zone mémoire ({})",
                        mem.len()
                    )));
                }
                mem[debut..arrondi].copy_from_slice(octets);
            }
            // Lecture seule : JAMAIS d'appel système d'écriture — la copie va
            // dans la projection privée, bornée par la garde ci-dessus.
            ZoneBacking::Privee(z) => {
                // SAFETY: contrat du substrat (aucune vue vivante sur la zone
                // pendant une écriture) ; borne vérifiée contre `self.len()`.
                let mem = unsafe { z.as_slice_mut() };
                mem[offset as usize..fin as usize].copy_from_slice(octets);
            }
        }
        Ok(())
    }

    /// Où recommencent les octets que le fichier porte, à partir de `position` : ce qui précède
    /// est un trou, et se lit à zéro. `position` quand on ne sait pas.
    ///
    /// Le demander coûte un appel, et rouvrir le fichier d'une zone par nom ([`Descripteur`]) :
    /// 0,1 ms sur macOS. On retient donc l'étendue où l'on est tombé.
    ///
    /// On ne le demande qu'aux systèmes de fichiers connus pour répondre de ce qu'une projection
    /// a écrit et que le disque n'a pas encore : ext4, XFS, Btrfs et tmpfs le comptent, APFS dit
    /// alors qu'il n'y a aucun trou. Un trou annoncé à tort ferait lire une valeur absente.
    pub(crate) fn fin_du_trou(&self, position: u64) -> u64 {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let Some((fichier, chemin)) = self.sur_disque() else {
                return position;
            };
            let longueur = self.len();
            if position >= longueur || self.portee.contient(position) {
                return position;
            }
            #[cfg(test)]
            TROUS_DEMANDES.with(|n| n.set(n.get() + 1));
            let Ok(f) = fichier.fichier(chemin) else {
                return position;
            };
            let Some(portes) = trous::suite(&f, position) else {
                // Il ne sait pas : inutile de le lui redemander.
                self.portee.retenir(&(position..u64::MAX));
                return position;
            };
            self.portee.retenir(&portes);
            portes.start.min(longueur)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        position
    }

    /// [`Self::fin_du_trou`], pour qui sait ce qui s'est écrit depuis la première réponse : elle
    /// a pu être relevée alors, et vaut jusqu'à [`Self::oublier_les_trous`].
    ///
    /// Sur macOS seulement, où chaque question oblige à rendre d'abord au disque ce qui est
    /// écrit : 72 ms pour une zone de 27 Go.
    pub(crate) fn fin_du_trou_releve(&self, position: u64) -> u64 {
        #[cfg(not(target_os = "macos"))]
        return self.fin_du_trou(position);
        #[cfg(target_os = "macos")]
        {
            let mut releve = self.releve.lock();
            let longueur = self.len();
            if position >= longueur {
                return position;
            }
            if releve.as_ref().is_none_or(|(l, _)| position >= *l) {
                #[cfg(test)]
                TROUS_DEMANDES.with(|n| n.set(n.get() + 1));
                let trous = self.sur_disque().and_then(|(fichier, chemin)| {
                    trous::tous(&*fichier.fichier(chemin).ok()?, longueur)
                });
                *releve = Some((longueur, trous.unwrap_or_default()));
            }
            let trous = releve.as_ref().map_or(&[][..], |(_, trous)| trous);
            let rang = trous.partition_point(|t| t.end <= position);
            match trous.get(rang) {
                Some(t) if t.start <= position => t.end.min(longueur),
                _ => position,
            }
        }
    }

    /// Voir [`Self::fin_du_trou_releve`].
    pub(crate) fn oublier_les_trous(&self) {
        #[cfg(target_os = "macos")]
        {
            *self.releve.lock() = None;
        }
    }

    /// Le fichier que cette zone projette, s'il porte tout ce qu'on y lit.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn sur_disque(&self) -> Option<(&Descripteur, &Path)> {
        match &self.backing {
            ZoneBacking::Mmap { file, .. } => Some((file, self.path.as_path())),
            // Écrite en privé, elle porte plus que son fichier.
            ZoneBacking::Privee(z) if !z.est_figee() => {
                z.fichier.as_ref().map(|f| (f, z.chemin.as_path()))
            }
            _ => None,
        }
    }

    /// Rend au système le disque donné à des zéros, si le fichier a pris depuis son ouverture
    /// plus de `seuil`, et plus du quart de ce qu'il prenait : le chercher relit ce qu'il porte.
    /// Ce qu'on y lit ne change pas. Rend combien d'octets sont partis.
    ///
    /// macOS donne du disque à tout ce qui est entre deux pages écrites par une projection :
    /// 81 pages écrites au hasard dans un fichier vide de 128 Mio lui en font prendre 128.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn creuser(&mut self, seuil: u64) -> u64 {
        /// Un trou plus court ne vaut pas de couper le fichier en deux.
        const GRAIN: usize = 1 << 16;
        let ZoneBacking::Mmap {
            file,
            map: Some(map),
        } = &self.backing
        else {
            return 0;
        };
        let Ok(fichier) = file.fichier(&self.path) else {
            return 0;
        };
        let pris = |f: &File| f.metadata().map_or(0, |m| sur_le_disque(&m));
        let avant = pris(&fichier);
        if self.lecture_seule || avant <= self.disque + seuil.max(self.disque / 4) {
            return 0;
        }
        self.oublier_les_trous();
        let octets: &[u8] = map;
        let nul = |grain: usize| {
            (octets.get(grain * GRAIN..(grain + 1) * GRAIN)).is_some_and(crate::creux::nul)
        };
        let grains = octets.len() / GRAIN;
        let mut grain = 0;
        while grain < grains {
            // Ce qui est déjà un trou n'est pas relu : une zone de 27 Go n'en porte parfois que 3.
            let trou = self.fin_du_trou_releve((grain * GRAIN) as u64) / GRAIN as u64;
            let debut = grain.max(usize::try_from(trou).unwrap_or(grains));
            grain = debut;
            while nul(grain) {
                grain += 1;
            }
            let (de, combien) = (debut * GRAIN, (grain - debut) * GRAIN);
            if combien != 0 && trous::percer(&fichier, de as u64, combien as u64).is_err() {
                // Ce système de fichiers ne sait pas le faire.
                break;
            }
            grain += 1;
        }
        let apres = pris(&fichier);
        drop(fichier);
        self.disque = apres;
        self.portee = Portee::default();
        self.oublier_les_trous();
        avant.saturating_sub(apres)
    }

    /// Ce système ne sait pas faire de trous.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(crate) fn creuser(&mut self, _seuil: u64) -> u64 {
        0
    }

    pub fn msync(&self) -> SubstrateResult<()> {
        #[cfg(test)]
        {
            let vise = crate::writer::ECHEC_MSYNC.with(|c| {
                c.borrow()
                    .as_deref()
                    .is_some_and(|suffixe| self.path.to_string_lossy().ends_with(suffixe))
            });
            if vise {
                crate::writer::ECHEC_MSYNC.with(|c| *c.borrow_mut() = None);
                return Err(SubstrateError::Io(std::io::Error::other(
                    "EIO simule (failpoint de test) : msync refuse",
                )));
            }
            let nom = self.path.file_name().unwrap_or_default();
            let nom = nom.to_string_lossy().into_owned();
            crate::writer::MSYNC_FAITS.with(|c| c.borrow_mut().push(nom));
        }
        match &self.backing {
            ZoneBacking::Mmap { map, .. } => {
                if let Some(m) = map.as_ref() {
                    m.flush()?;
                }
            }
            // En mémoire, il n'y a rien à « pousser » : les octets SONT l'état.
            // En lecture seule non plus : la projection est privée, et rien ne
            // doit — ni ne peut — rejoindre le fichier.
            ZoneBacking::Ram(_) | ZoneBacking::Privee(_) => {}
        }
        Ok(())
    }

    /// Fsync the underlying file descriptor.
    pub fn fsync(&self) -> SubstrateResult<()> {
        if let ZoneBacking::Mmap { file, .. } = &self.backing {
            crate::es::synchroniser(&*file.fichier(&self.path)?)?;
        }
        Ok(())
    }

    /// Evict pages backing this zone from the resident set via
    /// `madvise(MADV_DONTNEED)` (Unix only — on non-Unix this is a no-op).
    ///
    /// Primary use: the T11 Step 5 prefetch bench, which needs a cold
    /// page cache to measure the `WILLNEED` effect. Production code
    /// does not call this — `DONTNEED` is a destructive hint (subsequent
    /// reads miss the cache and fault in from disk).
    ///
    /// Marked `unsafe` because `DONTNEED` semantics on Linux include
    /// *discarding dirty pages* in anonymous mappings. For a
    /// file-backed mmap the behavior is benign (pages are re-read from
    /// the file on next access), but we surface the hazard so tests
    /// and developers explicitly opt in.
    ///
    /// # Safety
    /// The caller must ensure no other thread is reading this zone
    /// concurrently via an existing `&[u8]` reference, since the pages
    /// backing that slice may be evicted and re-faulted between reads.
    pub unsafe fn advise_dontneed(&self) -> SubstrateResult<()> {
        if let ZoneBacking::Mmap { map, .. } = &self.backing
            && let Some(m) = map.as_ref()
        {
            // SAFETY: delegated to caller — file-backed mapping, caller
            // attests no live &[u8] outstanding.
            // (2026-09-01) madvise n'existe pas sur wasm32 (stub memmap2) :
            // hint de perf no-op, sémantique inchangée.
            #[cfg(not(target_arch = "wasm32"))]
            unsafe {
                m.unchecked_advise(memmap2::UncheckedAdvice::DontNeed)?
            };
            #[cfg(target_arch = "wasm32")]
            let _ = m;
        }
        Ok(())
    }

    /// Advise the kernel that the byte range `[offset, offset + len)` of
    /// this zone will be accessed soon (`madvise(MADV_WILLNEED)` on Unix,
    /// `PrefetchVirtualMemory` on Windows, no-op elsewhere).
    ///
    /// This is a *hint* — it does not block and does not guarantee the
    /// range will be resident. It asks the kernel to schedule readahead
    /// for the given pages before the application touches them, which on
    /// cold-cache access patterns can remove most of the minor+major
    /// page-fault latency from the hot path (T11 Step 5).
    ///
    /// **Bounds.** `offset + len` is clamped to `self.len` so callers can
    /// safely advise a range that overruns the mapped region (typical
    /// when `last_slot + 1` rounds past the high-water mark on the last
    /// partial page).
    ///
    /// **No-op cases:**
    /// * Zone is unmapped (no mmap — empty file, ou zone en memoire) →
    ///   returns `Ok(())` immediately.
    /// * `len == 0` after clamping → `Ok(())` (the kernel call itself is
    ///   a no-op for zero-length ranges on most platforms, and skipping
    ///   avoids an unnecessary syscall).
    ///
    /// **Errors.** An I/O error from `madvise` is surfaced as
    /// `SubstrateError::Io`. Callers treat the result as best-effort: a
    /// prefetch failure must not abort the activation pipeline.
    pub fn advise_willneed(&self, offset: usize, len: usize) -> SubstrateResult<()> {
        let m = match &self.backing {
            ZoneBacking::Mmap { map, .. } => match map.as_ref() {
                Some(m) => m,
                None => return Ok(()),
            },
            // Lecture seule : la pré-lecture est un conseil au noyau, pas une
            // écriture — elle vaut aussi pour une projection privée de fichier.
            // SAFETY: lecture de l'état partagé, aucune vue mutable vivante.
            ZoneBacking::Privee(z) => match unsafe { z.projection_fichier() } {
                Some(m) => m,
                None => return Ok(()),
            },
            // Mode mémoire : pas de noyau à qui demander une pré-lecture.
            ZoneBacking::Ram(_) => return Ok(()),
        };
        let total = (self.len() as usize).min(m.len());
        if total == 0 || offset >= total {
            return Ok(());
        }
        let clamped = len.min(total - offset);
        if clamped == 0 {
            return Ok(());
        }
        // (2026-09-01) madvise n'existe pas sur wasm32 (stub memmap2) :
        // hint de prefetch no-op.
        #[cfg(not(target_arch = "wasm32"))]
        m.advise_range(Advice::WillNeed, offset, clamped)?;
        #[cfg(target_arch = "wasm32")]
        let _ = (m, offset, clamped);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Top-level SubstrateFile: the directory handle.
// ---------------------------------------------------------------------------

/// Le support de l'en-tête meta : fichier mmapé (mode natif) ou mémoire.
#[derive(Debug)]
enum MetaBacking {
    Mmap { file: File, map: MmapMut },
    Ram(std::sync::Arc<RamZone>),
}

/// A live substrate on disk. Owns the directory handle, the meta file mmap,
/// and lazy handles to the per-zone mmap files.
#[derive(Debug)]
pub struct SubstrateFile {
    path: PathBuf,
    /// L'en-tête : mmapé séparément en mode fichier (il est écrit à chaque
    /// commit), en mémoire en mode sans système de fichiers.
    meta: MetaBacking,
    /// Backing temp directory, when the substrate was created via
    /// [`SubstrateFile::open_tempfile`]. Dropped at the end of the substrate's
    /// lifetime, which unlinks the directory.
    _temp: Option<tempfile_guard::TempDirGuard>,
    /// (2026-08-21) Part du verrou exclusif du répertoire. Partagée entre
    /// toutes les ouvertures du MÊME répertoire dans CE processus ; le verrou
    /// OS n'est rendu que lorsque la dernière part disparaît.
    ///
    /// `None` en mode mémoire : il n'y a ni répertoire à verrouiller, ni second
    /// processus à en exclure (wasm32 n'a pas de multi-processus).
    _verrou: Option<std::sync::Arc<VerrouRepertoire>>,
    /// Jeton de poignée ÉCRIVAINE (voir [`CoordinationSlots`]) : `Some` pour les
    /// ouvertures en écriture (`open`, `create`, `open_shared_write`), `None` pour la
    /// lecture seule et la mémoire. Sa destruction retire l'écrivain du compte.
    _ecrivain: Option<JetonEcrivain>,
    /// L'ouverture a-t-elle pris un verrou PARTAGÉ (`open_shared_write`,
    /// `open_read_only`) plutôt qu'EXCLUSIF ?
    ///
    /// ── POURQUOI LE WAL A BESOIN DE LE SAVOIR (axe APPEND, 2026-10-06) ──────
    /// Un verrou exclusif de répertoire prouve qu'AUCUN autre processus ne peut
    /// écrire ce store : la coordination d'append inter-processus est alors
    /// inutile, et le WAL garde son chemin chaud (lire la fin + écrire). Un
    /// verrou PARTAGÉ, lui, autorise plusieurs `open_shared_write`
    /// simultanés (constat mesuré de la sonde `p3`) : il faut alors sérialiser
    /// la paire [lire la fin, écrire] entre processus, sans quoi deux écrivains
    /// peuvent lire la MÊME fin et estampiller le MÊME LSN.
    partage: bool,
    /// Registre des zones, en mode mémoire uniquement. `None` = mode fichier.
    /// C'est LUI qui garantit que deux poignées de la même zone partagent les
    /// mêmes octets (cf. [`RamZone`]).
    ram: Option<std::sync::Arc<RamDir>>,
    /// Registre des zones PRIVÉES, pour une ouverture en LECTURE SEULE
    /// uniquement (`open_read_only`). `Some` = aucune écriture n'atteint le
    /// disque par cette poignée : toutes les zones passent par [`ZonePrivee`].
    prive: Option<std::sync::Arc<RegistrePrive>>,
    /// Les colonnes de degrés d'un écrivain PARTAGÉ, privées aussi. Voir
    /// [`Self::open_zone_de_degres`].
    degres_prives: Option<std::sync::Arc<RegistrePrive>>,
    /// (RFC zorder-superposition, chantier 3) Époque des MUTATIONS de
    /// features (centrality_cached, arêtes/degrés, communautés, tombstones).
    /// Incrémentée par les écritures writer (write_node/write_edge/
    /// update_centrality/update_community) — PAS par le bulk sort, le
    /// compactage ni le replay (ce sont des opérations de layout). La voie
    /// « layout trié » (zruns) n'est prouvablement saine que si cette époque
    /// n'a pas bougé depuis le dernier tri (snapshot pris par le store).
    pub(crate) feature_epoch: std::sync::atomic::AtomicU64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OuvertureEcriture {
    Exclusive,
    Partagee,
    FormatCourant,
}

impl SubstrateFile {
    /// Open an existing substrate at `path`. Fails if the directory does not
    /// exist or the meta file has an invalid magic / unsupported version.
    pub fn open(path: impl AsRef<Path>) -> SubstrateResult<Self> {
        let path = path.as_ref();
        if !path.is_dir() {
            return Err(SubstrateError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("substrate directory does not exist: {}", path.display()),
            )));
        }
        Self::open_inner(path.to_path_buf(), None, OuvertureEcriture::Exclusive, None)
    }

    /// Ouvre en écriture exclusive un substrat déjà au format courant.
    /// Le fichier de verrou doit déjà exister. La version est lue sous ce
    /// verrou et tout autre format est refusé sans lancer de migration.
    pub(crate) fn open_existing_current_format(path: &Path) -> SubstrateResult<Self> {
        Self::open_inner(
            path.to_path_buf(),
            None,
            OuvertureEcriture::FormatCourant,
            None,
        )
    }

    /// Open an existing substrate in SHARED-WRITE mode : verrou PARTAGÉ
    /// (`LOCK_SH`), coexiste avec les lecteurs RO et avec d'autres écrivains
    /// du même répertoire. L'écriture est permise par append WAL : plusieurs
    /// processus écrivent, leurs appends sont sérialisés par `O_APPEND` et le
    /// registre partagé `substrate.wal.reg` (réservation de position). Les
    /// lecteurs rejouent le WAL à leur ouverture.
    ///
    /// Périmètre de la garantie v0.0.1 : seuls nœuds et arêtes SANS propriété
    /// sont garantis en écriture partagée. Une base dont un sidecar du régime
    /// hérité (`substrate.props`, `substrate.edge_props`, `substrate.extedges`)
    /// est non vide est refusée avec [`SubstrateError::BaseHeritee`], sans rien
    /// modifier, car ses propriétés sont tenues par l'état local d'un processus.
    pub fn open_shared_write(path: impl AsRef<Path>) -> SubstrateResult<Self> {
        let path = path.as_ref();
        if !path.is_dir() {
            return Err(SubstrateError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("substrate directory does not exist: {}", path.display()),
            )));
        }
        // Un verrou partagé se reprend sur PREUVE que son détenteur est mort
        // (`wal_presence`). Sans elle, il faudrait voler un vivant ou attendre un mort.
        if cfg!(not(unix)) {
            return Err(SubstrateError::Io(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "shared write needs a proof that a process is dead, which this platform \
                 does not give",
            )));
        }
        // ── BASE HÉRITÉE : REFUS AVANT TOUTE OUVERTURE ───────────────────────
        // Un sidecar non vide du régime hérité porte des propriétés ou des arêtes
        // externes tenus par l'état LOCAL d'un processus. En écriture partagée,
        // le premier flush d'un pair les écraserait en silence. On refuse ici,
        // avant d'ouvrir zones, WAL ou index, pour ne rien modifier.
        if let Some(sidecar) = crate::store::premier_sidecar_herite_non_vide(path) {
            return Err(SubstrateError::BaseHeritee {
                sidecar: sidecar.to_string(),
            });
        }
        Self::open_inner(path.to_path_buf(), None, OuvertureEcriture::Partagee, None)
    }

    /// Ouvre un substrat existant en LECTURE SEULE.
    ///
    /// LE CONTRAT : cette ouverture, tout ce qu'on lit par elle et sa fermeture
    /// ne modifient AUCUN octet d'AUCUN fichier de la base, n'en créent aucun
    /// et n'en suppriment aucun — quel que soit l'état où un écrivain a laissé
    /// la base, et qu'un écrivain partagé soit vivant ou non.
    ///
    /// COMMENT IL EST TENU : `substrate.meta`, `substrate.dirlock` et chaque
    /// zone sont ouverts SANS droit d'écriture ; meta et zones sont projetés en
    /// PRIVÉ (copy-on-write, voir `ZonePrivee`). Ce que l'ouverture doit
    /// « écrire » pour offrir une vue cohérente (rejeu du WAL, degrés au CRC
    /// périmé) reste dans la mémoire de ce processus. Un fichier absent n'est
    /// pas créé : sa zone vit en mémoire, vide.
    ///
    /// LE VERROU : partagé. Il exclut l'écrivain EXCLUSIF d'un autre processus,
    /// PAS un écrivain partagé — voir `acquerir_verrou_repertoire`.
    ///
    /// CE QUI EST REFUSÉ ([`SubstrateError::LectureSeuleRefusee`]) plutôt que
    /// servi en écrivant : une base d'un format antérieur (la migration est un
    /// acte d'écrivain), une base sans `substrate.dirlock`.
    pub fn open_read_only(path: impl AsRef<Path>) -> SubstrateResult<Self> {
        let path = path.as_ref();
        if !path.is_dir() {
            return Err(SubstrateError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("substrate directory does not exist: {}", path.display()),
            )));
        }
        Self::open_inner_lecture_seule(path.to_path_buf())
    }

    fn open_inner_lecture_seule(path: PathBuf) -> SubstrateResult<Self> {
        let meta_path = path.join(zone::META);
        // SANS droit d'écriture, et sans création : un répertoire qui n'est pas
        // une base échoue ici, avant que quoi que ce soit n'y soit posé.
        let meta_file = File::open(&meta_path).map_err(|e| {
            SubstrateError::Io(std::io::Error::new(
                e.kind(),
                format!(
                    "{} n'est pas une base obrain ({} : {e}) — une ouverture en lecture \
                     seule ne crée rien",
                    path.display(),
                    zone::META
                ),
            ))
        })?;
        let file_len = meta_file.metadata()?.len();
        if file_len < META_FILE_SIZE as u64 {
            return Err(SubstrateError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("meta file too short: {} (< {})", file_len, META_FILE_SIZE),
            )));
        }
        let verrou_path = path.join(zone::DIR_LOCK);
        let verrou = acquerir_verrou_repertoire(&path, &verrou_path, false, false)?;
        // SAFETY: projection PRIVÉE d'un fichier ouvert en lecture seule ; le
        // verrou partagé exclut l'écrivain exclusif. `substrate.meta` n'est
        // jamais tronqué (un checkpoint le REMPLACE par renommage : cette
        // projection garde alors l'ancien inode, comme avant).
        let meta_map = unsafe {
            MmapOptions::new()
                .len(META_FILE_SIZE)
                .map_copy(&meta_file)?
        };
        let sf = Self {
            path,
            meta: MetaBacking::Mmap {
                file: meta_file,
                map: meta_map,
            },
            _temp: None,
            partage: true,
            _verrou: Some(verrou),
            _ecrivain: None,
            ram: None,
            prive: Some(std::sync::Arc::new(RegistrePrive::default())),
            degres_prives: None,
            feature_epoch: std::sync::atomic::AtomicU64::new(0),
        };
        let header = sf.meta_header();
        if header.is_valid_magic() && header.format_version < SUBSTRATE_FORMAT_VERSION {
            return Err(SubstrateError::LectureSeuleRefusee {
                raison: format!(
                    "{} est au format {} et ce binaire lit le format {} : la migration \
                     est une écriture, qu'une ouverture en lecture seule ne fait pas. \
                     Ouvrez la base une fois en écriture (elle migre à l'ouverture), puis \
                     rouvrez en lecture seule",
                    sf.path.display(),
                    header.format_version,
                    SUBSTRATE_FORMAT_VERSION
                ),
            });
        }
        sf.validate_header()?;
        Ok(sf)
    }

    /// Cette poignée est-elle une ouverture en LECTURE SEULE
    /// ([`Self::open_read_only`]) ? Si oui, rien de ce qu'elle fait n'atteint le
    /// disque.
    pub fn est_lecture_seule(&self) -> bool {
        self.prive.is_some()
    }

    /// Refuse `operation` par [`SubstrateError::LectureSeule`] si cette poignée
    /// est en lecture seule. À appeler en tête de toute écriture qui ne passe
    /// PAS par une zone (publication de fichier, suppression, marqueur).
    pub fn exiger_ecriture(&self, operation: &str) -> SubstrateResult<()> {
        if self.est_lecture_seule() {
            return Err(SubstrateError::LectureSeule {
                operation: operation.to_string(),
            });
        }
        Ok(())
    }

    /// Create a fresh substrate at `path`. The directory is created if absent;
    /// fails if it exists and already contains a substrate.meta.
    pub fn create(path: impl AsRef<Path>) -> SubstrateResult<Self> {
        let path = path.as_ref().to_path_buf();
        std::fs::create_dir_all(&path)?;
        let meta_path = path.join(zone::META);
        // REFUS PRÉCOCE : si META est déjà visible, la base existe, et l'ancien contrat
        // est préservé — `AlreadyExists`, sans prendre de part ni de jeton, sans créer
        // `substrate.dirlock` (une base héritée n'en a pas), et sans dépendre de l'état
        // des autres poignées (un lecteur seul ou un écrivain d'un autre processus ne
        // transforme pas ce refus en `WouldBlock`). Ce contrôle n'AUTORISE aucune
        // écriture : il ne fait que refuser plus tôt. La SEULE autorisation de créer
        // reste `create_new` ci-dessous, prise après l'admission ; la course entre deux
        // créateurs reste donc fermée.
        if meta_path.exists() {
            return Err(base_deja_initialisee(&meta_path));
        }
        // PART + JETON D'ÉCRIVAIN AVANT TOUTE INITIALISATION. Deux `create` du même
        // répertoire pouvaient franchir `exists()` ensemble, puis le second écraser (META
        // et NODES) la base du premier, déjà ouverte voire préparée, avant d'être refusé
        // à l'ouverture. Prendre ici la part et le jeton refuse AVANT d'écrire un octet
        // si une préparation est vivante ; ce MÊME couple est transféré à `open_inner`,
        // qui ne compte donc pas deux fois.
        let verrou_path = path.join(zone::DIR_LOCK);
        let verrou = acquerir_verrou_repertoire(&path, &verrou_path, true, true)?;
        let ecrivain = CoordinationSlots::admettre_ecrivain(&verrou.slots)?;
        point("create_avant_init");
        // `create_new` (O_EXCL) est LE test d'existence, atomique : seul un créateur
        // unique passe, et un refus ne tronque AUCUN octet d'une base existante.
        let mut meta_neuf = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&meta_path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(base_deja_initialisee(&meta_path));
            }
            Err(e) => return Err(SubstrateError::Io(e)),
        };
        // Pre-write a blank 4 KiB meta file.
        let header = MetaHeader::new_blank();
        let mut buf = vec![0u8; META_FILE_SIZE];
        buf[..core::mem::size_of::<MetaHeader>()].copy_from_slice(bytemuck::bytes_of(&header));
        std::io::Write::write_all(&mut meta_neuf, &buf)?;
        drop(meta_neuf);

        // Pre-create empty zone files so later opens don't need to special-case
        // "missing file". The WAL file is append-only and lives outside the
        // ZoneFile abstraction.
        for name in zone::ALL_MMAPPED {
            let zp = path.join(name);
            if !zp.exists() {
                // Zero-byte file — will be grown on first write.
                OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&zp)?;
            }
        }
        // (jalon 2) La zone nodes v3 se decrit elle-meme : son slot 0
        // (reserve, les compteurs demarrent a 1, flags nuls donc jamais
        // vivant) porte le marqueur de stride NODES_ZONE_V3_MAGIC. Grave
        // des la CREATION pour que les etapes de migration sachent lire
        // une zone dont la version meta aurait ete reculee (fixtures de
        // banc) ou pas encore bumpee (kill entre rename et bump).
        std::fs::write(
            path.join(zone::NODES),
            bytemuck::bytes_of(&crate::record::NodeRecord::sentinelle_zone_v3()),
        )?;
        // Empty WAL file.
        let wal_path = path.join(zone::WAL);
        if !wal_path.exists() {
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&wal_path)?;
        }

        Self::open_inner(
            path,
            None,
            OuvertureEcriture::Exclusive,
            Some((verrou, ecrivain)),
        )
    }

    /// Crée un substrat EN MÉMOIRE : aucun répertoire, aucun mmap, aucune E/S.
    ///
    /// MÊME FORMAT que [`create`](Self::create) — méta vierge, zones vides,
    /// sentinelle de stride de la zone nodes — pour que le reste du substrat ne
    /// voie aucune différence de layout, seulement un support différent. C'est
    /// la brique qui permet à une base de naître là où il n'y a PAS de système
    /// de fichiers (wasm32), là où `open_tempfile` paniquait sur
    /// `std::env::temp_dir()`.
    ///
    /// Ce substrat ne persiste RIEN : c'est sa définition, pas une limite
    /// temporaire. Aucun snapshot natif n'existe encore (chantier T17b).
    pub fn open_memory() -> SubstrateResult<Self> {
        let dir = std::sync::Arc::new(RamDir::default());

        // En-tête meta vierge, comme `create()`.
        let meta = dir.zone(zone::META, META_FILE_SIZE);
        {
            let header = MetaHeader::new_blank();
            let n = core::mem::size_of::<MetaHeader>();
            // SAFETY: zone fraîche, créée à l'instant, aucune autre vue.
            let dst = unsafe { meta.as_slice_mut() };
            dst[..n].copy_from_slice(bytemuck::bytes_of(&header));
        }

        // Zones pré-créées vides — l'équivalent des fichiers de taille nulle
        // de `create()`, pour que les ouvertures ultérieures n'aient pas à
        // traiter le cas « absente ».
        for name in zone::ALL_MMAPPED {
            dir.zone(name, 0);
        }

        // (jalon 2) La zone nodes v3 se décrit elle-même : son slot 0 porte le
        // marqueur de stride, gravé dès la CRÉATION.
        let nodes = dir.zone(zone::NODES, 0);
        let sentinelle = crate::record::NodeRecord::sentinelle_zone_v3();
        let octets = bytemuck::bytes_of(&sentinelle);
        // SAFETY: zone fraîche ; la vue est prise APRÈS le redimensionnement
        // (aucune vue ne survit à un `resize`, cf. contrat de `RamZone`).
        unsafe {
            nodes.resize(octets.len() as u64);
            nodes.as_slice_mut().copy_from_slice(octets);
        }

        let sf = Self {
            path: PathBuf::from(MEMORY_DIR),
            meta: MetaBacking::Ram(meta),
            _temp: None,
            _verrou: None,
            _ecrivain: None,
            // En mémoire il n'y a pas de second processus : pas de partage.
            partage: false,
            ram: Some(dir),
            prive: None,
            degres_prives: None,
            feature_epoch: std::sync::atomic::AtomicU64::new(0),
        };
        sf.validate_header()?;
        Ok(sf)
    }

    /// Create an ephemeral substrate in a unique temporary directory. The
    /// directory is unlinked when the returned handle is dropped.
    pub fn open_tempfile() -> SubstrateResult<Self> {
        let td = tempfile_guard::TempDirGuard::new("substrate-")?;
        let path = td.path().to_path_buf();
        // Create as usual, then stash the guard so it outlives the handle.
        Self::create(&path)?;
        Self::open_inner(path, Some(td), OuvertureEcriture::Exclusive, None)
    }

    fn open_inner(
        path: PathBuf,
        temp: Option<tempfile_guard::TempDirGuard>,
        mode: OuvertureEcriture,
        preacquis: Option<(std::sync::Arc<VerrouRepertoire>, JetonEcrivain)>,
    ) -> SubstrateResult<Self> {
        let exclusif = mode != OuvertureEcriture::Partagee;
        let verrou_path = path.join(zone::DIR_LOCK);
        // Le checkpoint remplace l'inode de `substrate.meta`. En mode strict,
        // prendre le verrou AVANT d'ouvrir le meta fixe la version de l'inode
        // qui sera réellement utilisé, sans créer le fichier de verrou.
        let verrou_existant = if preacquis.is_none() && mode == OuvertureEcriture::FormatCourant {
            Some(acquerir_verrou_repertoire(
                &path,
                &verrou_path,
                true,
                false,
            )?)
        } else {
            None
        };
        let meta_path = path.join(zone::META);
        let meta_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&meta_path)
            .map_err(SubstrateError::Io)?;
        let file_len = meta_file.metadata()?.len();
        if file_len < META_FILE_SIZE as u64 {
            return Err(SubstrateError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("meta file too short: {} (< {})", file_len, META_FILE_SIZE),
            )));
        }

        // (2026-08-21) VERROU INTER-PROCESSUS — l'invariant qui
        // autorise le `unsafe` ci-dessous. Voir `acquerir_verrou_repertoire`.
        // (2026-08-31) `exclusif=false` (open read-only) → verrou PARTAGÉ :
        // plusieurs processus peuvent lire le même store simultanément.
        // (2026-10-12) Le verrou est posé sur `substrate.dirlock`, PAS sur
        // `substrate.meta` : ce dernier est RENOMMÉ à chaque checkpoint
        // (`atomically_write_meta`), ce qui remplaçait l'inode et invalidait
        // le `flock` (deux écrivains sur deux inodes distincts).
        let (verrou, ecrivain) = match preacquis {
            // `create` a déjà pris la part ET le jeton avant d'initialiser : même couple,
            // jamais compté deux fois.
            Some(couple) => couple,
            None => {
                let verrou = match verrou_existant {
                    Some(part) => part,
                    None => acquerir_verrou_repertoire(&path, &verrou_path, exclusif, true)?,
                };
                // ADMISSION D'ÉCRIVAIN : refusée tant qu'une création préparée est en vol
                // sur ce répertoire, AVANT toute projection mmap et donc avant tout rejeu
                // — une réouverture rejouerait sa déclaration. Quand aucune préparation
                // n'existe, rien ne change : les ouvertures multiples du même répertoire
                // (le pool de tmn) restent permises.
                let ecrivain = CoordinationSlots::admettre_ecrivain(&verrou.slots)?;
                (verrou, ecrivain)
            }
        };

        crate::publication::retirer_les_abandonnes(&path, exclusif);
        if exclusif {
            crate::wal_registre::retirer(&path.join(zone::WAL));
        }

        // SAFETY: we just opened the file and hold an advisory lock on it for
        // the lifetime of the returned `SubstrateFile` — exclusif (`open`) ou
        // partagé (`open_shared_write` : d'autres écrivains partagés peuvent
        // vivre, coordonnés par le WAL et les registres). La lecture seule ne
        // passe PLUS par ici : voir `open_inner_lecture_seule`, qui projette en
        // privé. On ne tronque jamais le fichier meta.
        let meta_map = unsafe { MmapOptions::new().len(META_FILE_SIZE).map_mut(&meta_file)? };

        let sf = Self {
            path,
            meta: MetaBacking::Mmap {
                file: meta_file,
                map: meta_map,
            },
            _temp: temp,
            partage: !exclusif,
            _verrou: Some(verrou),
            _ecrivain: Some(ecrivain),
            ram: None,
            prive: None,
            degres_prives: (!exclusif).then(std::sync::Arc::default),
            feature_epoch: std::sync::atomic::AtomicU64::new(0),
        };
        // (jalon 0 — RFC principal-natif-v2 §3) MIGRATION A L'OUVERTURE.
        // Sous verrou EXCLUSIF seulement : un store d'une version ANTERIEURE
        // est migré sur place par la chaîne de `migration::table()`, la
        // version meta bumpée en dernier (point de commit). Les ouvertures
        // partagées (read-only, shared-write) ne migrent jamais — le refus
        // propre de `validate_header` reste leur réponse. Une version
        // SUPÉRIEURE au binaire n'entre pas ici : refus propre inchangé.
        if mode == OuvertureEcriture::Exclusive {
            let header = sf.meta_header();
            if header.is_valid_magic() && header.format_version < SUBSTRATE_FORMAT_VERSION {
                crate::migration::migrer_repertoire(&sf.path)?;
            }
        }
        sf.validate_header()?;
        Ok(sf)
    }

    /// (2026-08-21) SIMULATION DE KILL — rend le verrou exclusif sans rien
    /// flusher.
    ///
    /// Les tests de reprise apres coupure simulent la mort du processus par
    /// `std::mem::forget(store)` : aucun destructeur ne tourne, donc aucun flush.
    /// C'est fidele sur ce point et INFIDELE sur un autre : un vrai kill fait
    /// fermer TOUS les descripteurs par le noyau, ce qui rend les verrous
    /// consultatifs. `mem::forget`, lui, garde le descripteur vivant — et donc
    /// le verrou — pour toute la duree du test.
    ///
    /// Cette methode retablit la fidelite du simulateur. Elle n'affaiblit pas
    /// l'invariant : elle modele ce que le noyau fait de toute facon.
    #[doc(hidden)]
    pub fn deverrouiller_pour_simuler_un_kill(&self) {
        // Rien à rendre en mode mémoire : aucun verrou n'a été pris. (Depuis
        // le 2026-10-12 le verrou vit sur `substrate.dirlock`, porté par la
        // part — pas sur `substrate.meta`, que cette méthode déverrouillait
        // encore, sans effet.)
        if let Some(part) = &self._verrou
            && let Some(fichier) = &part.fichier
        {
            let _ = deverrouiller_fichier(fichier);
        }
    }

    fn validate_header(&self) -> SubstrateResult<()> {
        let header = self.meta_header();
        if !header.is_valid_magic() {
            return Err(SubstrateError::BadMagic);
        }
        if header.format_version != SUBSTRATE_FORMAT_VERSION {
            return Err(SubstrateError::UnsupportedVersion(
                header.format_version,
                SUBSTRATE_FORMAT_VERSION,
            ));
        }
        Ok(())
    }

    /// Return a copy of the current meta header (small, 96 B — cheap to copy).
    pub fn meta_header(&self) -> MetaHeader {
        let n = core::mem::size_of::<MetaHeader>();
        match &self.meta {
            MetaBacking::Mmap { map, .. } => *bytemuck::from_bytes::<MetaHeader>(&map[..n]),
            MetaBacking::Ram(z) => {
                // Copie octet à octet, et non `bytemuck::from_bytes` : un
                // `Vec<u8>` n'offre pas l'alignement qu'exige la conversion
                // directe, qui paniquerait sur un en-tête mal aligné.
                // SAFETY: aucune vue mutable vivante (contrat du substrat).
                let octets = unsafe { z.as_slice() };
                let mut h = MetaHeader::new_blank();
                bytemuck::bytes_of_mut(&mut h).copy_from_slice(&octets[..n]);
                h
            }
        }
    }

    /// Rewrite the meta header in-place. Caller is responsible for ordering
    /// (the header is typically rewritten only after a successful checkpoint).
    pub fn write_meta_header(&mut self, header: &MetaHeader) -> SubstrateResult<()> {
        self.exiger_ecriture("réécrire l'en-tête meta")?;
        let n = core::mem::size_of::<MetaHeader>();
        match &mut self.meta {
            MetaBacking::Mmap { file, map } => {
                map[..n].copy_from_slice(bytemuck::bytes_of(header));
                map.flush()?;
                file.sync_all()?;
            }
            MetaBacking::Ram(z) => {
                // SAFETY: écriture de l'en-tête, aucune vue vivante (contrat).
                let dst = unsafe { z.as_slice_mut() };
                dst[..n].copy_from_slice(bytemuck::bytes_of(header));
            }
        }
        Ok(())
    }

    /// Path to the substrate directory.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Liste TOUTES les zones du substrat, quel que soit son support.
    ///
    /// Répertoire scanné en mode fichier, registre interrogé en mode mémoire —
    /// l'appelant voit la même chose. Sont EXCLUES : la zone meta (transportée à
    /// part par l'instantané, cf. `meta_bytes`) et le WAL (journal de rejeu, qui
    /// n'est pas une zone du support en mode mémoire).
    ///
    /// C'est ce qui rend `crate::instantane` portable : il ne connaît pas le
    /// support, il demande les noms et lit des octets.
    pub fn zone_names(&self) -> SubstrateResult<Vec<String>> {
        let mut noms: Vec<String> = match &self.ram {
            Some(dir) => dir.noms(),
            None => {
                let mut v = Vec::new();
                for entree in std::fs::read_dir(&self.path)? {
                    let entree = entree?;
                    if !entree.file_type()?.is_file() {
                        continue;
                    }
                    if let Some(nom) = entree.file_name().to_str() {
                        v.push(nom.to_string());
                    }
                }
                v
            }
        };
        noms.retain(|n| {
            n != zone::META && n != zone::WAL && n != zone::DIR_LOCK && n != zone::REJEU_LOCK
        });
        // ── LE SIDE-CAR D'ANCRE N'EST PAS UNE ZONE (axe APPEND, 2026-10-06) ──
        // `substrate.wal.lsn` décrit le WAL — et `instantane.rs` inclut TOUT ce
        // que cette fonction rend, alors qu'il EXCLUT explicitement le WAL. Une
        // image emporterait donc l'ancre d'un journal qu'elle ne contient pas :
        // un store restauré hériterait d'une base de LSN décrivant un fichier
        // disparu, et repartirait très au-dessus de 1 sans que rien ne
        // l'explique. On l'exclut, comme le WAL qu'il décrit — et avec lui le
        // temporaire `.lsn.tmp`, qui n'existe qu'entre le `write` et le `rename`
        // d'une publication d'ancre et rendrait l'inventaire non déterministe.
        noms.retain(|n| !(n.starts_with(zone::WAL) && n.len() > zone::WAL.len()));
        // ── LE FENCE DE PUBLICATION DU DICTIONNAIRE N'EST PAS UNE ZONE ───────
        // `substrate.dict.lock` (Phase B, pièce 3) ne porte AUCUN octet de données :
        // il porte un `flock` — le verrou qui sérialise le [lire → fusionner →
        // écrire] du dictionnaire entre processus (`store.rs::VerrouDictionnaire`).
        // L'inventaire ci-dessus, lui, prend TOUT fichier du répertoire : le fence
        // y entrait donc comme une zone de longueur nulle, et une image l'aurait
        // emporté (« un instantané transporte un verrou »), un store restauré
        // recréant un fichier dont il n'a que faire. Même précédent, et même
        // raison, que l'ancre du WAL juste au-dessus.
        // Ceux des catalogues non plus, ni les temporaires d'une publication en cours.
        let verrouilles = [crate::store::DICT_FILENAME_PUB];
        let verrouilles = [&verrouilles[..], &crate::store::CATALOGUES[..]].concat();
        noms.retain(|n| {
            let verrou = n.strip_suffix(crate::store::SUFFIXE_FENCE_DICTIONNAIRE);
            !verrou.is_some_and(|v| verrouilles.contains(&v))
                && !crate::publication::est_un_temporaire(n)
        });
        // ── LE VERROU ET LE JOURNAL DU DOMAINE NE SONT PAS DES ZONES ─────────
        // `substrate.domaine.lock` (verrou `flock`) et `domaine.fork` (journal de
        // fork transitoire) ne portent AUCUN octet de données persistées : l'un
        // sérialise les écrivains du domaine, l'autre rend un fork interrompu
        // récupérable. Les transporter dans l'instantané recréerait un verrou ou
        // un fork fantôme sur le store restauré. `domaine.id` et `domaine.init`,
        // EUX, restent transportés : ce sont les fichiers persistants de
        // l'identité (contrat de continuité — une restauration écrase la base
        // par la copie, identité comprise). Les `.tmp` de la publication
        // atomique sont transitoires, comme les autres temporaires.
        // ── UNE PAIRE D'IDENTITÉ EN COURS DE RÉÉCRITURE N'EST PAS UN INSTANTANÉ ──
        // `domaine.fork` présent = fork en cours OU interrompu : `domaine.id` et
        // `domaine.init` sont alors POTENTIELLEMENT discordants (réécrits l'un
        // après l'autre, chacun atomiquement). Les transporter SANS le journal
        // (exclu ci-dessus) mettrait l'instantané dans un état qu'aucune
        // réouverture ne peut résoudre (empreinte discordante) et SANS contexte
        // de récupération : c'est exactement la paire intermédiaire incohérente
        // que le contrat de continuité interdit. On les exclut donc AUSSI — un
        // instantané pris pendant un fork ne porte pas l'identité (la base
        // restaurée sera éphémère, migrable explicitement), jamais une paire
        // incohérente. Hors fork (journal absent), la paire reste transportée :
        // la continuité d'une restauration DÉCLARÉE est préservée.
        let fork_en_cours = self.ram.is_none()
            && self
                .path
                .join(crate::domaine_id::FICHIER_DOMAINE_FORK)
                .exists();
        noms.retain(|n| {
            n != crate::domaine_id::FICHIER_DOMAINE_VERROU
                && n != crate::domaine_id::FICHIER_DOMAINE_FORK
                && !(n.starts_with("domaine.") && n.ends_with(".tmp"))
                && !(fork_en_cours
                    && (n == crate::domaine_id::FICHIER_DOMAINE_ID
                        || n == crate::domaine_id::FICHIER_DOMAINE_INIT))
        });
        noms.sort();
        noms.dedup();
        Ok(noms)
    }

    /// Les octets BRUTS de l'en-tête meta, tels que le support les porte.
    ///
    /// L'instantané transporte le support, pas une re-sérialisation : c'est ce
    /// qui garantit qu'un store restauré a EXACTEMENT la même méta, champs
    /// réservés compris.
    pub fn meta_bytes(&self) -> Vec<u8> {
        let n = crate::meta::META_FILE_SIZE;
        let mut out = vec![0u8; n];
        match &self.meta {
            MetaBacking::Mmap { map, .. } => out.copy_from_slice(&map[..n]),
            MetaBacking::Ram(z) => {
                // SAFETY: aucune vue mutable vivante (contrat du substrat) ; la
                // zone meta est créée à META_FILE_SIZE, donc la longueur suffit.
                let src = unsafe { z.as_slice() };
                let copie = src.len().min(n);
                out[..copie].copy_from_slice(&src[..copie]);
            }
        }
        out
    }

    /// Écrit l'en-tête meta depuis des octets BRUTS (restauration d'instantané).
    ///
    /// Pendant de [`meta_bytes`](Self::meta_bytes) : ce qui a été transporté tel
    /// quel est reposé tel quel.
    pub fn write_meta_from_bytes(&mut self, octets: &[u8]) -> SubstrateResult<()> {
        self.exiger_ecriture("restaurer l'en-tête meta")?;
        let n = crate::meta::META_FILE_SIZE.min(octets.len());
        match &mut self.meta {
            MetaBacking::Mmap { file, map } => {
                map[..n].copy_from_slice(&octets[..n]);
                map.flush()?;
                file.sync_all()?;
            }
            MetaBacking::Ram(z) => {
                // SAFETY: écriture de l'en-tête, aucune vue vivante (contrat).
                let dst = unsafe { z.as_slice_mut() };
                let n = n.min(dst.len());
                dst[..n].copy_from_slice(&octets[..n]);
            }
        }
        Ok(())
    }

    /// Le substrat vit-il EN MÉMOIRE (aucun système de fichiers) ?
    ///
    /// Les rares endroits qui doivent choisir leur support — le WAL
    /// (`Writer::new`), les gardes lisant l'état durable — consultent ce
    /// prédicat au lieu de deviner d'après un chemin.
    pub fn is_memory(&self) -> bool {
        self.ram.is_some()
    }

    /// Path of a given zone file.
    pub fn zone_path(&self, zone: Zone) -> PathBuf {
        self.path.join(zone.filename())
    }

    /// Persiste la grille de tri `(order, max_degree)` du dernier bulk sort
    /// dans le sidecar `substrate.zgrid` (12 octets LE :
    /// magic `ZGRD` | order | max_degree, écriture tmp+rename+fsync).
    ///
    /// Sémantique « hint » (RFC zorder-superposition, D3b) : un échec
    /// d'écriture est loggé et NON fatal — l'absence du fichier désactive
    /// seulement l'accélération zruns des fenêtres 2D (repli scan exact).
    pub fn write_zgrid(&self, order: u32, max_degree: u32) -> SubstrateResult<()> {
        self.exiger_ecriture("écrire la grille de tri (substrate.zgrid)")?;
        use std::io::Write as _;
        const ZGRID_MAGIC: u32 = 0x5A47_5244; // "ZGRD"
        let final_path = self.path.join(zone::ZGRID);
        let mut bytes = [0u8; 12];
        bytes[0..4].copy_from_slice(&ZGRID_MAGIC.to_le_bytes());
        bytes[4..8].copy_from_slice(&order.to_le_bytes());
        bytes[8..12].copy_from_slice(&max_degree.to_le_bytes());
        match crate::publication::publier(&final_path, |f| f.write_all(&bytes)) {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::warn!(
                    path = %final_path.display(),
                    error = %e,
                    "write_zgrid failed (hint — acceleration zruns désactivée)"
                );
                Ok(())
            }
        }
    }

    /// Lit la grille de tri persistée `(order, max_degree)`.
    ///
    /// Retourne `None` si le fichier est absent, trop court, ou de magic
    /// invalide — jamais d'erreur (hint). Lecture par `fs::read` (pas de
    /// mmap) : fonctionne aussi sur les ouvertures en lecture seule.
    pub fn read_zgrid(&self) -> Option<(u32, u32)> {
        const ZGRID_MAGIC: u32 = 0x5A47_5244; // "ZGRD"
        let path = self.path.join(zone::ZGRID);
        let bytes = std::fs::read(&path).ok()?;
        if bytes.len() < 12 {
            return None;
        }
        let rd = |r: std::ops::Range<usize>| -> Option<u32> {
            Some(u32::from_le_bytes(bytes.get(r)?.try_into().ok()?))
        };
        if rd(0..4)? != ZGRID_MAGIC {
            return None;
        }
        Some((rd(4..8)?, rd(8..12)?))
    }

    /// Open (or re-open) a zone mmap handle. Each call creates a fresh
    /// [`ZoneFile`]; the caller is expected to keep it alive for as long as
    /// writes/reads are needed.
    pub fn open_zone(&self, zone: Zone) -> SubstrateResult<ZoneFile> {
        if let Some(dir) = &self.ram {
            return Ok(ZoneFile::open_ram(
                zone.filename(),
                dir.zone(zone.filename(), 0),
            ));
        }
        if let Some(reg) = &self.prive {
            return Ok(ZoneFile::open_privee(
                reg.zone(&self.path, zone.filename())?,
            ));
        }
        ZoneFile::open_or_create(&self.zone_path(zone))
    }

    /// Comme [`Self::open_zone`], mais SANS créer la zone absente : `Ok(None)`.
    ///
    /// - disque en écriture : vraie ouverture sans `create`, seul `NotFound` vaut
    ///   absence ([`ZoneFile::open_existing`]) ;
    /// - mémoire (`ram`) : `RamDir::zone_existante`, car `RamDir::zone` enregistrerait
    ///   une zone vide dans l'inventaire que l'instantané emporte ;
    /// - lecture seule (`prive`) : INCHANGÉ, `open_zone` par le registre privé, qui
    ///   ne crée rien sur disque et garde une zone issue du rejeu privé sans fichier
    ///   physique.
    pub(crate) fn open_zone_existante(&self, zone: Zone) -> SubstrateResult<Option<ZoneFile>> {
        if let Some(dir) = &self.ram {
            return Ok(dir
                .zone_existante(zone.filename())
                .map(|z| ZoneFile::open_ram(zone.filename(), z)));
        }
        if self.prive.is_some() {
            return self.open_zone(zone).map(Some);
        }
        ZoneFile::open_existing(&self.zone_path(zone))
    }

    /// Open a zone file by raw filename inside the substrate directory.
    ///
    /// This is the escape hatch for zones whose filenames are built
    /// dynamically from per-column metadata — currently only the
    /// `vec_column` subsystem (`substrate.veccol.<key>.<dtype>.<dim>`,
    /// one file per distinct prop-key / dimension). Each call creates a
    /// fresh [`ZoneFile`]; the caller keeps it alive for the window
    /// during which writes / reads are issued.
    ///
    /// The `filename` is interpreted verbatim as a file name **inside**
    /// `self.path()`; the caller must not pass a path with directory
    /// separators. We enforce this with a debug-assertion to catch
    /// caller bugs early without an extra syscall in release.
    pub fn open_named_zone(&self, filename: &str) -> SubstrateResult<ZoneFile> {
        debug_assert!(
            !filename.contains(std::path::MAIN_SEPARATOR) && !filename.contains('/'),
            "open_named_zone: filename must not contain path separators (got {filename:?})"
        );
        if let Some(dir) = &self.ram {
            return Ok(ZoneFile::open_ram(filename, dir.zone(filename, 0)));
        }
        if let Some(reg) = &self.prive {
            return Ok(ZoneFile::open_privee(reg.zone(&self.path, filename)?));
        }
        ZoneFile::open_or_create(&self.path.join(filename))
    }

    /// La zone d'une colonne de degrés.
    ///
    /// Un écrivain partagé la lit et la refait dans sa seule mémoire : le fichier n'est qu'à
    /// l'écrivain exclusif. Plusieurs processus qui y comptent, dont un peut mourir entre une
    /// relation et son compte, ne laissent rien de juste.
    pub(crate) fn open_zone_de_degres(&self, filename: &str) -> SubstrateResult<ZoneFile> {
        match &self.degres_prives {
            Some(reg) => Ok(ZoneFile::open_privee(reg.zone(&self.path, filename)?)),
            None => self.open_named_zone(filename),
        }
    }

    /// Ouvre une zone en LECTURE SEULE (le bridge RO partagé lit les zones
    /// journal sans exiger l'écriture — `open_or_create` refuse en RO).
    ///
    /// En mode mémoire, « lecture seule » est une PROMESSE de l'appelant, pas un
    /// mécanisme : il n'y a aucun moyen de refuser une écriture sur des octets
    /// partagés. La zone doit exister, comme en mode fichier.
    pub fn open_named_zone_read_only(&self, filename: &str) -> SubstrateResult<ZoneFile> {
        debug_assert!(
            !filename.contains(std::path::MAIN_SEPARATOR) && !filename.contains('/'),
            "open_named_zone: filename must not contain path separators (got {filename:?})"
        );
        if let Some(dir) = &self.ram {
            return match dir.zone_existante(filename) {
                Some(z) => Ok(ZoneFile::open_ram(filename, z)),
                None => Err(SubstrateError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("zone not found: {filename} (substrat en mémoire)"),
                ))),
            };
        }
        let path = self.path.join(filename);
        if !path.exists() {
            return Err(SubstrateError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("zone not found: {}", path.display()),
            )));
        }
        // Ouverture en lecture seule : la zone passe par le registre privé,
        // comme toutes les autres (une seule projection par fichier).
        if let Some(reg) = &self.prive {
            return Ok(ZoneFile::open_privee(reg.zone(&self.path, filename)?));
        }
        ZoneFile::open_read_only_zone(&path)
    }

    /// Coordination des slots en vol de ce répertoire (voir [`CoordinationSlots`]) :
    /// la MÊME instance pour toutes les poignées du répertoire canonique dans ce
    /// processus. En mémoire (aucune part), une instance PRIVÉE à cette poignée :
    /// aucun autre processus ni répertoire à coordonner.
    pub(crate) fn coordination_slots(&self) -> std::sync::Arc<CoordinationSlots> {
        self._verrou.as_ref().map_or_else(
            || std::sync::Arc::new(CoordinationSlots::default()),
            |v| std::sync::Arc::clone(&v.slots),
        )
    }

    /// L'ouverture est-elle PARTAGÉE (verrou `LOCK_SH`) ? Voir le champ.
    pub fn est_ecriture_partagee(&self) -> bool {
        self.partage
    }

    /// Path of the WAL file.
    pub fn wal_path(&self) -> PathBuf {
        self.path.join(zone::WAL)
    }

    /// Path of the checkpoint marker.
    pub fn checkpoint_path(&self) -> PathBuf {
        self.path.join(zone::CHECKPOINT)
    }

    /// Fsync the meta file. Typically called at the end of a checkpoint.
    pub fn fsync_meta(&self) -> SubstrateResult<()> {
        // Lecture seule : la projection est privée, il n'y a rien à pousser.
        if self.est_lecture_seule() {
            return Ok(());
        }
        if let MetaBacking::Mmap { file, map } = &self.meta {
            map.flush()?;
            file.sync_all()?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tempdir guard — owns the temporary directory and deletes it on drop.
// ---------------------------------------------------------------------------

mod tempfile_guard {
    use std::path::{Path, PathBuf};

    #[derive(Debug)]
    pub struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        pub fn new(prefix: &str) -> std::io::Result<Self> {
            // Build a unique directory in std::env::temp_dir(). We use
            // `tempfile::TempDir` indirectly via `std::env::temp_dir` +
            // process-id + monotonic counter to avoid pulling an extra dep —
            // but the `tempfile` crate is already in dev-dependencies, so for
            // tests we can rely on it; here we roll our own for the runtime
            // path since `tempfile` is a dev-dep only.
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = web_time::SystemTime::now()
                .duration_since(web_time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "{prefix}{pid}-{nanos}-{n}",
                pid = crate::wal_io::pid_portable()
            ));
            std::fs::create_dir_all(&path)?;
            Ok(Self { path })
        }

        pub fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn create_then_open_roundtrip() {
        let dir = tempdir().unwrap();
        let sub_path = dir.path().join("kb1");
        let s = SubstrateFile::create(&sub_path).unwrap();
        let h = s.meta_header();
        assert!(h.is_valid_magic());
        assert_eq!(h.format_version, SUBSTRATE_FORMAT_VERSION);
        assert_eq!(h.node_count, 0);
        drop(s);
        let s2 = SubstrateFile::open(&sub_path).unwrap();
        assert!(s2.meta_header().is_valid_magic());
    }

    /// (2026-08-31) NON-RÉGRESSION du verrou PARTAGÉ read-only : deux
    /// ouvertures RO (verrou `LOCK_SH`) coexistent dans le même processus ;
    /// une ouverture RW (exclusive) pendant qu'un RO tient est refusée.
    #[test]
    fn verrou_partage_ro_coexiste_et_bloque_rw() {
        let dir = tempdir().unwrap();
        let sub_path = dir.path().join("kb-ro");
        drop(SubstrateFile::create(&sub_path).unwrap());

        // 1. Deux RO simultanés : OK (verrou partagé intra-processus).
        let ro1 = SubstrateFile::open_read_only(&sub_path).unwrap();
        let ro2 = SubstrateFile::open_read_only(&sub_path).unwrap();
        assert!(ro1.meta_header().is_valid_magic());
        assert!(ro2.meta_header().is_valid_magic());

        // 2. RW pendant qu'un RO tient : REFUSÉ (le registre ne permet pas
        //    d'upgrader une part partagée en exclusive).
        let err = SubstrateFile::open(&sub_path).unwrap_err();
        matches!(err, SubstrateError::Io(_));

        // 3. Après fermeture des RO, RW repasse.
        drop(ro1);
        drop(ro2);
        let rw = SubstrateFile::open(&sub_path).unwrap();
        assert!(rw.meta_header().is_valid_magic());
    }

    #[test]
    fn double_create_fails() {
        let dir = tempdir().unwrap();
        let sub_path = dir.path().join("kb1");
        SubstrateFile::create(&sub_path).unwrap();
        let err = SubstrateFile::create(&sub_path).unwrap_err();
        matches!(err, SubstrateError::Io(_));
    }

    #[test]
    fn open_nonexistent_fails() {
        let dir = tempdir().unwrap();
        let err = SubstrateFile::open(dir.path().join("nope")).unwrap_err();
        matches!(err, SubstrateError::Io(_));
    }

    #[test]
    fn open_wrong_magic_fails() {
        let dir = tempdir().unwrap();
        let sub_path = dir.path().join("bad");
        std::fs::create_dir_all(&sub_path).unwrap();
        // Write a bogus meta file.
        let meta_path = sub_path.join(zone::META);
        std::fs::write(&meta_path, vec![0xFFu8; META_FILE_SIZE]).unwrap();
        let err = SubstrateFile::open(&sub_path).unwrap_err();
        assert!(matches!(err, SubstrateError::BadMagic));
    }

    #[test]
    fn tempfile_auto_deletes() {
        let path: PathBuf;
        {
            let s = SubstrateFile::open_tempfile().unwrap();
            path = s.path().to_path_buf();
            assert!(path.join(zone::META).exists());
        }
        // After drop, the tempdir should be gone.
        assert!(!path.exists());
    }

    #[test]
    fn zones_are_created_empty() {
        let s = SubstrateFile::open_tempfile().unwrap();
        for name in zone::ALL_MMAPPED {
            assert!(
                s.path().join(name).exists(),
                "zone file not created: {name}"
            );
        }
        assert!(s.path().join(zone::WAL).exists());
    }

    #[test]
    fn write_meta_header_persists() {
        let dir = tempdir().unwrap();
        let sub_path = dir.path().join("kb");
        let mut s = SubstrateFile::create(&sub_path).unwrap();
        let mut h = s.meta_header();
        h.node_count = 42;
        h.edge_count = 137;
        s.write_meta_header(&h).unwrap();
        drop(s);
        let s2 = SubstrateFile::open(&sub_path).unwrap();
        assert_eq!(s2.meta_header().node_count, 42);
        assert_eq!(s2.meta_header().edge_count, 137);
    }

    #[test]
    fn zonefile_grow_and_write() {
        let s = SubstrateFile::open_tempfile().unwrap();
        let mut zf = s.open_zone(Zone::Nodes).unwrap();
        // (jalon 2) la zone nodes nait avec le record sentinelle de stride
        // au slot 0 — plus jamais vide a la creation.
        assert_eq!(zf.len(), crate::record::NodeRecord::SIZE as u64);
        zf.grow_to(64).unwrap();
        assert_eq!(zf.len(), 64);
        zf.as_slice_mut()[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        zf.msync().unwrap();
        zf.fsync().unwrap();
        // Reopen via a fresh ZoneFile and check bytes.
        let zf2 = s.open_zone(Zone::Nodes).unwrap();
        assert_eq!(&zf2.as_slice()[..8], &[1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn zonefile_refuses_to_shrink() {
        let s = SubstrateFile::open_tempfile().unwrap();
        let mut zf = s.open_zone(Zone::Nodes).unwrap();
        zf.grow_to(4096).unwrap();
        let err = zf.grow_to(1024).unwrap_err();
        assert!(matches!(err, SubstrateError::WalBadFrame(_)));
    }

    /// (obrain#388) CAS DÉTERMINISTE de la branche « un pair a déjà grandi » :
    /// quand le fichier a été agrandi par un autre écrivain au-delà de notre
    /// cible, `grow_to` mappe la taille réelle au lieu de tronquer. Couvre le
    /// chemin `new_len <= reelle` (on saute `set_len`).
    #[test]
    fn grow_to_ne_tronque_pas_un_pair_qui_a_deja_grandi() {
        let dir = tempdir().unwrap();
        let zone = dir.path().join("substrate.nodes");
        let mut zf = ZoneFile::open_or_create(&zone).unwrap();
        zf.grow_to(4096).unwrap();
        // Un pair agrandit directement le fichier (descripteur séparé, comme un
        // écrivain partagé) au-delà de notre projection.
        {
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&zone)
                .unwrap();
            f.set_len(65536).unwrap();
        }
        // Notre cible (8192) est en-deçà de la taille réelle (65536) : grow_to
        // doit mapper 65536, jamais tronquer à 8192.
        zf.grow_to(8192).unwrap();
        assert_eq!(zf.len(), 65536);
    }

    // ═══════════════════════════════════════════════════════════════════
    //  VERROU DE CROISSANCE DE ZONE (obrain#388)
    // ═══════════════════════════════════════════════════════════════════

    /// Chemin de la zone que la sonde doit verrouiller (voir
    /// `sonde_grow_verrou_exterieur`). Absente : la sonde est inerte.
    const GROW_SONDE_ENV: &str = "OBRAIN_GROW_SONDE";
    /// Fichier-drapeau dont l'apparition libère la sonde.
    const GROW_LIBERE_ENV: &str = "OBRAIN_GROW_LIBERE";
    /// Chemin de la zone d'un enfant du stress (voir
    /// `enfant_croissance_concurrente`).
    const GROW_STRESS_PATH_ENV: &str = "OBRAIN_GROW_STRESS_PATH";
    /// Cible de croissance (octets) d'un enfant du stress.
    const GROW_STRESS_CIBLE_ENV: &str = "OBRAIN_GROW_STRESS_CIBLE";

    /// Côté ENFANT de la sonde : ouvre le fichier de zone désigné par
    /// `GROW_SONDE_ENV`, prend un `flock` EXCLUSIF bloquant, annonce
    /// « GROW_HELD » sur stdout, puis attend le drapeau `GROW_LIBERE_ENV`
    /// pour relâcher (et sortir). Sans la variable — exécution ordinaire de la
    /// suite — ne fait rien.
    #[test]
    fn sonde_grow_verrou_exterieur() {
        let Some(zone) = std::env::var_os(GROW_SONDE_ENV) else {
            return;
        };
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&zone)
            .expect("ouvrir la zone");
        verrouiller_bloquant_exclusif(&f).expect("flock exclusif sur la zone");
        println!("GROW_HELD");
        use std::io::Write as _;
        std::io::stdout().flush().ok();

        let drapeau =
            PathBuf::from(std::env::var_os(GROW_LIBERE_ENV).expect("drapeau de libération"));
        let debut = std::time::Instant::now();
        while !drapeau.exists() {
            assert!(
                debut.elapsed() < std::time::Duration::from_secs(30),
                "libération jamais venue"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        drop(f); // relâche le flock
    }

    /// (obrain#388) PREUVE DÉTERMINISTE du verrou : `grow_to` prend un `flock`
    /// EXCLUSIF sur le descripteur de la zone, et attend donc un détenteur
    /// extérieur. Un verrou `flock` est porté par la DESCRIPTION DE FICHIER :
    /// deux `open` distincts (ici deux PROCESSUS) entrent en exclusion, ce qui
    /// sérialise la paire [relire la longueur → set_len → remap].
    ///
    /// Sans le verrou, `grow_to` revient immédiatement alors que la sonde tient
    /// encore le `flock` — c'est le ROUGE attendu avant le correctif.
    #[test]
    fn grow_to_attend_un_verrou_exclusif_exterieur() {
        let dir = tempdir().unwrap();
        let zone = dir.path().join("substrate.nodes");
        {
            let mut zf = ZoneFile::open_or_create(&zone).unwrap();
            zf.grow_to(4096).unwrap();
        }

        let exe = std::env::current_exe().expect("binaire de test");
        let drapeau = dir.path().join("libere");
        let mut enfant = std::process::Command::new(&exe)
            .args([
                "--exact",
                "--nocapture",
                "file::tests::sonde_grow_verrou_exterieur",
            ])
            .env(GROW_SONDE_ENV, &zone)
            .env(GROW_LIBERE_ENV, &drapeau)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .expect("engendrer la sonde");

        // Attend que l'enfant annonce qu'il tient le verrou exclusif.
        {
            use std::io::BufRead as _;
            let sortie = enfant.stdout.as_mut().expect("stdout de la sonde");
            let mut lignes = std::io::BufReader::new(sortie).lines();
            let mut tenu = false;
            for _ in 0..64 {
                match lignes.next() {
                    Some(Ok(l)) if l.starts_with("GROW_HELD") => {
                        tenu = true;
                        break;
                    }
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => panic!("lecture de la sonde : {e}"),
                    None => break,
                }
            }
            assert!(tenu, "la sonde n'a pas annoncé le verrou");
        }

        // `grow_to` doit BLOQUER tant que la sonde tient le verrou.
        let (tx, rx) = std::sync::mpsc::channel();
        let zone2 = zone.clone();
        let ouvrier = std::thread::spawn(move || {
            let mut zf = ZoneFile::open_or_create(&zone2).unwrap();
            let r = zf.grow_to(8192).map(|_| zf.len());
            tx.send(r).unwrap();
        });

        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(
            rx.try_recv().is_err(),
            "grow_to n'a PAS attendu le verrou exclusif extérieur : terminé alors que la sonde le tient encore"
        );

        // Libère la sonde : `grow_to` doit alors aboutir.
        std::fs::write(&drapeau, b"go").unwrap();
        let statut = enfant.wait().expect("attendre la sonde");
        assert!(statut.success(), "la sonde a échoué : {statut:?}");

        let resultat = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("grow_to doit aboutir après libération")
            .expect("grow_to a échoué");
        assert_eq!(resultat, 8192);
        ouvrier.join().unwrap();
    }

    /// Côté ENFANT du stress : ouvre la zone désignée par
    /// `GROW_STRESS_PATH_ENV` et monte l'échelle de paliers jusqu'à la cible
    /// `GROW_STRESS_CIBLE_ENV`. « Refuse de rétrécir » est attendu quand un
    /// pair a déjà grandi au-delà — c'est le partage normal, pas un défaut.
    /// Sans la variable — exécution ordinaire de la suite — ne fait rien.
    #[test]
    fn enfant_croissance_concurrente() {
        let (Some(chemin), Some(cible)) = (
            std::env::var_os(GROW_STRESS_PATH_ENV),
            std::env::var_os(GROW_STRESS_CIBLE_ENV),
        ) else {
            return;
        };
        let cible: u64 = cible.to_string_lossy().parse().expect("cible numérique");
        let mut zf = ZoneFile::open_or_create(Path::new(&chemin)).expect("ouvrir la zone");
        for palier in [4096u64, 65536, 1048576, 2097152, 4194304, 8388608] {
            if palier > cible {
                break;
            }
            match zf.grow_to(palier) {
                Ok(()) => {}
                Err(SubstrateError::WalBadFrame(_)) => {}
                Err(e) => panic!("grow_to inattendu : {e}"),
            }
        }
    }

    /// (obrain#388) STRESS INTER-PROCESSUS : plusieurs processus font grandir
    /// la même zone jusqu'à des tailles différentes, puis on vérifie (a) que la
    /// longueur finale est le maximum demandé — une croissance plus petite
    /// n'a tronqué aucune croissance plus grande — et (b) qu'une sentinelle
    /// écrite AVANT la croissance est toujours lisible.
    ///
    /// La course exacte (un pair grandit ENTRE notre `metadata` et notre
    /// `set_len`) n'est pas reproductible de façon déterministe sans
    /// instrumentation : ce test dresse N processus sur M paliers et attrape la
    /// troncature si elle se produit (longueur finale inférieure au maximum
    /// demandé). La preuve DÉTERMINISTE du verrou, elle, est
    /// `grow_to_attend_un_verrou_exclusif_exterieur`.
    #[test]
    fn croissance_concurrente_ne_tronque_pas() {
        let dir = tempdir().unwrap();
        let zone = dir.path().join("substrate.nodes");
        // Sentinelle écrite AVANT toute croissance concurrente.
        {
            let mut zf = ZoneFile::open_or_create(&zone).unwrap();
            zf.grow_to(4096).unwrap();
            zf.as_slice_mut()[0] = 0xAB;
            zf.msync().unwrap();
            zf.fsync().unwrap();
        }

        let cibles: &[u64] = &[1 << 20, 2 << 20, 4 << 20, 8 << 20];
        let mut enfants = Vec::new();
        for &cible in cibles {
            enfants.push(
                std::process::Command::new(std::env::current_exe().expect("binaire de test"))
                    .args([
                        "--exact",
                        "--test-threads=1",
                        "file::tests::enfant_croissance_concurrente",
                    ])
                    .env(GROW_STRESS_PATH_ENV, &zone)
                    .env(GROW_STRESS_CIBLE_ENV, cible.to_string())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::inherit())
                    .spawn()
                    .expect("engendrer l'enfant"),
            );
        }
        for mut e in enfants {
            let statut = e.wait().expect("attendre l'enfant");
            assert!(statut.success(), "un enfant a échoué : {statut:?}");
        }

        // (a) la longueur finale est le maximum demandé : aucune croissance
        // n'a été tronquée par une croissance concurrente plus petite.
        let reelle = std::fs::metadata(&zone).expect("metadata").len();
        let max_cible = cibles.iter().copied().max().unwrap();
        assert!(
            reelle >= max_cible,
            "la zone a été tronquée : longueur finale {reelle} < maximum demandé {max_cible}"
        );

        // (b) la sentinelle écrite avant la croissance est toujours lisible.
        let zf = ZoneFile::open_or_create(&zone).unwrap();
        assert_eq!(zf.as_slice()[0], 0xAB, "la sentinelle a été perdue");
    }

    // ═══════════════════════════════════════════════════════════════════
    //  VERROU DE RÉPERTOIRE
    // ═══════════════════════════════════════════════════════════════════

    /// Variable qui porte, à l'enfant de la sonde, le chemin du fichier de
    /// verrou à tenter. Absente : `sonde_verrou_enfant_exterieur` est inerte.
    const SONDE_VERROU_ENV: &str = "OBRAIN_SONDE_VERROU_EXTERIEUR";

    /// Un détenteur EXTÉRIEUR est un AUTRE PROCESSUS, rien de moins. Le verrou
    /// est un verrou de processus (`fcntl`, voir `verrouiller_fichier`) : un
    /// second descripteur ouvert ICI l'obtiendrait (même processus) et, pire,
    /// sa fermeture rendrait celui de la part vivante — la simulation d'avant
    /// (un descripteur indépendant, fidèle pour `flock`) dirait désormais le
    /// contraire de la réalité. La sonde engendre donc le binaire de test
    /// lui-même, qui tente la pose depuis son propre processus et répond par
    /// son code de sortie.
    fn un_autre_detenteur_peut_il_verrouiller(verrou: &Path) -> bool {
        let exe = std::env::current_exe().expect("binaire de test");
        std::process::Command::new(exe)
            .args([
                "--exact",
                "--test-threads=1",
                "file::tests::sonde_verrou_enfant_exterieur",
            ])
            .env(SONDE_VERROU_ENV, verrou)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("engendrer la sonde")
            .success()
    }

    /// Côté ENFANT de la sonde : tente le verrou exclusif sur le fichier que
    /// désigne `OBRAIN_SONDE_VERROU_EXTERIEUR`, et échoue (code de sortie
    /// non nul) s'il est refusé. Sans la variable — exécution ordinaire de la
    /// suite — ne fait rien et passe.
    #[test]
    fn sonde_verrou_enfant_exterieur() {
        let Some(verrou) = std::env::var_os(SONDE_VERROU_ENV) else {
            return;
        };
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&verrou)
            .expect("ouvrir le fichier de verrou");
        assert!(
            verrouiller_fichier(&f, true).is_ok(),
            "verrou tenu par un autre processus"
        );
    }

    const SONDE_FORMAT_COURANT_ENV: &str = "OBRAIN_SONDE_OUVERTURE_FORMAT_COURANT";

    #[test]
    #[ignore = "lancé par le test qui possède le répertoire temporaire"]
    fn sonde_ouverture_format_courant_verrou_occupe() {
        let Some(chemin) = std::env::var_os(SONDE_FORMAT_COURANT_ENV) else {
            return;
        };
        assert!(matches!(
            SubstrateFile::open_existing_current_format(Path::new(&chemin)),
            Err(SubstrateError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock
        ));
    }

    #[test]
    fn ouverture_format_courant_cherche_le_verrou_avant_le_meta() {
        let td = tempdir().unwrap();
        let verrou_path = td.path().join(zone::DIR_LOCK);
        let verrou = acquerir_verrou_repertoire(td.path(), &verrou_path, true, true).unwrap();

        let sortie = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "file::tests::sonde_ouverture_format_courant_verrou_occupe",
                "--ignored",
            ])
            .env(SONDE_FORMAT_COURANT_ENV, td.path())
            .output()
            .unwrap();
        assert!(sortie.status.success(), "{sortie:?}");
        assert!(String::from_utf8_lossy(&sortie.stdout).contains("1 passed"));

        drop(verrou);
        assert!(matches!(
            SubstrateFile::open_existing_current_format(td.path()),
            Err(SubstrateError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound
        ));
        assert_eq!(std::fs::read_dir(td.path()).unwrap().count(), 1);
    }

    #[test]
    fn ouverture_format_courant_refuse_une_autre_version_sans_mutation() {
        let td = tempdir().unwrap();
        for version in [SUBSTRATE_FORMAT_VERSION - 1, SUBSTRATE_FORMAT_VERSION + 1] {
            let chemin = td.path().join(format!("v{version}"));
            let mut sf = SubstrateFile::create(&chemin).unwrap();
            let mut header = sf.meta_header();
            header.format_version = version;
            sf.write_meta_header(&header).unwrap();
            sf.fsync_meta().unwrap();
            drop(sf);
            let lire_fichiers = || {
                std::fs::read_dir(&chemin)
                    .unwrap()
                    .map(|entree| {
                        let entree = entree.unwrap();
                        let contenu = std::fs::read(entree.path()).unwrap();
                        (entree.file_name(), contenu)
                    })
                    .collect::<std::collections::BTreeMap<_, _>>()
            };
            let avant = lire_fichiers();
            assert!(matches!(
                SubstrateFile::open_existing_current_format(&chemin),
                Err(SubstrateError::UnsupportedVersion(v, SUBSTRATE_FORMAT_VERSION)) if v == version
            ));
            assert_eq!(lire_fichiers(), avant);
        }
    }

    #[test]
    fn ouverture_format_courant_tient_le_verrou_jusqua_la_fermeture() {
        let td = tempdir().unwrap();
        let chemin = td.path().join("kb");
        drop(SubstrateFile::create(&chemin).unwrap());
        let sf = SubstrateFile::open_existing_current_format(&chemin).unwrap();
        let verrou_path = chemin.join(zone::DIR_LOCK);
        assert_eq!(sf.meta_header().format_version, SUBSTRATE_FORMAT_VERSION);
        assert!(!un_autre_detenteur_peut_il_verrouiller(&verrou_path));
        drop(sf);
        assert!(un_autre_detenteur_peut_il_verrouiller(&verrou_path));
    }

    /// LE CAS QUI A CASSÉ LA PRODUCTION. Le pool d'`obrain-tmn` ouvre une même
    /// base deux fois en concurrence — délibérément, hors du verrou de sa
    /// table — puis jette le perdant. Un `flock` nu refusait la seconde
    /// ouverture et faisait tomber le test de non-régression de la famine du
    /// 2026-07-23. Les deux ouvertures doivent réussir.
    #[test]
    fn deux_ouvertures_du_meme_repertoire_dans_ce_processus_reussissent() {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("kb");
        let a = SubstrateFile::create(&chemin).expect("premiere ouverture");
        let b = SubstrateFile::open(&chemin).expect(
            "la SECONDE ouverture dans le meme processus doit reussir — \
             c'est la course benigne du pool (obrain_db_pool.rs:714)",
        );
        // Les deux sont utilisables, et voient la même en-tête.
        assert!(a.meta_header().is_valid_magic());
        assert!(b.meta_header().is_valid_magic());
    }

    /// L'autre moitié de l'invariant : un verrou qui ne bloque plus personne
    /// serait aussi faux que celui qui bloquait tout le monde. C'est lui qui
    /// justifie le `allow(unsafe_code)` du module.
    #[test]
    fn un_detenteur_exterieur_est_refuse_pendant_qu_une_part_vit() {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("kb");
        let verrou = chemin.join(zone::DIR_LOCK);
        let sf = SubstrateFile::create(&chemin).unwrap();
        assert!(
            !un_autre_detenteur_peut_il_verrouiller(&verrou),
            "un detenteur EXTERIEUR ne doit pas pouvoir verrouiller pendant qu'une part vit"
        );
        drop(sf);
    }

    /// Le verrou ne doit être rendu qu'à la disparition de la DERNIÈRE part.
    /// Fermer la première ouverture pendant que la seconde vit encore
    /// libérerait le répertoire alors qu'il est toujours mmappé — soit
    /// exactement la corruption que l'invariant existe pour empêcher.
    #[test]
    fn le_verrou_survit_a_la_fermeture_d_une_part_et_tombe_avec_la_derniere() {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("kb");
        let verrou = chemin.join(zone::DIR_LOCK);

        let a = SubstrateFile::create(&chemin).unwrap();
        let b = SubstrateFile::open(&chemin).unwrap();

        drop(a);
        assert!(
            !un_autre_detenteur_peut_il_verrouiller(&verrou),
            "le verrou ne doit PAS etre rendu tant qu'une part vit encore"
        );

        drop(b);
        assert!(
            un_autre_detenteur_peut_il_verrouiller(&verrou),
            "le verrou doit etre rendu quand la DERNIERE part disparait"
        );
    }

    /// NON-RÉGRESSION (2026-10-12, perte de messages multi-writer).
    ///
    /// Le checkpoint réécrit `substrate.meta` par `tmp + rename` — ce qui
    /// REMPLACE son inode. Avant le correctif, le verrou d'écrivain était posé
    /// sur `substrate.meta` : après le rename, un second processus pouvait
    /// prendre un `flock` frais sur le nouvel inode, et deux écrivains
    /// coexistaient (WAL corrompu). Le verrou vit désormais sur
    /// `substrate.dirlock`, un inode STABLE que le checkpoint ne renomme pas.
    ///
    /// Ce test simule exactement la réécriture atomique du meta pendant qu'une
    /// part exclusive vit, puis vérifie qu'un détenteur extérieur est TOUJOURS
    /// refusé — le verrou a survécu au rename.
    #[test]
    fn le_verrou_survit_a_la_reecriture_atomique_du_meta() {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("kb");
        let verrou = chemin.join(zone::DIR_LOCK);
        let sf = SubstrateFile::create(&chemin).unwrap();

        // Simule `checkpoint::atomically_write_meta` : tmp + rename sur le meta.
        let meta = chemin.join(zone::META);
        let tmp = chemin.join(format!("{}.tmp", zone::META));
        let len = std::fs::metadata(&meta).unwrap().len();
        std::fs::write(&tmp, vec![0u8; len as usize]).unwrap();
        std::fs::rename(&tmp, &meta).unwrap();

        // Le verrou doit tenir sur substrate.dirlock, inode intact.
        assert!(
            !un_autre_detenteur_peut_il_verrouiller(&verrou),
            "le verrou d'ecrivain doit survivre au rename atomique du meta (checkpoint)"
        );
        drop(sf);
    }

    /// Le registre est indexé sur le chemin CANONISÉ : deux écritures
    /// différentes du même répertoire doivent tomber sur la même entrée.
    /// Sinon le registre croirait à deux répertoires distincts et le second
    /// `flock` échouerait sur le premier.
    #[test]
    fn deux_ecritures_du_meme_chemin_partagent_la_meme_part() {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("kb");
        let a = SubstrateFile::create(&chemin).unwrap();
        // Même répertoire, écrit avec un détour. Le répertoire traversé doit
        // EXISTER : `canonicalize` échoue si un composant manque, et le
        // registre retombe alors sur le chemin brut — deux clés distinctes
        // pour un même répertoire, donc un `flock` qui se refuse lui-même.
        // Cest une limite RÉELLE de limplémentation, pas du test : un chemin
        // non canonisable ne partage pas.
        std::fs::create_dir_all(td.path().join("autre")).unwrap();
        let detour = td.path().join("autre").join("..").join("kb");
        let b = SubstrateFile::open(&detour)
            .expect("un chemin equivalent doit partager la part, pas se refuser lui-meme");
        assert!(a.meta_header().is_valid_magic());
        assert!(b.meta_header().is_valid_magic());
    }

    // ═══════════════════════════════════════════════════════════════════
    //  FILET MMAP — invariants de ZoneFile AVANT la résolution mmap
    //  (huge pages conditionnelles, advise_dontneed, remap).
    //
    //  Cible verrouillée : open_or_create / grow_to / advise_huge_pages /
    //  advise_dontneed / advise_willneed. Ce que ces tests protègent, dans
    //  l'ordre de criticité :
    //   1. write-through : ce qu'on écrit dans le mmap se relit à l'octet près
    //      après reouverture (open_or_create garde le contenu, mmap partagé) ;
    //   2. survie du contenu à la CROISSANCE (grow_to → set_len + remap) — c'est
    //      le WAL/store, aucune perte tolérée, y compris en franchissant le
    //      seuil huge (8 Mio) où MADV_HUGEPAGE entre en jeu ;
    //   3. DONTNEED est bénin sur un mapping fichier partagé (re-fault correct,
    //      zone toujours écrivable) — jamais appelé en prod aujourd'hui, mais
    //      candidat de la résolution mmap ;
    //   4. frontières de page (4 Ko, 2 Mio) et bornes (dernier octet, zone vide,
    //      zone exactement au seuil) tiennent au remap.
    // ═══════════════════════════════════════════════════════════════════

    /// Motif déterministe couvrant TOUT l'octet (0x00..=0xFF présents), avec un
    /// blob UTF-8 (unicode multi-octets), un NUL, des scalaires aux bornes, et
    /// 0xFF / 0x00 aux deux derniers octets. `sel` sale la région pour que deux
    /// zones écrites dans le même test diffèrent.
    fn motif(len: usize, sel: u8) -> Vec<u8> {
        let mut v = vec![0u8; len];
        for (i, b) in v.iter_mut().enumerate() {
            *b = ((i as u64)
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .wrapping_add((sel as u64).wrapping_mul(0x1000_0001))
                >> 11) as u8;
        }
        // Unicode multi-octets + NUL + scalaires aux bornes de plan.
        let blob = "abcé→世界\u{0}\u{7f}\u{80}\u{ffff}".as_bytes();
        let n = blob.len().min(len);
        v[..n].copy_from_slice(&blob[..n]);
        if len >= 1 {
            v[len - 1] = 0xFF;
        }
        if len >= 2 {
            v[len - 2] = 0x00;
        }
        v
    }

    fn zone_jetable(dir: &tempfile::TempDir, nom: &str) -> ZoneFile {
        ZoneFile::open_or_create(&dir.path().join(nom)).unwrap()
    }

    /// INVARIANT 1 — write-through : le motif écrit dans le mmap se relit à
    /// l'octet près après fermeture + réouverture. Verrouille `open_or_create`
    /// (`truncate(false)`, garde le contenu) et le mmap PARTAGÉ (les écritures
    /// atterrissent dans le fichier).
    #[test]
    fn mmap_roundtrip_survit_a_reouverture() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("z");
        let len = 4096usize;
        let attendu = motif(len, 0);
        {
            let mut zf = ZoneFile::open_or_create(&p).unwrap();
            assert!(zf.is_empty(), "résultat attendu vide");
            zf.grow_to(len as u64).unwrap();
            zf.as_slice_mut().copy_from_slice(&attendu);
            zf.msync().unwrap();
            zf.fsync().unwrap();
        }
        let zf2 = ZoneFile::open_or_create(&p).unwrap();
        assert_eq!(zf2.len(), len as u64);
        assert_eq!(
            zf2.as_slice(),
            &attendu[..],
            "le write-through doit persister a l'octet pres apres reouverture"
        );
    }

    /// INVARIANT 2 (CRITIQUE, WAL/store) — le contenu survit à `grow_to` /
    /// remap sans reouverture : les octets écrits avant chaque croissance
    /// restent intacts, la région neuve est zéro-remplie, et `remap_count`
    /// suit exactement le nombre de croissances effectives.
    #[test]
    fn mmap_contenu_survit_a_grow_et_remap() {
        let dir = tempdir().unwrap();
        let mut zf = zone_jetable(&dir, "z");
        let (a, b, c) = (4096usize, 65_536usize, 200_003usize);
        let p0 = motif(a, 0);
        zf.grow_to(a as u64).unwrap();
        zf.as_slice_mut().copy_from_slice(&p0);
        assert_eq!(zf.remap_count(), 1);

        zf.grow_to(b as u64).unwrap();
        assert_eq!(zf.remap_count(), 2);
        assert_eq!(
            &zf.as_slice()[..a],
            &p0[..],
            "les octets ecrits avant le grow doivent survivre au remap"
        );
        assert!(
            zf.as_slice()[a..b].iter().all(|&x| x == 0),
            "la region neuve doit etre zero-remplie"
        );
        let p1 = motif(b - a, 1);
        zf.as_slice_mut()[a..b].copy_from_slice(&p1);

        zf.grow_to(c as u64).unwrap();
        assert_eq!(zf.remap_count(), 3);
        assert_eq!(&zf.as_slice()[..a], &p0[..]);
        assert_eq!(&zf.as_slice()[a..b], &p1[..]);
        assert!(zf.as_slice()[b..c].iter().all(|&x| x == 0));
    }

    /// INVARIANT 2 bis — croissance À TRAVERS le seuil huge (8 Mio) : le grow
    /// qui fait franchir `HUGE_PAGE_MIN_BYTES` déclenche `advise_huge_pages`
    /// (MADV_HUGEPAGE sur Linux). Le contenu écrit AVANT doit survivre, et la
    /// zone doit rester lisible ET écrivable APRÈS l'advise.
    #[test]
    fn mmap_contenu_survit_a_grow_a_travers_le_seuil_huge() {
        let dir = tempdir().unwrap();
        let mut zf = zone_jetable(&dir, "z");
        let sous = (HUGE_PAGE_MIN_BYTES - 4096) as usize; // sous le seuil : pas d'advise
        let sur = (HUGE_PAGE_MIN_BYTES + 2 * 1024 * 1024) as usize; // au-dessus + une frontiere huge
        let p = motif(sous, 0);
        zf.grow_to(sous as u64).unwrap();
        zf.as_slice_mut().copy_from_slice(&p);

        zf.grow_to(sur as u64).unwrap(); // franchit le seuil -> advise_huge_pages s'applique
        assert_eq!(
            &zf.as_slice()[..sous],
            &p[..],
            "le contenu doit survivre au grow qui franchit le seuil huge (WAL/store)"
        );
        // La zone reste LISIBLE et ECRIVABLE apres MADV_HUGEPAGE.
        let q = motif(sur - sous, 1);
        zf.as_slice_mut()[sous..sur].copy_from_slice(&q);
        assert_eq!(&zf.as_slice()[sous..sur], &q[..]);
        assert_eq!(&zf.as_slice()[..sous], &p[..]);
    }

    /// BORNE — zone EXACTEMENT au seuil huge (`len == HUGE_PAGE_MIN_BYTES`) :
    /// l'advise s'applique (`len < seuil` est faux). La zone doit être
    /// entièrement lisible/écrivable, dernier octet compris, avant et après
    /// réécriture complète.
    #[test]
    fn mmap_zone_exactement_au_seuil_huge_reste_lisible_et_ecrivable() {
        let dir = tempdir().unwrap();
        let mut zf = zone_jetable(&dir, "z");
        let n = HUGE_PAGE_MIN_BYTES as usize;
        zf.grow_to(n as u64).unwrap();
        let p = motif(n, 0);
        zf.as_slice_mut().copy_from_slice(&p);
        assert_eq!(zf.as_slice(), &p[..]);
        let q = motif(n, 2);
        zf.as_slice_mut().copy_from_slice(&q);
        assert_eq!(zf.as_slice(), &q[..]);
        assert_eq!(
            zf.as_slice()[n - 1],
            q[n - 1],
            "dernier octet de la zone au seuil"
        );
    }

    /// INVARIANT 3 — `advise_dontneed` est BÉNIN sur un mapping fichier
    /// PARTAGÉ. On écrit P1, on le `msync` (dans le fichier), puis P2 SANS
    /// msync (pages sales), puis DONTNEED. Le re-fault doit rendre P2 (l'état
    /// courant), jamais un retour à P1 : un mapping privé (MAP_PRIVATE)
    /// reviendrait à P1 — c'est le piège que ce test verrouille. La zone reste
    /// écrivable après DONTNEED.
    #[test]
    fn mmap_dontneed_refault_sans_corruption_et_reste_ecrivable() {
        let dir = tempdir().unwrap();
        let mut zf = zone_jetable(&dir, "z");
        let n = HUGE_PAGE_MIN_BYTES as usize; // >= seuil : le cas le plus proche de la prod
        zf.grow_to(n as u64).unwrap();
        let p1 = motif(n, 0);
        zf.as_slice_mut().copy_from_slice(&p1);
        zf.msync().unwrap(); // P1 pousse dans le fichier
        let p2 = motif(n, 1);
        zf.as_slice_mut().copy_from_slice(&p2); // P2 : pages sales, PAS de msync
        // SAFETY: aucune reference &[u8] vivante sur cette zone pendant l'appel.
        unsafe {
            zf.advise_dontneed().unwrap();
        }
        assert_eq!(
            zf.as_slice(),
            &p2[..],
            "DONTNEED ne doit ni corrompre ni annuler les ecritures sales (mapping PARTAGE)"
        );
        let p3 = motif(n, 3);
        zf.as_slice_mut().copy_from_slice(&p3);
        assert_eq!(
            zf.as_slice(),
            &p3[..],
            "la zone doit rester ecrivable apres DONTNEED"
        );
    }

    /// BORNE — `advise_dontneed` sur une zone VIDE (map `None`) est un no-op
    /// silencieux, pas une panique.
    #[test]
    fn mmap_dontneed_sur_zone_vide_est_un_noop() {
        let dir = tempdir().unwrap();
        let zf = zone_jetable(&dir, "z");
        assert!(zf.is_empty(), "résultat attendu vide");
        // SAFETY: zone vide, aucune reference vivante.
        unsafe {
            zf.advise_dontneed().unwrap();
        }
    }

    /// INVARIANT — `advise_willneed` clampe `offset + len` à `self.len` : une
    /// plage qui déborde la zone (typique de `last_slot + 1` sur la dernière
    /// page partielle) ne doit ni paniquer ni échouer. Couvre aussi zone vide,
    /// offset au-delà de la fin, et `len == 0`.
    #[test]
    fn mmap_willneed_clampe_les_depassements_sans_paniquer() {
        let dir = tempdir().unwrap();
        let mut zf = zone_jetable(&dir, "z");
        zf.advise_willneed(0, 4096).unwrap(); // zone vide : no-op
        zf.grow_to(8192).unwrap();
        zf.advise_willneed(4096, 1 << 20).unwrap(); // deborde largement -> clampe
        zf.advise_willneed(8192, 4096).unwrap(); // offset == fin : no-op
        zf.advise_willneed(999_999, 10).unwrap(); // offset au-dela : no-op
        zf.advise_willneed(0, 0).unwrap(); // len 0 : no-op
    }

    /// FRONTIÈRES DE PAGE — sentinelles à cheval sur 4 Ko et 2 Mio (avant / sur
    /// / après la frontière), qui doivent survivre à l'octet près au remap.
    #[test]
    fn mmap_frontieres_de_page_4k_et_2m_survivent_au_remap() {
        let dir = tempdir().unwrap();
        let mut zf = zone_jetable(&dir, "z");
        let n = 2 * 1024 * 1024 + 8192usize; // franchit 4 Ko et 2 Mio
        zf.grow_to(n as u64).unwrap();
        let bornes = [4096usize, 2 * 1024 * 1024];
        for (k, &off) in bornes.iter().enumerate() {
            zf.as_slice_mut()[off - 1] = 0xA0 + k as u8;
            zf.as_slice_mut()[off] = 0xB0 + k as u8;
            zf.as_slice_mut()[off + 1] = 0xC0 + k as u8;
        }
        zf.grow_to((n + 4096) as u64).unwrap(); // remap
        for (k, &off) in bornes.iter().enumerate() {
            assert_eq!(
                zf.as_slice()[off - 1],
                0xA0 + k as u8,
                "octet avant la frontiere {off}"
            );
            assert_eq!(
                zf.as_slice()[off],
                0xB0 + k as u8,
                "octet a la frontiere {off}"
            );
            assert_eq!(
                zf.as_slice()[off + 1],
                0xC0 + k as u8,
                "octet apres la frontiere {off}"
            );
        }
    }

    /// BORNE — écriture au DERNIER octet avant remap : elle survit au grow, la
    /// région neuve est zéro-remplie, et le nouveau dernier octet est écrivable.
    #[test]
    fn mmap_ecriture_au_dernier_octet_avant_remap_survit() {
        let dir = tempdir().unwrap();
        let mut zf = zone_jetable(&dir, "z");
        let n = 4096usize;
        zf.grow_to(n as u64).unwrap();
        zf.as_slice_mut()[n - 1] = 0x5A;
        let m = 3 * n;
        zf.grow_to(m as u64).unwrap();
        assert_eq!(
            zf.as_slice()[n - 1],
            0x5A,
            "le dernier octet ecrit avant le remap doit survivre"
        );
        assert!(
            zf.as_slice()[n..m].iter().all(|&x| x == 0),
            "la region neuve est zero-remplie"
        );
        zf.as_slice_mut()[m - 1] = 0xA5;
        assert_eq!(
            zf.as_slice()[m - 1],
            0xA5,
            "le nouveau dernier octet est ecrivable"
        );
    }

    /// BORNE — `grow_to` vers la MÊME taille est un no-op : pas de remap, pas
    /// de perturbation du contenu.
    #[test]
    fn mmap_grow_egal_est_un_noop_et_ne_remap_pas() {
        let dir = tempdir().unwrap();
        let mut zf = zone_jetable(&dir, "z");
        zf.grow_to(4096).unwrap();
        let p = motif(4096, 0);
        zf.as_slice_mut().copy_from_slice(&p);
        assert_eq!(zf.remap_count(), 1);
        zf.grow_to(4096).unwrap(); // egal : no-op
        assert_eq!(
            zf.remap_count(),
            1,
            "un grow vers la meme taille ne doit pas remapper"
        );
        assert_eq!(
            zf.as_slice(),
            &p[..],
            "le no-op ne doit pas toucher au contenu"
        );
    }

    /// BORNE — un fichier VIDE n'est pas mappé et expose un slice vide dans les
    /// deux sens (lecture et écriture).
    #[test]
    fn mmap_fichier_vide_expose_un_slice_vide_et_pas_de_map() {
        let dir = tempdir().unwrap();
        let mut zf = zone_jetable(&dir, "z");
        assert_eq!(zf.len(), 0);
        assert!(zf.is_empty(), "résultat attendu vide");
        assert!(
            matches!(&zf.backing, ZoneBacking::Mmap { map: None, .. }),
            "un fichier vide ne doit pas etre mappe"
        );
        assert_eq!(zf.as_slice(), &[] as &[u8]);
        assert!(zf.as_slice_mut().is_empty(), "résultat attendu vide");
    }

    // ═══════════════════════════════════════════════════════════════════
    //  WS-B — huge pages CONDITIONNELLES (flag OBRAIN_TMN_HUGEPAGE)
    //
    //  `advise_huge_pages` ne pose `MADV_HUGEPAGE` que si, et seulement si,
    //  `should_advise_huge_pages(len, huge_pages_enabled())` est vrai : c'est
    //  sa SEULE porte. Tester ces deux fonctions verrouille donc, de bout en
    //  bout, « le flag pilote l'application de l'advise » — falsifiable sans
    //  avoir à observer le madvise dans /proc/self/smaps.
    // ═══════════════════════════════════════════════════════════════════

    /// Sérialise les tests qui modifient `OBRAIN_TMN_HUGEPAGE` : la variable
    /// d'environnement est PROCESS-WIDE et `set_var`/`remove_var` sont `unsafe`
    /// précisément parce qu'ils courent avec les lecteurs concurrents.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// FALSIFIABILITÉ — la décision d'advise est pilotée par le flag ET par le
    /// seuil de taille, RIEN d'autre. Flag ON + zone ≥ seuil ⇒ advise ; flag OFF
    /// ⇒ jamais d'advise, quelle que soit la taille ; sous le seuil ⇒ pas
    /// d'advise même flag ON. Casse le lien flag→advise et ce test tombe.
    #[test]
    fn should_advise_huge_pages_est_pilote_par_le_flag_et_le_seuil() {
        let seuil = HUGE_PAGE_MIN_BYTES;
        // Flag ON (défaut) + zone au seuil ou au-dessus ⇒ advise posé.
        assert!(
            should_advise_huge_pages(seuil, true),
            "ON + len == seuil ⇒ advise"
        );
        assert!(
            should_advise_huge_pages(seuil * 8, true),
            "ON + grande zone ⇒ advise"
        );
        // Flag OFF ⇒ AUCUN advise, même très au-dessus du seuil : c'est le levier WS-B.
        assert!(
            !should_advise_huge_pages(seuil * 8, false),
            "OFF ⇒ pas d'advise, quelle que soit la taille"
        );
        assert!(
            !should_advise_huge_pages(seuil, false),
            "OFF + len == seuil ⇒ pas d'advise"
        );
        // Le seuil de taille reste opposable même flag ON (invariant pré-existant).
        assert!(
            !should_advise_huge_pages(seuil - 1, true),
            "ON mais sous le seuil ⇒ pas d'advise"
        );
        assert!(
            !should_advise_huge_pages(0, true),
            "ON + zone vide ⇒ pas d'advise"
        );
    }

    /// FALSIFIABILITÉ — `huge_pages_enabled()` lit bien l'environnement : défaut
    /// ON quand absente (comportement INCHANGÉ), OFF sur `"0"` uniquement, et
    /// toute AUTRE valeur retombe sur ON (le côté sûr : pas de régression
    /// séquentielle silencieuse). Restaure l'état initial de la variable en
    /// sortie.
    #[test]
    fn huge_pages_enabled_defaut_on_off_sur_zero() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sauv = std::env::var("OBRAIN_TMN_HUGEPAGE").ok();

        // Absente ⇒ défaut ON : aucun déploiement ne change de comportement.
        unsafe { std::env::remove_var("OBRAIN_TMN_HUGEPAGE") };
        assert!(huge_pages_enabled(), "absente ⇒ défaut ON (inchangé)");

        // Seul "0" coupe les huge pages.
        unsafe { std::env::set_var("OBRAIN_TMN_HUGEPAGE", "0") };
        assert!(!huge_pages_enabled(), "\"0\" ⇒ OFF");

        // Toute autre valeur ⇒ ON (fallback sûr).
        for on in ["1", "true", "on", "yes", "banane", ""] {
            unsafe { std::env::set_var("OBRAIN_TMN_HUGEPAGE", on) };
            assert!(huge_pages_enabled(), "{on:?} ⇒ ON (fallback sûr)");
        }

        // Restaure l'état initial exact.
        match sauv {
            Some(v) => unsafe { std::env::set_var("OBRAIN_TMN_HUGEPAGE", v) },
            None => unsafe { std::env::remove_var("OBRAIN_TMN_HUGEPAGE") },
        }
    }

    /// FALSIFIABILITÉ (bout en bout) — le flag ABSENT pose l'advise, le flag
    /// `"0"` le SAUTE, aux DEUX sites (`open_or_create` et `grow_to`). On passe
    /// par `advise_huge_pages` lui-même (via `huge_pages_enabled()`), donc c'est
    /// la porte réelle qui est testée, pas seulement la décision pure.
    #[test]
    fn flag_pilote_l_advise_aux_deux_sites() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sauv = std::env::var("OBRAIN_TMN_HUGEPAGE").ok();
        let seuil = HUGE_PAGE_MIN_BYTES;

        // Défaut (absente) ⇒ ON : advise posé aux deux sites.
        unsafe { std::env::remove_var("OBRAIN_TMN_HUGEPAGE") };
        assert!(
            should_advise_huge_pages(seuil, huge_pages_enabled()),
            "absente + open_or_create sur zone ≥ seuil ⇒ advise posé"
        );

        // "0" ⇒ OFF : advise sauté aux deux sites, même sur grande zone.
        unsafe { std::env::set_var("OBRAIN_TMN_HUGEPAGE", "0") };
        assert!(
            !should_advise_huge_pages(seuil, huge_pages_enabled()),
            "\"0\" + open_or_create ⇒ advise SAUTÉ"
        );
        assert!(
            !should_advise_huge_pages(seuil * 8, huge_pages_enabled()),
            "\"0\" + grow_to/remap ⇒ advise SAUTÉ quelle que soit la taille"
        );

        match sauv {
            Some(v) => unsafe { std::env::set_var("OBRAIN_TMN_HUGEPAGE", v) },
            None => unsafe { std::env::remove_var("OBRAIN_TMN_HUGEPAGE") },
        }
    }

    /// GARDE — le flag ON (défaut) laisse une zone ≥ seuil pleinement lisible et
    /// écrivable à travers grow/remap : c'est la non-régression du chemin de
    /// PROD (défaut inchangé), pendant t. Le contenu écrit avant l'advise doit
    /// survivre au remap qui (re)pose MADV_HUGEPAGE.
    #[test]
    fn flag_on_zone_advisee_reste_lisible_et_ecrivable() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sauv = std::env::var("OBRAIN_TMN_HUGEPAGE").ok();
        unsafe { std::env::set_var("OBRAIN_TMN_HUGEPAGE", "1") };

        let dir = tempdir().unwrap();
        let mut zf = zone_jetable(&dir, "z");
        let n = (HUGE_PAGE_MIN_BYTES + 2 * 1024 * 1024) as usize; // ≥ seuil : advise posé
        zf.grow_to(n as u64).unwrap(); // advise_huge_pages appliqué (flag ON)
        let p = motif(n, 0);
        zf.as_slice_mut().copy_from_slice(&p);
        assert_eq!(zf.as_slice(), &p[..], "zone advisée lisible à l'octet près");
        let q = motif(n, 3);
        zf.as_slice_mut().copy_from_slice(&q);
        assert_eq!(zf.as_slice(), &q[..], "zone advisée toujours écrivable");

        match sauv {
            Some(v) => unsafe { std::env::set_var("OBRAIN_TMN_HUGEPAGE", v) },
            None => unsafe { std::env::remove_var("OBRAIN_TMN_HUGEPAGE") },
        }
    }

    /// GARDE — le flag OFF (le nouveau chemin, à mesurer au banc) n'introduit
    /// AUCUNE régression fonctionnelle : la même zone ≥ seuil, non advisée,
    /// reste lisible et écrivable à travers grow/remap. Seule la backing en
    /// pages change (4 Ko au lieu de 2 Mo) ; le contenu est intact.
    #[test]
    fn flag_off_zone_non_advisee_reste_lisible_et_ecrivable() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sauv = std::env::var("OBRAIN_TMN_HUGEPAGE").ok();
        unsafe { std::env::set_var("OBRAIN_TMN_HUGEPAGE", "0") };

        let dir = tempdir().unwrap();
        let mut zf = zone_jetable(&dir, "z");
        let n = (HUGE_PAGE_MIN_BYTES + 2 * 1024 * 1024) as usize; // ≥ seuil mais flag "0" ⇒ pas d'advise
        zf.grow_to(n as u64).unwrap();
        let p = motif(n, 0);
        zf.as_slice_mut().copy_from_slice(&p);
        assert_eq!(
            zf.as_slice(),
            &p[..],
            "zone non advisée lisible à l'octet près"
        );
        let q = motif(n, 4);
        zf.as_slice_mut().copy_from_slice(&q);
        assert_eq!(zf.as_slice(), &q[..], "zone non advisée toujours écrivable");

        match sauv {
            Some(v) => unsafe { std::env::set_var("OBRAIN_TMN_HUGEPAGE", v) },
            None => unsafe { std::env::remove_var("OBRAIN_TMN_HUGEPAGE") },
        }
    }
}

// ---------------------------------------------------------------------------
// Tests — mode MÉMOIRE (le substrat sans système de fichiers)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests_memoire {
    use super::*;

    /// LE test qui justifie le registre : deux poignées ouvertes sur la même
    /// zone doivent voir les MÊMES octets, comme deux mmaps du même fichier
    /// voient le même cache de pages. Sans le registre de `RamDir`, chacune
    /// posséderait son tampon et la seconde lirait des zéros — une corruption
    /// silencieuse, pas une erreur.
    #[test]
    fn deux_poignees_de_la_meme_zone_partagent_les_octets() {
        let sub = SubstrateFile::open_memory().expect("substrat en mémoire");

        let mut ecrivain = sub.open_named_zone("substrate.partagee").unwrap();
        ecrivain.grow_to(16).unwrap();
        ecrivain.as_slice_mut()[..5].copy_from_slice(b"alix!");

        let lecteur = sub.open_named_zone("substrate.partagee").unwrap();
        assert_eq!(lecteur.len(), 16);
        assert_eq!(&lecteur.as_slice()[..5], b"alix!");

        // Et dans l'autre sens : la seconde poignée écrit, la première voit.
        let sub2 = sub.open_named_zone("substrate.partagee").unwrap();
        drop(ecrivain);
        let mut second_ecrivain = sub2;
        second_ecrivain.as_slice_mut()[5..10].copy_from_slice(b"gus!!");
        let relu = sub.open_named_zone("substrate.partagee").unwrap();
        assert_eq!(&relu.as_slice()[..10], b"alix!gus!!");
    }

    /// La croissance en mémoire se comporte comme un remap : la zone grandit,
    /// le contenu déjà écrit est conservé, et les octets neufs sont à zéro.
    #[test]
    fn croissance_conserve_le_contenu_et_zero_remplit() {
        let sub = SubstrateFile::open_memory().unwrap();
        let mut zone = sub.open_named_zone("substrate.croissance").unwrap();
        zone.grow_to(8).unwrap();
        zone.as_slice_mut()[..3].copy_from_slice(b"abc");
        assert_eq!(zone.remap_count(), 1);

        zone.grow_to(64).unwrap();
        assert_eq!(zone.remap_count(), 2);
        assert_eq!(zone.len(), 64);
        assert_eq!(&zone.as_slice()[..3], b"abc");
        assert!(
            zone.as_slice()[3..].iter().all(|o| *o == 0),
            "les octets neufs doivent être à zéro"
        );
        assert!(zone.shrink_to(16).is_ok());
        assert_eq!(zone.len(), 16);
        assert_eq!(&zone.as_slice()[..3], b"abc");
    }

    /// L'en-tête meta doit faire l'aller-retour SANS alignement garanti (un
    /// `Vec<u8>` ne promet rien) : on écrit un en-tête non vierge et on le relit.
    #[test]
    fn en_tete_meta_aller_retour() {
        let mut sub = SubstrateFile::open_memory().unwrap();
        let vierge = sub.meta_header();
        assert!(
            vierge.is_valid_magic(),
            "la méta vierge doit porter le magic"
        );

        let mut modifie = vierge;
        let avant = modifie.last_checkpoint;
        modifie.last_checkpoint = avant.wrapping_add(42);
        sub.write_meta_header(&modifie).unwrap();

        let relu = sub.meta_header();
        assert_eq!(relu.last_checkpoint, avant.wrapping_add(42));
        assert_eq!(relu.format_version, vierge.format_version);
        // Fsync d'une zone en mémoire : rien à pousser, mais pas d'erreur.
        sub.fsync_meta().unwrap();
    }

    /// Les zones pré-créées par `create()` existent aussi en mémoire, vides —
    /// sans quoi chaque ouverture aurait à traiter le cas « absente ».
    #[test]
    fn zones_de_base_presentes_et_vides() {
        let sub = SubstrateFile::open_memory().unwrap();
        for nom in zone::ALL_MMAPPED {
            let z = sub.open_named_zone(nom).expect("zone pré-créée");
            if *nom == zone::NODES {
                continue; // seule zone non vide : elle porte la sentinelle v3
            }
            assert!(z.is_empty(), "{nom} doit être vide à la création");
        }
        // Sauf la zone nodes, qui porte sa sentinelle de stride.
        let n = sub.open_zone(Zone::Nodes).unwrap();
        assert!(!n.is_empty(), "la zone nodes porte la sentinelle v3");
    }

    /// Ouvrir en lecture seule une zone absente doit ÉCHOUER (NotFound), comme
    /// en mode fichier — la promesse « lecture seule » n'autorise pas à créer.
    #[test]
    fn lecture_seule_sur_zone_absente_echoue() {
        let sub = SubstrateFile::open_memory().unwrap();
        let err = sub.open_named_zone_read_only("substrate.jamais.creee");
        assert!(
            err.is_err(),
            "une zone absente ne doit pas être créée en RO"
        );
    }

    /// LE MODE MÉMOIRE NE SAIT PAS ENCORE CHECKPOINTER — ce test fige la raison.
    ///
    /// (2026-09-17, MESURÉ) `SubstrateStore::checkpoint()` rend `Err(NotFound)` :
    /// son `flush()` initial persiste dictionnaire, propriétés et arêtes externes
    /// dans un répertoire qui n'existe pas.
    ///
    /// Les SAUTER ne suffit pas — essai fait, puis REVERTÉ : le flush aboutit
    /// alors, ce qui laisse la surveillance du WAL déclencher un VRAI checkpoint,
    /// et la ré-ancrage des index qui le suit nomme ses fichiers temporaires avec
    /// `std::process::id()` (`props_index.rs:1009`, `props_eq_index.rs:668`,
    /// `props_ord_index.rs:406`) — qui PANIQUE sur wasm32, « no pids on this
    /// platform ». Mesuré : la suite wasm est passée de 22/22 à 1/22 lors de cet
    /// essai.
    ///
    /// Pour le rendre possible : (1) des `fusionner_index_*` sans `process::id`
    /// (un compteur atomique suffit), (2) PUIS sauter les trois persistances de
    /// `flush()` en mode mémoire.
    #[test]
    fn le_mode_memoire_ne_sait_pas_encore_checkpointer() {
        let store = crate::store::SubstrateStore::open_memory().expect("store en mémoire");
        assert!(
            store.checkpoint().is_err(),
            "si le checkpoint en mémoire se met à aboutir, c'est une BONNE nouvelle : \
             mettre à jour ce test ET la documentation, pas l'inverse"
        );
        assert!(
            !std::path::Path::new(MEMORY_DIR).exists(),
            "le mode mémoire ne doit créer AUCUN répertoire, même en échouant"
        );
    }

    /// Le store complet doit pouvoir naître en mémoire — c'est la vraie
    /// exigence : `Config::in_memory()` doit donner une base utilisable.
    #[test]
    fn store_complet_en_memoire() {
        use obrain_core::graph::GraphStore as _;

        let store = crate::store::SubstrateStore::open_memory().expect("store en mémoire");
        // Le store doit être LISIBLE sans système de fichiers, pas seulement
        // constructible : une base neuve n'a aucun nœud, et la lecture d'un
        // identifiant absent rend `None` au lieu d'échouer.
        assert!(store.get_node(obrain_common::types::NodeId(1)).is_none());
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  ZONES PRIVÉES (ouverture en lecture seule) — rafraîchissement, croissance,
//  plafond. Chaque test exige que le FICHIER ne bouge pas d'un octet.
// ═══════════════════════════════════════════════════════════════════════════
#[cfg(test)]
mod tests_zone_privee {
    use super::*;

    fn fichier_de(dir: &tempfile::TempDir, octets: &[u8]) -> PathBuf {
        let p = dir.path().join("zone");
        std::fs::write(&p, octets).unwrap();
        p
    }

    /// Une zone privée qui grandit (rejeu d'un WAL au-delà du fichier) le fait EN
    /// MÉMOIRE : le fichier garde sa taille et son contenu, les octets d'origine
    /// sont conservés et le complément est zéro-rempli.
    #[test]
    fn grandir_une_zone_privee_ne_touche_pas_au_fichier() {
        let td = tempfile::tempdir().unwrap();
        let origine = vec![7u8; 8192];
        let chemin = fichier_de(&td, &origine);
        let mut zf =
            ZoneFile::open_privee(std::sync::Arc::new(ZonePrivee::ouvrir(&chemin).unwrap()));
        assert_eq!(zf.len(), 8192);

        zf.grow_to(20_000).unwrap();
        assert_eq!(zf.len(), 20_000);
        assert_eq!(
            &zf.as_slice()[..8192],
            &origine[..],
            "octets d'origine conservés"
        );
        assert!(
            zf.as_slice()[8192..].iter().all(|&b| b == 0),
            "complément zéro-rempli"
        );
        zf.as_slice_mut()[10_000] = 9;
        zf.ecrire_a(15_000, &[5, 5]).unwrap();
        zf.msync().unwrap();
        zf.fsync().unwrap();

        assert_eq!(
            std::fs::read(&chemin).unwrap(),
            origine,
            "le fichier a changé"
        );
    }

    /// Croissance dans la réserve : aucune recopie, la même projection sert.
    #[test]
    fn grandir_dans_la_reserve_garde_les_octets_ecrits() {
        let td = tempfile::tempdir().unwrap();
        let chemin = fichier_de(&td, &[1u8; 4096]);
        let mut zf =
            ZoneFile::open_privee(std::sync::Arc::new(ZonePrivee::ouvrir(&chemin).unwrap()));
        zf.grow_to(8192).unwrap();
        zf.as_slice_mut()[6000] = 42;
        zf.grow_to(12_288).unwrap();
        assert_eq!(
            zf.as_slice()[6000],
            42,
            "un octet écrit avant la 2ᵉ croissance a disparu"
        );
        assert_eq!(zf.len(), 12_288);
    }

    /// Une zone dont le fichier n'existe pas vit en mémoire : rien n'est créé.
    #[test]
    fn une_zone_sans_fichier_vit_en_memoire_et_ne_cree_rien() {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("absente");
        let mut zf =
            ZoneFile::open_privee(std::sync::Arc::new(ZonePrivee::ouvrir(&chemin).unwrap()));
        assert!(zf.is_empty());
        zf.grow_to(4096).unwrap();
        zf.as_slice_mut()[0] = 1;
        assert!(!chemin.exists(), "la lecture seule a créé le fichier");
    }

    /// `rafraichir` : un écrivain agrandit le fichier, le lecteur reprojette la
    /// nouvelle taille — en privé, sans écrire. Une zone sortie de son fichier
    /// (devenue mémoire) n'est plus reprojetée.
    #[test]
    fn rafraichir_reprojette_un_fichier_agrandi_sans_l_ecrire() {
        let td = tempfile::tempdir().unwrap();
        let chemin = fichier_de(&td, &[3u8; 4096]);
        let mut zf =
            ZoneFile::open_privee(std::sync::Arc::new(ZonePrivee::ouvrir(&chemin).unwrap()));
        assert!(!zf.rafraichir().unwrap(), "rien n'a grandi");

        // Un écrivain agrandit le fichier.
        let mut agrandi = vec![3u8; 4096];
        agrandi.extend(vec![8u8; 4096]);
        std::fs::write(&chemin, &agrandi).unwrap();
        assert!(
            zf.rafraichir().unwrap(),
            "la croissance du fichier n'est pas vue"
        );
        assert_eq!(zf.len(), 8192);
        assert_eq!(&zf.as_slice()[4096..], &agrandi[4096..]);
        assert_eq!(
            std::fs::read(&chemin).unwrap(),
            agrandi,
            "le lecteur a écrit le fichier"
        );

        // Zone sortie de son fichier : plus de reprojection.
        zf.grow_to(20_000).unwrap();
        std::fs::write(&chemin, vec![0u8; 100_000]).unwrap();
        assert!(!zf.rafraichir().unwrap());
        assert_eq!(zf.len(), 20_000);
    }

    /// (#157) Une zone que le lecteur n'a pas écrite suit les écritures EN
    /// PLACE d'un écrivain (même taille, donc sans reprojection) — y compris
    /// sous macOS, où une projection privée est un instantané. Sa première
    /// écriture reste privée.
    #[test]
    #[cfg(unix)]
    fn zone_privee_suit_l_ecrivain_tant_qu_elle_n_est_pas_ecrite() {
        use std::os::unix::fs::FileExt;
        let td = tempfile::tempdir().unwrap();
        let chemin = fichier_de(&td, &[3u8; 8192]);
        let mut zf =
            ZoneFile::open_privee(std::sync::Arc::new(ZonePrivee::ouvrir(&chemin).unwrap()));
        assert_eq!(zf.as_slice()[4096], 3, "page lue avant l'écriture");

        let ecrivain = OpenOptions::new().write(true).open(&chemin).unwrap();
        ecrivain.write_all_at(&[9u8; 16], 4096).unwrap();
        assert_eq!(
            &zf.as_slice()[4096..4112],
            &[9u8; 16],
            "le lecteur ne voit pas une écriture en place de l'écrivain"
        );

        zf.as_slice_mut()[0] = 7;
        assert_eq!(zf.as_slice()[0], 7);
        assert_eq!(
            zf.as_slice()[4096],
            9,
            "la projection privée a perdu l'écrivain"
        );
        assert_eq!(
            std::fs::read(&chemin).unwrap()[0],
            3,
            "le lecteur a écrit le fichier"
        );
    }

    /// Plafond : une zone adossée à un fichier plus gros que le plafond ne se
    /// recopie pas en mémoire pour grandir — refus NOMMÉ, qui dit quoi lancer.
    #[test]
    fn au_dela_du_plafond_la_croissance_est_refusee_par_une_erreur_nommee() {
        let td = tempfile::tempdir().unwrap();
        let chemin = fichier_de(&td, &[1u8; 16_384]);
        let zp = ZonePrivee::ouvrir(&chemin).unwrap();
        // SAFETY: test mono-fil, aucune vue vivante.
        let r = unsafe { zp.grandir_avec_plafond(32_768, 8192) };
        match r {
            Err(SubstrateError::LectureSeuleRefusee { raison }) => {
                assert!(
                    raison.contains("consolider"),
                    "le refus doit dire quoi faire : {raison}"
                );
            }
            autre => panic!("refus nommé attendu, obtenu {autre:?}"),
        }
        assert_eq!(zp.len(), 16_384, "la zone a changé malgré le refus");
        // Sous le plafond, la même croissance passe.
        // SAFETY: idem.
        unsafe { zp.grandir_avec_plafond(32_768, 1 << 20) }.unwrap();
        assert_eq!(zp.len(), 32_768);
        assert_eq!(std::fs::read(&chemin).unwrap(), vec![1u8; 16_384]);
    }

    /// Une zone plus grande que la mémoire se lit, et s'écrit en privé, page par page.
    #[cfg(target_os = "linux")]
    #[test]
    fn une_zone_privee_peut_depasser_la_memoire() {
        const TAILLE: u64 = 1 << 40;
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("zone");
        let fichier = std::fs::File::create(&chemin).unwrap();
        // Creux : un téraoctet de trou n'occupe rien.
        if fichier.set_len(TAILLE).is_err() {
            eprintln!("système de fichiers sans fichier d'un téraoctet : test non joué");
            return;
        }
        let mut z =
            ZoneFile::open_privee(std::sync::Arc::new(ZonePrivee::ouvrir(&chemin).unwrap()));
        let place = TAILLE as usize - 5000;
        z.as_slice_mut()[place] = 7;
        assert_eq!(z.as_slice()[place], 7);
        drop(z);
        let relue = ZonePrivee::ouvrir(&chemin).unwrap();
        // SAFETY: aucune vue mutable de cette zone.
        assert_eq!(
            unsafe { relue.as_slice() }[place],
            0,
            "le fichier n'a pas bougé"
        );
    }

    /// `shrink_to` est refusé nommément : rétrécir, c'est `set_len`.
    #[test]
    fn retrecir_une_zone_privee_est_refuse_par_lecture_seule() {
        let td = tempfile::tempdir().unwrap();
        let chemin = fichier_de(&td, &[1u8; 8192]);
        let mut zf =
            ZoneFile::open_privee(std::sync::Arc::new(ZonePrivee::ouvrir(&chemin).unwrap()));
        assert!(matches!(
            zf.shrink_to(4096),
            Err(SubstrateError::LectureSeule { .. })
        ));
        assert_eq!(std::fs::read(&chemin).unwrap().len(), 8192);
    }
}

/// Verrou de rejeu (`verrou_rejeu_bloquant`, #322) : le chemin d'erreur que le
/// reste de la suite n'exerce pas.
#[cfg(test)]
mod tests_verrou_rejeu {
    // Le module ne contient qu'un test Linux : sans ce `cfg`, l'import devient
    // inutilisé sur macOS et `clippy -D warnings` échoue — donc un développeur
    // macOS ne peut pas vérifier localement ce que la CI vérifie sur Linux.
    #[cfg(target_os = "linux")]
    use super::*;

    /// Un `flock` refusé par le noyau remonte l'erreur du système, telle quelle :
    /// ni avalée, ni changée en succès. Sous Linux, un descripteur ouvert en
    /// `O_PATH` refuse `flock` (`EBADF`) : c'est un vrai refus, pas une doublure.
    #[cfg(target_os = "linux")]
    #[test]
    fn un_flock_refuse_remonte_l_erreur_du_systeme() {
        use std::os::fd::FromRawFd;
        use std::os::unix::ffi::OsStrExt;

        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("cible");
        std::fs::write(&chemin, b"x").unwrap();
        let c = std::ffi::CString::new(chemin.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c` est une chaîne C valide qui vit pendant l'appel.
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        assert!(
            fd >= 0,
            "open(O_PATH) : {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: `fd` vient d'être ouvert et n'appartient à personne d'autre ;
        // `File` le ferme au `drop`.
        let fichier = unsafe { File::from_raw_fd(fd) };

        let e = verrouiller_bloquant_exclusif(&fichier).expect_err("flock sur O_PATH doit échouer");
        assert_eq!(
            e.raw_os_error(),
            Some(libc::EBADF),
            "erreur inattendue : {e}"
        );
    }
}

/// Témoins de la coordination des slots en vol côté `file.rs` : `create` atomique et
/// registre des parts. Chaque interleaving est posé à un POINT D'ARRÊT nommé
/// (`armer_point`), jamais laissé à une course au hasard. Les noms portent
/// `creation_preparee` pour que le filtre du premier lot les sélectionne.
#[cfg(test)]
mod creation_preparee_coordination {
    use super::{armer_point, zone};
    use crate::error::SubstrateError;
    use crate::store::{IntegriteTentative, ModePublication, SubstrateStore};
    use obrain_common::types::Value;
    use std::cell::RefCell;
    use std::path::Path;
    use std::rc::Rc;
    use std::sync::mpsc;
    use std::time::Duration;

    /// Instantané comparé autour d'un point d'arrêt : `(octets META, octets NODES)`.
    type Instantane = (Vec<u8>, Vec<u8>);

    fn ecritures() -> Vec<(&'static str, Value)> {
        vec![("i", Value::Int64(42))]
    }

    fn octets(base: &Path, nom: &str) -> Vec<u8> {
        std::fs::read(base.join(nom)).expect("lecture d'une zone")
    }

    fn est_wouldblock(e: &SubstrateError) -> bool {
        matches!(e, SubstrateError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock)
    }

    /// Inventaire exact d'un répertoire : noms et tailles, trié. « Inchangé » veut dire
    /// qu'aucun fichier n'a été créé, supprimé ou tronqué.
    fn inventaire(base: &Path) -> Vec<(String, u64)> {
        let mut v: Vec<(String, u64)> = std::fs::read_dir(base)
            .expect("read_dir")
            .map(|e| {
                let e = e.expect("entrée");
                (
                    e.file_name().to_string_lossy().into_owned(),
                    e.metadata().expect("metadata").len(),
                )
            })
            .collect();
        v.sort();
        v
    }

    fn est_already_exists(e: &SubstrateError) -> bool {
        matches!(e, SubstrateError::Io(io) if io.kind() == std::io::ErrorKind::AlreadyExists)
    }

    /// `create` et `create_with_mode` sur une base EXISTANTE, avec un lecteur seul vivant
    /// (part PARTAGÉE) : l'ancien contrat est `AlreadyExists`, pas `WouldBlock`, et
    /// aucun octet ne bouge.
    #[test]
    fn creation_preparee_create_sur_base_existante_avec_lecteur_ro_rend_already_exists() {
        let td = tempfile::tempdir().unwrap();
        let base = td.path().join("base");
        let s = SubstrateStore::create(&base).unwrap();
        s.close().unwrap();
        drop(s);
        let _ro = SubstrateStore::open_read_only(&base).expect("lecteur seul");
        let (avant, meta) = (inventaire(&base), octets(&base, zone::META));

        let e = SubstrateStore::create(&base)
            .err()
            .expect("create sur une base existante doit être refusé");
        assert!(est_already_exists(&e), "create : {e:?}");
        let e = SubstrateStore::create_with_mode(&base, crate::wal_io::SyncMode::EveryCommit)
            .err()
            .expect("create_with_mode sur une base existante doit être refusé");
        assert!(est_already_exists(&e), "create_with_mode : {e:?}");

        assert_eq!(
            inventaire(&base),
            avant,
            "un refus a créé ou tronqué un fichier"
        );
        assert_eq!(octets(&base, zone::META), meta, "un refus a réécrit META");
    }

    /// Base HÉRITÉE : META présent, pas de `substrate.dirlock`. Le refus doit précéder
    /// toute prise de part, sinon `create` fabriquerait un sidecar avant de refuser.
    #[test]
    fn creation_preparee_create_sur_base_legacy_sans_dirlock_ne_cree_aucun_sidecar() {
        let td = tempfile::tempdir().unwrap();
        let base = td.path().join("base");
        let s = SubstrateStore::create(&base).unwrap();
        s.close().unwrap();
        drop(s);
        std::fs::remove_file(base.join(zone::DIR_LOCK)).expect("retirer le verrou dédié");
        let (avant, meta) = (inventaire(&base), octets(&base, zone::META));
        assert!(
            !avant.iter().any(|(n, _)| n == zone::DIR_LOCK),
            "précondition : base sans verrou dédié"
        );

        let e = SubstrateStore::create(&base)
            .err()
            .expect("create sur une base héritée doit être refusé");
        assert!(est_already_exists(&e), "create : {e:?}");
        let e = SubstrateStore::create_with_mode(&base, crate::wal_io::SyncMode::EveryCommit)
            .err()
            .expect("create_with_mode sur une base héritée doit être refusé");
        assert!(est_already_exists(&e), "create_with_mode : {e:?}");

        assert_eq!(
            inventaire(&base),
            avant,
            "un refus a créé un sidecar (substrate.dirlock ?) ou tronqué un fichier"
        );
        assert_eq!(octets(&base, zone::META), meta, "un refus a réécrit META");
    }

    /// A est suspendu APRÈS avoir pris sa part et son jeton, AVANT toute initialisation.
    /// B crée alors la base. Le refus de A ne doit tronquer ni réécrire aucun octet de
    /// B, et tant que A tient son jeton, aucune préparation n'est admise sur B.
    #[test]
    fn creation_preparee_create_interleave_ne_tronque_aucune_base() {
        let td = tempfile::tempdir().unwrap();
        let base = td.path().join("base");
        let b_cell: Rc<RefCell<Option<SubstrateStore>>> = Rc::new(RefCell::new(None));
        let instantane = Rc::new(RefCell::new(None::<Instantane>));
        {
            let (base2, b2, inst2) = (base.clone(), Rc::clone(&b_cell), Rc::clone(&instantane));
            armer_point(
                "create_avant_init",
                Box::new(move || {
                    let b = SubstrateStore::create(&base2)
                        .expect("B crée la base pendant que A est suspendu");
                    let e = b
                        .preparer_creation_anonyme(&["T"], &ecritures(), ModePublication::Strict)
                        .expect_err("A tient encore son jeton : aucune préparation n'est admise");
                    assert!(e.to_string().contains("poignée"), "{e}");
                    *inst2.borrow_mut() =
                        Some((octets(&base2, zone::META), octets(&base2, zone::NODES)));
                    *b2.borrow_mut() = Some(b);
                }),
            );
        }
        let e = SubstrateStore::create(&base)
            .err()
            .expect("A doit être refusé : la base existe désormais");
        assert!(
            matches!(&e, SubstrateError::Io(io) if io.kind() == std::io::ErrorKind::AlreadyExists),
            "{e:?}"
        );
        let (meta_avant, nodes_avant) = instantane
            .borrow_mut()
            .take()
            .expect("le point d'arrêt n'a pas été atteint");
        assert_eq!(
            octets(&base, zone::META),
            meta_avant,
            "le refus de A a réécrit META"
        );
        assert_eq!(
            octets(&base, zone::NODES),
            nodes_avant,
            "le refus de A a tronqué ou réécrit NODES"
        );

        // A parti, son jeton aussi : B est seul, et sa base fonctionne.
        let b = b_cell.borrow_mut().take().expect("B");
        assert_eq!(b.coordination_pour_test().ecrivains(), 1);
        let prep = b
            .preparer_creation_anonyme(&["T"], &ecritures(), ModePublication::Strict)
            .expect("B seul : la préparation est admise");
        let rf = prep.reference_tentative();
        prep.publier().expect("publier");
        let r = b.resoudre_reference(&rf).expect("resoudre");
        assert_eq!(r.integrite(), IntegriteTentative::Integrale);
    }

    /// Le dernier détenteur de la part tombe : son `Drop` est suspendu AVANT de prendre
    /// le mutex du registre (compte d'`Arc` à zéro, entrée encore présente, descripteur
    /// encore ouvert). Une ouverture est alors REFUSÉE, sans remplacer l'entrée ni
    /// réessayer ; une fois la fermeture finie, la réouverture réussit sur une part
    /// unique dont la coordination est partagée.
    #[test]
    fn creation_preparee_part_expiree_refusee_tant_que_le_drop_n_a_pas_ferme() {
        let td = tempfile::tempdir().unwrap();
        let base = td.path().join("base");
        let (demarre_tx, demarre_rx) = mpsc::channel::<()>();
        let (libere_tx, libere_rx) = mpsc::channel::<()>();
        let base2 = base.clone();
        let t1 = std::thread::spawn(move || {
            let s = SubstrateStore::create(&base2).expect("créer");
            s.close().expect("close");
            armer_point(
                "drop_verrou_avant_mutex",
                Box::new(move || {
                    demarre_tx.send(()).ok();
                    // Borne d'échec seulement : la libération est un événement.
                    let _ = libere_rx.recv_timeout(Duration::from_secs(120));
                }),
            );
            drop(s);
        });
        demarre_rx.recv_timeout(Duration::from_secs(120)).expect(
            "le Drop du dernier détenteur n'a pas atteint son point : un autre Arc tient la part ?",
        );

        // Part expirée, entrée présente, Drop pas fini : refus nommé, sans réessai.
        for tentative in 1..=2 {
            let e = SubstrateStore::open(&base)
                .err()
                .expect("l'ouverture doit être refusée tant que la fermeture n'est pas finie");
            assert!(est_wouldblock(&e), "tentative {tentative} : {e:?}");
            assert!(
                e.to_string().contains("being closed"),
                "tentative {tentative} : {e}"
            );
        }

        libere_tx.send(()).unwrap();
        t1.join().expect("fil de fermeture");

        // Fermeture finie : une SEULE part neuve, une coordination unique.
        let b = SubstrateStore::open(&base).expect("après la fermeture, l'ouverture réussit");
        assert_eq!(b.coordination_pour_test().ecrivains(), 1);
        let prep = b
            .preparer_creation_anonyme(&["T"], &ecritures(), ModePublication::Strict)
            .expect("une poignée écrivaine : la préparation est admise");
        let e = SubstrateStore::open(&base)
            .err()
            .expect("coordination unique : l'activité de la préparation doit refuser l'ouverture");
        assert!(e.to_string().contains("création préparée"), "{e}");
        prep.abandonner().expect("abandonner");
    }

    /// Après un `upgrade` réussi, le mutex du registre est relâché AVANT l'erreur de mode.
    /// Ici le seul autre détenteur disparaît pile après l'`upgrade` : la part devient le
    /// DERNIER `Arc`, et son `Drop` reprend ce mutex. Détruite sous le mutex, elle
    /// s'interbloquerait elle-même.
    #[test]
    fn creation_preparee_erreur_de_mode_apres_relachement_du_registre() {
        let td = tempfile::tempdir().unwrap();
        let base = td.path().join("base");
        let s = SubstrateStore::create(&base).unwrap();
        s.close().unwrap();
        drop(s);
        let ro = SubstrateStore::open_read_only(&base).expect("lecteur seul (part partagée)");
        let cellule = Rc::new(RefCell::new(Some(ro)));
        let c2 = Rc::clone(&cellule);
        armer_point(
            "acquerir_apres_upgrade",
            Box::new(move || {
                drop(c2.borrow_mut().take());
            }),
        );
        // Garde-fou : l'interblocage ferait pendre le test. Seul le DÉLAI d'échec est borné.
        let (fin, attente) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            if let Err(mpsc::RecvTimeoutError::Timeout) =
                attente.recv_timeout(Duration::from_secs(120))
            {
                eprintln!(
                    "INTERBLOCAGE : l'erreur de mode a détruit la part sous le mutex du registre"
                );
                std::process::abort();
            }
        });
        let e = SubstrateStore::open(&base)
            .err()
            .expect("une demande exclusive sur une part partagée est refusée");
        fin.send(()).ok();
        assert!(est_wouldblock(&e), "{e:?}");
        assert!(e.to_string().contains("read-only"), "{e}");
        assert!(
            cellule.borrow().is_none(),
            "le point d'arrêt n'a pas été atteint"
        );
        // La part est morte proprement : une ouverture écrivaine réussit.
        SubstrateStore::open(&base).expect("après la disparition de la part");
    }
}

#[cfg(test)]
mod tests_retry_fermeture {
    use super::*;

    /// R7 (revue indépendante) — une ouverture qui croise une entrée PRÉSENTE mais
    /// EXPIRÉE (le `Drop` d'un autre fil n'a pas encore retiré l'entrée sous le
    /// mutex) reçoit d'abord un `WouldBlock` TRANSITOIRE. Le wrapper
    /// `acquerir_verrou_repertoire` doit RÉESSAYER et aboutir, pas rendre ce
    /// `WouldBlock` à l'appelant. ROUGE sans le retry (premier `WouldBlock`
    /// remonté), VERT avec.
    #[test]
    fn ouverture_retente_une_entree_expiree_puis_reussit() {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().to_path_buf();
        let cle = std::fs::canonicalize(&chemin).unwrap_or_else(|_| chemin.clone());
        let verrou_path = chemin.join("substrate.dirlock");
        // Entrée PRÉSENTE mais EXPIRÉE : simule la micro-fenêtre entre `Arc::drop`
        // (compteur à 0) et le `Drop` qui, sous le mutex, retire l'entrée et ferme.
        {
            let mut t = registre_verrous().lock().unwrap();
            t.insert(cle.clone(), std::sync::Weak::<VerrouRepertoire>::new());
        }
        // Un fil retire l'entrée après quelques ms, comme le `Drop` qui aboutit.
        let c2 = cle.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            registre_verrous().lock().unwrap().remove(&c2);
        });
        // Sans retry : `WouldBlock` immédiat (test rouge). Avec retry : aboutit.
        let part = acquerir_verrou_repertoire(&chemin, &verrou_path, true, true)
            .expect("le retry doit aboutir après l'expiration de l'ancienne part");
        assert!(part.exclusif, "part exclusive obtenue");
        h.join().unwrap();
    }
}
