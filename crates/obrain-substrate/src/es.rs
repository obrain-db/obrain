//! Espace de fichiers du substrat (P0 du RFC « persistance navigateur »).
//!
//! Toutes les opérations de fichier NON mappées du substrat passent par cette
//! interface : lecture entière, publication atomique, temporaires synchronisés,
//! synchronisation de répertoire. L'implémentation native [`Natif`] reprend mot
//! pour mot les séquences qui étaient écrites en ligne dans chaque module : aucun
//! changement de comportement, de durabilité ou de format.
//!
//! Le choix de l'implémentation est fait à la compilation par [`espace`]. Une
//! implémentation navigateur (OPFS, en worker) viendra sur cible wasm32 sans rien
//! changer aux appelants ; les zones mappées (`ZoneFile`) relèvent d'un autre
//! seam (`ZoneBacking`) et ne passent PAS par ici.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

// ── UNE SUITE DE FICHIERS, UN SEUL VIDAGE DU DISQUE ─────────────────────────

thread_local! {
    /// Combien de [`Suite`] ce thread a en cours.
    static SUITES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Des fichiers rendus durables l'un après l'autre, et qui ne valent qu'ensemble : un flush, un
/// checkpoint.
///
/// Chez Apple, `File::sync_all` ne pousse pas seulement le fichier : il attend que le disque ait vidé
/// tout son cache (`F_FULLFSYNC`), donc aussi ce que les autres programmes écrivent. Un flush qui vide
/// le WAL en comptait trente, et tenait l'écrivain dix secondes pendant qu'un compilateur chargeait le
/// disque. Dans une suite, chaque fichier est poussé puis suivi d'une BARRIÈRE (`F_BARRIERFSYNC`) :
/// rien de ce qui vient après n'atteint le support avant lui. L'ordre est donc le même à chaque étape,
/// et une coupure laisse un des états qu'elle laissait déjà ; seul [`Self::finir`] attend le disque,
/// pour tout ce qui précède. Ailleurs, rien ne change.
///
/// Ne vaut que pour son thread, et jamais pour le WAL : un autre peut attendre son `fsync` pour
/// acquitter une transaction.
pub(crate) struct Suite<'a> {
    /// Un fichier de la base, par lequel demander au disque de se vider.
    temoin: &'a Path,
    _de_ce_thread: std::marker::PhantomData<*const ()>,
}

impl<'a> Suite<'a> {
    pub(crate) fn commencer(temoin: &'a Path) -> Self {
        SUITES.with(|n| n.set(n.get() + 1));
        Self {
            temoin,
            _de_ce_thread: std::marker::PhantomData,
        }
    }

    /// Tout ce qui a été poussé depuis le début est sur le support au retour. Une suite abandonnée
    /// (une erreur) ne promet rien, et son appelant non plus.
    pub(crate) fn finir(self) -> io::Result<()> {
        jusqu_au_support(self.temoin)
    }
}

impl Drop for Suite<'_> {
    fn drop(&mut self) {
        SUITES.with(|n| n.set(n.get() - 1));
    }
}

/// Dans une [`Suite`], attend que ce qu'elle a déjà poussé soit sur le support : avant de détruire ce
/// qui permettrait de le refaire. Hors d'une suite, tout l'est déjà.
pub(crate) fn jusqu_au_support(temoin: &Path) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    if SUITES.with(std::cell::Cell::get) > 0 {
        return File::open(temoin)?.sync_all();
    }
    let _ = temoin;
    Ok(())
}

/// Le contenu d'un fichier (ou les noms d'un répertoire) sur le support ; dans une [`Suite`], au plus
/// tard à sa fin, et avant tout ce qui la suit.
#[cfg_attr(target_vendor = "apple", allow(unsafe_code))]
pub(crate) fn synchroniser(fichier: &File) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    if SUITES.with(std::cell::Cell::get) > 0 {
        use std::os::fd::AsRawFd as _;
        /// `<sys/fcntl.h>`.
        const F_BARRIERFSYNC: libc::c_int = 85;
        // SAFETY: le descripteur est celui d'un `File` emprunté ; la commande ne prend rien d'autre.
        if unsafe { libc::fcntl(fichier.as_raw_fd(), F_BARRIERFSYNC) } != -1 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        // Un système de fichiers sans barrière. Toute autre erreur est celle de l'écriture : la
        // redemander autrement pourrait réussir sans avoir rien écrit.
        if !matches!(
            e.raw_os_error(),
            Some(libc::ENOTSUP | libc::EINVAL | libc::ENOTTY)
        ) {
            return Err(e);
        }
    }
    fichier.sync_all()
}

/// Opérations de fichier non mappées du substrat.
pub trait EspaceFichiers: Send + Sync + std::fmt::Debug {
    /// Lit tout le contenu d'un fichier.
    fn lire_tout(&self, chemin: &Path) -> io::Result<Vec<u8>>;

    /// Crée ou tronque `chemin`, écrit `octets`, puis synchronise les DONNÉES et
    /// les métadonnées du fichier (`sync_all`). Ne publie rien : c'est le temporaire
    /// d'une publication.
    fn ecrire_synchronise(&self, chemin: &Path, octets: &[u8]) -> io::Result<()>;

    /// Écrit `octets` dans `chemin` (crée ou tronque), sans synchronisation.
    fn ecrire_tout(&self, chemin: &Path, octets: &[u8]) -> io::Result<()>;

    /// Renomme `de` vers `vers` (atomique sur POSIX pour le même répertoire).
    fn renommer(&self, de: &Path, vers: &Path) -> io::Result<()>;

    /// Supprime un fichier.
    fn supprimer(&self, chemin: &Path) -> io::Result<()>;

    /// Synchronise un répertoire : rend durables les entrées qu'un `rename` y a
    /// créées. No-op hors Unix (le répertoire ne s'ouvre pas en écriture).
    fn synchroniser_repertoire(&self, repertoire: &Path) -> io::Result<()>;

    /// Le chemin existe-t-il ?
    fn existe(&self, chemin: &Path) -> bool;

    /// Ouvre (ou crée) un journal en ajout : le WAL.
    fn ouvrir_journal(&self, chemin: &Path) -> io::Result<Box<dyn FichierJournal>>;

    /// Ouvre un fichier existant en lecture, et en écriture si `ecriture` est
    /// vrai (réécritures en place de la migration).
    fn ouvrir_donnees(&self, chemin: &Path, ecriture: bool) -> io::Result<Box<dyn FichierDonnees>>;

    /// Ouvre (ou crée, sans tronquer) un fichier de VERROU.
    fn ouvrir_verrou(&self, chemin: &Path) -> io::Result<Box<dyn FichierVerrou>>;
}

/// Un journal ouvert en AJOUT (le WAL) : écrire à la fin, lire à décalage,
/// tronquer, synchroniser. Reproduit la sémantique de `File` ouvert avec
/// `append(true)` : chaque écriture va à la fin, atomiquement.
pub trait FichierJournal: Send + std::fmt::Debug {
    /// Ajoute `buf` à la fin (un seul appel système, nombre d'octets rendu).
    fn ajouter(&mut self, buf: &[u8]) -> io::Result<usize>;
    /// Taille courante, mesurée sur le support.
    fn taille(&self) -> io::Result<u64>;
    /// Tronque ou raccourcit à `longueur` (jamais un allongement par l'appelant).
    fn tronquer(&mut self, longueur: u64) -> io::Result<()>;
    /// Remplit `buf` depuis `debut` (lecture exacte à décalage, sans curseur).
    fn lire_a(&self, debut: u64, buf: &mut [u8]) -> io::Result<()>;
    /// Ramène le curseur au début (sans effet sur les ajouts).
    fn rembobiner(&mut self) -> io::Result<()>;
    /// Synchronise. `tout = true` : données et métadonnées ; `false` : données.
    fn synchroniser(&mut self, tout: bool) -> io::Result<()>;
    /// Poignée de synchronisation INDÉPENDANTE du verrou du journal (un `dup` du
    /// descripteur) : elle permet de fsyncer hors du verrou d'écriture, ce qui
    /// rend possible le fsync partagé des commits concurrents. `None` si le support
    /// ne peut pas la rendre ; l'appelant retombe alors sur `synchroniser` sous verrou.
    fn poignee_synchro(&self) -> io::Result<Option<PoigneeSynchro>> {
        Ok(None)
    }
}

/// Poignée de synchronisation d'un journal, utilisable hors de son verrou.
/// L'argument est `tout` (données + métadonnées si `true`, données sinon).
pub type PoigneeSynchro = std::sync::Arc<dyn Fn(bool) -> io::Result<()> + Send + Sync>;

/// Implémentation native de [`FichierJournal`] sur un `File`.
#[derive(Debug)]
pub struct JournalNatif {
    fichier: File,
}

impl FichierJournal for JournalNatif {
    fn poignee_synchro(&self) -> io::Result<Option<PoigneeSynchro>> {
        let clone = self.fichier.try_clone()?;
        Ok(Some(std::sync::Arc::new(move |tout: bool| {
            if tout {
                clone.sync_all()
            } else {
                clone.sync_data()
            }
        })))
    }

    fn ajouter(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.fichier.write(buf)
    }

    fn taille(&self) -> io::Result<u64> {
        Ok(self.fichier.metadata()?.len())
    }

    fn tronquer(&mut self, longueur: u64) -> io::Result<()> {
        self.fichier.set_len(longueur)
    }

    fn lire_a(&self, debut: u64, buf: &mut [u8]) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt as _;
            self.fichier.read_exact_at(buf, debut)
        }
        #[cfg(not(unix))]
        {
            let _ = (debut, buf);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "lecture à décalage non disponible sur cette cible",
            ))
        }
    }

    fn rembobiner(&mut self) -> io::Result<()> {
        use std::io::Seek as _;
        self.fichier.seek(io::SeekFrom::Start(0)).map(|_| ())
    }

    fn synchroniser(&mut self, tout: bool) -> io::Result<()> {
        if tout {
            self.fichier.sync_all()
        } else {
            self.fichier.sync_data()
        }
    }
}

/// Le journal d'une base ouverte en LECTURE SEULE : le fichier est ouvert SANS
/// droit d'écriture (jamais créé s'il manque — le journal est alors vide), et
/// chaque opération d'écriture est refusée. Le refus est porté deux fois : par
/// ce type, et par le descripteur lui-même, qui n'a pas le droit d'écrire.
#[derive(Debug)]
pub struct JournalLectureSeule {
    fichier: Option<File>,
}

fn refus_lecture_seule(quoi: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("journal ouvert en lecture seule : {quoi} refusé"),
    )
}

impl FichierJournal for JournalLectureSeule {
    fn ajouter(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(refus_lecture_seule("ajout"))
    }

    fn taille(&self) -> io::Result<u64> {
        match &self.fichier {
            Some(f) => Ok(f.metadata()?.len()),
            None => Ok(0),
        }
    }

    fn tronquer(&mut self, _longueur: u64) -> io::Result<()> {
        Err(refus_lecture_seule("troncature"))
    }

    fn lire_a(&self, debut: u64, buf: &mut [u8]) -> io::Result<()> {
        let Some(f) = &self.fichier else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "journal absent : rien à lire",
            ));
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt as _;
            f.read_exact_at(buf, debut)
        }
        #[cfg(not(unix))]
        {
            let _ = (f, debut, buf);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "lecture à décalage non disponible sur cette cible",
            ))
        }
    }

    fn rembobiner(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// Rien n'a pu être écrit : il n'y a rien à rendre durable.
    fn synchroniser(&mut self, _tout: bool) -> io::Result<()> {
        Ok(())
    }
}

/// Ouvre le journal `chemin` pour une base en LECTURE SEULE : sans droit
/// d'écriture, sans le créer.
pub fn ouvrir_journal_lecture_seule(chemin: &Path) -> io::Result<Box<dyn FichierJournal>> {
    let fichier = match File::open(chemin) {
        Ok(f) => Some(f),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    Ok(Box::new(JournalLectureSeule { fichier }))
}

/// Un fichier ouvert en LECTURE-ÉCRITURE à décalage : les réécritures en place
/// de la migration de format (patch d'un slot, d'un drapeau d'en-tête).
pub trait FichierDonnees: Send + std::fmt::Debug {
    /// Taille courante du support.
    fn taille(&self) -> io::Result<u64>;
    /// Remplit `buf` depuis `debut` (lecture exacte, `UnexpectedEof` si trop court).
    fn lire_a(&self, debut: u64, buf: &mut [u8]) -> io::Result<()>;
    /// Écrit `buf` à `debut` (écriture exacte).
    fn ecrire_a(&mut self, debut: u64, buf: &[u8]) -> io::Result<()>;
    /// Synchronise. `tout = true` : données et métadonnées.
    fn synchroniser(&mut self, tout: bool) -> io::Result<()>;
}

/// Un verrou EXCLUSIF tenu tant que l'objet vit (ou jusqu'à [`liberer`](Self::liberer)). Sur
/// natif : `flock` via `fs2`, comme les fences du checkpoint et du dictionnaire.
/// Le navigateur le réalisera par l'exclusivité d'un `SyncAccessHandle`.
pub trait FichierVerrou: Send + std::fmt::Debug {
    /// Tente le verrou sans attendre : `Ok(true)` si pris, `Ok(false)` si un pair
    /// le tient, `Err` si le support refuse le verrouillage.
    fn essayer_exclusif(&self) -> io::Result<bool>;
    /// Prend le verrou exclusif en bloquant.
    fn exclusif(&self) -> io::Result<()>;
    /// Prend le verrou PARTAGÉ en bloquant : compatible avec d'autres verrous
    /// partagés, exclusif vis-à-vis de [`exclusif`](Self::exclusif). C'est la
    /// primitive lecteurs/écrivain qui sérialise une publication (partagé) contre
    /// un fork (exclusif) SANS sérialisation globale permanente (#334/#418).
    fn partage(&self) -> io::Result<()>;
    /// Rend le verrou explicitement (sinon : à la fermeture).
    fn liberer(&self) -> io::Result<()>;
}

/// Implémentation native de [`FichierDonnees`] sur un `File`.
#[derive(Debug)]
pub struct DonneesNatives {
    fichier: File,
}

impl FichierDonnees for DonneesNatives {
    fn taille(&self) -> io::Result<u64> {
        Ok(self.fichier.metadata()?.len())
    }

    fn lire_a(&self, debut: u64, buf: &mut [u8]) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt as _;
            self.fichier.read_exact_at(buf, debut)
        }
        #[cfg(not(unix))]
        {
            use std::io::{Read as _, Seek as _};
            let mut f = &self.fichier;
            f.seek(io::SeekFrom::Start(debut))?;
            f.read_exact(buf)
        }
    }

    fn ecrire_a(&mut self, debut: u64, buf: &[u8]) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt as _;
            self.fichier.write_all_at(buf, debut)
        }
        #[cfg(not(unix))]
        {
            use std::io::{Seek as _, Write as _};
            self.fichier.seek(io::SeekFrom::Start(debut))?;
            self.fichier.write_all(buf)
        }
    }

    fn synchroniser(&mut self, tout: bool) -> io::Result<()> {
        if tout {
            self.fichier.sync_all()
        } else {
            self.fichier.sync_data()
        }
    }
}

/// Implémentation native de [`FichierVerrou`] : `flock` via `fs2` (unix et
/// Windows). Absente sur wasm32, où `fs2` ne compile pas.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
pub struct VerrouNatif {
    fichier: File,
}

#[cfg(not(target_arch = "wasm32"))]
impl FichierVerrou for VerrouNatif {
    fn essayer_exclusif(&self) -> io::Result<bool> {
        use fs2::FileExt as _;
        match self.fichier.try_lock_exclusive() {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn exclusif(&self) -> io::Result<()> {
        use fs2::FileExt as _;
        self.fichier.lock_exclusive()
    }

    fn partage(&self) -> io::Result<()> {
        // `File::lock_shared` est la méthode INHÉRENTE de std (stabilisée) :
        // même `flock(LOCK_SH)` que fs2, compatible avec `lock_exclusive` de
        // `exclusif`. Pas d'import de trait nécessaire ici.
        self.fichier.lock_shared()
    }

    fn liberer(&self) -> io::Result<()> {
        self.fichier.unlock()
    }
}

/// Implémentation native : le système de fichiers de l'OS.
#[derive(Debug, Default, Clone, Copy)]
pub struct Natif;

impl EspaceFichiers for Natif {
    fn lire_tout(&self, chemin: &Path) -> io::Result<Vec<u8>> {
        fs::read(chemin)
    }

    fn ecrire_synchronise(&self, chemin: &Path, octets: &[u8]) -> io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(chemin)?;
        f.write_all(octets)?;
        synchroniser(&f)
    }

    fn ecrire_tout(&self, chemin: &Path, octets: &[u8]) -> io::Result<()> {
        fs::write(chemin, octets)
    }

    fn renommer(&self, de: &Path, vers: &Path) -> io::Result<()> {
        obrain_common::utils::panne::pas();
        fs::rename(de, vers)
    }

    fn supprimer(&self, chemin: &Path) -> io::Result<()> {
        fs::remove_file(chemin)
    }

    fn synchroniser_repertoire(&self, repertoire: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            synchroniser(&File::open(repertoire)?)
        }
        #[cfg(not(unix))]
        {
            let _ = repertoire;
            Ok(())
        }
    }

    fn existe(&self, chemin: &Path) -> bool {
        chemin.exists()
    }

    fn ouvrir_journal(&self, chemin: &Path) -> io::Result<Box<dyn FichierJournal>> {
        // Mêmes options que le WAL : lecture, ajout, création. Le texte exact
        // compte : `append` est ce qui rend chaque écriture atomique vis-à-vis des
        // autres processus (voir `wal_io`).
        let fichier = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(chemin)?;
        Ok(Box::new(JournalNatif { fichier }))
    }

    fn ouvrir_donnees(&self, chemin: &Path, ecriture: bool) -> io::Result<Box<dyn FichierDonnees>> {
        let fichier = OpenOptions::new().read(true).write(ecriture).open(chemin)?;
        Ok(Box::new(DonneesNatives { fichier }))
    }

    fn ouvrir_verrou(&self, chemin: &Path) -> io::Result<Box<dyn FichierVerrou>> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            // Mêmes options que les fences : lecture, écriture, création, SANS
            // troncature (le contenu d'un fichier de verrou n'a aucun sens).
            let fichier = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(chemin)?;
            Ok(Box::new(VerrouNatif { fichier }))
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = chemin;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "verrou de fichier non disponible sur cette cible",
            ))
        }
    }
}

static NATIF: Natif = Natif;

/// L'espace de fichiers utilisé par le substrat sur cette cible.
#[must_use]
pub fn espace() -> &'static dyn EspaceFichiers {
    &NATIF
}
