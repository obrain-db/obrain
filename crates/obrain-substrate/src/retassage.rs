//! Réécrire au plus serré la zone de propriétés d'une base (obrain-db/obrain#181).
//!
//! Une base écrite avant les unités de 512 octets (`unite.rs`), ou remplie par un import en lot,
//! donne une page de 4 Kio à chaque nœud, presque toujours vide : 30 Go pour 6 Go de valeurs
//! sur une base de 4 millions de nœuds. Lire une propriété de tous les nœuds, c'est alors lire
//! 30 Go. Le format des unités est celui de toute écriture d'aujourd'hui ; il ne manquait que
//! de quoi y porter l'existant.
//!
//! La source n'est jamais modifiée. La copie se fait à côté, sous un nom provisoire, se relit
//! en entier contre la source, et ne prend son nom qu'à la fin : tuée en route, elle laisse un
//! répertoire `….partiel` à effacer.

use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};

use obrain_common::types::{EdgeId, NodeId, PropertyMap, Value};
use obrain_common::utils::hash::{FxHashMap, FxHashSet};
use obrain_core::graph::traits::GraphStore;

use crate::error::{SubstrateError, SubstrateResult};
use crate::file::{SubstrateFile, acquerir_verrou_repertoire, zone};
use crate::page::{OwnerKind, PAGE_SIZE, PropertyEntry, PropertyPage};
use crate::props_zone::{PROPS_V2_FILENAME, PropsZone};
use crate::record::{EdgeRecord, NodeRecord, U48};
use crate::store::SubstrateStore;
use crate::unite::{
    CarrierControl, SLOT_PAYLOAD_SIZE, SLOTS_UTILISABLES_PAR_CARRIER, SlotPage, UNITE_SIZE,
    encode_slot,
};

/// Ce que [`retasser`] a fait.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Retassage {
    /// Nœuds dont les propriétés ont été réécrites.
    pub noeuds: u64,
    /// Relations dont les propriétés ont été réécrites.
    pub relations: u64,
    /// Longueur de la zone de propriétés, en octets, avant et après.
    pub octets: (u64, u64),
}

/// Copie la base `source` dans `destination`, la zone de propriétés réécrite au plus serré.
///
/// `destination` ne doit pas exister. `source` ne doit être ouverte par personne, et reste telle
/// quelle. Chaque nœud et chaque relation de la copie sont relus contre elle.
///
/// # Errors
///
/// `source` ouverte ailleurs ou d'un format à migrer d'abord, `destination` déjà là, un essai
/// interrompu à effacer, une erreur de disque, ou une relecture qui diffère.
pub fn retasser(source: &Path, destination: &Path) -> SubstrateResult<Retassage> {
    let partiel = nom_provisoire(destination)?;
    for present in [destination, &partiel] {
        if present.exists() {
            return Err(refus(format!("{} existe déjà", present.display())));
        }
    }
    let bilan = preparer(source, &partiel).inspect_err(|_| {
        // Le nôtre : il n'existait pas avant cet appel.
        let _ = std::fs::remove_dir_all(&partiel);
    })?;
    std::fs::rename(&partiel, destination)?;
    if let Some(parent) = destination.parent().filter(|p| !p.as_os_str().is_empty()) {
        synchroniser_repertoire(parent)?;
    }
    Ok(bilan)
}

fn preparer(source: &Path, partiel: &Path) -> SubstrateResult<Retassage> {
    {
        let verrou = source.join(zone::DIR_LOCK);
        let seul = acquerir_verrou_repertoire(source, &verrou, true, false)?;
        // Dans un même processus, le verrou se partage au lieu d'exclure.
        if std::sync::Arc::strong_count(&seul) > 1 {
            return Err(refus(format!("{} est ouverte", source.display())));
        }
        copier(source, partiel)?;
    }
    vider_le_journal(partiel)?;
    let bilan = reecrire(partiel)?;
    comparer(source, partiel)?;
    Ok(bilan)
}

fn refus(raison: String) -> SubstrateError {
    SubstrateError::Internal(format!("retassage : {raison}"))
}

fn nom_provisoire(destination: &Path) -> SubstrateResult<PathBuf> {
    let nom = (destination.file_name())
        .ok_or_else(|| refus(format!("{} n'est pas un nom", destination.display())))?;
    let mut nom = nom.to_os_string();
    nom.push(".partiel");
    Ok(destination.with_file_name(nom))
}

/// Un répertoire ne s'ouvre pas partout : là où il ne s'ouvre pas, le système n'a rien à vider.
fn synchroniser_repertoire(repertoire: &Path) -> SubstrateResult<()> {
    if cfg!(unix) {
        std::fs::File::open(repertoire)?.sync_all()?;
    }
    Ok(())
}

fn copier(source: &Path, destination: &Path) -> SubstrateResult<()> {
    std::fs::create_dir(destination)?;
    for entree in std::fs::read_dir(source)? {
        let entree = entree?;
        if entree.file_type()?.is_file() {
            // Une copie sur écriture là où le système de fichiers sait en faire.
            std::fs::copy(entree.path(), destination.join(entree.file_name()))?;
        }
    }
    Ok(())
}

/// Rejoue le journal de la copie et le tronque : ses trames portent des adresses de pages, qui
/// ne désigneront plus rien.
fn vider_le_journal(base: &Path) -> SubstrateResult<()> {
    {
        let store = SubstrateStore::open(base)?;
        if store.porte_des_proprietes_heritees() {
            return Err(refus(
                "des propriétés sont encore dans l'ancien fichier ; ouvrir la base en écriture \
                 et la fermer, ou lancer `obrain-migrate --finalize-v2`"
                    .into(),
            ));
        }
        store.checkpoint()?;
    }
    let journal = crate::wal_io::WalReader::open(base.join(zone::WAL))?;
    for trame in journal.iter_from(0) {
        let (trame, position, _) = trame?;
        if !matches!(
            trame.payload,
            crate::wal::WalPayload::Checkpoint { .. } | crate::wal::WalPayload::NoOp
        ) {
            return Err(refus(format!(
                "le journal n'est pas vide après un point de reprise (octet {position}, {:?})",
                trame.payload.kind()
            )));
        }
    }
    Ok(())
}

/// Réécrit les chaînes de propriétés d'une base fermée, au journal vide.
fn reecrire(base: &Path) -> SubstrateResult<Retassage> {
    let sub = SubstrateFile::open(base)?;
    let ancienne = PropsZone::open(&sub)?;
    let provisoire = base.join("substrate.props.v2.serree");
    let mut serree = ZoneSerree::creer(&provisoire)?;
    let mut bilan = Retassage::default();

    let mut noeuds = sub.open_zone(crate::file::Zone::Nodes)?;
    for (slot, noeud) in fiches::<NodeRecord>(noeuds.as_slice_mut()).enumerate() {
        let vivant = noeud.is_allocated() && !noeud.is_tombstoned();
        let tete = noeud.first_prop_off.to_u64();
        let nouvelle = serree.deplacer(&ancienne, tete, vivant, slot, OwnerKind::Node)?;
        noeud.first_prop_off = U48::from_u64(nouvelle);
        bilan.noeuds += u64::from(nouvelle != 0);
    }
    noeuds.msync()?;

    let mut relations = sub.open_zone(crate::file::Zone::Edges)?;
    for (slot, relation) in fiches::<EdgeRecord>(relations.as_slice_mut()).enumerate() {
        let tete = relation.first_prop_off.to_u64();
        let vivante = !relation.is_tombstoned();
        let nouvelle = serree.deplacer(&ancienne, tete, vivante, slot, OwnerKind::Edge)?;
        relation.first_prop_off = U48::from_u64(nouvelle);
        bilan.relations += u64::from(nouvelle != 0);
    }
    relations.msync()?;

    bilan.octets = (ancienne.props_len(), serree.terminer()?);
    drop((ancienne, noeuds, relations, sub));
    std::fs::rename(&provisoire, base.join(PROPS_V2_FILENAME))?;
    // Il retient jusqu'où les pages étaient allouées, et se refait depuis les zones.
    let borne = base.join(crate::borne_allocation::FILENAME_BORNE_ALLOCATION);
    if borne.exists() {
        std::fs::remove_file(borne)?;
    }
    synchroniser_repertoire(base)?;
    Ok(bilan)
}

/// Les fiches d'une zone, sans le reste que laisse sa croissance. Une zone vide n'est pas
/// projetée, et son adresse n'est pas alignée.
fn fiches<T: bytemuck::Pod>(zone: &mut [u8]) -> std::slice::IterMut<'_, T> {
    let entieres = zone.len() / size_of::<T>() * size_of::<T>();
    if entieres == 0 {
        return [].iter_mut();
    }
    bytemuck::cast_slice_mut(&mut zone[..entieres]).iter_mut()
}

type Page = [u8; PAGE_SIZE];

/// La nouvelle zone, écrite d'un trait.
struct ZoneSerree {
    fichier: BufWriter<std::fs::File>,
    /// Le numéro de la première page de `en_attente`.
    premiere: u32,
    /// Les pages pas encore écrites : la première est celle dont des unités restent libres.
    en_attente: Vec<Page>,
    /// Les unités prises dans cette première page, celle du contrôle comprise. 0 : aucune page
    /// n'est ouverte.
    prises: u8,
}

/// Combien de pages une page à unités libres retient au plus.
const PAGES_RETENUES: usize = 1_024;

impl ZoneSerree {
    fn creer(chemin: &Path) -> SubstrateResult<Self> {
        let mut fichier = BufWriter::with_capacity(1 << 20, std::fs::File::create_new(chemin)?);
        // La page 0 n'est à personne : une adresse nulle est une chaîne vide.
        fichier.write_all(&[0; PAGE_SIZE])?;
        Ok(Self {
            fichier,
            premiere: 1,
            en_attente: Vec::new(),
            prises: 0,
        })
    }

    /// Porte ici la chaîne `tete` d'`ancienne`, et rend sa nouvelle adresse. Une entité morte
    /// n'en garde pas : son ancienne adresse désignerait la page d'une autre.
    fn deplacer(
        &mut self,
        ancienne: &PropsZone,
        tete: u64,
        vivante: bool,
        slot: usize,
        genre: OwnerKind,
    ) -> SubstrateResult<u64> {
        if tete == 0 || !vivante {
            return Ok(0);
        }
        let (mut valeurs, mut effacees) = (FxHashMap::default(), FxHashSet::default());
        ancienne.collect_live_props_by_key_unite(Some(tete), &mut valeurs, &mut effacees)?;
        let mut entrees: Vec<PropertyEntry> = valeurs.into_values().collect();
        entrees.sort_unstable_by_key(|e| e.prop_key);
        let proprietaire =
            u32::try_from(slot).map_err(|_| refus(format!("emplacement {slot} hors bornes")))?;
        self.poser(proprietaire, genre, &entrees)
    }

    /// Une unité si tout y tient, des pages entières sinon.
    fn poser(
        &mut self,
        proprietaire: u32,
        genre: OwnerKind,
        entrees: &[PropertyEntry],
    ) -> SubstrateResult<u64> {
        if entrees.is_empty() {
            return Ok(0);
        }
        let taille: usize = entrees.iter().map(PropertyEntry::encoded_len).sum();
        if taille <= SLOT_PAYLOAD_SIZE {
            return self.poser_dans_une_unite(proprietaire, genre, entrees);
        }
        let mut tete = 0;
        let mut page = PropertyPage::with_owner(proprietaire, genre);
        for entree in entrees {
            if page.append_entry(entree).is_err() {
                tete = self.ajouter_une_page(&mut page);
                page = PropertyPage::with_owner(proprietaire, genre);
                page.header.next_page = U48::from_u64(tete);
                page.append_entry(entree)
                    .map_err(|e| refus(format!("entrée trop longue pour une page : {e}")))?;
            }
        }
        let derniere = self.ajouter_une_page(&mut page);
        debug_assert_ne!(tete, derniere);
        self.ecrire_ce_qui_est_plein(false)?;
        Ok(derniere)
    }

    fn ajouter_une_page(&mut self, page: &mut PropertyPage) -> u64 {
        page.seal_crc32();
        let numero = u64::from(self.premiere) + self.en_attente.len() as u64;
        self.en_attente
            .push(*bytemuck::from_bytes::<Page>(bytemuck::bytes_of(page)));
        numero
    }

    fn poser_dans_une_unite(
        &mut self,
        proprietaire: u32,
        genre: OwnerKind,
        entrees: &[PropertyEntry],
    ) -> SubstrateResult<u64> {
        if self.prises == 0 {
            self.en_attente.push([0; PAGE_SIZE]);
            self.prises = 1;
        }
        let unite = self.prises;
        let mut contenu = SlotPage::with_owner(proprietaire, genre);
        for entree in entrees {
            contenu
                .append_entry(entree)
                .map_err(|e| refus(format!("unité refusée : {e:?}")))?;
        }
        contenu.seal_crc32();
        let debut = usize::from(unite) * UNITE_SIZE;
        self.en_attente[0][debut..debut + UNITE_SIZE].copy_from_slice(bytemuck::bytes_of(&contenu));
        self.prises += 1;
        let adresse = encode_slot(self.premiere, unite)
            .ok_or_else(|| refus(format!("page {} hors bornes", self.premiere)))?;
        self.ecrire_ce_qui_est_plein(false)?;
        Ok(adresse)
    }

    /// Écrit les pages en attente quand la première n'a plus d'unité libre, ou quand elle en
    /// retient trop. `tout` : quoi qu'il arrive.
    fn ecrire_ce_qui_est_plein(&mut self, tout: bool) -> SubstrateResult<()> {
        let pleine = usize::from(self.prises) > SLOTS_UTILISABLES_PAR_CARRIER;
        let ouverte = self.prises != 0;
        if ouverte && !pleine && !tout && self.en_attente.len() < PAGES_RETENUES {
            return Ok(());
        }
        if ouverte {
            let mut controle = CarrierControl::new();
            controle.nb_unites_utilisees = self.prises;
            controle.seal_crc32();
            let octets = bytemuck::bytes_of(&controle);
            self.en_attente[0][..octets.len()].copy_from_slice(octets);
        }
        for page in &self.en_attente {
            self.fichier.write_all(page)?;
        }
        self.premiere = u32::try_from(self.en_attente.len())
            .ok()
            .and_then(|n| self.premiere.checked_add(n))
            .ok_or_else(|| refus("zone trop longue".into()))?;
        self.en_attente.clear();
        self.prises = 0;
        Ok(())
    }

    /// Rend la longueur écrite.
    fn terminer(mut self) -> SubstrateResult<u64> {
        self.ecrire_ce_qui_est_plein(true)?;
        let fichier =
            (self.fichier.into_inner()).map_err(|e| SubstrateError::Io(e.into_error()))?;
        fichier.sync_all()?;
        Ok(u64::from(self.premiere) * PAGE_SIZE as u64)
    }
}

/// Relit chaque nœud et chaque relation des deux bases, et prépare les index déclarés de la
/// copie, que la réécriture a périmés.
fn comparer(source: &Path, copie: &Path) -> SubstrateResult<()> {
    let source = SubstrateStore::open_read_only(source)?;
    let copie = SubstrateStore::open(copie)?;
    for slot in 1..source.slot_high_water().max(copie.slot_high_water()) {
        let id = NodeId(u64::from(slot));
        let memes = match [&source, &copie].map(|s| GraphStore::get_node(s, id)) {
            [None, None] => true,
            [Some(a), Some(b)] => a.labels == b.labels && identiques(&a.properties, &b.properties),
            _ => false,
        };
        if !memes {
            return Err(refus(format!("le nœud {slot} diffère après réécriture")));
        }
    }
    for slot in 1..source
        .edge_slot_high_water()
        .max(copie.edge_slot_high_water())
    {
        let id = EdgeId(slot);
        let memes = match [&source, &copie].map(|s| GraphStore::get_edge(s, id)) {
            [None, None] => true,
            [Some(a), Some(b)] => {
                (a.src, a.dst, &a.edge_type) == (b.src, b.dst, &b.edge_type)
                    && identiques(&a.properties, &b.properties)
            }
            _ => false,
        };
        if !memes {
            return Err(refus(format!(
                "la relation {slot} diffère après réécriture"
            )));
        }
    }
    copie.preparer_index_egalite();
    copie.checkpoint()?;
    Ok(())
}

fn identiques(a: &PropertyMap, b: &PropertyMap) -> bool {
    // Un `NaN` n'est pas égal à lui-même, et doit pourtant être resté : il se compare écrit.
    let meme = |x: &Value, y: &Value| x == y || format!("{x:?}") == format!("{y:?}");
    a.len() == b.len() && (a.iter()).all(|(cle, x)| b.get(cle).is_some_and(|y| meme(x, y)))
}
