//! Publication exclusive d'une base neuve sur un système de fichiers natif.

use std::ffi::OsString;
use std::fs::{self, File, Permissions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;

use obrain_common::utils::error::{Error, Result as ResultObrain};
use obrain_substrate::SubstrateStore;
use rustix::fs::{RenameFlags, renameat_with};
use tempfile::TempDir;

use super::ObrainDB;

/// Échec du provisionnement d'une nouvelle base native.
#[derive(Debug, thiserror::Error)]
pub enum ErreurCreationBase {
    /// Le renommage n'a pas eu lieu. La destination a été préservée.
    #[error("provisionnement Obrain avant publication : {0}")]
    AvantPublication(#[from] Error),
    /// Le renommage a réussi, puis un fsync de répertoire a échoué.
    /// La base visible doit rester en place le temps de vérifier son état.
    #[error("base Obrain publiée ; durabilité du nom indéterminée : {0}")]
    PublieeMaisNonConfirmee(#[source] io::Error),
}

impl From<io::Error> for ErreurCreationBase {
    fn from(error: io::Error) -> Self {
        Self::AvantPublication(error.into())
    }
}

impl ObrainDB {
    /// Crée une base neuve au format courant sous un nom encore absent.
    /// Disponible sous Linux et macOS.
    ///
    /// Le parent doit déjà exister et rester sous le contrôle de l'appelant
    /// pendant l'opération. Il faut exclure les autres écrivains susceptibles
    /// de déplacer ou de remplacer le staging dans ce parent. La base est
    /// initialisée et fermée dans un staging privé voisin. Seul le
    /// renommage sans remplacement publie la base complète (mode 0700).
    ///
    /// Un nom déjà occupé, même par un répertoire vide, produit
    /// `AlreadyExists`. Aucun chemin de refus n'ouvre la destination.
    /// Pour servir la base publiée, utiliser
    /// [`open_existing_current_format`](Self::open_existing_current_format).
    ///
    /// Si un fsync échoue après renommage, l'erreur
    /// [`ErreurCreationBase::PublieeMaisNonConfirmee`] identifie la base visible
    /// dont la persistance après coupure reste inconnue. Le nom est conservé.
    /// Une interruption brutale avant le renommage peut laisser un staging
    /// privé voisin. Cette méthode ne reprend jamais un staging antérieur.
    pub fn create_new_current_format(path: impl AsRef<Path>) -> Result<(), ErreurCreationBase> {
        Self::create_new_current_format_with(path, |_| Ok(()))
    }

    /// Comme [`create_new_current_format`](Self::create_new_current_format), avec
    /// ajout de fichiers applicatifs dans la base privée avant publication.
    ///
    /// Le callback reçoit le chemin de la base fermée, encore invisible au nom
    /// final. Il doit laisser les fichiers moteur intacts et rendre durables
    /// les fichiers qu'il ajoute. Le moteur synchronise ensuite le répertoire.
    /// Une erreur du callback refuse la publication et libère le staging.
    pub fn create_new_current_format_with(
        path: impl AsRef<Path>,
        initialiser: impl FnOnce(&Path) -> ResultObrain<()>,
    ) -> Result<(), ErreurCreationBase> {
        Creation::preparer(path.as_ref(), initialiser)?.publier()
    }
}

struct Creation {
    parent: File,
    nom: OsString,
    staging: TempDir,
}

impl Creation {
    fn preparer(
        path: &Path,
        initialiser: impl FnOnce(&Path) -> ResultObrain<()>,
    ) -> ResultObrain<Self> {
        let nom = path.file_name().ok_or_else(|| {
            io::Error::new(ErrorKind::InvalidInput, "nouveau nom de base Obrain requis")
        })?;
        let nom = nom.to_os_string();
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
        fs::DirBuilder::new().mode(0o700).create(&base)?;
        let store = SubstrateStore::create(&base)
            .map_err(|e| Error::Internal(format!("création du staging Obrain : {e}")))?;
        store
            .close()
            .map_err(|e| Error::Internal(format!("fermeture du staging Obrain : {e}")))?;
        drop(store);
        initialiser(&base)?;
        File::open(&base)?.sync_all()?;

        Ok(Self {
            parent: parent_fd,
            nom,
            staging,
        })
    }

    fn publier(self) -> Result<(), ErreurCreationBase> {
        self.publier_avec(|parent, staging| {
            parent.sync_all()?;
            staging.sync_all()
        })
    }

    fn publier_avec(
        self,
        synchroniser: impl FnOnce(&File, &File) -> io::Result<()>,
    ) -> Result<(), ErreurCreationBase> {
        let source = File::open(self.staging.path())?;
        source.sync_all()?;
        renameat_with(
            &source,
            "base",
            &self.parent,
            self.nom.as_os_str(),
            RenameFlags::NOREPLACE,
        )
        .map_err(io::Error::from)?;
        synchroniser(&self.parent, &source).map_err(ErreurCreationBase::PublieeMaisNonConfirmee)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation_refuse_le_nom_pris_par_une_ouverture_historique() {
        let dir = tempfile::tempdir().unwrap();

        let cible = dir.path().join("base");
        let reservation = Creation::preparer(&cible, |_| Ok(())).unwrap();
        assert!(!cible.exists());
        let historique = ObrainDB::open_substrate(&cible).unwrap();
        historique.create_node(&["Temoin"]);
        historique.close().unwrap();
        drop(historique);
        let meta = fs::read(cible.join("substrate.meta")).unwrap();
        assert!(matches!(
            reservation.publier(),
            Err(ErreurCreationBase::AvantPublication(Error::Io(e))) if e.kind() == ErrorKind::AlreadyExists
        ));
        assert_eq!(fs::read(cible.join("substrate.meta")).unwrap(), meta);
        let rouverte = ObrainDB::open_existing_current_format(&cible).unwrap();
        assert_eq!(rouverte.node_count(), 1);
        rouverte.close().unwrap();

        let vide = dir.path().join("vide");
        fs::create_dir(&vide).unwrap();
        assert!(matches!(
            ObrainDB::create_new_current_format(&vide),
            Err(ErreurCreationBase::AvantPublication(Error::Io(e))) if e.kind() == ErrorKind::AlreadyExists
        ));
        assert_eq!(fs::read_dir(&vide).unwrap().count(), 0);

        let neuve = dir.path().join("neuve");
        ObrainDB::create_new_current_format(&neuve).unwrap();
        assert_eq!(
            fs::metadata(&neuve).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let db = ObrainDB::open_existing_current_format(&neuve).unwrap();
        assert_eq!(db.node_count(), 0);
        db.close().unwrap();
    }

    #[test]
    fn lechec_de_synchronisation_apres_rename_identifie_la_base_publiee() {
        let dir = tempfile::tempdir().unwrap();
        let cible = dir.path().join("base");
        let creation = Creation::preparer(&cible, |_| Ok(())).unwrap();
        let erreur = creation
            .publier_avec(|_, _| Err(io::Error::from_raw_os_error(libc::EIO)))
            .unwrap_err();
        assert!(matches!(
            erreur,
            ErreurCreationBase::PublieeMaisNonConfirmee(e) if e.raw_os_error() == Some(libc::EIO)
        ));
        let db = ObrainDB::open_existing_current_format(&cible).unwrap();
        assert_eq!(db.node_count(), 0);
        db.close().unwrap();
    }

    #[test]
    fn le_fichier_applicatif_est_publie_avec_la_base() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let cible = dir.path().join("base");
        ObrainDB::create_new_current_format_with(&cible, |base| {
            assert!(!cible.exists());
            let mut fichier = File::create(base.join("marqueur-applicatif"))?;
            fichier.write_all(b"schema=1")?;
            fichier.sync_all()?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            fs::read(cible.join("marqueur-applicatif")).unwrap(),
            b"schema=1"
        );
        ObrainDB::open_existing_current_format(&cible)
            .unwrap()
            .close()
            .unwrap();
    }

    #[test]
    fn lerreur_du_callback_ne_publie_rien() {
        let dir = tempfile::tempdir().unwrap();
        let cible = dir.path().join("base");
        let erreur = ObrainDB::create_new_current_format_with(&cible, |base| {
            fs::write(base.join("marqueur-incomplet"), b"temporaire")?;
            Err(io::Error::from_raw_os_error(libc::EIO).into())
        })
        .unwrap_err();
        assert!(matches!(
            erreur,
            ErreurCreationBase::AvantPublication(Error::Io(e))
                if e.raw_os_error() == Some(libc::EIO)
        ));
        assert!(!cible.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
