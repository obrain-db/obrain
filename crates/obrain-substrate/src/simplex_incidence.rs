//! Zone `SimplexIncidence` — incidence sommet→simplexes (T4, décision
//! 2d461b89, spec 271180c3 §2).
//!
//! L'équivalent natif d'`idx_hyperedge_members_node` de cbm : pour chaque
//! slot de nœud, la liste des `simplex_id` dont il est membre, lisible en
//! O(degré simplicial) — jamais de scan global.
//!
//! ## Disposition
//!
//! `substrate.simplex_incidence` ([`crate::file::Zone::SimplexIncidence`]) —
//! répertoire PLAT indexé par slot de nœud (croissance triviale, comme la
//! zone nodes) :
//!
//! ```text
//!   0..64      en-tête (magic "SPXI", version)
//!   64..       entrées 16 B par slot : { head U48, tail U48, count u32 }
//!              head/tail = offset OCTET de BLOC dans le side-car postings
//!              (0 = aucun — le premier bloc réel vit à 4104)
//! ```
//!
//! `substrate.simplex_postings` (side-car nommé,
//! [`SIMPLEX_POSTINGS_FILENAME`]) — pages 4 KiB à CRC32, découpées en
//! BLOCS de 32 octets chaînés par U48 (discipline props_zone : pages 4 KiB,
//! CRC32, chaînage U48 — mais le grain d'allocation est le bloc, pas la
//! page : un nœud au degré simplicial 1 coûte 32 B, pas 4 Kio ; c'est ce
//! qui tient le budget de la décision, ~8 B amortis par posting sur la
//! distribution de référence) :
//!
//! ```text
//!   0..4096      en-tête du side-car (magic "SPXP", version,
//!                next_block_off u64, octet 16 = reconstruction en cours)
//!   4096..       pages de 4096 octets :
//!                  0..4    magic de page "SXPG"
//!                  4..8    crc32 (sur les octets 0..4 ++ 8..4096)
//!                  8..4072 127 blocs de 32 octets :
//!                            0..6   next (U48, offset octet du bloc
//!                                   suivant de la chaîne, 0 = fin)
//!                            6      used (u8, entrées occupées, ≤ 6)
//!                            7      réservé
//!                            8..32  6 entrées simplex_id u32 LE
//!                  4072..4096 remplissage
//! ```
//!
//! ## Sémantique
//!
//! Les postings sont APPEND-ONLY : le tombstone d'un simplexe ne retire pas
//! son id des chaînes — la lecture filtre contre le répertoire
//! (`SimplexDir`), et [`SimplexIncidenceZone::compact_postings`] réécrit
//! les chaînes sans les morts (ordre des nœuds croissant, déterministe —
//! I4). Un id vivant trouvé dans la chaîne d'un nœud contient toujours ce
//! nœud : les postings ne sont posés que pour les membres réels, et
//! l'ensemble des membres d'un id vivant ne change jamais (la clé EST la
//! liste triée des membres).

use crate::error::{SubstrateError, SubstrateResult};
use crate::file::ZoneFile;
use crate::record::{SimplexRecord, U48};
use crate::simplex_zone::{self, SimplexDirZone, SimplexHeapZone, SimplexId};
use crate::writer::ensure_room;

/// Nom du side-car des pages de postings.
pub const SIMPLEX_POSTINGS_FILENAME: &str = "substrate.simplex_postings";

/// Magic de la zone répertoire d'incidence : `b"SPXI"`.
pub const SIMPLEX_INCIDENCE_MAGIC: u32 = u32::from_le_bytes(*b"SPXI");
/// Magic du side-car postings : `b"SPXP"`.
pub const SIMPLEX_POSTINGS_MAGIC: u32 = u32::from_le_bytes(*b"SPXP");
/// Magic d'une page de postings : `b"SXPG"`.
pub const POSTING_PAGE_MAGIC: u32 = u32::from_le_bytes(*b"SXPG");
/// Version on-disk courante.
pub const SIMPLEX_INCIDENCE_VERSION: u32 = 1;

/// Taille de l'en-tête du répertoire (octets).
pub const INCIDENCE_HEADER_SIZE: usize = 64;
/// Taille d'une entrée de répertoire : head U48 + tail U48 + count u32.
pub const INCIDENCE_ENTRY_SIZE: usize = 16;

/// Taille d'une page de postings.
pub const POSTING_PAGE_SIZE: usize = 4096;
/// En-tête de page : magic + crc.
pub const POSTING_PAGE_HEADER: usize = 8;
/// Taille d'un bloc de postings.
pub const POSTING_BLOCK_SIZE: usize = 32;
/// En-tête de bloc : next U48 + used u8 + réservé u8.
pub const POSTING_BLOCK_HEADER: usize = 8;
/// Entrées u32 par bloc.
pub const POSTINGS_PER_BLOCK: usize = (POSTING_BLOCK_SIZE - POSTING_BLOCK_HEADER) / 4;
/// Blocs par page.
pub const BLOCKS_PER_PAGE: usize = (POSTING_PAGE_SIZE - POSTING_PAGE_HEADER) / POSTING_BLOCK_SIZE;
/// Offset de la première page dans le side-car (l'en-tête du fichier occupe
/// la première tranche de 4 KiB ; l'offset 0 sert de sentinelle « aucun »).
pub const POSTING_REGION_OFFSET: usize = 4096;
/// Offset du premier bloc allouable.
pub const FIRST_BLOCK_OFFSET: u64 = (POSTING_REGION_OFFSET + POSTING_PAGE_HEADER) as u64;

// Réservé (zéro) dans un index achevé. Un rejeu interrompu doit reprendre
// la reconstruction même si les CRC des pages déjà refaites sont valides.
const RECONSTRUCTION: usize = 16;

/// Entrée de répertoire décodée.
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
pub struct IncidenceEntry {
    pub head: u64,
    pub tail: u64,
    pub count: u32,
}

/// Opérations sur la paire (répertoire d'incidence, side-car postings).
/// Stateless — les fichiers de zone portent tout l'état persistant.
pub struct SimplexIncidenceZone;

impl SimplexIncidenceZone {
    // ---- répertoire -------------------------------------------------------

    pub fn init_dir(zf: &mut ZoneFile) -> SubstrateResult<()> {
        if (zf.len() as usize) < INCIDENCE_HEADER_SIZE {
            ensure_room(zf, INCIDENCE_HEADER_SIZE + (INCIDENCE_ENTRY_SIZE << 8), 0)?;
            let slice = zf.as_slice_mut();
            slice[..4].copy_from_slice(&SIMPLEX_INCIDENCE_MAGIC.to_le_bytes());
            slice[4..8].copy_from_slice(&SIMPLEX_INCIDENCE_VERSION.to_le_bytes());
            for b in &mut slice[8..INCIDENCE_HEADER_SIZE] {
                *b = 0;
            }
            return Ok(());
        }
        Self::validate_dir(zf)
    }

    fn validate_dir(zf: &ZoneFile) -> SubstrateResult<()> {
        let slice = zf.as_slice();
        if u32::from_le_bytes(slice[0..4].try_into().unwrap()) != SIMPLEX_INCIDENCE_MAGIC {
            return Err(SubstrateError::BadMagic);
        }
        let version = u32::from_le_bytes(slice[4..8].try_into().unwrap());
        if version != SIMPLEX_INCIDENCE_VERSION {
            return Err(SubstrateError::UnsupportedVersion(
                version,
                SIMPLEX_INCIDENCE_VERSION,
            ));
        }
        Ok(())
    }

    /// Lit l'entrée du slot `node`. `None` si le répertoire ne couvre pas
    /// encore ce slot (jamais aucun posting).
    pub fn entry(zf: &ZoneFile, node: u32) -> SubstrateResult<Option<IncidenceEntry>> {
        if (zf.len() as usize) < INCIDENCE_HEADER_SIZE {
            return Ok(None);
        }
        Self::validate_dir(zf)?;
        let off = INCIDENCE_HEADER_SIZE + node as usize * INCIDENCE_ENTRY_SIZE;
        let slice = zf.as_slice();
        if off + INCIDENCE_ENTRY_SIZE > slice.len() {
            return Ok(None);
        }
        let mut h = [0u8; 6];
        h.copy_from_slice(&slice[off..off + 6]);
        let mut t = [0u8; 6];
        t.copy_from_slice(&slice[off + 6..off + 12]);
        let count = u32::from_le_bytes(slice[off + 12..off + 16].try_into().unwrap());
        Ok(Some(IncidenceEntry {
            head: U48(h).to_u64(),
            tail: U48(t).to_u64(),
            count,
        }))
    }

    fn write_entry(zf: &mut ZoneFile, node: u32, e: IncidenceEntry) -> SubstrateResult<()> {
        Self::init_dir(zf)?;
        let off = INCIDENCE_HEADER_SIZE + node as usize * INCIDENCE_ENTRY_SIZE;
        ensure_room(zf, off + INCIDENCE_ENTRY_SIZE, 1 << 20)?;
        let slice = zf.as_slice_mut();
        slice[off..off + 6].copy_from_slice(&U48::from_u64(e.head).0);
        slice[off + 6..off + 12].copy_from_slice(&U48::from_u64(e.tail).0);
        slice[off + 12..off + 16].copy_from_slice(&e.count.to_le_bytes());
        Ok(())
    }

    // ---- side-car postings ------------------------------------------------

    pub fn init_posts(zf: &mut ZoneFile) -> SubstrateResult<()> {
        if (zf.len() as usize) < POSTING_REGION_OFFSET {
            ensure_room(zf, POSTING_REGION_OFFSET, 0)?;
            let slice = zf.as_slice_mut();
            slice[..4].copy_from_slice(&SIMPLEX_POSTINGS_MAGIC.to_le_bytes());
            slice[4..8].copy_from_slice(&SIMPLEX_INCIDENCE_VERSION.to_le_bytes());
            slice[8..16].copy_from_slice(&FIRST_BLOCK_OFFSET.to_le_bytes());
            for b in &mut slice[16..64] {
                *b = 0;
            }
            return Ok(());
        }
        Self::validate_posts(zf)
    }

    fn validate_posts(zf: &ZoneFile) -> SubstrateResult<()> {
        let slice = zf.as_slice();
        if u32::from_le_bytes(slice[0..4].try_into().unwrap()) != SIMPLEX_POSTINGS_MAGIC {
            return Err(SubstrateError::BadMagic);
        }
        let version = u32::from_le_bytes(slice[4..8].try_into().unwrap());
        if version != SIMPLEX_INCIDENCE_VERSION {
            return Err(SubstrateError::UnsupportedVersion(
                version,
                SIMPLEX_INCIDENCE_VERSION,
            ));
        }
        Ok(())
    }

    /// Offset octet où le prochain bloc sera alloué.
    fn next_block_off(zf: &ZoneFile) -> SubstrateResult<u64> {
        Self::validate_posts(zf)?;
        Ok(u64::from_le_bytes(zf.as_slice()[8..16].try_into().unwrap()))
    }

    fn set_next_block_off(zf: &mut ZoneFile, off: u64) {
        zf.as_slice_mut()[8..16].copy_from_slice(&off.to_le_bytes());
    }

    /// Début de la page 4 KiB contenant l'offset `off`.
    #[inline]
    fn page_of(off: u64) -> u64 {
        off & !(POSTING_PAGE_SIZE as u64 - 1)
    }

    /// Alloue un bloc vierge (bump-allocateur : les blocs se suivent dans
    /// les pages ; une page neuve est initialisée au passage) et retourne
    /// son offset octet.
    fn alloc_block(zf: &mut ZoneFile) -> SubstrateResult<u64> {
        Self::init_posts(zf)?;
        let off = Self::next_block_off(zf)?;
        let page = Self::page_of(off);
        ensure_room(zf, (page as usize) + POSTING_PAGE_SIZE, 1 << 20)?;
        if off == page + POSTING_PAGE_HEADER as u64 {
            // Première allocation dans cette page : poser magic + CRC.
            let p = &mut zf.as_slice_mut()[page as usize..page as usize + POSTING_PAGE_SIZE];
            p.fill(0);
            p[0..4].copy_from_slice(&POSTING_PAGE_MAGIC.to_le_bytes());
            Self::stamp_crc(zf, page);
        }
        // Prochain bloc : dans la même page s'il reste de la place, sinon
        // au premier bloc de la page suivante.
        let mut next = off + POSTING_BLOCK_SIZE as u64;
        if next + POSTING_BLOCK_SIZE as u64 > page + POSTING_PAGE_SIZE as u64 {
            next = page + POSTING_PAGE_SIZE as u64 + POSTING_PAGE_HEADER as u64;
        }
        Self::set_next_block_off(zf, next);
        Ok(off)
    }

    /// `off` est-il le début d'un bloc déjà alloué ? `fin` est le curseur
    /// d'allocation : tout bloc alloué est en deçà.
    fn est_un_bloc_alloue(off: u64, fin: u64) -> bool {
        let dans_la_page = off.wrapping_sub(Self::page_of(off) + POSTING_PAGE_HEADER as u64);
        (FIRST_BLOCK_OFFSET..fin).contains(&off)
            && off >= Self::page_of(off) + POSTING_PAGE_HEADER as u64
            && dans_la_page.is_multiple_of(POSTING_BLOCK_SIZE as u64)
            && dans_la_page / (POSTING_BLOCK_SIZE as u64) < BLOCKS_PER_PAGE as u64
    }

    /// Recalcule et écrit le CRC32 d'une page (octets 0..4 ++ 8..4096).
    fn stamp_crc(zf: &mut ZoneFile, page_off: u64) {
        let crc = {
            let page = &zf.as_slice()[page_off as usize..page_off as usize + POSTING_PAGE_SIZE];
            let mut h = crc32fast::Hasher::new();
            h.update(&page[0..4]);
            h.update(&page[8..POSTING_PAGE_SIZE]);
            h.finalize()
        };
        zf.as_slice_mut()[page_off as usize + 4..page_off as usize + 8]
            .copy_from_slice(&crc.to_le_bytes());
    }

    /// Valide magic + CRC de la page portant le bloc, puis lit l'en-tête du
    /// bloc : `(used, next)`.
    fn check_block(zf: &ZoneFile, block_off: u64) -> SubstrateResult<(usize, u64)> {
        let slice = zf.as_slice();
        let page = Self::page_of(block_off) as usize;
        if page + POSTING_PAGE_SIZE > slice.len() {
            return Err(SubstrateError::WalBadFrame(format!(
                "bloc de postings hors zone : off={block_off} len={}",
                slice.len()
            )));
        }
        let p = &slice[page..page + POSTING_PAGE_SIZE];
        if u32::from_le_bytes(p[0..4].try_into().unwrap()) != POSTING_PAGE_MAGIC {
            return Err(SubstrateError::WalBadFrame(format!(
                "page de postings sans magic à l'offset {page}"
            )));
        }
        let claimed = u32::from_le_bytes(p[4..8].try_into().unwrap());
        let actual = {
            let mut h = crc32fast::Hasher::new();
            h.update(&p[0..4]);
            h.update(&p[8..POSTING_PAGE_SIZE]);
            h.finalize()
        };
        if claimed != actual {
            return Err(SubstrateError::WalCrcMismatch { claimed, actual });
        }
        let b = block_off as usize;
        let mut n = [0u8; 6];
        n.copy_from_slice(&slice[b..b + 6]);
        let used = slice[b + 6] as usize;
        Ok((used, U48(n).to_u64()))
    }

    // ---- opérations -------------------------------------------------------

    /// Poste `id` dans la chaîne du nœud `node`. O(1) amorti : l'entrée de
    /// répertoire pointe le bloc de queue.
    pub fn append(
        inc: &mut ZoneFile,
        posts: &mut ZoneFile,
        node: u32,
        id: SimplexId,
    ) -> SubstrateResult<()> {
        Self::verifier_disponible(posts)?;
        Self::append_interne(inc, posts, node, id)
    }

    fn append_interne(
        inc: &mut ZoneFile,
        posts: &mut ZoneFile,
        node: u32,
        id: SimplexId,
    ) -> SubstrateResult<()> {
        Self::init_dir(inc)?;
        Self::init_posts(posts)?;
        let mut e = Self::entry(inc, node)?.unwrap_or_default();

        let block_off = if e.head == 0 {
            let b = Self::alloc_block(posts)?;
            e.head = b;
            e.tail = b;
            b
        } else {
            let (mut used, mut next) = Self::check_block(posts, e.tail)?;
            // La queue du répertoire a un suivant : une écriture s'est arrêtée
            // après avoir chaîné un bloc neuf et avant d'écrire le répertoire
            // (obrain#627). Écraser ce lien détacherait le bloc, et le posting
            // qu'il porte peut-être déjà. La vraie queue est au bout des liens.
            if next != 0 {
                let fin = Self::next_block_off(posts)?;
                let mut pas = (fin / POSTING_BLOCK_SIZE as u64).max(1);
                while next != 0 {
                    if pas == 0 || !Self::est_un_bloc_alloue(next, fin) {
                        return Err(SubstrateError::WalBadFrame(format!(
                            "chaîne de postings du nœud {node} : le lien vers {next} \
                             ne mène pas à un bloc de cette chaîne"
                        )));
                    }
                    pas -= 1;
                    e.tail = next;
                    (used, next) = Self::check_block(posts, next)?;
                    // Ce que ce bloc porte n'était pas compté.
                    e.count += used as u32;
                }
            }
            if used >= POSTINGS_PER_BLOCK {
                let b = Self::alloc_block(posts)?;
                // Chaîner l'ancienne queue vers la neuve.
                let old = e.tail as usize;
                posts.as_slice_mut()[old..old + 6].copy_from_slice(&U48::from_u64(b).0);
                Self::stamp_crc(posts, Self::page_of(e.tail));
                e.tail = b;
                b
            } else {
                e.tail
            }
        };

        let (used, _next) = Self::check_block(posts, block_off)?;
        let b = block_off as usize;
        {
            let slice = posts.as_slice_mut();
            let slot = b + POSTING_BLOCK_HEADER + used * 4;
            slice[slot..slot + 4].copy_from_slice(&id.to_le_bytes());
            slice[b + 6] = (used + 1) as u8;
        }
        Self::stamp_crc(posts, Self::page_of(block_off));
        e.count += 1;
        Self::write_entry(inc, node, e)
    }

    /// Poste `id` dans `node` seulement s'il n'y figure pas déjà. Réservé au
    /// REJEU : après un kill -9 au milieu de la pose des postings d'un
    /// simplexe, le record du répertoire est présent et les postings sont
    /// partiels. Le rejeu doit compléter sans dupliquer. Coût O(degré) : jamais
    /// sur le chemin d'écriture en direct.
    pub fn ensure_posted(
        inc: &mut ZoneFile,
        posts: &mut ZoneFile,
        node: u32,
        id: SimplexId,
    ) -> SubstrateResult<()> {
        if Self::postings(inc, posts, node)?.contains(&id) {
            return Ok(());
        }
        Self::append(inc, posts, node, id)
    }

    /// Liste BRUTE des postings du nœud (ids tombstonés compris — le
    /// filtrage de vie appartient à l'appelant, qui tient le répertoire
    /// des simplexes). O(degré simplicial du nœud).
    pub fn postings(
        inc: &ZoneFile,
        posts: &ZoneFile,
        node: u32,
    ) -> SubstrateResult<Vec<SimplexId>> {
        Self::verifier_disponible(posts)?;
        let Some(e) = Self::entry(inc, node)? else {
            return Ok(Vec::new());
        };
        if e.head == 0 {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(e.count as usize);
        let mut block_off = e.head;
        while block_off != 0 {
            let (used, next) = Self::check_block(posts, block_off)?;
            let start = block_off as usize + POSTING_BLOCK_HEADER;
            let slice = posts.as_slice();
            for i in 0..used {
                out.push(u32::from_le_bytes(
                    slice[start + i * 4..start + i * 4 + 4].try_into().unwrap(),
                ));
            }
            block_off = next;
        }
        Ok(out)
    }

    /// Si le dernier bloc d'une page est en cours de publication, le
    /// curseur désigne déjà la page suivante. Sans lien vers ce bloc, le
    /// rejeu incrémental sauterait la page où l'écriture a été interrompue.
    pub(crate) fn verifier_fin(posts: &ZoneFile) -> SubstrateResult<()> {
        if posts.is_empty() {
            return Ok(());
        }
        if posts.len() < POSTING_REGION_OFFSET as u64 {
            return Err(SubstrateError::WalBadFrame(
                "en-tête de postings tronqué".into(),
            ));
        }
        let suivant = Self::next_block_off(posts)?;
        if suivant > FIRST_BLOCK_OFFSET
            && suivant % POSTING_PAGE_SIZE as u64 == POSTING_PAGE_HEADER as u64
        {
            Self::check_block(posts, suivant - POSTING_PAGE_SIZE as u64)?;
        }
        Ok(())
    }

    pub(crate) fn reconstruction_en_cours(posts: &ZoneFile) -> bool {
        posts.as_slice().get(RECONSTRUCTION) == Some(&1)
    }

    fn verifier_disponible(posts: &ZoneFile) -> SubstrateResult<()> {
        if Self::reconstruction_en_cours(posts) {
            return Err(SubstrateError::WalBadFrame(
                "reconstruction de l'incidence simpliciale interrompue, rejeu requis".into(),
            ));
        }
        Ok(())
    }

    /// Une page de postings peut porter les chaînes de 127 nœuds, y compris
    /// ceux d'avant le checkpoint. Sa seule source de reconstruction est le
    /// répertoire entier, une fois les états absolus du WAL appliqués.
    pub(crate) fn reconstruire(
        dir: &ZoneFile,
        heap: &ZoneFile,
        inc: &mut ZoneFile,
        posts: &mut ZoneFile,
    ) -> SubstrateResult<()> {
        let fin = SimplexDirZone::high_water(dir)?;
        if fin as usize
            > (dir.as_slice().len() - simplex_zone::SIMPLEX_HEADER_SIZE) / SimplexRecord::SIZE
        {
            return Err(SubstrateError::WalBadFrame(
                "répertoire simplicial tronqué".into(),
            ));
        }
        // Valider avant de remplacer quoi que ce soit. Deux parcours pour
        // ne conserver en mémoire que les membres d'un seul simplexe.
        for id in 0..fin {
            Self::membres_vivants(dir, heap, id)?;
        }
        Self::init_dir(inc)?;
        Self::init_posts(posts)?;
        posts.as_slice_mut()[RECONSTRUCTION] = 1;
        posts.msync()?;
        posts.fsync()?;

        inc.as_slice_mut()[INCIDENCE_HEADER_SIZE..].fill(0);
        // alloc_block initialise à zéro chaque page au premier bloc utilisé.
        Self::set_next_block_off(posts, FIRST_BLOCK_OFFSET);
        for id in 0..fin {
            for membre in Self::membres_vivants(dir, heap, id)? {
                Self::append_interne(inc, posts, membre, id)?;
            }
        }
        // Persister aussi les records qui viennent d'être matérialisés.
        // Sans eux le prochain rejeu doublerait leurs postings.
        for zone in [dir, heap, &*inc, &*posts] {
            zone.msync()?;
            zone.fsync()?;
        }
        posts.as_slice_mut()[RECONSTRUCTION] = 0;
        posts.msync()?;
        posts.fsync()
    }

    fn membres_vivants(
        dir: &ZoneFile,
        heap: &ZoneFile,
        id: SimplexId,
    ) -> SubstrateResult<Vec<u32>> {
        let invalide = || {
            SubstrateError::WalBadFrame(format!(
                "simplexe {id} incohérent pendant la reconstruction de l'incidence"
            ))
        };
        let rec = SimplexDirZone::read(dir, id)?.ok_or_else(invalide)?;
        if rec.is_tombstoned() {
            // Le compactage peut déjà avoir réutilisé son emplacement.
            return Ok(Vec::new());
        }
        simplex_zone::validate_flags(rec.kind, rec.flags)?;
        let n = usize::from(rec.member_count);
        let membres = if rec.is_hyperedge() {
            let fin =
                rec.payload_off() + u64::from(rec.member_count) * 4 + u64::from(rec.props_len());
            if fin > SimplexHeapZone::payload_used(heap)?
                || fin > heap.len() - simplex_zone::SIMPLEX_HEADER_SIZE as u64
            {
                return Err(invalide());
            }
            // Seuls les membres sont nécessaires, pas les propriétés.
            SimplexHeapZone::read_snapshot(heap, rec.payload_off(), n, 0)?.0
        } else {
            if rec.type_id != 0 || n > SimplexRecord::INLINE_MAX_MEMBERS {
                return Err(invalide());
            }
            rec.inline_members()
        };
        let (stockes, tries) = simplex_zone::canonicalize_members(rec.kind, rec.flags, &membres)?;
        if membres != stockes
            || (rec.is_hyperedge()
                && rec.stored_key_hash() != simplex_zone::key_hash_members(&tries))
        {
            return Err(invalide());
        }
        Ok(membres)
    }

    /// Réécrit TOUTES les chaînes en ne gardant que les postings pour
    /// lesquels `garder(node, id)` est vrai. Ordre déterministe (nœuds
    /// croissants, postings dans leur ordre d'origine) — I4. La région de
    /// pages est zéro-remplie puis réallouée séquentiellement.
    pub fn compact_postings(
        inc: &mut ZoneFile,
        posts: &mut ZoneFile,
        garder: impl Fn(u32, SimplexId) -> bool,
    ) -> SubstrateResult<()> {
        Self::verifier_disponible(posts)?;
        if (inc.len() as usize) < INCIDENCE_HEADER_SIZE {
            return Ok(());
        }
        Self::validate_dir(inc)?;
        let slot_cap = (inc.len() as usize - INCIDENCE_HEADER_SIZE) / INCIDENCE_ENTRY_SIZE;

        // (1) Collecter les chaînes survivantes.
        let mut chains: Vec<(u32, Vec<SimplexId>)> = Vec::new();
        for node in 0..slot_cap as u32 {
            let Some(e) = Self::entry(inc, node)? else {
                continue;
            };
            if e.head == 0 {
                continue;
            }
            let ids = Self::postings(inc, posts, node)?;
            let kept: Vec<SimplexId> = ids.into_iter().filter(|&id| garder(node, id)).collect();
            chains.push((node, kept));
        }

        // (2) Effacer la région pages et réallouer séquentiellement.
        let old_end = Self::page_of(
            Self::next_block_off(posts).unwrap_or(FIRST_BLOCK_OFFSET) + POSTING_PAGE_SIZE as u64
                - 1,
        ) as usize;
        {
            let slice = posts.as_slice_mut();
            let end = old_end.min(slice.len());
            for b in &mut slice[POSTING_REGION_OFFSET.min(end)..end] {
                *b = 0;
            }
        }
        Self::set_next_block_off(posts, FIRST_BLOCK_OFFSET);

        for (node, ids) in chains {
            Self::write_entry(inc, node, IncidenceEntry::default())?;
            for id in ids {
                Self::append(inc, posts, node, id)?;
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::{SubstrateFile, Zone};

    fn zones() -> (SubstrateFile, ZoneFile, ZoneFile) {
        let sub = SubstrateFile::open_tempfile().unwrap();
        let inc = sub.open_zone(Zone::SimplexIncidence).unwrap();
        let posts = sub.open_named_zone(SIMPLEX_POSTINGS_FILENAME).unwrap();
        (sub, inc, posts)
    }

    #[test]
    fn noeud_sans_postings_liste_vide() {
        let (_s, inc, posts) = zones();
        assert!(
            SimplexIncidenceZone::postings(&inc, &posts, 42)
                .unwrap()
                .is_empty(),
            "résultat attendu"
        );
    }

    #[test]
    fn append_et_relecture() {
        let (_s, mut inc, mut posts) = zones();
        for id in [7u32, 9, 11] {
            SimplexIncidenceZone::append(&mut inc, &mut posts, 5, id).unwrap();
        }
        SimplexIncidenceZone::append(&mut inc, &mut posts, 6, 100).unwrap();
        assert_eq!(
            SimplexIncidenceZone::postings(&inc, &posts, 5).unwrap(),
            vec![7, 9, 11]
        );
        assert_eq!(
            SimplexIncidenceZone::postings(&inc, &posts, 6).unwrap(),
            vec![100]
        );
        assert!(
            SimplexIncidenceZone::postings(&inc, &posts, 7)
                .unwrap()
                .is_empty(),
            "résultat attendu"
        );
    }

    #[test]
    fn un_noeud_au_degre_1_coute_un_bloc_pas_une_page() {
        let (_s, mut inc, mut posts) = zones();
        // 100 nœuds à un posting chacun : tous les blocs tiennent dans UNE
        // page de postings (127 blocs/page) — c'est la densité qui tient le
        // budget disque de la décision.
        for node in 0..100u32 {
            SimplexIncidenceZone::append(&mut inc, &mut posts, node, node + 1_000).unwrap();
        }
        let next = SimplexIncidenceZone::next_block_off(&posts).unwrap();
        assert!(
            next < (POSTING_REGION_OFFSET + POSTING_PAGE_SIZE) as u64,
            "100 blocs doivent tenir dans la première page (next={next})"
        );
        for node in 0..100u32 {
            assert_eq!(
                SimplexIncidenceZone::postings(&inc, &posts, node).unwrap(),
                vec![node + 1_000]
            );
        }
    }

    #[test]
    fn chainage_multi_blocs_et_multi_pages() {
        let (_s, mut inc, mut posts) = zones();
        // Assez d'entrées pour chaîner des blocs À TRAVERS une frontière de
        // page : 127 blocs/page × 6 entrées = 762 ; 800 en traverse une.
        let n = BLOCKS_PER_PAGE * POSTINGS_PER_BLOCK + 38;
        for id in 0..n as u32 {
            SimplexIncidenceZone::append(&mut inc, &mut posts, 3, id).unwrap();
        }
        let got = SimplexIncidenceZone::postings(&inc, &posts, 3).unwrap();
        assert_eq!(got.len(), n);
        assert_eq!(got, (0..n as u32).collect::<Vec<_>>());
        let e = SimplexIncidenceZone::entry(&inc, 3).unwrap().unwrap();
        assert_eq!(e.count as usize, n);
        assert!(
            SimplexIncidenceZone::page_of(e.tail) > SimplexIncidenceZone::page_of(e.head),
            "la chaîne doit traverser une frontière de page"
        );
    }

    #[test]
    fn crc_detecte_la_corruption() {
        let (_s, mut inc, mut posts) = zones();
        SimplexIncidenceZone::append(&mut inc, &mut posts, 1, 42).unwrap();
        let e = SimplexIncidenceZone::entry(&inc, 1).unwrap().unwrap();
        // Corrompre un octet de données du bloc.
        posts.as_slice_mut()[e.head as usize + POSTING_BLOCK_HEADER] ^= 0xFF;
        let err = SimplexIncidenceZone::postings(&inc, &posts, 1).unwrap_err();
        assert!(matches!(err, SubstrateError::WalCrcMismatch { .. }));
    }

    /// Remplit le bloc de queue du nœud 3, puis joue l'écriture de `id` jusqu'à
    /// celle du répertoire, exclue : l'état que laisse un `kill -9` à cet instant.
    /// Rend l'entrée du répertoire, restée comme avant cette écriture.
    fn arret_avant_le_repertoire(
        inc: &mut ZoneFile,
        posts: &mut ZoneFile,
        id: SimplexId,
    ) -> IncidenceEntry {
        for i in 0..POSTINGS_PER_BLOCK as u32 {
            SimplexIncidenceZone::append(inc, posts, 3, i).unwrap();
        }
        let avant = SimplexIncidenceZone::entry(inc, 3).unwrap().unwrap();
        SimplexIncidenceZone::append(inc, posts, 3, id).unwrap();
        SimplexIncidenceZone::write_entry(inc, 3, avant).unwrap();
        avant
    }

    /// obrain#627. Le posting d'une écriture interrompue avant celle du
    /// répertoire survit au rejeu, puis à l'écriture suivante.
    #[test]
    fn un_bloc_chaine_n_est_pas_detache_par_l_ecriture_suivante() {
        let (_s, mut inc, mut posts) = zones();
        let avant = arret_avant_le_repertoire(&mut inc, &mut posts, 100);
        let blocs = SimplexIncidenceZone::next_block_off(&posts).unwrap();
        // Le rejeu trouve le posting : il n'écrit rien, et le répertoire garde
        // l'ancienne queue.
        SimplexIncidenceZone::ensure_posted(&mut inc, &mut posts, 3, 100).unwrap();
        assert_eq!(SimplexIncidenceZone::entry(&inc, 3).unwrap(), Some(avant));
        // La vie reprend : le bloc chaîné est la queue, 100 y reste.
        SimplexIncidenceZone::append(&mut inc, &mut posts, 3, 101).unwrap();
        assert_eq!(
            SimplexIncidenceZone::postings(&inc, &posts, 3).unwrap(),
            [0, 1, 2, 3, 4, 5, 100, 101]
        );
        // Le répertoire dit de nouveau vrai, et aucun bloc de plus n'est alloué.
        let apres = SimplexIncidenceZone::entry(&inc, 3).unwrap().unwrap();
        assert_eq!((apres.head, apres.count), (avant.head, 8));
        assert_ne!(apres.tail, avant.tail);
        assert_eq!(SimplexIncidenceZone::next_block_off(&posts).unwrap(), blocs);
        // Et la suite s'écrit comme d'habitude, jusqu'au bloc d'après.
        for id in 102..110 {
            SimplexIncidenceZone::append(&mut inc, &mut posts, 3, id).unwrap();
        }
        let tous = SimplexIncidenceZone::postings(&inc, &posts, 3).unwrap();
        assert_eq!(tous.len(), 16);
        assert_eq!(
            tous[6..],
            [100, 101, 102, 103, 104, 105, 106, 107, 108, 109]
        );
        let fin = SimplexIncidenceZone::entry(&inc, 3).unwrap().unwrap();
        assert_eq!(fin.count, 16);
    }

    /// L'arrêt peut aussi tomber avant l'écriture du posting : le bloc chaîné
    /// est vide. Le rejeu y pose le posting, sans allouer un bloc de plus.
    #[test]
    fn un_bloc_chaine_vide_recoit_le_posting_du_rejeu() {
        let (_s, mut inc, mut posts) = zones();
        let avant = arret_avant_le_repertoire(&mut inc, &mut posts, 100);
        // Défaire l'écriture du posting : le bloc reste chaîné, et vide.
        let (_, chaine) = SimplexIncidenceZone::check_block(&posts, avant.tail).unwrap();
        let b = chaine as usize;
        posts.as_slice_mut()[b + 6] = 0;
        posts.as_slice_mut()[b + POSTING_BLOCK_HEADER..b + POSTING_BLOCK_SIZE].fill(0);
        SimplexIncidenceZone::stamp_crc(&mut posts, SimplexIncidenceZone::page_of(chaine));
        let blocs = SimplexIncidenceZone::next_block_off(&posts).unwrap();

        SimplexIncidenceZone::ensure_posted(&mut inc, &mut posts, 3, 100).unwrap();
        assert_eq!(
            SimplexIncidenceZone::postings(&inc, &posts, 3).unwrap(),
            [0, 1, 2, 3, 4, 5, 100]
        );
        let apres = SimplexIncidenceZone::entry(&inc, 3).unwrap().unwrap();
        assert_eq!((apres.tail, apres.count), (chaine, 7));
        assert_eq!(SimplexIncidenceZone::next_block_off(&posts).unwrap(), blocs);
        // Un second rejeu ne double rien.
        SimplexIncidenceZone::ensure_posted(&mut inc, &mut posts, 3, 100).unwrap();
        assert_eq!(SimplexIncidenceZone::entry(&inc, 3).unwrap(), Some(apres));
    }

    /// Un lien qui ne mène pas à un bloc de la chaîne est refusé, et rien
    /// n'est écrit : ni hors de ce qui est alloué, ni de travers, ni en rond.
    #[test]
    fn un_lien_invalide_est_refuse_sans_rien_ecrire() {
        type Lien = fn(&ZoneFile, u64) -> u64;
        let liens: [Lien; 4] = [
            // Au-delà du curseur d'allocation.
            |posts, _queue| SimplexIncidenceZone::next_block_off(posts).unwrap(),
            // Au milieu d'un bloc.
            |_, queue| queue + 4,
            // Dans l'en-tête d'une page.
            |_, queue| SimplexIncidenceZone::page_of(queue) + 4,
            // Sur lui-même : une boucle.
            |_, queue| queue,
        ];
        for lien in liens {
            let (_s, mut inc, mut posts) = zones();
            for id in 0..POSTINGS_PER_BLOCK as u32 {
                SimplexIncidenceZone::append(&mut inc, &mut posts, 3, id).unwrap();
            }
            let avant = SimplexIncidenceZone::entry(&inc, 3).unwrap().unwrap();
            let cible = lien(&posts, avant.tail);
            let queue = avant.tail as usize;
            posts.as_slice_mut()[queue..queue + 6].copy_from_slice(&U48::from_u64(cible).0);
            SimplexIncidenceZone::stamp_crc(&mut posts, SimplexIncidenceZone::page_of(avant.tail));
            let image = posts.as_slice().to_vec();

            let err = SimplexIncidenceZone::append(&mut inc, &mut posts, 3, 100).unwrap_err();
            assert!(
                matches!(err, SubstrateError::WalBadFrame(_)),
                "{cible} : {err}"
            );
            assert_eq!(SimplexIncidenceZone::entry(&inc, 3).unwrap(), Some(avant));
            assert!(posts.as_slice() == image.as_slice(), "{cible}");
        }
    }

    #[test]
    fn est_un_bloc_alloue_ne_reconnait_que_les_debuts_de_bloc() {
        let premier = FIRST_BLOCK_OFFSET;
        let fin = premier + 3 * POSTING_BLOCK_SIZE as u64;
        let alloue = |off| SimplexIncidenceZone::est_un_bloc_alloue(off, fin);
        assert!(alloue(premier) && alloue(premier + 32) && alloue(premier + 64));
        // Le curseur lui-même, l'en-tête du fichier, celui d'une page, un milieu de bloc.
        for off in [
            fin,
            0,
            8,
            POSTING_REGION_OFFSET as u64,
            premier + 1,
            premier + 16,
        ] {
            assert!(!alloue(off), "{off}");
        }
        // Le remplissage de fin de page n'est pas un bloc.
        let loin = 3 * POSTING_PAGE_SIZE as u64;
        let dernier = POSTING_REGION_OFFSET as u64
            + (POSTING_PAGE_HEADER + (BLOCKS_PER_PAGE - 1) * POSTING_BLOCK_SIZE) as u64;
        assert!(SimplexIncidenceZone::est_un_bloc_alloue(dernier, loin));
        assert!(!SimplexIncidenceZone::est_un_bloc_alloue(
            dernier + 32,
            loin
        ));
    }

    #[test]
    fn compaction_filtre_et_reste_deterministe() {
        let (_s, mut inc, mut posts) = zones();
        for node in [2u32, 5, 9] {
            for id in 0..10u32 {
                SimplexIncidenceZone::append(&mut inc, &mut posts, node, id).unwrap();
            }
        }
        // Garder les ids pairs seulement.
        SimplexIncidenceZone::compact_postings(&mut inc, &mut posts, |_n, id| id % 2 == 0).unwrap();
        for node in [2u32, 5, 9] {
            assert_eq!(
                SimplexIncidenceZone::postings(&inc, &posts, node).unwrap(),
                vec![0, 2, 4, 6, 8]
            );
        }

        // Déterminisme : une seconde base au même contenu vivant produit la
        // même région de pages à l'octet près.
        let (_s2, mut inc2, mut posts2) = zones();
        for node in [2u32, 5, 9] {
            for id in [0u32, 2, 4, 6, 8] {
                SimplexIncidenceZone::append(&mut inc2, &mut posts2, node, id).unwrap();
            }
        }
        SimplexIncidenceZone::compact_postings(&mut inc2, &mut posts2, |_, _| true).unwrap();
        let end1 = SimplexIncidenceZone::next_block_off(&posts).unwrap() as usize;
        let end2 = SimplexIncidenceZone::next_block_off(&posts2).unwrap() as usize;
        assert_eq!(end1, end2);
        assert_eq!(
            &posts.as_slice()[POSTING_REGION_OFFSET..end1],
            &posts2.as_slice()[POSTING_REGION_OFFSET..end2],
            "I4 : mêmes chaînes vivantes ⇒ pages byte-identiques après compaction"
        );
    }
}
