//! Publication exclusive d'une base neuve sur un système de fichiers natif.

use std::ffi::{CStr, CString};
use std::fs::{self, File, Permissions};
use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;
use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
use std::path::Path;

use obrain_common::utils::error::{Error, Result};
use obrain_substrate::SubstrateStore;
use tempfile::TempDir;

use super::ObrainDB;

impl ObrainDB {
    /// Crée une base neuve au format courant sous un nom encore absent.
    /// Disponible sous Linux GNU et macOS.
    ///
    /// Le parent doit déjà exister et rester sous le contrôle de l'appelant
    /// pendant l'opération. Il faut exclure les autres écrivains susceptibles
    /// de déplacer ou de remplacer le staging dans ce parent. La base est
    /// initialisée et fermée dans un staging privé voisin (0700). Seul le
    /// renommage sans remplacement publie la base complète.
    ///
    /// Un nom déjà occupé, même par un répertoire vide, produit
    /// `AlreadyExists`. Aucun chemin de refus n'ouvre la destination.
    /// Pour servir la base publiée, utiliser
    /// [`open_existing_current_format`](Self::open_existing_current_format).
    ///
    /// Si le fsync du parent échoue après renommage, l'erreur indique qu'une
    /// base a été publiée et que sa persistance après coupure reste inconnue.
    /// La destination reste en place pour inspection.
    pub fn create_new_current_format(path: impl AsRef<Path>) -> Result<()> {
        Creation::preparer(path.as_ref())?.publier()
    }
}

struct Creation {
    parent: File,
    nom: CString,
    staging: TempDir,
}

impl Creation {
    fn preparer(path: &Path) -> Result<Self> {
        let nom = path.file_name().ok_or_else(|| {
            io::Error::new(ErrorKind::InvalidInput, "nouveau nom de base Obrain requis")
        })?;
        let nom =
            CString::new(nom.as_bytes()).map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let parent_fd = File::open(parent)?;

        // Ce filtre économise la préparation dans le cas usuel. Le contrôle
        // décisif reste le renommage sans remplacement sous le parent ouvert.
        match fs::symlink_metadata(path) {
            Ok(_) => {
                return Err(io::Error::new(
                    ErrorKind::AlreadyExists,
                    format!("la cible Obrain {} existe déjà", path.display()),
                )
                .into());
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }

        let staging = tempfile::Builder::new()
            .prefix(".obrain-creation-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        let base = staging.path().join("base");
        let store = SubstrateStore::create(&base)
            .map_err(|e| Error::Internal(format!("création du staging Obrain : {e}")))?;
        store
            .close()
            .map_err(|e| Error::Internal(format!("fermeture du staging Obrain : {e}")))?;
        drop(store);
        File::open(&base)?.sync_all()?;

        Ok(Self {
            parent: parent_fd,
            nom,
            staging,
        })
    }

    fn publier(self) -> Result<()> {
        let source = File::open(self.staging.path())?;
        renommer_sans_remplacer(&source, &self.parent, &self.nom)?;
        self.parent.sync_all().map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "base Obrain {:?} publiée ; durabilité du nom indéterminée (fsync du parent : {e})",
                    self.nom
                ),
            )
        })?;
        Ok(())
    }
}

fn renommer_sans_remplacer(source: &File, parent: &File, nom: &CStr) -> io::Result<()> {
    // SAFETY: both descriptors remain open for the call. The names are
    // NUL-terminated, local to those directories, and live through the call.
    // These flags make an occupied destination an error on the two targets.
    let resultat = unsafe {
        #[cfg(target_os = "linux")]
        {
            libc::renameat2(
                source.as_raw_fd(),
                c"base".as_ptr(),
                parent.as_raw_fd(),
                nom.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        }
        #[cfg(target_os = "macos")]
        {
            libc::renameatx_np(
                source.as_raw_fd(),
                c"base".as_ptr(),
                parent.as_raw_fd(),
                nom.as_ptr(),
                libc::RENAME_EXCL,
            )
        }
    };
    if resultat == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation_refuse_le_nom_pris_par_une_ouverture_historique() {
        let dir = tempfile::tempdir().unwrap();

        let cible = dir.path().join("base");
        let reservation = Creation::preparer(&cible).unwrap();
        assert!(!cible.exists());
        let historique = ObrainDB::open_substrate(&cible).unwrap();
        historique.create_node(&["Temoin"]);
        historique.close().unwrap();
        drop(historique);
        let meta = fs::read(cible.join("substrate.meta")).unwrap();
        assert!(matches!(
            reservation.publier(),
            Err(Error::Io(e)) if e.kind() == ErrorKind::AlreadyExists
        ));
        assert_eq!(fs::read(cible.join("substrate.meta")).unwrap(), meta);
        let rouverte = ObrainDB::open_existing_current_format(&cible).unwrap();
        assert_eq!(rouverte.node_count(), 1);
        rouverte.close().unwrap();

        let vide = dir.path().join("vide");
        fs::create_dir(&vide).unwrap();
        assert!(matches!(
            ObrainDB::create_new_current_format(&vide),
            Err(Error::Io(e)) if e.kind() == ErrorKind::AlreadyExists
        ));
        assert_eq!(fs::read_dir(&vide).unwrap().count(), 0);

        let neuve = dir.path().join("neuve");
        ObrainDB::create_new_current_format(&neuve).unwrap();
        let db = ObrainDB::open_existing_current_format(&neuve).unwrap();
        assert_eq!(db.node_count(), 0);
        db.close().unwrap();
    }
}
