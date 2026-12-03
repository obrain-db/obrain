//! Identité d'écrivain stable (`writer_id`), pour #334.
//!
//! Le `writer_id` identifie UN ÉCRIVAIN — un démon, un import, un banc —
//! pas un store ni un processus : il est tiré une fois, persisté dans
//! `writer.id` dans le répertoire d'état de cet écrivain, et relu à ses
//! démarrages suivants. Il ne remplace pas l'identité de transaction MP-8
//! (`identite_de_processus`, 31 bits, par ouverture) : il sert à attribuer
//! une écriture à son auteur de façon stable, condition d'une règle de
//! convergence (HLC + tie-break).
//!
//! PIÈGE : le répertoire est celui de l'ÉCRIVAIN, jamais celui du store. En
//! écriture partagée, deux processus ouvrent le MÊME répertoire de store ;
//! s'ils y lisaient `writer.id`, ils auraient le même identifiant et l'auteur
//! d'une écriture serait indécidable. C'est pourquoi `SubstrateStore` ne
//! déduit pas de `writer_id` de son chemin : l'appelant le fournit.
//!
//! Le fichier n'est pas un champ de `substrate.meta` : cet en-tête est de
//! taille figée (96 octets), y ajouter un champ imposerait une migration de
//! format — et l'identité d'un écrivain n'appartient de toute façon pas au
//! store.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// Nom du fichier qui porte le `writer_id` dans le répertoire d'état de
/// l'écrivain.
pub const FICHIER_WRITER_ID: &str = "writer.id";

/// Variable d'environnement qui DÉCLARE l'identité d'écrivain d'un processus
/// qui ne tient pas de répertoire d'état ([`EcrivainOuverture::Implicite`]) :
/// décimale, hors valeurs réservées. C'est la voie qui rend l'identité STABLE
/// à travers un redémarrage pour un démon, un import ou un banc.
pub const VAR_ENV_WRITER_ID: &str = "OBRAIN_WRITER_ID";

/// Valeurs qu'un `writer_id` ne doit jamais prendre : elles sont réservées par
/// le mécanisme de transactions (MP-8, `SYSTEM=1`, `INVALID=u64::MAX`).
fn valeur_reservee(id: u64) -> bool {
    id == 0 || id == 1 || id == u64::MAX
}

/// Valide une identité FOURNIE par l'appelant ([`EcrivainOuverture::Id`]) :
/// refuse les valeurs réservées au lieu de les laisser passer.
///
/// 0 n'est pas « l'écrivain numéro zéro », c'est « aucun écrivain » : une
/// estampille d'auteur 0 ne permet pas d'attribuer l'écriture, et la rendre
/// possible en silence serait exactement le repli que ce module interdit.
///
/// # Errors
///
/// `InvalidInput` pour 0, 1 (`SYSTEM` de MP-8) et `u64::MAX` (`INVALID`).
pub fn valider(id: u64) -> io::Result<u64> {
    if valeur_reservee(id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "writer_id {id} : valeur réservée (0 = aucun écrivain, 1 = SYSTEM MP-8, \
                 u64::MAX = INVALID)"
            ),
        ));
    }
    Ok(id)
}

/// Tire un `writer_id` frais, hors valeurs réservées.
fn tirer() -> u64 {
    // wasm32 : ni `std::process::id()` (panique) ni `SystemTime::now()` (aucune
    // horloge) — même source que `domaine_id::tirer`, `getrandom`
    // (`crypto.getRandomValues`).
    #[cfg(target_arch = "wasm32")]
    {
        loop {
            let mut octets = [0u8; 8];
            getrandom::fill(&mut octets)
                .expect("writer_id::tirer : getrandom indisponible sur wasm32");
            let id = u64::from_le_bytes(octets);
            if !valeur_reservee(id) {
                return id;
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        use std::hash::{BuildHasher, Hasher};
        loop {
            // Graine aléatoire par `RandomState`, mêlée à l'horloge et au pid.
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u32(std::process::id());
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            h.write_u128(nanos);
            let id = h.finish();
            if !valeur_reservee(id) {
                return id;
            }
        }
    }
}

/// D'où vient l'identité de l'écrivain qui ouvre un store.
///
/// L'entrée du store est l'INJECTION : `SubstrateStore` ne déduit plus son
/// `writer_id` de son propre répertoire (voir le piège en tête de module). Le
/// store reçoit donc cette valeur d'ouverture, résolue UNE fois par
/// [`resoudre`](Self::resoudre) et portée jusqu'aux estampilles.
///
/// Choix du mécanisme (minimal, cohérent avec `DomaineOuverture`) : un
/// paramètre d'ouverture plutôt qu'un `setter`. Un setter arrive APRÈS la
/// construction — donc après les écritures de reprise d'ouverture — et laisse
/// une fenêtre où le store estampille sans identité ; un paramètre, lui, rend
/// impossible un store dont l'auteur n'est pas résolu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EcrivainOuverture {
    /// Aucun écrivain déclaré par l'appelant : identité tirée UNE fois par
    /// PROCESSUS (donc stable pour toutes les ouvertures de ce processus,
    /// distincte de celle des autres processus), surchargeable par
    /// [`VAR_ENV_WRITER_ID`] pour survivre à un redémarrage.
    ///
    /// C'est un défaut HONNÊTE et non un repli : il ne dérive rien du chemin
    /// du store, et il ne vaut jamais 0. Sa limite est nommée : sans variable
    /// d'environnement ni répertoire d'état, l'identité change au redémarrage
    /// du processus — un écrivain qui doit durer déclare
    /// [`Etat`](Self::Etat) ou [`Id`](Self::Id).
    Implicite,
    /// Répertoire d'ÉTAT de l'écrivain : `writer.id` y est persisté puis relu
    /// ([`writer_id`]). C'est la voie durable, celle qui distingue deux
    /// écrivains qui partagent le répertoire de la base. Le répertoire doit
    /// EXISTER : `writer_id` ne le crée pas (un répertoire absent rend
    /// `NotFound`), parce qu'inventer l'emplacement d'une identité est une
    /// décision de l'appelant, pas un effet de bord de l'ouverture.
    Etat(PathBuf),
    /// Identité déjà résolue et persistée par l'appelant (fichier de
    /// configuration, argument de ligne de commande, autre base…). Validée
    /// ([`valider`]) : les valeurs réservées sont refusées.
    Id(u64),
}

impl EcrivainOuverture {
    /// Résout l'identité à injecter dans le store, une fois par ouverture.
    ///
    /// # Errors
    ///
    /// E/S du répertoire d'état, valeur réservée, ou variable
    /// d'environnement illisible (`Implicite`). Jamais un repli silencieux :
    /// une identité non résoluble fait ÉCHOUER l'ouverture.
    pub fn resoudre(&self) -> io::Result<u64> {
        match self {
            Self::Implicite => implicite(),
            Self::Etat(dir) => writer_id(dir),
            Self::Id(id) => valider(*id),
        }
    }
}

/// Identité implicite : une par PROCESSUS, tirée au premier besoin.
///
/// En `OnceLock` et non « à chaque ouverture » : un processus qui rouvre le
/// même store (l'exocortex le fait toutes les 5 min) est le MÊME écrivain, pas
/// un nouveau à chaque ouverture. Deux processus, eux, tirent deux valeurs
/// distinctes — c'est ce que le répertoire de la base ne savait pas dire.
fn implicite() -> io::Result<u64> {
    static ID: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    if let Some(id) = ID.get() {
        return Ok(*id);
    }
    let id = match std::env::var(VAR_ENV_WRITER_ID) {
        Ok(v) => {
            let n = v.trim().parse::<u64>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{VAR_ENV_WRITER_ID}={v} : décimale attendue"),
                )
            })?;
            valider(n).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{VAR_ENV_WRITER_ID} : {e}"),
                )
            })?
        }
        Err(std::env::VarError::NotPresent) => tirer(),
        Err(e) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{VAR_ENV_WRITER_ID} illisible : {e}"),
            ));
        }
    };
    Ok(*ID.get_or_init(|| id))
}

/// Renvoie le `writer_id` de l'écrivain dont le répertoire d'état est `dir`,
/// en le créant au premier appel. Les appels suivants sur le même répertoire
/// rendent la même valeur : même répertoire = même écrivain, par définition.
///
/// `dir` est le répertoire de l'ÉCRIVAIN, pas celui du store (voir le piège
/// en tête de module). La création écrit `writer.id` dans `dir`.
///
/// # Errors
///
/// Remonte les erreurs d'E/S, et une `InvalidData` si le fichier existant ne
/// fait pas 8 octets ou porte une valeur réservée.
pub fn writer_id(dir: &Path) -> io::Result<u64> {
    let chemin = dir.join(FICHIER_WRITER_ID);
    match std::fs::File::open(&chemin) {
        Ok(mut f) => {
            let mut buf = Vec::with_capacity(8);
            f.read_to_end(&mut buf)?;
            let octets: [u8; 8] = buf.as_slice().try_into().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("writer.id : 8 octets attendus, {} lus", buf.len()),
                )
            })?;
            let id = u64::from_le_bytes(octets);
            if valeur_reservee(id) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("writer.id : valeur réservée {id}"),
                ));
            }
            Ok(id)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let id = tirer();
            // `create_new` : si un autre écrivain l'a créé entre-temps, on ne
            // l'écrase pas, et on relit sa valeur.
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&chemin)
            {
                Ok(mut f) => {
                    f.write_all(&id.to_le_bytes())?;
                    f.sync_all()?;
                    Ok(id)
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => writer_id(dir),
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Critère d'acceptation de l'étape 1 de #334 : deux démarrages du MÊME
    /// écrivain (même répertoire d'état) rendent le même `writer_id`.
    #[test]
    fn meme_repertoire_meme_writer_id() {
        let dir = tempfile::tempdir().unwrap();
        let premier = writer_id(dir.path()).unwrap();
        let second = writer_id(dir.path()).unwrap();
        assert_eq!(premier, second);
        assert!(!valeur_reservee(premier));
    }

    /// Deux écrivains distincts (deux répertoires d'état) reçoivent deux
    /// identités distinctes.
    #[test]
    fn repertoires_distincts_writer_ids_distincts() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        assert_ne!(writer_id(a.path()).unwrap(), writer_id(b.path()).unwrap());
    }

    /// Le scénario de #334 : deux écrivains sur le MÊME store, chacun avec
    /// son répertoire d'état. Ils restent distinguables. Le même test écrit
    /// avec le répertoire du store à la place rendrait un seul identifiant
    /// pour les deux — c'est le piège nommé en tête de module.
    #[test]
    fn deux_ecrivains_sur_le_meme_store_restent_distincts() {
        let store = tempfile::tempdir().unwrap();
        let etat_a = tempfile::tempdir().unwrap();
        let etat_b = tempfile::tempdir().unwrap();
        let a = writer_id(etat_a.path()).unwrap();
        let b = writer_id(etat_b.path()).unwrap();
        assert_ne!(
            a, b,
            "deux écrivains du même store doivent rester distincts"
        );
        // Le répertoire du store ne porte aucun writer.id : il n'en a pas.
        assert!(!store.path().join(FICHIER_WRITER_ID).exists());
    }

    /// Un fichier corrompu (mauvaise taille) est refusé, pas réinterprété.
    #[test]
    fn fichier_corrompu_refuse() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FICHIER_WRITER_ID), b"trop court").unwrap();
        let err = writer_id(dir.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    /// Une valeur réservée stockée sur disque est refusée.
    #[test]
    fn valeur_reservee_refusee() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FICHIER_WRITER_ID), 1u64.to_le_bytes()).unwrap();
        let err = writer_id(dir.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    /// Le répertoire d'état n'existe pas : la lecture rend `NotFound`, puis
    /// `create_new` échoue aussi parce que le parent manque. L'erreur remonte
    /// au lieu qu'un identifiant soit inventé.
    #[test]
    fn repertoire_inexistant_rend_une_erreur() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("pas_la");
        let e = writer_id(&absent).expect_err("un répertoire absent ne porte pas d'identité");
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }

    /// `writer.id` est un RÉPERTOIRE : la lecture échoue autrement qu'en
    /// `NotFound` (EISDIR), et l'erreur remonte telle quelle. Un identifiant
    /// régénéré en silence masquerait un état corrompu — c'est précisément ce
    /// qu'un auteur d'écriture ne doit pas faire.
    #[test]
    fn un_repertoire_a_la_place_du_fichier_rend_une_erreur() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(FICHIER_WRITER_ID)).unwrap();
        let e = writer_id(dir.path()).expect_err("writer.id en répertoire doit être refusé");
        assert_ne!(
            e.kind(),
            io::ErrorKind::NotFound,
            "ce n'est pas l'absence du fichier qui doit remonter"
        );
    }

    /// Une identité FOURNIE est validée, pas avalée : 0 (« aucun écrivain »),
    /// 1 (`SYSTEM` MP-8) et `u64::MAX` (`INVALID`) sont refusés. C'est le
    /// critère (c) de l'injection : le repli 0 ne se réinstalle pas par la
    /// porte de l'appelant.
    #[test]
    fn identite_fournie_reservee_refusee() {
        for interdit in [0u64, 1, u64::MAX] {
            let e = EcrivainOuverture::Id(interdit)
                .resoudre()
                .expect_err("valeur réservée refusée");
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "pour {interdit}");
        }
        assert_eq!(
            EcrivainOuverture::Id(0x00A1_1CE0_0001u64)
                .resoudre()
                .unwrap(),
            0x00A1_1CE0_0001u64,
            "une identité fournie hors valeurs réservées est rendue telle quelle"
        );
    }

    /// Les trois variantes disent la même chose quand l'appelant le veut :
    /// `Etat(dir)` et `Id(writer_id(dir))` rendent le même identifiant, et
    /// deux répertoires d'état distincts restent distincts.
    #[test]
    fn etat_et_id_sont_interchangeables() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let par_etat = EcrivainOuverture::Etat(a.path().to_path_buf())
            .resoudre()
            .unwrap();
        let par_id = EcrivainOuverture::Id(writer_id(a.path()).unwrap())
            .resoudre()
            .unwrap();
        assert_eq!(par_etat, par_id, "Etat(dir) ≡ Id(writer_id(dir))");
        let autre = EcrivainOuverture::Etat(b.path().to_path_buf())
            .resoudre()
            .unwrap();
        assert_ne!(par_etat, autre, "deux répertoires d'état ≠ deux identités");
    }

    /// L'identité implicite est tirée UNE fois par processus : deux résolutions
    /// rendent la même valeur, et elle n'est jamais réservée. (Un processus qui
    /// rouvre sa base est le même écrivain.)
    #[test]
    fn implicite_stable_dans_le_processus_et_jamais_reservee() {
        let premier = EcrivainOuverture::Implicite.resoudre().unwrap();
        let second = EcrivainOuverture::Implicite.resoudre().unwrap();
        assert_eq!(premier, second);
        assert!(!valeur_reservee(premier));
    }

    /// Le chemin de tirage aléatoire (`tirer`) rend une valeur hors des
    /// réservées. Le `OnceCell` — et `VAR_ENV_WRITER_ID` lorsqu'il est
    /// renseigné — court-circuitent ce chemin dès qu'un autre test a initialisé
    /// l'identité implicite ; on l'exerce donc directement, ce qui couvre le
    /// `return id` du tirage (dernière ligne du code neuf non couverte de #481).
    #[test]
    fn tirer_rend_un_id_hors_des_reservees() {
        let id = tirer();
        assert!(!valeur_reservee(id));
    }
}
