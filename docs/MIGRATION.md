---
title: Migration Guide — LpgStore → SubstrateStore
description: Step-by-step migration of legacy `.obrain` databases to the Substrate format.
tags:
  - migration
  - substrate
  - operations
---

# Migration Guide — LpgStore → SubstrateStore

## Shrinking a database written with one page per node

Databases written before #265, or filled by a bulk import before v0.0.1, give
each node its own 4 KiB property page, almost always mostly empty. Current
writes pack seven short nodes per page. To rewrite an existing database, close
it and run

```sh
cargo run --release --locked -p obrain-substrate --example retasser -- \
  "$SOURCE" "$DESTINATION"
```

The source is left untouched. The copy takes about as much time as reading
every node and relationship twice: each one is compared with the source before
`$DESTINATION` gets its name. `du -sh` on both tells what was gained; one
million nodes with six short properties went from 4,100 MiB of properties to
558. The copy also gives back the blocks of zeros that older versions wrote in
their columns, 5.3 GiB on one database of 4 million nodes. Keep the source until
the application has run on the copy.

## Recovering vectors and long values that read as absent

Before v0.0.1, two defects left vectors and values over 256 bytes in their
files while the database read them as absent, without saying so: a bulk import
killed before its checkpoint, and two processes in shared writing where the
late one published the dictionary. An open now logs a warning when it finds
files the database does not know. To list every file that holds more than what
is read, without writing anything:

```sh
cargo run --release --locked -p obrain-substrate --example completer_colonnes -- "$BASE"
```

To make those values readable, stop every program that uses the database, copy
it, then add `--ecrire`. A property removed from a node while its file was
unknown gets its old value back. If the nodes were renumbered since the
database was created, unknown files are left out: they would give a node the
value of another.

## Before importing node labels (v0.0.1)

A database holds up to **65 535 names**, shared by its node labels and by the
combinations of labels described below. The first 64 labels each own one bit
of `NodeRecord.label_bitset`. The labels after them have none: a node that
carries some of them points to the *set* it carries, and each distinct set is
one more name. A node carries at most 1 365 labels without a bit.

A name stays registered after its last node loses the label or is deleted.
Edge types and property keys have separate registries.

A small set of labels combined freely can produce many sets. Labels used
alone or in a few fixed combinations cannot: 200 node kinds, one label each,
use 336 names (200 labels, 136 sets). Register the labels you filter on most
first, so that they get a bit.

For a new database, check the distinct label names in the entire input
and in the writes the application will perform later. For an existing
database, use a current copy with writers stopped. From the repository root,
pass its directory and the exact names the application needs, one argument
per label. For example, to check `File`, `Function` and `Class`, run

```sh
cargo run --locked -p obrain-substrate --example verifier_etiquettes -- \
  "$OBRAIN_COPY" File Function Class
```

Set `OBRAIN_COPY` to the directory containing `substrate.meta`. The example
opens the copy read-only. With no names it lists the registered names and
remaining capacity. With names it also lists missing ones and exits with an
error if the request exceeds capacity. Duplicates count once. Names are
nonempty and at most 4 096 UTF-8 bytes.

The check cannot reserve names or predict another writer's allocations. If
capacity is insufficient, decide which labels can be reused or which graphs
belong in separate databases before importing. A full registry can still
accept writes using known names. Changing a label to a property changes
queries and constraints and requires an explicit migration decision.

A database that has a 65th label cannot be opened by an earlier release:
its dictionary is at version 10, and an earlier release refuses it. One with
64 labels or fewer is written byte for byte as before.

See [the example](../crates/obrain-substrate/examples/verifier_etiquettes.rs)
and [the capacity tests](../crates/obrain-substrate/tests/capacite_etiquettes.rs).

## Historical LpgStore conversion notes

The following instructions refer to a separate hub and migration tool.
This workspace ships neither command. Check the version and tools of the
source deployment before using these notes.

**Applies to:** Obrain ≥ 0.2.0 (T17 Substrate cutover).

As of this release, Obrain's primary storage backend is
[`SubstrateStore`](./architecture/overview.md#storage) — a single mmap'd
file where the topology is the storage. The legacy `LpgStore`
(in-memory graph + bincode snapshots + separate HNSW/BM25 indexes) is
deprecated and will be removed in a subsequent release.

This guide walks you through migrating existing `.obrain` databases
without data loss.

## TL;DR

```bash
# 1. Stop the hub / any writer
obrain-hub stop

# 2. Snapshot the legacy file as insurance
cp -a /path/to/db.obrain /path/to/db.obrain.pre-substrate.bak

# 3. Run the migrator (dry-run first — ALWAYS)
obrain-migrate --db /path/to/db.obrain --dry-run

# 4. Run it for real
obrain-migrate --db /path/to/db.obrain --upgrade

# 5. Reopen with the new binary — substrate is auto-detected
obrain-hub start
```

## What changes

| Aspect | Legacy (LpgStore) | Substrate |
|---|---|---|
| On-disk layout | `.obrain` bincode snapshot + sidecar WAL | `substrate.obrain/` directory (mmap zones + WAL) |
| Cognitive state | 7 separate stores, rehydrated on open, WAL-bypass gotchas | Inline columns on nodes/edges, WAL-logged by construction |

The performance figures that used to sit in this table (open time ≤ 100 ms on
10⁶ nodes, RSS ≤ 1 GiB, retrieval p95 ≤ 1 ms, recall@10 ≥ 99 %) are the
**targets of the Substrate RFC** (`docs/rfc/substrate/format-spec.md` §10),
not measurements. What has actually been measured, with the command, the
machine and the load, is in [`docs/BENCHMARKS.md`](BENCHMARKS.md); nothing
there measures open time, RSS or recall yet.

## Snapshot and rollback plan

**Always snapshot before migrating.** The migrator is one-way in the
sense that the substrate directory is a new layout; the `.obrain`
file is not modified in place, but any downstream tooling that only
knows the legacy format will not understand the new directory.

- Keep the `.obrain.pre-substrate.bak` file for **≥ 7 days** on hot
  storage. If a regression surfaces during that window, you can roll
  back to a binary ≤ 0.1.x (tagged on crates.io and GitHub releases
  under `legacy-v0.1`) that still reads the legacy format.
- After the 7-day window, archive the `.bak` to cold storage; you can
  re-run the migrator at any time later.

## Step-by-step

### 1. Quiesce writers

Stop any process that holds the database open for writes. This
includes `obrain-hub`, any CLI with `--read-write`, and any in-process
embedders.

```bash
systemctl stop obrain-hub
# or if you run it in a terminal:
kill -TERM $(pgrep -f obrain-hub)
```

### 2. Back up the legacy file

```bash
cp -a /var/lib/obrain/db.obrain /var/lib/obrain/db.obrain.pre-substrate.bak
```

The migrator does not modify the source file, but the defence-in-depth
cost is negligible.

### 3. Dry-run the migrator

```bash
obrain-migrate \
  --db /var/lib/obrain/db.obrain \
  --dry-run \
  --log-level info
```

The dry-run will:

- Validate the `.obrain` file header and checksums.
- Enumerate nodes, edges, properties, and indexes.
- Report the expected substrate layout (node zone size, edge zone size,
  property page count, string heap size).
- **Not write anything.**

Inspect the output. If the dry-run reports errors, do not proceed —
file an issue with the dry-run log attached.

### 4. Run the upgrade

```bash
obrain-migrate \
  --db /var/lib/obrain/db.obrain \
  --upgrade \
  --out /var/lib/obrain/substrate.obrain
```

The migrator writes to `substrate.obrain/` (a directory). The original
`.obrain` file is untouched.

Under the hood:

1. Read the legacy snapshot into memory (one-shot).
2. Allocate the substrate zones (nodes, edges, props, string heap).
3. Write records with the new 32 B / 30 B layout.
4. Rebuild embedding tiers L0 / L1 / L2 from the existing `embedding`
   property.
5. Run initial `LDleiden` to populate `community_id`.
6. `msync` all zones + fsync the WAL checkpoint.

The migrator is idempotent with respect to the substrate output: if
`--out` already exists, it fails unless `--force` is passed.

### 5. Point the hub at the new database

Update `hub.toml`:

```toml
[storage]
# Old:
# path = "/var/lib/obrain/db.obrain"

# New:
path = "/var/lib/obrain/substrate.obrain"
```

Then restart:

```bash
systemctl start obrain-hub
```

The hub auto-detects the substrate format by directory layout — no
feature flag is needed.

### 6. Verify

```bash
# Startup time (RFC target ≤ 100 ms on 10⁶ nodes — not yet measured, see docs/BENCHMARKS.md):
time obrain-cli --db /var/lib/obrain/substrate.obrain ping

# Counts match:
obrain-cli --db /var/lib/obrain/substrate.obrain stats
# node_count: <same as before>
# edge_count: <same as before>

# Retrieval sanity check:
obrain-cli --db /var/lib/obrain/substrate.obrain \
  vector-search --label Doc --property embedding --k 10 --query "<any text>"
```

Run your normal smoke tests against the hub before decommissioning
the backup.

## Rollback

If anything is wrong within the 7-day window:

```bash
systemctl stop obrain-hub
mv /var/lib/obrain/substrate.obrain /var/lib/obrain/substrate.obrain.broken
cp -a /var/lib/obrain/db.obrain.pre-substrate.bak /var/lib/obrain/db.obrain
# Point hub.toml back at the .obrain path, downgrade to obrain ≤ 0.1.x
systemctl start obrain-hub
```

Then file an issue with:

- The dry-run log
- The upgrade log
- The `substrate.obrain.broken` directory (tar it up) if size permits

## FAQ

**Q: Do I need to re-import from Neo4j?**
No. `obrain-migrate` reads the existing `.obrain` file directly. A
re-import is only needed if you want to pick up new `neo4j2obrain`
features (auto-computed embeddings, initial Ricci curvature, etc.).

**Q: Can I run substrate and legacy side by side?**
Yes, on different paths. A single process opens a single database.

**Q: What about custom cognitive extensions that wrote to LpgStore
directly?**
They must be ported to `SubstrateStore` or to the `GraphStoreMut`
trait. See the [architecture overview](./architecture/overview.md) and
the T6 cognitive stores migration (commit `84b0f5d1`).

**Q: What happens to my HNSW and BM25 indexes?**
HNSW is replaced by the L0/L1/L2 tier cascade (rebuilt during
migration). BM25 stays on the same trait — the inverted index is
still an `obrain-core::index::text::InvertedIndex`, rebuilt from the
substrate node stream.

## References

- [RFC-SUBSTRATE](./rfc/substrate/format-spec.md) — on-disk format
  specification, bit-precise.
- [WAL spec](./rfc/substrate/wal-spec.md) — durability semantics.
- [T9 validation gates](./rfc/substrate/format-spec.md#13-validation-gates) — recall,
  p95, RSS, startup.
- Cognitive quality reports (non publiés dans ce dépôt) —
  end-to-end quality measurements on PO / megalaw / wikipedia.
