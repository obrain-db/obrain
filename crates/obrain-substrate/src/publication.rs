//! ── REMPLACER UN FICHIER D'UN COUP (obrain#709) ─────────────────────────────
//!
//! Un fichier réécrit en entier passe par un temporaire, puis un `rename` : qui le lit voit
//! l'ancien ou le nouveau. Plusieurs ouvertures de la base, d'un processus ou de deux, publient
//! les mêmes fichiers au même moment. Un temporaire au nom commun se tronque sous l'autre, qui
//! l'a peut-être déjà renommé et projeté : le processus meurt en `SIGBUS`. Ici, chaque écriture
//! a le sien.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Un temporaire écrit et synchronisé. Relâché sans être publié, il disparaît.
pub struct Temporaire {
    chemin: PathBuf,
    publie: bool,
}

impl Temporaire {
    /// Écrit à côté de `cible` ce que `ecrire` donne, jusqu'au disque.
    ///
    /// # Errors
    ///
    /// Création, écriture ou synchronisation impossible : rien ne reste.
    pub fn ecrire(
        cible: &Path,
        ecrire: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> io::Result<Self> {
        let chemin = crate::wal_io::chemin_tmp_unique(cible);
        let mut fichier = File::create(&chemin)?;
        let temporaire = Self {
            chemin,
            publie: false,
        };
        ecrire(&mut fichier)?;
        crate::es::synchroniser(&fichier)?;
        Ok(temporaire)
    }

    /// Prend la place de `cible`.
    ///
    /// # Errors
    ///
    /// Le `rename` a échoué : `cible` reste ce qu'elle était.
    pub fn publier(mut self, cible: &Path) -> io::Result<()> {
        obrain_common::utils::panne::pas();
        std::fs::rename(&self.chemin, cible)?;
        self.publie = true;
        Ok(())
    }
}

impl Drop for Temporaire {
    fn drop(&mut self) {
        if !self.publie {
            let _ = std::fs::remove_file(&self.chemin);
        }
    }
}

/// [`Temporaire::ecrire`] puis [`Temporaire::publier`].
///
/// # Errors
///
/// Celles des deux : `cible` reste ce qu'elle était.
pub fn publier(cible: &Path, ecrire: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    Temporaire::ecrire(cible, ecrire)?.publier(cible)
}

/// Le processus qui a écrit ce temporaire (`<fichier>.tmp.<processus>.<rang>`), si c'en est un.
fn auteur(nom: &str) -> Option<u32> {
    let (_, suite) = nom.rsplit_once(".tmp.")?;
    let (processus, rang) = suite.split_once('.')?;
    rang.parse::<u64>().ok()?;
    processus.parse().ok()
}

pub(crate) fn est_un_temporaire(nom: &str) -> bool {
    auteur(nom).is_some()
}

/// Un temporaire s'écrit d'une traite : plus vieux, son processus est mort.
const ABANDON: Duration = Duration::from_secs(3600);

/// Retire les temporaires qu'un arrêt brutal a laissés. `seul` : aucun autre processus n'a la
/// base, donc aucun n'écrit le sien. Au mieux : ce qui ne se retire pas reste.
pub(crate) fn retirer_les_abandonnes(dossier: &Path, seul: bool) {
    let Ok(entrees) = std::fs::read_dir(dossier) else {
        return;
    };
    let moi = crate::wal_io::pid_portable();
    for entree in entrees.flatten() {
        let nom = entree.file_name();
        // Les nôtres : une autre ouverture de ce processus peut être en train de les écrire.
        if nom.to_str().and_then(auteur).is_none_or(|a| a == moi) {
            continue;
        }
        let age = || entree.metadata().ok()?.modified().ok()?.elapsed().ok();
        if seul || age().is_some_and(|a| a > ABANDON) {
            tracing::info!(fichier = %entree.path().display(), "temporaire abandonné, retiré");
            let _ = std::fs::remove_file(entree.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    fn noms(dossier: &Path) -> Vec<String> {
        let mut l: Vec<String> = (std::fs::read_dir(dossier).unwrap().flatten())
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        l.sort();
        l
    }

    #[test]
    fn publier_remplace_et_ne_laisse_rien() {
        let td = tempfile::tempdir().unwrap();
        let cible = td.path().join("f");
        publier(&cible, |f| f.write_all(b"un")).unwrap();
        publier(&cible, |f| f.write_all(b"deux")).unwrap();
        assert_eq!(std::fs::read(&cible).unwrap(), b"deux");
        let refus = publier(&cible, |f| {
            f.write_all(b"tro")?;
            Err(io::Error::other("coupé"))
        });
        assert!(refus.is_err());
        assert_eq!(std::fs::read(&cible).unwrap(), b"deux");
        // Une cible qui ne se remplace pas : un dossier.
        std::fs::create_dir(td.path().join("d")).unwrap();
        assert!(publier(&td.path().join("d"), |_| Ok(())).is_err());
        assert_eq!(noms(td.path()), ["d", "f"]);
    }

    #[test]
    fn seuls_les_temporaires_des_autres_partent() {
        let td = tempfile::tempdir().unwrap();
        let moi = std::process::id();
        let (autre, notre) = (format!("f.tmp.{}.0", moi + 1), format!("f.tmp.{moi}.7"));
        for nom in [&autre, &notre, "f", "f.tmp", "f.tmp.x.0", "f.tmp.12"] {
            std::fs::write(td.path().join(nom), b"").unwrap();
        }
        retirer_les_abandonnes(td.path(), false);
        assert_eq!(
            noms(td.path()).len(),
            6,
            "récent : un pair l'écrit peut-être"
        );
        let vieux = std::time::SystemTime::now() - 2 * ABANDON;
        File::options()
            .write(true)
            .open(td.path().join(&autre))
            .unwrap()
            .set_modified(vieux)
            .unwrap();
        retirer_les_abandonnes(td.path(), false);
        assert!(!noms(td.path()).contains(&autre));
        std::fs::write(td.path().join(&autre), b"").unwrap();
        retirer_les_abandonnes(td.path(), true);
        let mut restent = vec!["f".to_string(), "f.tmp".into(), "f.tmp.12".into()];
        restent.extend([notre, "f.tmp.x.0".into()]);
        restent.sort();
        assert_eq!(noms(td.path()), restent);
        retirer_les_abandonnes(&td.path().join("absent"), true);
    }
}
