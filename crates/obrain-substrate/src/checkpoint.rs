//! Atomic checkpoint — durably snapshot the substrate state and reset the WAL.
//!
//! A checkpoint is the mechanism that keeps the WAL bounded: every time we
//! checkpoint, all mutations up to that point are reflected on disk in the
//! zone mmaps and the WAL can safely start over from offset 0.
//!
//! ## Protocol
//!
//! 1. **Pause writes** — the caller holds an exclusive lock on the writer so
//!    no new WAL records can be appended during the checkpoint.
//! 2. **Flush zones** — `msync` every live zone mmap, then `fsync` each
//!    backing file. Zone bytes are now durable.
//! 3. **Meta rewrite (atomic)** — build a new `MetaHeader` with
//!    `last_checkpoint = now`, `last_wal_offset = 0`, and write it to
//!    `substrate.meta.tmp`, fsync, rename → `substrate.meta`.
//! 4. **Checkpoint marker** — append a `WalPayload::Checkpoint` record with
//!    `FLAG_CHECKPOINT` to the new WAL. This marker is the first frame of
//!    the post-checkpoint WAL; any replay will see it at offset 0.
//! 5. **WAL truncate** — the new WAL starts with only the checkpoint marker.
//!
//! ## Crash safety
//!
//! The rename in step 3 is atomic on POSIX: the new meta either exists
//! (checkpoint succeeded) or doesn't (the old meta + old WAL are intact and
//! will be replayed). Either way the on-disk state is consistent.

use crate::error::{SubstrateError, SubstrateResult};
use crate::file::{SubstrateFile, Zone};
use crate::meta::MetaHeader;
use crate::wal::{WalPayload, WalRecord};
use crate::wal_io::{ElectionCheckpoint, WalWriter};
use std::fs;
use std::path::{Path, PathBuf};
use tracing::info;

/// Outcome of a checkpoint operation.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct CheckpointStats {
    /// WAL byte offset at the start of the checkpoint (will be 0 after).
    pub wal_offset_before: u64,
    /// The LSN stamped into the Checkpoint marker in the new WAL.
    pub at_lsn: u64,
    /// `last_checkpoint` timestamp written into the new meta.
    pub checkpoint_timestamp: i64,
}

/// ── QUI A CHECKPOINTÉ ? (Phase B, pièce 1) ──────────────────────────────────
///
/// Un checkpoint n'est pas une opération locale : il TRONQUE un fichier que
/// d'autres processus écrivent. Le rendre élu (un seul checkpointeur à la fois,
/// désigné par un `flock` sur `<wal>.chk`) dissocie deux issues qui n'ont rien à
/// voir :
///
/// * [`CheckpointOutcome::Fait`] — nous étions élus, le WAL a été tronqué ;
/// * [`CheckpointOutcome::NonElu`] — un pair détenait le fence. **Rien n'a été
///   fait, et ce n'est pas un échec** : le pair vient de faire le même travail.
///   Un appelant automatique (surveillance de taille) doit le traiter comme un
///   « rien à faire » et surtout PAS comme une panne — sans quoi chaque flush
///   d'un store multi-écrivains journaliserait un avertissement mensonger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckpointOutcome {
    /// Nous étions le checkpointeur élu : le WAL a été tronqué.
    Fait(CheckpointStats),
    /// Un autre processus détenait le fence : RIEN n'a été fait.
    NonElu {
        /// Chemin du fence détenu par le pair — pour que le refus soit
        /// actionnable (« qui » n'est pas nommable sans sonder `/proc`, mais
        /// « quoi » l'est).
        fence: PathBuf,
    },
    /// MP-8 : nous étions élus, mais une transaction en vol non scellée borne la
    /// troncature. RIEN n'a été tronqué ; la borne est celle de la déclaration.
    Differe {
        /// Offset de la déclaration la plus ancienne non scellée.
        offset: u64,
        /// Transaction à laquelle elle appartient.
        tx: u64,
    },
}

impl CheckpointOutcome {
    /// Les statistiques, si le checkpoint a bien eu lieu.
    #[must_use]
    pub fn stats(&self) -> Option<CheckpointStats> {
        match self {
            Self::Fait(s) => Some(*s),
            Self::NonElu { .. } | Self::Differe { .. } => None,
        }
    }

    /// Le checkpoint a-t-il été fait par nous ?
    #[must_use]
    pub fn fait(&self) -> bool {
        matches!(self, Self::Fait(_))
    }
}

/// Perform a full checkpoint, apres ELECTION.
///
/// ── L'ÉLECTION EST ICI, ET PAS CHEZ L'APPELANT ──────────────────────────────
/// Le fence est pris dans cette fonction, avant la PREMIÈRE E/S, et rendu à sa
/// sortie (y compris sur un chemin d'erreur : [`ElectionCheckpoint`] le rend dans
/// son `Drop`). Un appelant ne peut donc ni l'oublier, ni l'inverser, ni le
/// garder par accident. C'est la même discipline que l'ordre ancre-avant-
/// troncature, qui vit dans [`WalWriter::truncate`] pour la même raison.
pub fn checkpoint_elu(
    substrate: &mut SubstrateFile,
    wal: &WalWriter,
) -> SubstrateResult<CheckpointOutcome> {
    let fence = wal.path().to_path_buf();
    let Some(_election) = ElectionCheckpoint::tenter(&fence) else {
        return Ok(CheckpointOutcome::NonElu {
            fence: crate::wal_io::chemin_fence_checkpoint(&fence),
        });
    };
    match checkpoint_sous_fence(substrate, wal, None) {
        Ok(stats) => Ok(CheckpointOutcome::Fait(stats)),
        Err(SubstrateError::CheckpointDiffere { offset, tx }) => {
            Ok(CheckpointOutcome::Differe { offset, tx })
        }
        Err(e) => Err(e),
    }
}

/// Le corps du checkpoint, pour un appelant qui a DÉJÀ gagné l'élection.
///
/// ── POURQUOI CETTE PORTE EXISTE SÉPARÉMENT DE `checkpoint_elu` ──────────────
/// `SubstrateStore::checkpoint_elu` doit prendre le fence AVANT son `flush()`
/// (sinon chaque processus du store paierait le msync de toutes les zones pour
/// qu'un seul soit utile) ; il ne peut donc pas appeler `checkpoint_elu`, qui
/// reprendrait le fence. Cette porte rend le corps réutilisable sans jamais
/// laisser un appelant exécuter un checkpoint NON élu : elle exige un
/// [`ElectionCheckpoint`] en argument, c'est-à-dire une preuve d'élection qui ne
/// se fabrique qu'en gagnant le `flock`.
pub fn checkpoint_sous_election(
    substrate: &mut SubstrateFile,
    wal: &WalWriter,
    _election: &ElectionCheckpoint,
) -> SubstrateResult<CheckpointStats> {
    checkpoint_sous_fence(substrate, wal, None)
}

/// Perform a full checkpoint.
///
/// The caller owns `substrate` (typically wrapped in an `Arc<Mutex<..>>`) and
/// `wal` and MUST ensure no concurrent writes are in flight for the duration
/// of this call. The WAL is truncated and reseeded with a Checkpoint marker.
///
/// Cette porte ÉCHOUE si un pair détient le fence ([`SubstrateError::
/// CheckpointNonElu`]) : un appelant qui demande explicitement un checkpoint veut
/// savoir qu'il n'a pas eu lieu, plutôt que de croire à un succès qui a tronqué
/// le segment d'un autre.
pub fn checkpoint(
    substrate: &mut SubstrateFile,
    wal: &WalWriter,
) -> SubstrateResult<CheckpointStats> {
    match checkpoint_elu(substrate, wal)? {
        CheckpointOutcome::Fait(s) => Ok(s),
        CheckpointOutcome::NonElu { fence } => Err(SubstrateError::CheckpointNonElu {
            fence: fence.display().to_string(),
        }),
        CheckpointOutcome::Differe { offset, tx } => {
            Err(SubstrateError::CheckpointDiffere { offset, tx })
        }
    }
}

/// Combien de fois resynchroniser les zones quand le journal grandit pendant ce temps. Qui a
/// fermé la porte ([`crate::wal_registre`]) n'en a besoin que d'une.
const ESSAIS: u32 = 4;

/// Le corps du checkpoint, exécuté SOUS le fence d'élection.
///
/// `couvert` : jusqu'où les colonnes (propriétés, valeurs longues, vecteurs) sont déjà
/// durables, par le flush qui précède. `None` : on ne sait pas.
pub(crate) fn checkpoint_sous_fence(
    substrate: &mut SubstrateFile,
    wal: &WalWriter,
    couvert: Option<u64>,
) -> SubstrateResult<CheckpointStats> {
    let before = wal.offset();
    let now = unix_seconds();
    let mut colonnes = couvert;
    let mut essai = 1;
    // ── NE JETER QUE CE QUI EST DURABLE AILLEURS ────────────────────────────
    // Un pair peut écrire pendant qu'on synchronise : ce qu'il a validé n'est alors que
    // dans le journal. On retient où il finissait AVANT de synchroniser ; s'il a grandi
    // au moment de le vider, on recommence.
    loop {
        // Le tampon du group commit est posé d'abord, pour que le balayage voie ce qui sera
        // tronqué.
        if wal.octets_en_tampon() > 0 {
            wal.fsync()?;
        }
        let fin = wal.fin_ecrite();

        // ---- (1) Flush zones. Open each zone briefly, msync+fsync. ---------
        synchroniser_les_zones(substrate)?;
        if colonnes != Some(fin) {
            synchroniser_les_colonnes(substrate)?;
            colonnes = Some(fin);
        }

        // ---- (1 bis) MP-8 : la troncature ne passe pas une transaction en vol. --
        // Le balayage porte sur TOUT le WAL (un checkpoint est rare : un par seuil).
        // Refus AVANT toute écriture de méta : rien n'a changé hors les msync de zones, qui
        // sont sans effet sur le contenu logique.
        if let Some(decl) = crate::wal_io::plus_ancienne_declaration_en_vol(wal.path(), 0)? {
            tracing::warn!(
                tx = decl.tx,
                offset = decl.offset,
                wal_octets = before,
                "checkpoint REFUSÉ : une transaction en vol non scellée borne la troncature — le \
                 WAL grossit jusqu'à son scellement ou son abandon (rejeu d'un processus mort \
                 possible à partir de ce décalage)"
            );
            return Err(SubstrateError::CheckpointDiffere {
                offset: decl.offset,
                tx: decl.tx,
            });
        }

        crate::store::point_de_reprise("checkpoint:apres_balayage");

        // ---- (2) Build the new meta header and atomically write it. --------
        let mut header = substrate.meta_header();
        header.last_checkpoint = now;
        header.last_wal_offset = 0;
        atomically_write_meta(substrate.path(), &header)?;
        // Reopen the mmap-backed meta with the new bytes.
        substrate.write_meta_header(&header)?;

        // ---- (3) Truncate the WAL and write the checkpoint marker. ---------
        // ── L'ORDRE EST L'INVARIANT (pièce 4, 2026-10-06) ───────────────────
        // `tronquer` publie d'abord l'ANCRE durable, qui avance de la taille du segment
        // abandonné, PUIS tronque. L'ordre n'est pas ici, il est DANS `WalWriter` : un
        // appelant ne peut donc pas l'inverser ni l'oublier.
        //
        // #499 : une troncature dont l'exclusion des écrivains n'est pas prouvée est
        // DIFFÉRÉE comme MP-8 (`tx = 0` : aucune transaction ne borne). Le méta écrit en (2)
        // annonce `last_wal_offset = 0` sur un WAL intact : c'est l'état d'un arrêt entre
        // (2) et (3), que le rejeu idempotent couvre déjà.
        let dict = substrate.path().join(crate::store::DICT_FILENAME_PUB);
        let _dict = crate::store::VerrouDictionnaire::prendre(&dict);
        crate::store::oublier_la_reprise(&dict)?;
        crate::es::jusqu_au_support(wal.path())?;
        match wal.tronquer(Some(fin)) {
            Ok(_) => break,
            Err(SubstrateError::TroncatureDifferee { .. }) if essai < ESSAIS => essai += 1,
            Err(SubstrateError::TroncatureDifferee {
                taille,
                tete,
                raison,
            }) => {
                tracing::warn!(
                    taille,
                    tete,
                    raison,
                    "checkpoint DIFFÉRÉ : la troncature n'a pas pu exclure les écrivains"
                );
                return Err(SubstrateError::CheckpointDiffere {
                    offset: taille,
                    tx: 0,
                });
            }
            Err(e) => return Err(e),
        }
    }
    let at_lsn = wal.peek_lsn();
    let marker = WalRecord {
        lsn: 0, // assigned by append
        timestamp: unix_micros(),
        flags: WalRecord::FLAG_CHECKPOINT | WalRecord::FLAG_COMMIT,
        payload: WalPayload::Checkpoint { at_lsn },
    };
    wal.append(marker)?;
    wal.fsync()?;
    // ── SCELLER LE PLANCHER DU SEGMENT ──────────────────────────────────────
    // Une fois le marqueur posé, la taille courante devient le PLANCHER du
    // nouveau segment : à la réouverture, un fichier plus court que ce plancher
    // est une troncature ÉTRANGÈRE, et elle est nommée comme telle
    // (`Reconciliation::TroncatureEtrangere`). Sans ce plancher, une troncature
    // à zéro serait indiscernable d'un WAL neuf.
    wal.sceller_segment()?;

    // ---- (4) Drop a checkpoint marker file next to the WAL. ---------------
    // Useful for external tooling (obrain-migrate, audit) to see the last
    // checkpoint without reading the WAL.
    let marker_path = substrate.checkpoint_path();
    let body = format!("{now}\n{at_lsn}\n");
    fs::write(&marker_path, body)?;

    info!(
        wal_before = before,
        at_lsn,
        timestamp = now,
        "checkpoint completed"
    );
    Ok(CheckpointStats {
        wal_offset_before: before,
        at_lsn,
        checkpoint_timestamp: now,
    })
}

/// Chaque zone, rendue durable par une projection FRAÎCHE : sans toucher à celles des
/// écrivains, qui les tiennent peut-être.
fn synchroniser_les_zones(substrate: &mut SubstrateFile) -> SubstrateResult<()> {
    for zone in [
        Zone::Nodes,
        Zone::Edges,
        Zone::Props,
        Zone::Strings,
        Zone::Tier0,
        Zone::Tier1,
        Zone::Tier2,
        Zone::Hilbert,
        Zone::Community,
        Zone::Zorder,
        Zone::SimplexDir,
        Zone::SimplexIncidence,
        Zone::EngramMembers,
        Zone::EngramBitset,
        Zone::EngramWeights,
    ] {
        let zf = substrate.open_zone(zone)?;
        // An empty zone has no mmap; skip silently.
        if !zf.is_empty() {
            zf.msync()?;
            zf.fsync()?;
        }
    }
    // Side-cars simpliciaux nommés (T4) — même discipline que les zones.
    // (2026-11-24) L'index d'incidence des synapses (répertoire + postings) est
    // un side-car NOMMÉ comme les simpliciaux : il n'a AUCUN enregistrement WAL
    // (l'append d'incidence est une écriture mmap directe, cf.
    // `create_synapse_slot`), donc un checkpoint qui ne le fsync pas le perd à la
    // première coupure de courant — alors que les arêtes SYNAPSE, elles, sont
    // fsyncées par la boucle de zones ci-dessus. Sans ce fsync, après un
    // checkpoint + coupure, `for_each_synapse` (qui lit l'incidence) rendrait 0
    // tandis que `len()`/`snapshot()` (qui lisent la colonne d'arêtes) rendraient 2.
    for name in [
        crate::simplex_zone::SIMPLEX_HEAP_FILENAME,
        crate::simplex_incidence::SIMPLEX_POSTINGS_FILENAME,
        crate::synapse_incidence::SYNAPSE_INCIDENCE_FILENAME,
        crate::synapse_incidence::SYNAPSE_POSTINGS_FILENAME,
    ] {
        let zf = substrate.open_named_zone(name)?;
        if !zf.is_empty() {
            zf.msync()?;
            zf.fsync()?;
        }
    }

    Ok(())
}

/// Les propriétés, les valeurs longues et les vecteurs, qui ne sont pas des [`Zone`].
fn synchroniser_les_colonnes(substrate: &SubstrateFile) -> SubstrateResult<()> {
    if substrate.is_memory() {
        return Ok(());
    }
    for entree in fs::read_dir(substrate.path())? {
        let nom = entree?.file_name();
        let Some(nom) = nom.to_str().filter(|n| est_une_colonne(n)) else {
            continue;
        };
        let zf = substrate.open_named_zone(nom)?;
        if !zf.is_empty() {
            zf.msync()?;
            zf.fsync()?;
        }
    }
    Ok(())
}

fn est_une_colonne(nom: &str) -> bool {
    nom == crate::props_zone::PROPS_V2_FILENAME
        || nom == crate::props_zone::PROPS_HEAP_V2_FILENAME
        || nom.starts_with("substrate.blobcol.")
        || nom.starts_with("substrate.veccol.")
}

/// Write the meta header to `<dir>/substrate.meta.tmp`, fsync it, then rename
/// to `<dir>/substrate.meta`. The rename is atomic on POSIX.
fn atomically_write_meta(dir: &Path, header: &MetaHeader) -> SubstrateResult<()> {
    let final_path = dir.join(crate::file::zone::META);
    let tmp_path = dir.join(format!("{}.tmp", crate::file::zone::META));

    let current_len = fs::metadata(&final_path)?.len() as usize;
    let mut buf = vec![0u8; current_len.max(crate::meta::META_FILE_SIZE)];
    buf[..core::mem::size_of::<MetaHeader>()].copy_from_slice(bytemuck::bytes_of(header));

    let es = crate::es::espace();
    es.ecrire_synchronise(&tmp_path, &buf)?;
    es.renommer(&tmp_path, &final_path)?;
    // Fsync the directory so the rename is durable.
    es.synchroniser_repertoire(dir)?;
    Ok(())
}

// Les deux horloges du checkpoint suivent la même règle que
// `meta::now_unix_seconds` : sur wasm32 il n'existe AUCUNE source de temps
// (`SystemTime::now()` y panique), et zéro est la réponse honnête parce que
// les deux valeurs alimentent des champs DOCUMENTAIRES — `last_checkpoint`
// dans l'en-tête meta, `timestamp` d'un `WalRecord` (dont l'ordre réel vient
// du `lsn`, cf. `wal.rs`), et le texte du fichier marqueur lu par les outils
// externes. Aucune reprise ne trie sur ces valeurs.
fn unix_seconds() -> i64 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        use web_time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }
    #[cfg(target_arch = "wasm32")]
    {
        0
    }
}

fn unix_micros() -> i64 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        use web_time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_micros() as i64)
            .unwrap_or(0)
    }
    #[cfg(target_arch = "wasm32")]
    {
        0
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::SubstrateFile;
    use crate::record::{NodeRecord, PackedScarUtilAff, U48, f32_to_q1_15};
    use crate::wal_io::{SyncMode, WalReader};
    use crate::writer::Writer;
    use tempfile::tempdir;

    fn n(i: u32) -> NodeRecord {
        NodeRecord {
            label_bitset: i as u64 + 1,
            first_edge_off: U48::default(),
            first_prop_off: U48::default(),
            community_id: 0,
            energy: f32_to_q1_15(0.5),
            scar_util_affinity: PackedScarUtilAff::new(0, 0, 0, false).pack(),
            centrality_cached: 0,
            flags: 0,
            // (jalon 2) appartenance : fixture publique.
            tenant_id: 0,
            ensemble: 0,
        }
    }

    /// #499, couverture ciblée (branche « DIFFÉRÉ » de `checkpoint`). Registre
    /// d'append indisponible (`<wal>.reg` occupé par un répertoire) : la fermeture
    /// de chaîne est refusée, `truncate` rend `TroncatureDifferee`, le checkpoint
    /// rend `CheckpointDiffere` au décalage mesuré, et le WAL n'est PAS raccourci.
    #[test]
    fn checkpoint_differe_quand_le_registre_est_indisponible_sans_raccourcir() {
        let dir = tempdir().unwrap();
        let sub_path = dir.path().join("kb");
        let sub = SubstrateFile::create(&sub_path).unwrap();
        let wal_path = sub.wal_path();
        let w = Writer::new(sub, SyncMode::EveryCommit).unwrap();
        for i in 0..5u32 {
            w.write_node(i, n(i)).unwrap();
        }
        w.commit().unwrap();
        let wal_writer = w.wal();
        drop(w);
        wal_writer.coordination(crate::wal_io::CoordinationAppend::OAppend);
        std::fs::create_dir(crate::wal_registre::chemin_registre(&wal_path)).unwrap();
        let taille = std::fs::metadata(&wal_path).unwrap().len();
        let mut sub2 = SubstrateFile::open(&sub_path).unwrap();
        match checkpoint(&mut sub2, &wal_writer) {
            Err(SubstrateError::CheckpointDiffere { offset, .. }) => {
                assert_eq!(offset, taille, "décalage mesuré = taille du segment");
            }
            autre => panic!("CheckpointDiffere attendu : {autre:?}"),
        }
        assert_eq!(
            std::fs::metadata(&wal_path).unwrap().len(),
            taille,
            "rien n'est raccourci"
        );
    }

    /// Un store dont le WAL a dépassé son seuil : le prochain `flush()` le vide.
    fn store_au_wal_trop_gros(chemin: &Path) -> crate::SubstrateStore {
        use obrain_core::graph::GraphStoreMut as _;
        let s = crate::SubstrateStore::create(chemin).unwrap();
        for i in 0..200_i64 {
            let n = s.create_node(&["N"]);
            s.set_node_property(n, "i", obrain_common::types::Value::Int64(i));
        }
        s.fsync_wal().unwrap();
        s.definir_seuil_checkpoint(1024);
        s
    }

    fn octets_du_wal(chemin: &Path) -> u64 {
        fs::metadata(chemin.join("substrate.wal")).unwrap().len()
    }

    /// Vider le WAL commence par tout rendre durable : `flush()` ne le fait pas une première fois
    /// pour rien. Il le faisait, et tenait l'écrivain deux fois plus longtemps.
    #[test]
    fn un_flush_qui_vide_le_wal_ne_pousse_les_colonnes_qu_une_fois() {
        let td = tempdir().unwrap();
        let chemin = td.path().join("kb");
        let s = store_au_wal_trop_gros(&chemin);
        let avant = octets_du_wal(&chemin);
        crate::writer::MSYNC_FAITS.with(|c| c.borrow_mut().clear());
        s.flush().unwrap();
        assert!(octets_du_wal(&chemin) < avant, "le WAL n'a pas été vidé");
        let pousses = crate::writer::MSYNC_FAITS.with(|c| c.borrow().clone());
        let fois = |zone: &str| pousses.iter().filter(|z| *z == zone).count();
        assert_eq!(fois(crate::props_zone::PROPS_V2_FILENAME), 1, "{pousses:?}");
        assert_eq!(
            fois(crate::props_zone::PROPS_HEAP_V2_FILENAME),
            1,
            "{pousses:?}"
        );
        drop(s);
        let s = crate::SubstrateStore::open(&chemin).unwrap();
        use obrain_core::graph::GraphStore as _;
        assert_eq!(s.node_count(), 200);
    }

    /// Un checkpoint automatique raté n'est pas une panne ; des zones que le système a refusé
    /// d'écrire en sont une, même quand c'est lui qui les poussait. La redemander ne prouverait rien :
    /// après un `msync` refusé, le suivant peut réussir sans avoir écrit.
    #[test]
    fn un_flush_qui_vide_le_wal_dit_que_les_zones_ne_sont_pas_ecrites() {
        let td = tempdir().unwrap();
        let chemin = td.path().join("kb");
        let s = store_au_wal_trop_gros(&chemin);
        let avant = octets_du_wal(&chemin);
        crate::writer::armer_echec_msync("substrate.nodes");
        assert!(s.flush().is_err());
        assert!(crate::writer::echec_msync_a_tire());
        assert!(
            octets_du_wal(&chemin) >= avant,
            "le WAL a été vidé malgré l'échec"
        );
        s.flush().unwrap();
        assert!(octets_du_wal(&chemin) < avant);
    }

    #[test]
    fn checkpoint_resets_wal() {
        let dir = tempdir().unwrap();
        let sub_path = dir.path().join("kb");
        let sub = SubstrateFile::create(&sub_path).unwrap();
        let wal_path = sub.wal_path();
        let w = Writer::new(sub, SyncMode::EveryCommit).unwrap();
        for i in 0..5u32 {
            w.write_node(i, n(i)).unwrap();
        }
        w.commit().unwrap();
        let before = w.wal().offset();
        assert!(before > 0);

        // Checkpoint needs an exclusive &mut SubstrateFile — drop the writer's
        // ownership and re-open the substrate directly.
        let wal_writer = w.wal();
        drop(w);
        let mut sub2 = SubstrateFile::open(&sub_path).unwrap();
        let stats = checkpoint(&mut sub2, &wal_writer).unwrap();
        assert_eq!(stats.wal_offset_before, before);

        // The new WAL should contain exactly one record: the checkpoint marker.
        let r = WalReader::open(&wal_path).unwrap();
        let items: Vec<_> = r.iter_from(0).collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(items.len(), 1);
        assert!(items[0].0.is_checkpoint());
        matches!(items[0].0.payload, WalPayload::Checkpoint { .. });

        // Meta reflects the checkpoint.
        let h = sub2.meta_header();
        assert!(h.last_checkpoint > 0);
        assert_eq!(h.last_wal_offset, 0);
    }

    #[test]
    fn checkpoint_persists_zone_data() {
        let dir = tempdir().unwrap();
        let sub_path = dir.path().join("kb");
        let sub = SubstrateFile::create(&sub_path).unwrap();
        let w = Writer::new(sub, SyncMode::EveryCommit).unwrap();
        for i in 0..20u32 {
            w.write_node(i, n(i)).unwrap();
        }
        w.commit().unwrap();
        let wal_writer = w.wal();
        drop(w);
        let mut sub2 = SubstrateFile::open(&sub_path).unwrap();
        checkpoint(&mut sub2, &wal_writer).unwrap();

        // Reopen, no replay needed — checkpoint flushed everything.
        drop(sub2);
        let sub3 = SubstrateFile::open(&sub_path).unwrap();
        let nz = sub3.open_zone(Zone::Nodes).unwrap();
        let slice: &[NodeRecord] = bytemuck::cast_slice(&nz.as_slice()[..20 * NodeRecord::SIZE]);
        for i in 0..20u32 {
            assert_eq!(slice[i as usize].label_bitset, i as u64 + 1);
        }
    }

    #[test]
    fn checkpoint_marker_file_written() {
        let dir = tempdir().unwrap();
        let sub_path = dir.path().join("kb");
        let sub = SubstrateFile::create(&sub_path).unwrap();
        let w = Writer::new(sub, SyncMode::EveryCommit).unwrap();
        w.commit().unwrap();
        let wal_writer = w.wal();
        drop(w);
        let mut sub2 = SubstrateFile::open(&sub_path).unwrap();
        let marker = sub2.checkpoint_path();
        checkpoint(&mut sub2, &wal_writer).unwrap();
        assert!(marker.exists());
        let body = std::fs::read_to_string(&marker).unwrap();
        assert!(body.lines().count() >= 2);
    }

    /// Un échec de SYNCHRONISATION du side-car d'incidence des synapses doit
    /// faire échouer le checkpoint AVANT la troncature du WAL / la suppression
    /// des infos de récupération. L'ordre est celui de `checkpoint_sous_fence` :
    /// les side-cars nommés (dont `substrate.synapse_incidence` /
    /// `substrate.synapse_postings`) sont msync+fsync en étape (1), la méta et
    /// la troncature n'arrivent qu'aux étapes (2)-(3). Un failpoint de msync
    /// déterministe (`armer_echec_msync`) prouve que l'échec de sync remonte et
    /// que le WAL reste INTACT (aucun marqueur de checkpoint posé, les
    /// enregistrements originaux survivent).
    #[test]
    fn echec_sync_incidence_empeche_la_troncature_du_wal() {
        use crate::synapse_incidence::{
            SYNAPSE_INCIDENCE_FILENAME, SYNAPSE_POSTINGS_FILENAME, SynapseIncidenceZone,
        };

        let dir = tempdir().unwrap();
        let sub_path = dir.path().join("kb");
        let sub = SubstrateFile::create(&sub_path).unwrap();
        let wal_path = sub.wal_path();
        let w = Writer::new(sub, SyncMode::EveryCommit).unwrap();
        // Contenu WAL observable : si le checkpoint tronquait, ces nœuds
        // disparaîtraient du WAL au profit du seul marqueur de checkpoint.
        for i in 0..3u32 {
            w.write_node(i, n(i)).unwrap();
        }
        w.commit().unwrap();
        let before = w.wal().offset();
        assert!(before > 0);
        let wal_writer = w.wal();
        drop(w);

        let mut sub2 = SubstrateFile::open(&sub_path).unwrap();
        // Side-car d'incidence rendu NON VIDE (mmap direct, AUCUN enregistrement
        // WAL) pour que le checkpoint le msync/fsync réellement.
        {
            let mut inc = sub2.open_named_zone(SYNAPSE_INCIDENCE_FILENAME).unwrap();
            let mut posts = sub2.open_named_zone(SYNAPSE_POSTINGS_FILENAME).unwrap();
            SynapseIncidenceZone::append(&mut inc, &mut posts, 1, 42).unwrap();
        }

        // Arme l'échec de msync sur le side-car d'incidence.
        crate::writer::armer_echec_msync(SYNAPSE_INCIDENCE_FILENAME);

        let result = checkpoint(&mut sub2, &wal_writer);
        assert!(
            result.is_err(),
            "un échec de sync du side-car doit faire échouer le checkpoint"
        );
        // Anti-vacuité : le failpoint a bien tiré (le test a atteint le msync
        // du side-car, et non un échec antérieur sans rapport).
        assert!(
            crate::writer::echec_msync_a_tire(),
            "le failpoint msync devait tirer"
        );

        // La troncature n'a PAS eu lieu : le WAL contient toujours les nœuds
        // originaux et AUCUN marqueur de checkpoint.
        let r = WalReader::open(&wal_path).unwrap();
        let items: Vec<_> = r.iter_from(0).collect::<Result<Vec<_>, _>>().unwrap();
        assert!(
            items
                .iter()
                .any(|(rec, ..)| matches!(&rec.payload, WalPayload::NodeInsertV3 { .. })),
            "le WAL ne doit pas être tronqué : les enregistrements d'origine (nœuds) survivent"
        );
        assert!(
            !items.iter().any(|(rec, ..)| rec.is_checkpoint()),
            "aucun marqueur de checkpoint ne doit être posé après un échec de sync"
        );
    }

    #[test]
    fn replay_after_checkpoint_sees_only_marker() {
        let dir = tempdir().unwrap();
        let sub_path = dir.path().join("kb");
        {
            let sub = SubstrateFile::create(&sub_path).unwrap();
            let w = Writer::new(sub, SyncMode::EveryCommit).unwrap();
            for i in 0..10u32 {
                w.write_node(i, n(i)).unwrap();
            }
            w.commit().unwrap();
            let wal_writer = w.wal();
            drop(w);
            let mut sub2 = SubstrateFile::open(&sub_path).unwrap();
            checkpoint(&mut sub2, &wal_writer).unwrap();
        }

        // Reopen + replay: should find exactly 1 applied record (the marker).
        let sub = SubstrateFile::open(&sub_path).unwrap();
        let stats = crate::replay::replay_from(&sub, 0).unwrap();
        assert_eq!(stats.applied, 1);
        assert_eq!(stats.decode_errors, 0);
    }
}
