//! # obrain-substrate
//!
//! Topology-as-storage substrate: fixed-size `#[repr(C)]` Pod records, 4 KiB pages,
//! a native WAL for durability, and tiered (binary + f16) embedding indexes.
//!
//! This crate implements the on-disk format specified in
//! [`docs/rfc/substrate/format-spec.md`](https://github.com/obrain-db/obrain/blob/main/docs/rfc/substrate/format-spec.md)
//! and the WAL protocol in
//! [`docs/rfc/substrate/wal-spec.md`](https://github.com/obrain-db/obrain/blob/main/docs/rfc/substrate/wal-spec.md).
//!
//! ## Module map
//!
//! | module   | content                                                           |
//! |----------|-------------------------------------------------------------------|
//! | `record` | `NodeRecord` (32 B) and `EdgeRecord` (32 B) Pod types + accessors |
//! | `page`   | 4 KiB `PropertyPage` with CRC32 and slot directory                |
//! | `heap`   | 4 KiB `HeapPage` + in-memory `StringHeap` writer/reader           |
//! | `meta`   | `substrate.meta` header (magic, version, counters)                |
//! | `wal`    | `WalRecord` framing, `WalPayload` enum, encode/decode             |
//! | `tiers`  | `Tier0` / `Tier1` / `Tier2` embeddings + Hamming / cosine kernels |
//! | `error`  | `SubstrateError`, `SubstrateResult<T>`                            |
//!
//! ## Stability
//!
//! The on-disk types are **ABI-sensitive**. Any change to a `#[repr(C)]` record
//! MUST bump `meta::SUBSTRATE_FORMAT_VERSION` and provide a migration via the
//! `obrain-migrate` binary.

#![deny(unsafe_code)]

mod attente;
pub mod blob_column;
pub mod blob_column_registry;
pub mod borne_allocation;
mod chaines_longues;
pub mod checkpoint;
pub mod compteurs;
mod creux;
mod decodage;
pub mod degree_column;
pub mod dict;
pub mod domaine_id;
mod ecrits;
#[cfg(test)]
mod ecrivain_tue;
pub mod engram;
pub mod engram_bitset;
pub mod engram_recall;
pub mod error;
pub mod es;
mod etendue;
mod etiquettes;
pub mod file;
#[cfg(not(target_arch = "wasm32"))]
pub mod flux_commits;
pub mod geometric;
pub mod heap;
pub mod hilbert;
pub mod horloge_hybride;
mod index_informes;
pub mod index_labels;
pub mod instantane;
#[cfg(test)]
mod journal_de_test;
pub mod jump;
pub mod meta;
pub mod migration;
pub mod miroir;
mod noeuds_ecrits;
mod noms_durables;
#[cfg(target_arch = "wasm32")]
pub mod opfs;
pub mod page;
pub mod popcount;
mod presence;
pub mod principal;
pub mod props_codec;
pub mod props_eq_index;
pub mod props_index;
pub mod props_ord_index;
pub mod props_snapshot;
pub mod props_trigram_index;
pub mod props_zone;
pub mod publication;
pub mod record;
pub mod registres_partages;
pub mod repair_props;
pub mod replay;
pub mod reservation;
pub mod result_buf;
#[cfg(not(target_arch = "wasm32"))]
pub mod retassage;
pub mod retrieval;
pub mod roles;
mod schema_partage;
pub mod simd;
pub mod simplex_incidence;
pub mod simplex_passes;
pub mod simplex_zone;
pub mod slot_remap;
pub mod store;
mod suivi_lecteur;
mod suivi_pairs;
pub mod synapse_incidence;
mod tetes_entrantes;
pub mod tier_persist;
pub mod tiered_scan;
pub mod tiers;
pub mod typed_degree;
pub mod unite;
pub mod vec_column;
pub mod vec_column_registry;
pub mod vec_projection;
mod verrou_etale;
mod verrou_partage;
pub mod view;
mod voies;
mod vue_validee;
pub mod wal;
pub mod wal_io;
mod wal_presence;
pub mod wal_registre;
pub mod warden;
pub mod writer;
pub mod writer_id;

pub use blob_column::{
    BLOB_COLUMN_MAGIC, BLOB_COLUMN_VERSION, BLOB_HEADER_SIZE, BLOB_SLOT_STRIDE, BlobColSpec,
    BlobColumnHeader, BlobColumnReader, BlobColumnWriter, BlobSlotEntry,
};
pub use blob_column_registry::BLOB_COLUMN_THRESHOLD_BYTES;
pub use checkpoint::{CheckpointStats, checkpoint};
pub use dict::DictSnapshot;
pub use domaine_id::{FICHIER_DOMAINE_FORK, FICHIER_DOMAINE_ID, FICHIER_DOMAINE_INIT, forker};
pub use engram::{
    ENGRAM_HEADER_SIZE, ENGRAM_MAGIC, ENGRAM_ZONE_VERSION, EngramZone, MAX_ENGRAM_ID,
};
pub use engram_bitset::{BITSET_ENTRY_SIZE, EngramBitsetColumn, engram_bit_mask};
pub use engram_recall::{scan_overlap, scan_overlap_scalar, top_k_by_overlap};
pub use error::{EngramIncoherence, SubstrateError, SubstrateResult};
pub use file::{SubstrateFile, Zone, ZoneFile, zone};
pub use geometric::{
    CsrAdjacency, HKS_DT, HKS_HUTCHINSON_PROBES, HKS_T_GLOBAL, HKS_T_LOCAL, HKS_T_MESO,
    RicciRefreshStats, compute_all_forman, compute_all_node_curvatures, compute_hks_descriptors,
    compute_ricci_fast, compute_ricci_for_edge, effective_resistance_csr, geodesic_distance_csr,
    heat_diffuse_unweighted, heat_kernel_signature_with_csr, heat_step_unweighted,
    heat_step_unweighted_csr, heat_step_weighted, heat_step_weighted_csr,
    mark_incident_edges_stale, node_curvature, refresh_all_ricci, refresh_edge_ricci,
    refresh_ricci_for_nodes, refresh_stale_edges,
};
pub use heap::{HEAP_PAGE_MAGIC, HEAP_PAGE_SIZE, HeapPage, HeapPageHeader, StringHeap};
pub use hilbert::{
    compute_hilbert_permutation, compute_hilbert_permutation_page_aligned, hilbert_index_2d,
    hilbert_key_from_features, invert_permutation,
};
pub use meta::{
    META_FILE_SIZE, META_HEADER_SIZE, MetaHeader, SUBSTRATE_FORMAT_VERSION, SUBSTRATE_MAGIC,
    meta_flags,
};
pub use page::{
    HeapRef, OwnerKind, PAGE_SIZE, PROP_PAGE_MAGIC, PROP_PAGE_MAGIC_EDGE, PROP_PAGE_MAGIC_NODE,
    PropertyPage, PropertyPageHeader, ValueTag,
};
pub use popcount::{
    Backend as PopcountBackend, backend as popcount_backend, t0_hamming, t1_hamming,
    xor_popcount_t0, xor_popcount_t0_scalar, xor_popcount_t1, xor_popcount_t1_scalar,
};
pub use principal::PrincipalSubstrat;
pub use props_codec::{
    BYTES_DISCRIMINATOR_BINCODE, BYTES_DISCRIMINATOR_RAW, decode_value as decode_property_value,
    encode_value as encode_property_value,
};
pub use props_snapshot::{PROPS_FILENAME, PropertiesSnapshotV1, PropertiesStreamingWriter};
pub use props_zone::{
    PROPS_HEAP_V2_FILENAME, PROPS_V2_FILENAME, PROPS_V2_MIGRATION_ACHEVEE_FILENAME, PropsZone,
    decode_page_id, encode_page_id,
};
pub use record::{
    COACT_EDGE_TYPE_NAME, EdgeRecord, NODE_ALLOC_PAGE_BYTES, NODES_PER_PAGE, NODES_ZONE_V3_MAGIC,
    NodeRecord, PackedScarUtilAff, SCAR_MAX_INTENSITY_Q5, U48, UTILITY_MAX_SCORE_Q5,
    affinity_to_q5, edge_flags, f32_to_q1_15, node_flags, q1_15_to_f32, q5_to_affinity, q5_to_scar,
    q5_to_utility, scar_to_q5, tenant, utility_to_q5,
};
pub use record::{
    SIMPLEX_HYPEREDGE_MAX_MEMBERS, SIMPLEX_HYPEREDGE_MIN_MEMBERS, SimplexRecord, simplex_flags,
    simplex_kind,
};
pub use replay::{ReplayStats, replay_from};
pub use reservation::{IssueReservation, PROP_CLE, PROP_DEFINITION, ReservationIndex, hash_cle};
pub use result_buf::ResultBuf;
pub use retrieval::{
    EmpreinteStore, K0_DEFAUT, K0_MAX, K1_DEFAUT, K1_MAX, LargeursCascade, NodeOffset,
    SourceNative, SubstrateTieredIndex, VectorIndex,
};
pub use schema_partage::ChangementDeSchema;
pub use simplex_incidence::{SIMPLEX_POSTINGS_FILENAME, SimplexIncidenceZone};
pub use simplex_passes::{
    DispatchConfig, DispatchSpec, MaterialiseStats, OrientationFace, SimplexPassesConfig,
    SimplexPassesSpec, passes_flags,
};
pub use simplex_zone::{
    SIMPLEX_HEAP_FILENAME, SimplexDirZone, SimplexHeapZone, SimplexId, SimplexKeyIndex,
    SimplexView, canonicalize_members, key_hash_members,
};
pub use store::{
    BLOB_WAL_MAX_BYTES, DeclarationIndex, DeclarationProcedure, DeclarationType,
    EdgePropsV2FinalizeStats, EffetResolu, EstampilleComplete, EtatPropriete, IntegriteTentative,
    IssuePublication, ModePublication, Precondition, PreparationDifferee, PropsV2FinalizeStats,
    REFERENCE_TENTATIVE_MAGIC, REFERENCE_TENTATIVE_VERSION, ReferenceTentative, ResolutionEffet,
    ResolutionTentative, SKIP_ON_LOAD_PROP_KEYS, StoreMutationObserver, SubstrateStore,
    TransformationPrete, VerdictEffet, noeuds_hydrates,
};
pub use tiers::{
    L0_BITS, L1_BITS, L2_DIM, Tier0, Tier1, Tier2, f16_to_f32, f32_to_f16, tier0_hamming,
    tier0_topk, tier1_hamming, tier1_topk, tier2_cosine,
};
pub use wal::{PropValue, WAL_HEADER_SIZE, WalKind, WalPayload, WalRecord};
pub use wal_io::{
    ANCRE_INITIALE, AncreDurable, MAX_FRAME_BYTES, Reconciliation, ReparationQueue, SyncMode,
    WalIter, WalReader, WalWriter, chemin_ancre, lire_ancre_durable,
};
pub use warden::{
    CommunityFragmentation, CommunityWarden, DEFAULT_FRAGMENTATION_TRIGGER, FragmentationReport,
};
pub use writer::{CompactionResult, Writer, apply_coact_decay_to_zone};
