# Substrate Storage — Binary Format Specification

**Status**: RFC de conception (avril 2026), conservé pour l'histoire. **La section 0 ci-dessous décrit l'état RÉEL du format en v0.0.1** ; en cas d'écart entre une section ≥ 1 et le code, le code fait foi, et la section 0 dit où le lire.
**RFC**: Substrate — Replacement of LpgStore with mmap-native, topology-as-storage substrate
**Target crate**: `obrain-substrate`
**Endianness**: little-endian (native for x86_64 and aarch64 — no byte-swapping on these platforms)
**Alignment**: all records are `#[repr(C)]` and `bytemuck::Pod`. Each section is 4 KiB page-aligned.
**Version du format en v0.0.1**: `SUBSTRATE_FORMAT_VERSION = 4` (`crates/obrain-substrate/src/meta.rs`) — le format 4 est celui de #431 ; une base plus ancienne est migrée à l'ouverture (voir la ligne « Migration » ci-dessous).

## 0. État réel du format en v0.0.1 (2026-11-01, relu dans le code ; version 4 relevée le 2026-11-30)

Ce que la v0.0.1 GÈLE, et où chaque fait se vérifie :

| Élément | Valeur en v0.0.1 | Source de vérité |
|---|---|---|
| Version du répertoire substrat | `format_version = 4` | `meta.rs` : `SUBSTRATE_FORMAT_VERSION` |
| En-tête `substrate.meta` | 96 octets utiles (`MetaHeader`, `#[repr(C)]`, Pod) dans un fichier de 4096 octets ; champs : magic, format_version, flags (bits : `COGNITIVE_ACTIVE`, `HILBERT_SORTED`, `MONO_TENANT_PUBLIC`), node_count, edge_count, property_page_count, string_heap_size, created_at, last_checkpoint, last_wal_offset, tier0_dim_bits, tier1_dim_bits, tier2_dim, hilbert_order, schema_crc32, embedding_matrix_seed (u32) | `meta.rs` : `MetaHeader`, `meta_flags` |
| `NodeRecord` | **40 octets** (jalon 2 : colonne `tenant_id` + réserve ; la §3 ci-dessous décrit l'ancien 32 B des formats 1 et 2) | `record.rs` : `NodeRecord::SIZE`, assertion de taille |
| `EdgeRecord` | **36 octets** | `record.rs` : `EdgeRecord::SIZE` |
| Zones mmap (`Zone`) | nodes, edges, props, strings, tier0, tier1, tier2, hilbert, community, zorder, engram_members, engram_bitset, simplex_dir, simplex_incidence — fichiers `substrate.<zone>` ; plus `substrate.zgrid` | `file.rs` : `enum Zone`, module `zone` |
| Journal | `substrate.wal` (frames : en-tête 28 octets + payload bincode + CRC32 ; opcodes dans `wal.rs::WalKind`, **ajouts en fin de table uniquement**), `substrate.checkpoint`, `substrate.dirlock` (verrou de processus, fcntl) | `wal.rs`, `wal_io.rs`, `file.rs` |
| Sidecars versionnés chacun | `substrate.dict` (`DictSnapshot`, accepte 1..=10, écrit v7 sans reçu, v8 avec, v9 si un nom dépasse 255 octets, v10 au-delà de 64 étiquettes), `substrate.props` / `substrate.edge_props` (`PropertiesSnapshotV1`, version 1 — **une autre version ou un CRC faux est une ERREUR d'ouverture**, plus un snapshot vide, depuis le 2026-11-01), `substrate.props.v2` + `substrate.props.heap.v2` (zone de propriétés v2), `substrate.props.idx.v2`, `substrate.props.ord.idx.v2`, `substrate.props.eq.idx.v2`, `substrate.degrees.node.u32`, `substrate.alloc`, `substrate.synapse_incidence` / `substrate.synapse_postings` | constantes `*_FILENAME` des modules respectifs |
| Migration | table de production **1 → 2 → 3 → 4** (`migration.rs::table()`), exécutée en place à l'ouverture sous verrou exclusif, idempotente, étape par étape (kill -9 au milieu : la version meta ne bouge pas, reprise à l'ouverture suivante — tests `migration_versionnee.rs`). L'étape 3 → 4 (format 4, #431) ajoute une empreinte d'association aux poids d'engrammes : chaque entrée existante est reclassée à la lecture — ambiguë (positionnelle, préservée sans certification), vérifiable (liée, empreinte cohérente) ou corrompue (cardinalité incohérente ou empreinte divergente). Voir `migration_3_vers_4` | `migration.rs` |
| Version plus récente que le binaire | **refus** net à l'ouverture (`UnsupportedVersion`) ; rien n'est touché | `migration.rs` |
| Rétrograder un binaire | **checkpoint forcé AVANT tout downgrade** : un binaire antérieur s'arrête sur un opcode WAL inconnu (0x54/0x55 repermutations V2 ; 0x56–0x5A frontières de transaction ; 0x5B–0x5E et 0x68 transactions des écrivains partagés, #648, #721) | `slot_remap.rs` §« Retrograder un binaire », `wal.rs` |
| Format mono-fichier `.obrain` | **n'existe plus** : le module `obrain-adapters::storage::file` (format v1/v2 mono-fichier) a été retiré à la bascule substrat (T17) ; ses sources orphelines ont été supprimées le 2026-11-01. Le seul format on-disk est le répertoire `substrate.*` | `obrain-adapters/src/storage/mod.rs` |
| `schema_crc32` | écrit, **jamais vérifié à la lecture** (connu, non traité en v0.0.1) | `meta.rs` |
| Identité de domaine (`domaine.id`) | magic `OBRD1\n` (6 octets) + 16 octets (u128 big-endian, UUID v4), total **22 octets** — l'identité persistante de la base | `domaine_id.rs` : `ENTETE`, `TAILLE`, `lire`, `ecrire_atomique` |
| Marqueur d'initialisation (`domaine.init`) | magic `OBRI1\n` (6 octets) + 16 octets (empreinte 128 bits, u128 big-endian), total **22 octets** | `domaine_id.rs` : `ENTETE_INIT`, `TAILLE_INIT`, `lire_init` |
| Journal de fork (`domaine.fork`) | magic `OBRF1\n` (6 octets) + 16 octets (nouveau domaine, u128 big-endian), total **22 octets** — transitoire, jamais transporté | `domaine_id.rs` : `ENTETE_FORK`, `TAILLE_FORK`, `lire_journal_fork` |
| Verrou de domaine (`substrate.domaine.lock`) | verrou `flock` EXCLUSIF, fichier stable, contenu sans signification — exclu de `zone_names` | `domaine_id.rs` : `FICHIER_DOMAINE_VERROU`, `verrouiller_domaine` ; `es.rs` : `FichierVerrou` |
| `reserved` non nul | aucun avertissement implémenté (la §12 le promettait) | — |

Ce que la v0.0.1 ne promet PAS : la compatibilité ascendante d'un `substrate.wal` non checkpointé entre versions mineures du binaire (règle du checkpoint forcé) ; la lecture d'un répertoire écrit par un binaire plus récent.

### Étendues physiques dans `substrate.dict` (#605)

La v8 ajoute quatre `u64` little-endian après `wal_offset_at_flush`, avant
le bourrage à quatre octets et le CRC32C. Le dictionnaire et ces 32 octets
sont publiés ensemble par renommage du fichier temporaire synchronisé.

| Champ | Signification |
|---|---|
| `noeuds` | Nombre minimal d'emplacements de 40 octets dans `substrate.nodes` |
| `aretes` | Nombre minimal d'emplacements de 36 octets dans `substrate.edges` |
| `ancre_wal` | Ancre du segment du journal au point de mesure |
| `fin_wal` | Fin en octets dans ce segment, marqueur de commit ou de checkpoint compris |

Une zone vide vaut zéro. Sinon le minimum inclut la sentinelle 0 et va
jusqu'au dernier enregistrement non nul, même supprimé. Les réservations
bornent la recherche à rebours. La mesure porte uniquement sur la longueur
physique. Elle ne garantit ni l'identité ni le contenu des enregistrements.
La borne de rejeu `wal_offset_at_flush` reste distincte de `fin_wal`.

Sur une base neuve ou déjà munie d'un reçu, un écrivain exclusif mesure les
zones synchronisées au flush ou au checkpoint. Si l'écrivain est partagé,
si une transaction reste en vol ou si la mesure est instable, le reçu
précédent reste un minimum. Ce minimum est contrôlé aussi avant le rejeu
en écriture pour éviter d'entériner une troncature.

En lecture seule, `SubstrateStore::etendues_verifiees_a_ouverture()` rend
`Some` si le segment et la fin correspondent au journal. Les flushs sans
mutation peuvent ajouter des marqueurs `NoOp` sans réécrire le dictionnaire.
Le lecteur accepte jusqu'à 4 096 octets de ces trames valides après la fin
annoncée pour borner le coût du contrôle. Au-delà, ou sans concordance, il
rend `None` et maintient aussi la garde historique d'un bloc sous la
réservation. Il ne balaie aucune des deux zones.

Les dictionnaires v1 à v7 restent lisibles sans reçu et une simple ouverture,
un flush ou un checkpoint ne les promeut pas en v8. Mettre à jour tous les
lecteurs et écrivains avant d'utiliser la v8. Un lecteur limité à la v7
refuse la v8, même après un checkpoint. Le format de `substrate.meta` reste
en version 4. Voir `dict.rs`, `etendue.rs` et `store.rs`.

La v9 n'est écrite que si un nom d'étiquette, de type ou de clé dépasse 255 octets. La
longueur de chaque nom y tient sur un `u16` little-endian au lieu d'un octet, et un `u32`
placé après `wal_offset_at_flush` dit si les quatre `u64` de la v8 suivent (1) ou non (0).

La v10 (#594) n'est écrite qu'à partir de la 65ᵉ étiquette. C'est une v9 où, entre
`wal_offset_at_flush` et ce `u32`, viennent les comptes des étiquettes sans bit : une liste
`(étiquette u16, nœuds u64)`, puis deux listes `(type u16, étiquette u16, relations u64)`,
pour les cibles et pour les sources. Chacune est précédée de son nombre d'entrées, en `u32`.

---

## 0.1 Format d'identité de domaine (v0.0.1, relu dans le code)

Le protocole d'identité de domaine (#334/#418) persiste l'identité de la BASE
dans **trois fichiers** du répertoire substrat — `domaine.id`, `domaine.init`,
`domaine.fork` — plus un **verrou** `substrate.domaine.lock`. Sources de vérité :
`crates/obrain-substrate/src/domaine_id.rs` (entête de module + constantes +
fonctions), `store.rs` (`DomaineOuverture`, `forker_domaine`,
`migrer_legacy_domaine`, garde de publication), `file.rs::zone_names` (exclusion
du verrou/journal de l'instantané), `instantane.rs` (transport de l'identité),
`error.rs` (`SubstrateError::DomaineForke`).

### 0.1.1 Les trois fichiers et leurs magics (réels, lus dans le code)

| Fichier | Entête (6 octets) | Charge utile | Longueur totale | Rôle |
|---|---|---|---|---|
| `domaine.id` | `OBRD1\n` (magic `OBRD` + version `1` + `\n`) | l'identité de domaine : u128, UUID v4 RFC 4122, **16 octets big-endian** | **22 octets** | identité persistante de la BASE — la base, pas l'écrivain ni la tentative |
| `domaine.init` | `OBRI1\n` (magic `OBRI` + version `1` + `\n`) | l'EMPREINTE COMPLÈTE du `domaine_id` sur **16 octets** (128 bits, big-endian) | **22 octets** | marqueur DURABLE et VERSIONNÉ d'initialisation — atteste « cette base a été identifiée » indépendamment de toute donnée |
| `domaine.fork` | `OBRF1\n` (magic `OBRF` + version `1` + `\n`) | le NOUVEAU domaine vers lequel un fork interrompu doit converger (u128, 16 octets big-endian) | **22 octets** | journal de fork TRANSITOIRE — posé avant la réécriture de l'identité, retiré après |

Chaque magic est un `const ENTETE*: &[u8; 6]` dans `domaine_id.rs` (`ENTETE =
b"OBRD1\n"` ligne 186, `ENTETE_INIT = b"OBRI1\n"` ligne 192, `ENTETE_FORK =
b"OBRF1\n"` ligne 198) ; chaque longueur totale est `const TAILLE*: usize = 6 +
16` (lignes 189, 195, 201). **La charge utile fait 16 octets (128 bits), jamais
8** — voir §0.1.6 pour la compatibilité.

- **`OBRD`** : le magic de `domaine.id`, **réel dans le code** (ce n'est pas un
  nom historique à remplacer). Contenu exact : 6 octets d'entête `OBRD1\n` puis
  16 octets = l'`u128` big-endian (UUID RFC 4122, bits version=4 / variant=0b10).
  Rôle : porter l'identité de la base, relue à chaque ouverture, réécrite par le
  fork déclaré (`forker`).
- **`OBRI`** : le magic de `domaine.init`. Format EXACT : `OBRI1\n` + **16
  octets** (l'empreinte = l'identité COMPLÈTE, u128 big-endian — `empreinte()`
  rend `id.to_be_bytes()`, ligne 261). **N = 16 (128 bits), et non 8** : un
  préfixe 64 bits ferait partager le même marqueur par deux domaines distincts.
- **`OBRF`** : le magic de `domaine.fork`. Format exact : `OBRF1\n` + 16 octets
  (le nouveau domaine). Moment de pose/retrait : posé AVANT de réécrire
  `domaine.id`/`domaine.init` lors d'un fork, retiré APRÈS (`forker`, ligne 699).

### 0.1.2 Le verrou `substrate.domaine.lock`

- **Nature** : `flock` EXCLUSIF (via `fs2`, trait `FichierVerrou` dans `es.rs`),
  un verrou inter-PROCESSUS posé sur un fichier STABLE jamais renommé
  (`verrouiller_domaine`, `domaine_id.rs` ligne 488). Même famille que les fences
  du checkpoint et du dictionnaire.
- **Périmètre** : sérialise la matérialisation, la migration, le fork et la
  récupération de fork entre processus. Le contenu du fichier est **sans
  signification** (jamais lu).
- **Jamais transporté** : exclu de `zone_names` (`file.rs` ligne 2602), donc
  absent de tout instantané — transporter un verrou recréerait un `flock` fantôme
  sur le store restauré.

### 0.1.3 Ordre des écritures, durabilité, états intermédiaires

Chaque fichier est écrit par **publication atomique** :
1. écrire `<fichier>.tmp` avec `sync_all` (données + métadonnées) —
   `ecrire_synchronise` de `es.rs` ;
2. `rename` du `.tmp` vers le final (atomique POSIX) ;
3. `sync_all` du RÉPERTOIRE (durabilité du rename) — `synchroniser_repertoire`.

Un lecteur concurrent ne voit jamais un fichier partiel. Les `.tmp`
(`domaine.id.tmp`, `domaine.init.tmp`, `domaine.fork.tmp`) sont transitoires et
exclus de `zone_names`.

**Ordre des écritures** :
- **Matérialisation** (création ou migration legacy) : écrire `domaine.id`
  d'abord, puis `domaine.init` (`executer` → `Materialiser`, ligne 581).
- **Fork** : `ecrire_journal_fork` (journal AVANT tout) → `ecrire_atomique` (id)
  → `ecrire_init_atomique` (init) → `effacer_journal_fork` (retrait APRÈS), le
  tout sous verrou (`forker`, ligne 699). Le journal doit être durable AVANT la
  première réécriture, sinon un crash entre le journal et l'identité ne serait
  pas récupérable.

### 0.1.4 Récupération (la matrice), migration, restauration

- **Matrice de décision à l'ouverture** (tableau complet en tête de
  `domaine_id.rs`) : `domaine.id`+`domaine.init` concordants → LUE ; `id` présent
  sans `init` → MIGRER (écrire l'empreinte du domaine EXISTANT, jamais une
  identité neuve) ; `id` ABSENT avec `init` présent → **refus explicite**
  (identité perdue, même base VIDE) ; les deux absents → MATÉRIALISER (création)
  ou ÉPHÉMÈRE (réouverture/lecture seule) ; empreinte DISCORDANTE → refus.
- **Régimes** : `DomaineOuverture { Creation, Reouverture }` (`store.rs` ligne
  3939). `create` → `Creation` (matérialise) ; `open` → `Reouverture` (éphémère
  sur « les deux absents », jamais de réattribution) ; lecture seule →
  `lire_ou_ephemere` (aucune écriture).
- **Récupération de fork interrompu** (`recuperer_fork_interrompu`, ligne 601) :
  idempotente, sous verrou, force `domaine.id`+`domaine.init` à converger vers le
  journal puis retire le journal. Un journal corrompu (longueur, magic ou valeur
  nulle) est un refus explicite, jamais un effacement silencieux.
- **Migration** : `migrer_legacy_domaine()` (`store.rs` ligne 9000) et
  `migrer_legacy()` (`domaine_id.rs` ligne 658) — l'opération EXPLICITE qui
  matérialise une identité persistée sur une base legacy à l'historique inconnu.
- **Restauration** : `domaine.id` et `domaine.init` sont transportés par
  l'instantané (`instantane.rs`, contrat de continuité — restaurer = écraser la
  base par la copie, identité comprise). SEULS le verrou et le journal en sont
  exclus. Si `domaine.fork` est présent au moment de la capture, la paire
  id+init est exclue AUSSI (`file.rs` lignes 2596-2607) : un instantané pris
  pendant un fork ne porte pas l'identité (jamais une paire incohérente sans
  contexte de récupération).

### 0.1.5 Limites (documentées dans le code)

1. Une copie intégrale NON déclarée (`cp -a`) partage le MÊME `domaine_id` — la
   distinguer exige `forker` (structurel : « déplacer » et « copier » produisent
   des répertoires byte-identiques, seule l'intention de l'opérateur les
   distingue).
2. La suppression des DEUX fichiers (`domaine.id` ET `domaine.init`) rend la base
   indistinguable d'un legacy jamais identifié ; en réouverture on ne la
   ré-identifie plus (identité éphémère, `migrer_legacy` exigée). Seule la perte
   de `domaine.id` SEUL (marqueur restant) est refusée.
3. **Garde de publication** (`store.rs` ligne ~4409) : avant de publier, on relit
   `domaine.id` du FICHIER (pas du cache mémoire du store ouvert) ; si un pair a
   fork le domaine entre-temps, publication refusée `SubstrateError::DomaineForke`
   (`error.rs` ligne 438) — pas de commit fantôme.
4. **Interruption ≠ perte électrique** : le protocole rend une interruption
   (kill -9) récupérable par les deux `rename` atomiques + le journal ; il ne
   couvre pas la perte électrique d'une écriture non arrivée au disque. La
   visibilité inter-processus d'un `domaine.id` réécrit passe par le cache de
   pages — d'où la relecture du FICHIER par la garde (point 3), jamais du cache
   mémoire du store ouvert.

### 0.1.6 Compatibilité des versions (8 octets → 16 octets)

**Le même entête `OBRI1` ne rend pas deux formats compatibles.** L'entête
`OBRI1\n` encode le magic (`OBRI`) et la VERSION (`1`, 5ᵉ octet) mais **pas la
longueur de la charge utile** : un `domaine.init` « historique » à 8 octets
(préfixe 64 bits, évoqué dans le RFC #334) porterait le MÊME entête `OBRI1` que
le format réel à 16 octets, tout en étant un format DIFFÉRENT.

**Ce que le code fait réellement** d'une lecture d'un `domaine.init` de 8 octets
(ou de toute longueur ≠ 22) : **REFUS explicite** (`InvalidData`), pas de
relecture ni de régénération. `lire_init` (ligne 320) lit le fichier jusqu'au
bout puis exige `buf.len() == TAILLE_INIT` (22) : un fichier de 8 octets — ou de
14 octets (`OBRI1\n` + 8) — échoue avec « `domaine.init : 22 octets attendus
(entête 6 + empreinte 16), N lus` ». Même traitement pour `domaine.id` (`lire`,
ligne 273) et `domaine.fork` (`lire_journal_fork`, ligne 364) : longueur stricte
+ entête stricte + valeur non nulle, chaque écart étant un refus nommé.

**Ce qu'il FAUT faire** (règle à tenir) : tout changement de disposition d'un de
ces fichiers — en particulier la taille de la charge utile — **doit incrémenter
la version dans l'entête** (`OBRI2\n`, `OBRD2\n`, …), jamais réutiliser le même
chiffre avec une charge différente. Le code compare 6 octets d'entête (version
comprise) : une version inconnue est refusée (`InvalidData` « entête inconnue »)
avant toute interprétation de la charge. **Aucune migration en place ne convertit
un marqueur 8 octets en 16 octets** : un tel artefact, s'il existait, serait
refusé et l'opérateur devrait le re-matérialiser explicitement — les seules
migrations implémentées sont « id sans init → écrire init » et « les deux absents
→ matérialiser ».

---
## 1. File layout

A Substrate database is a directory:

```
<db_path>/
  substrate.meta          # 4 KiB — magic, version, offsets, counters
  substrate.nodes         # array of NodeRecord (32 B each)
  substrate.edges         # array of EdgeRecord (30 B each, padded to 32 B on disk)
  substrate.props         # array of PropertyPage (4 KiB each)
  substrate.strings       # StringHeap — variable-length, page-indexed
  substrate.tier0         # L0 binary embeddings — 16 B per node (128 bits)
  substrate.tier1         # L1 binary embeddings — 64 B per node (512 bits)
  substrate.tier2         # L2 f16 embeddings — 768 B per node (384 × f16)
  substrate.hilbert       # Hilbert-ordered node_id permutation (u32 × node_count)
  substrate.community     # community_id per node (u32 × node_count) — may alias NodeRecord.community_id
  substrate.wal           # append-only write-ahead log (see wal-spec.md)
  substrate.checkpoint    # periodic checkpoint marker (timestamp + last fsync'd WAL offset)
```

All data files except `substrate.wal` and `substrate.checkpoint` are memory-mapped read-only via `memmap2::Mmap`. Writers mutate through a write-through mmap + WAL path (see wal-spec.md §3).

## 2. Meta file (`substrate.meta` — 4096 B)

```
offset  size  field
------  ----  -----
0       8     magic             = b"SUBSTRT\0"
8       4     format_version    = 1 (u32 LE)
12      4     flags             (u32 LE, bit 0 = "cognitive state active", bit 1 = "hilbert sorted")
16      8     node_count        (u64 LE)
24      8     edge_count        (u64 LE)
32      8     property_page_count (u64 LE)
40      8     string_heap_size  (u64 LE, bytes)
48      8     created_at        (i64 LE, Unix seconds)
56      8     last_checkpoint   (i64 LE, Unix seconds)
64      8     last_wal_offset   (u64 LE, bytes written to WAL at last checkpoint)
72      4     tier0_dim_bits    = 128
76      4     tier1_dim_bits    = 512
80      4     tier2_dim         = 384 (elements, f16 each)
84      4     hilbert_order     (u32 LE — 0 = node_id, 1 = hilbert curve rank)
88      4     schema_crc32      (u32 LE — crc32 of the label/property-key dictionary)
92      4     reserved
96     ...    — reserved (4000 B of zeros, for future extensions)
```

The meta file is rewritten atomically at every checkpoint (`tmpfile + rename + fsync`).

## 3. NodeRecord (32 B, `#[repr(C)]`, Pod)

```rust
#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
pub struct NodeRecord {
    pub label_bitset:         u64,  // bit i set ⇒ node has label i, for the first 64 labels (see §9)
    pub first_edge_off:       [u8; 6],  // u48 LE — offset into EdgeRecord array of first outgoing edge
    pub first_prop_off:       [u8; 6],  // u48 LE — offset into PropertyPage array of first property page
    pub community_id:         u32,  // LDleiden community id (u32::MAX ⇒ unassigned)
    pub energy:               u16,  // Q1.15 fixed-point in [0,1) — 0x8000 = 1.0
    pub scar_util_affinity:   u16,  // packed: scar(5b) | utility(5b) | affinity(5b) | flags(1b)
    pub centrality_cached:    u16,  // Q0.16 — pagerank × 65535, stale_bit in flags
    pub flags:                u16,  // bit 0 = tombstoned, 1 = centrality_stale, 2 = embedding_stale,
                                    // 3 = engram_seed, 4 = hilbert_dirty, 5 = identity,
                                    // 6..15 reserved
}
```

**Invariants**:
- `size_of::<NodeRecord>() == 32`, `align_of == 8`
- `first_edge_off == 0` ⇒ no outgoing edges (offset 0 is reserved as sentinel — EdgeRecord at index 0 is the null edge)
- `flags.bit(0) == 1` ⇒ record is logically deleted; excluded from scans
- `community_id == u32::MAX` ⇒ node pending first LDleiden assignment
- `energy` is reinforced on activation, decayed on maintenance tick (see cognitive/energy.md)

**`scar_util_affinity` layout (16 bits, LSB first)**:
```
bits  0..5   scar       (u5, 0..31)  — scar tissue accumulator
bits  5..10  utility    (u5, 0..31)  — how often used in successful retrievals
bits 10..15  affinity   (u5, 0..31)  — user-facing relevance boost
bit  15      dirty_flag (u1)         — any of the three fields updated since last checkpoint
```

## 4. EdgeRecord (30 B logical, 32 B on-disk stride)

```rust
#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
pub struct EdgeRecord {
    pub src:          u32,  // source node index
    pub dst:          u32,  // target node index
    pub edge_type:    u16,  // interned edge-type id (u16 ⇒ 65 535 types max)
    pub weight_u16:   u16,  // Q0.16 synapse weight (Hebbian reinforcement)
    pub next_from:    [u8; 6],  // u48 LE — next EdgeRecord with same src (linked list)
    pub next_to:      [u8; 6],  // u48 LE — next EdgeRecord with same dst (linked list)
    pub ricci_u8:     u8,   // quantized Ricci-Ollivier curvature in [-1, 1] ⇒ (x+1)*127.5
    pub flags:        u8,   // bit 0 = tombstoned, 1 = ricci_stale, 2 = coact, 3 = synapse_active,
                            // 4 = bridge, 5..7 reserved
    pub engram_tag:   u16,  // interned engram cluster id (0 = none)
    // Total: 4 + 4 + 2 + 2 + 6 + 6 + 1 + 1 + 2 = 28 B + 4 B padding ⇒ stride 32 B
    pub _pad:         [u8; 4],
}
```

**Invariants**:
- `size_of::<EdgeRecord>() == 32`, `align_of == 4`
- `next_from`, `next_to` form singly-linked intrusive lists — O(1) insertion at head
- `src == 0 && dst == 0` is the sentinel null edge at index 0 — never a real edge
- `weight_u16` is Q0.16; rescale to f32 by `w_u16 as f32 / 65535.0`
- `ricci_u8` — unsigned quantization: `curvature = (ricci_u8 as f32 / 127.5) - 1.0`

## 5. PropertyPage (4096 B, `#[repr(C)]`, Pod)

A property page holds a heterogeneous, variable-sized property list for a single node (or a chain of pages if overflow).

```
offset  size  field
------  ----  -----
0       4     magic            = 0xPROP_PAGE (0xF5075FA6 — FNV of "property")
4       4     node_id          (u32 LE — owning node)
8       6     next_page        (u48 LE — offset of next PropertyPage in chain, 0 = tail)
14      2     entry_count      (u16 LE)
16      2     free_offset      (u16 LE — first free byte within page, from page start)
18      2     tombstones       (u16 LE — count of tombstoned entries in page)
20      4     crc32            (u32 LE — crc32 of bytes [0..20] XOR [24..end])
24   ...4072  entries          (see PropertyEntry layout below)
```

**PropertyEntry** (variable):
```
offset  size  field
------  ----  -----
0       2     key_id         (u16 LE — interned property-key id)
2       1     value_tag      (u8  — 0=null, 1=bool, 2=i64, 3=f64, 4=string_ref,
                              5=bytes_ref, 6=arr_i64, 7=arr_f64, 8=arr_string_ref)
3       1     reserved
4     ...     value          (layout depends on value_tag)
```

- value_tag=1 (bool)        → 1 B `0x00` / `0x01` (total 6 B entry, padded to 8 B)
- value_tag=2 (i64)         → 8 B little-endian (total 12 B, padded to 16 B)
- value_tag=3 (f64)         → 8 B little-endian (total 12 B, padded to 16 B)
- value_tag=4 (string_ref)  → 8 B StringRef { heap_page_id: u32, heap_offset: u32 }
- value_tag=5 (bytes_ref)   → 8 B StringRef
- value_tag=6..8 (arrays)   → 8 B ArrayRef { heap_page_id: u32, heap_offset: u32 } → heap entry has { len: u32, then `len` elements }

**Invariants**:
- `size_of::<PropertyPage>() == 4096`, `align_of == 4096` (page-aligned)
- A single node's properties are chained across pages via `next_page` (at most 4 pages in practice; longer chains indicate schema abuse)
- Tombstoned entries are reclaimed at checkpoint-time compaction

## 6. StringHeap (variable size, page-indexed)

The StringHeap is a sequence of 4 KiB heap pages. String/bytes values referenced by `value_tag ∈ {4,5,6,7,8}` are stored here.

```
HeapPage (4096 B):
offset  size  field
------  ----  -----
0       4     magic            = 0xHEAP_PAGE (0xF1EA95FF)
4       4     page_id          (u32 LE)
8       2     entry_count      (u16 LE)
10      2     free_offset      (u16 LE)
12      4     crc32            (u32 LE)
16   ...4080  entries          (see HeapEntry layout)
```

**HeapEntry** (variable):
```
offset  size  field
------  ----  -----
0       4     len              (u32 LE — bytes for strings/raw, count for arrays)
4     ...     payload          (UTF-8 for strings, raw for bytes, array elements for arrays)
```

Entries are **never resized in place** — updates append a new entry and mark the old one tombstoned (reclaimed at checkpoint compaction).

## 7. Tier files (binary and f16 embeddings)

Each tier is a flat, 4 KiB-page-aligned array indexed by node index (same index space as `substrate.nodes`).

| Tier | Stride | Content | Purpose |
|------|--------|---------|---------|
| `substrate.tier0` | 16 B | 128-bit signed random projection (`u128`) | AVX-512 vpopcntq / NEON scalar — first filter |
| `substrate.tier1` | 64 B | 512-bit random projection (`[u64; 8]`) | refine candidates from tier0 |
| `substrate.tier2` | 768 B | 384 × f16 | final rerank (cosine similarity) |

**Invariants**:
- All tiers are 64-byte aligned for SIMD loads (AVX-512 lane width)
- Re-computing a node's embedding sets `NodeRecord.flags.bit(2) = 1` (embedding_stale). The retrieval path MUST either skip stale nodes or rerank them in tier2.
- The random projection matrix used to compute tier0/tier1 is deterministic (xxh3_64 seeded) — stored in `substrate.meta` as `embedding_matrix_seed: u64` (in flags word — TBD).

## 8. Hilbert and Community files

- `substrate.hilbert` — `u32 × node_count` — a permutation of node indices, ordered by Hilbert curve rank in (community_id, pagerank-rank) 2D space. Rewritten at checkpoint when `flags.bit(4)` (hilbert_dirty) is set on ≥ 0.5% of nodes.
- `substrate.community` — `u32 × node_count` — materialized community id (redundant with `NodeRecord.community_id` but cache-line contiguous for community-scan queries).

## 9. Label & property-key dictionaries

Labels and property keys are interned as `u16` ids. The dictionary is stored inline at the head of `substrate.meta` after offset 4096:

```
section "dict" (grows, ends at next 4 KiB boundary):
  label_count: u16
  for i in 0..label_count:
    len: u8
    name: [u8; len]  (UTF-8)
  — padded to 2 B alignment —
  prop_key_count: u16
  for i in 0..prop_key_count:
    len: u8
    name: [u8; len]
  — padded to 4 KiB —
  crc32: u32  (covers the dict section)
```

**Invariants**:
- Dictionary is append-only during a database's lifetime (labels/keys never removed, only deprecated)
- `schema_crc32` in meta header covers the dictionary section
- Loading verifies `schema_crc32`; mismatch ⇒ rebuild from WAL or abort with diagnostic

### 9.1 Labels without a bit (#594)

The first 64 labels own bit *i* of `NodeRecord.label_bitset`. A node that carries others
stores, in `NodeRecord.ensemble` (`u32`, formerly reserved and zero), the id of the *set* of
those others; 0 means none. A set is itself a name of the label registry: `U+0001`, then
three characters per member id, ascending, six bits each from `'0'`. No label can start with
`U+0001`. The set therefore reaches the dictionary, the WAL (`LabelIntern`) and the shared
name table with no code of its own.

A database with 64 labels or fewer has no set, and its records, dictionary and WAL are byte
for byte those of earlier releases. Beyond, node creation and label changes also log
`EnsembleNoeud` (0x66) and, for a shared writer's open transaction, `TxPairEnsemble` (0x67).

## 10. Size envelope (design targets)

| Artefact | megalaw (12 M nodes, 90 M edges) | PO (500 k nodes, 4 M edges) |
|----------|----------------------------------|-----------------------------|
| `substrate.nodes`    | 384 MiB (12 M × 32 B)     | 16 MiB   |
| `substrate.edges`    | 2.88 GiB (90 M × 32 B)    | 128 MiB  |
| `substrate.props`    | ~500 MiB (sparse)          | ~20 MiB  |
| `substrate.strings`  | ~800 MiB                   | ~30 MiB  |
| `substrate.tier0`    | 192 MiB                    | 8 MiB    |
| `substrate.tier1`    | 768 MiB                    | 32 MiB   |
| `substrate.tier2`    | 9.2 GiB                    | 384 MiB  |
| **Total on disk**    | **~15 GiB**                | **~620 MiB** |
| **Resident mmap (hot)** | **~1.2 GiB** (nodes + edges + tier0 + Hilbert window) | **~180 MiB** |

Compared to the current LpgStore snapshot approach (~110 GiB RSS for megalaw), this is a **≥60× reduction in resident memory** with a warm-cache retrieval path that hits tier0 directly from mmap.

## 11. Invariants summary (bytemuck / ABI)

1. All records are `#[repr(C)]`, contain only `Pod` fields, and have static asserts:
   ```rust
   const _: () = assert!(std::mem::size_of::<NodeRecord>() == 32);
   const _: () = assert!(std::mem::size_of::<EdgeRecord>() == 32);
   const _: () = assert!(std::mem::size_of::<PropertyPage>() == 4096);
   ```
2. All multi-byte integers are little-endian; u48 fields use a `[u8; 6]` wrapper with `from_le_bytes` / `to_le_bytes` accessors.
3. Reading via `bytemuck::cast_slice::<u8, NodeRecord>` is legal iff the mmap is aligned to `align_of::<NodeRecord>() == 8` — enforced by 4 KiB page alignment of file headers.
4. Writers MUST NOT tear-write cognitive-state fields (`energy`, `scar_util_affinity`, `centrality_cached`) in the mmap without going through the WAL path — atomicity is guaranteed by WAL replay on crash.

## 12. Versioning and forward compatibility

- Bumping `format_version` requires a migration step in `crates/obrain-substrate/src/migration.rs::table()` (there is no `obrain-migrate` crate: the table is in the substrate crate and runs in place at open, under the exclusive lock). State as of v0.0.1: 1 → 2 → 3.
- Unknown `flags` bits MUST be preserved on read-modify-write (mask-preserving update).
- `reserved` bytes in `substrate.meta` MUST be zero. (Readers do NOT verify this in v0.0.1 — see §0.)
- WAL opcodes are appended at the end of `WalKind`; an older binary stops at the first unknown opcode, hence the « forced checkpoint before any downgrade » rule (§0).

## 13. Validation Gates

These are the pass/fail criteria enforced by `make bench-compare` (T9) after both baseline and substrate JSON outputs are produced. Failing any gate → non-zero exit, blocks merge.

**Reference workloads**:
- **PO**: small fixture (~500 k nodes, ~4 M edges) — `~/.obrain/hub.db`
- **megalaw**: large fixture (~12 M nodes, ~90 M edges) — `~/.obrain/megalaw.obrain` (or user-provided path)

### Hard gates (MUST pass before T15 merge)

| Metric | Target (Substrate) | Baseline reference | Source |
|--------|-------------------|--------------------|--------|
| `rss_anon_peak` on megalaw | ≤ 1 GiB (≈1.07 × 10⁹ B) | 5–10 GiB | `RssSampler::peaks().0` |
| `rss_total_peak` on megalaw | ≤ 18 GiB | ~110 GiB | `RssSampler::peaks().1` |
| `open_duration` on megalaw | ≤ 100 ms | 5 000–15 000 ms | `bench-{baseline,substrate} --target megalaw` |
| `open_duration` on PO | ≤ 20 ms | 200–800 ms | same, `--target po` |
| `retrieval_latency` @ p95 on megalaw | ≤ 1 000 µs | 3 000–10 000 µs | criterion `retrieval` bench |
| `activation_latency` @ p95 on megalaw | ≤ 1 000 µs | 5 000–20 000 µs | criterion `activation` bench |
| `recall@10` vs baseline on megalaw | ≥ 99 % | — (Substrate must match LpgStore top-10 on a fixed query set of ≥ 1 000 queries) | T9 compare harness |
| `recall@100` vs baseline on megalaw | ≥ 99.5 % | — | T9 compare harness |

### Soft gates (warn, don't block)

| Metric | Target | Notes |
|--------|--------|-------|
| `crud_latency` @ p99 (single-node insert) on megalaw | ≤ 2 × baseline | Trade-off accepted: WAL roundtrip is heavier than in-memory LpgStore insert, but durability is the compensation. |
| `rss_anon_peak` steady-state growth over 1 h cognitive workload | ≤ 50 MiB | Catches thinker leaks. |
| `wal_size_bytes` growth rate under write workload | ≤ 2 × mutation throughput | Sanity check on WAL format overhead. |

### Correctness gates (green/red binary)

| Gate | Verification |
|------|--------------|
| Idempotent replay | SIGKILL test: 1 000 random mutations + SIGKILL at random offset → reopen → graph equal to state at last commit marker. Zero mismatches across 100 seeds. |
| Static ABI asserts | `cargo test -p obrain-substrate -- static_asserts` → all size_of / align_of match the format spec. |
| Schema CRC stability | Opening a database with mismatched `schema_crc32` → diagnostic error, no silent corruption. |
| LDleiden convergence | Modularity on megalaw ≥ 90 % of Louvain batch reference. |

### Running the gates

```bash
# Produce baseline JSONs
make bench-baseline PO_DB=/path/to/po.obrain MEGALAW_DB=/path/to/megalaw.obrain

# After T3 + T8 + T10 land — produce substrate JSONs
make bench-substrate

# Evaluate all gates (T9)
make bench-compare
```

`bench-compare` reads the two JSON pairs, applies the table above, emits a
markdown report to `target/bench/gates-report.md`, and exits non-zero on any
hard-gate failure.

## 14. Open questions (for T2 implementation review)

- Should `EdgeRecord.edge_type` promote to `u32` to accommodate richer typed-graph use cases? (Trade-off: +2 B per edge, 180 MiB on megalaw.)
- Should we add a `substrate.engram` sidecar for the engram cluster bitset, or keep `NodeRecord.flags.bit(3)` + `EdgeRecord.engram_tag`? (Trade-off: O(1) engram lookup vs. +16 B/node.)
- Hilbert rank: recompute incrementally on every 1% of dirty nodes, or defer to maintenance tick? (Trade-off: write amplification vs. stale locality.)
