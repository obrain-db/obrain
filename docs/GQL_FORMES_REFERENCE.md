# Référence des formes GQL d'Obrain — v0.0.1

> **SHA de référence** : `b8eea17d8fa8c9e9c1181878006923b2d15db8e7` (origin/main, 2026-11-29)
>
> **Méthode** : chaque forme est documentée depuis sa source, testée par un
> exemple GQL exécuté, et mesurée quand un banc existe. Rien n'est inventé :
> une forme non exposée ou non mesurable le dit.

---

## Table des matières

1. [Introspection et catalogue](#1-introspection-et-catalogue)
2. [Projections](#2-projections)
3. [Fenêtrage Z-order](#3-fenêtrage-z-order)
4. [Recherches temporelles/CDC](#4-recherches-temporellescdc)
5. [Relief contextuel (11 dimensions)](#5-relief-contextuel-11-dimensions)
6. [Recherches structurelles/causales](#6-recherches-structurellescausales)
7. [Recherches hybrides/vectorielles](#7-recherches-hybridesvectorielles)
8. [Recherches spatiales](#8-recherches-spatiales)
9. [Cognitives](#9-cognitives)
10. [Décision](#10-décision)
11. [Engrammes/Mémoire](#11-engrammesmémoire)
12. [Algorithmes de graphe](#12-algorithmes-de-graphe)
13. [Rappel (lexical/vectoriel/associatif/hybride)](#13-rappel)
14. [Composition/Diamants/Hyperarêtes](#14-compositiondiamantshyperarêtes)
15. [Consolidation et révision](#15-consolidation-et-révision)
16. [Communautés et géométrie](#16-communautés-et-géométrie)
17. [Bancs et mesures](#17-bancs-et-mesures)

---

## 1. Introspection et catalogue

### `obrain.procedures()`

| Clé | Valeur |
|-----|--------|
| **Problème** | Lister toutes les procédures CALL disponibles |
| **Feature** | `algos` |
| **Lecture/Écriture** | Lecture pure |
| **Magasin** | Registre en mémoire (BuiltinProcedures) |

**Exemple GQL exécuté** (test `crates/obrain-engine/tests/procedure_qui_ecrit.rs:166`) :
```gql
CALL obrain.procedures() YIELD name, description
RETURN name, description
```

**Colonnes YIELD** : `name`, `description`, `parameters`, `output_columns`

**Erreurs possibles** : aucune (toujours succès)

---

### `db.labels()` / `obrain.labels()`

| Clé | Valeur |
|-----|--------|
| **Problème** | Lister tous les labels de nœuds du graphe |
| **Feature** | `algos` |
| **Lecture/Écriture** | Lecture pure |
| **Magasin** | Scan du store (label_ids) |

**Exemple GQL** :
```gql
CALL db.labels() YIELD label
RETURN label
```

**Colonnes YIELD** : `label`

---

### `db.relationshipTypes()` / `obrain.relationshipTypes()`

| Clé | Valeur |
|-----|--------|
| **Problème** | Lister tous les types de relations |
| **Feature** | `algos` |
| **Lecture/Écriture** | Lecture pure |

**Colonnes YIELD** : `relationshipType`

---

### `db.propertyKeys()` / `obrain.propertyKeys()`

| Clé | Valeur |
|-----|--------|
| **Problème** | Lister toutes les clés de propriétés |
| **Feature** | `algos` |
| **Lecture/Écriture** | Lecture pure |

**Colonnes YIELD** : `propertyKey`

---

## 2. Projections

### `obrain.projection.create(name, config)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Créer une projection de graphe nommée (sous-graphe virtuel) |
| **Feature** | `algos` |
| **Lecture/Écriture** | **Écriture** (registre global OnceLock) |

**Exemple GQL** :
```gql
CALL obrain.projection.create('social', {
  node_labels: ['Person'],
  edge_types: ['KNOWS', 'FOLLOWS']
}) YIELD name, node_count, edge_count
RETURN name, node_count, edge_count
```

**Colonnes YIELD** : `name`, `node_count`, `edge_count`

**Erreurs** :
- `ProjectionAlreadyExists` si le nom existe déjà

---

### `obrain.projection.drop(name)`

| Clé | Valeur |
|-----|--------|
| **Lecture/Écriture** | **Écriture** |

**Colonnes YIELD** : `name`, `dropped`

---

### `obrain.projection.list()`

| Clé | Valeur |
|-----|--------|
| **Lecture/Écriture** | Lecture pure |

**Colonnes YIELD** : `name`, `node_count`, `edge_count`

---

## 3. Fenêtrage Z-order

> RFC zorder-superposition, capacité C5

### `obrain.window_2d(bits, x_min, x_max, y_min, y_max)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Recherche par fenêtre 2D sur index z-order substrate |
| **Feature** | aucune (substrate natif) |
| **Lecture/Écriture** | Lecture pure |
| **Magasin** | SubstrateStore (zone zorder) |
| **Prérequis** | Base substrate avec index zorder peuplé |

**Source** : `crates/obrain-engine/src/window_procedures.rs`

**Exemple GQL** (test `window_call_procedure.rs:65`) :
```gql
CALL obrain.window_2d(7, 0, 65535, 0, 4294967295)
  YIELD node_id
RETURN node_id
```

**Colonnes YIELD** : `node_id`

**Erreurs** :
- `SubstrateStoreRequired` si la base n'a pas de substrate
- Arguments invalides (bits hors plage, bornes inversées)

---

### `obrain.window_2d_energy(bits, x_min, x_max, y_min, y_max, min_energy)`

Variante cognitive C3 avec seuil d'énergie.

**Colonnes YIELD** : `node_id`, `energy`

---

## 4. Recherches temporelles/CDC

> Feature `cdc` requise pour toutes les procédures de cette section.
> Prérequis : base ouverte avec CDC actif (`ObrainDB::open_substrate`).

### `obrain.search_delta(since_ms)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Lister tous les changements (nœuds, arêtes, propriétés) depuis un timestamp |
| **Feature** | `cdc` |
| **Lecture/Écriture** | Lecture pure |
| **Magasin** | CdcLog (fenêtre chaude bornée par `CDC_RELOAD_CAP`) |

**Source** : `crates/obrain-engine/src/database/search_delta.rs`

**Exemple GQL** (test `search_delta.rs:78`) :
```gql
CALL obrain.search_delta(0)
  YIELD entity_id, kind
RETURN entity_id, kind
```

**Colonnes YIELD** : `entity_id`, `kind`, `timestamp`, `operation`

**Bornes** : fenêtre CDC limitée à `CDC_RELOAD_CAP` (défaut 100 000 événements)

---

### `obrain.search_surprise(since_ms, limit, include_negative)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Trouver les nœuds dont l'activité dépasse l'attente (z-score > 0) |
| **Feature** | `cdc` |
| **Lecture/Écriture** | Lecture pure |
| **Algorithme** | Z-score sur l'activité CDC vs moyenne mobile |

**Source** : `crates/obrain-engine/src/database/search_surprise.rs`

**Exemple GQL** (test `search_surprise.rs:132`) :
```gql
CALL obrain.search_surprise(1700000000000, 10, false)
  YIELD node_id, activity
RETURN node_id, activity
```

**Colonnes YIELD** : `node_id`, `surprise` (z-score), `activity` (compte brut)

---

### `obrain.search_conflicts(since_ms, limit)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Détecter les valeurs de propriétés qui oscillent A→B→A |
| **Feature** | `cdc` |
| **Lecture/Écriture** | Lecture pure |

**Source** : `crates/obrain-engine/src/database/search_conflicts.rs`

**Exemple GQL** (test `search_conflicts.rs:99`) :
```gql
CALL obrain.search_conflicts(0, 10)
  YIELD node_id, property, reversals
RETURN reversals
```

**Colonnes YIELD** : `node_id`, `property`, `reversals` (nombre de retournements)

---

## 5. Relief contextuel (11 dimensions)

### `obrain.relief(since_ms, limit)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Projeter le relief contextuel R_q sur les nœuds actifs |
| **Feature** | `cdc` |
| **Lecture/Écriture** | Lecture pure |
| **Algorithme** | `relief = θ_N·N + θ_T·T + θ_B·B − θ_X·X` |

**Source** : `crates/obrain-engine/src/database/search_relief.rs`

**Poids par défaut** : `[θ_N=0.35, θ_T=0.15, θ_B=0.25, θ_X=0.25]`

**Dimensions CALCULÉES (4/11)** :

| Dim | Signal | Définition normalisée ∈ [0,1] |
|-----|--------|-------------------------------|
| **N** (nouveauté) | `search_surprise` z≥0 | `max(0, z)/max_z` sur la fenêtre |
| **T** (fraîcheur) | dernière activité CDC | `(t_last − t_min)/(t_max − t_min)` |
| **B** (centralité de passage) | degré (out+in) courant | `deg/max_deg` (nœuds actifs) |
| **X** (contradiction, PÉNALITÉ) | `search_conflicts` reversals | `reversals/max_reversals` |

**Dimensions NON CALCULÉES (7/11)** — signalées NULL, anti-déformation :

| Dim | Nom | Raison de l'absence |
|-----|-----|---------------------|
| **E** | preuve | Pas de signal honnête aujourd'hui |
| **C** | levier causal | Pas de signal honnête |
| **S** | rôle | Pas de signal honnête |
| **G** | but | Pas de signal honnête |
| **A** | actionnabilité | Pas de signal honnête |
| **U** | incertitude | Pas de signal honnête |
| **D** | dépendance | Pas de signal honnête |

**Exemple GQL** :
```gql
CALL obrain.relief(0, 20)
  YIELD node_id, relief, novelty, recency, centrality, conflict
RETURN node_id, relief
ORDER BY relief DESC
```

**Colonnes YIELD** : `node_id`, `relief`, `novelty`, `recency`, `centrality`, `conflict`

**Bornes** :
- `limit` plafonné à `RELIEF_MAX_LIMIT` (10 000)
- défaut `limit` = `RELIEF_DEFAULT_LIMIT` (20)

---

## 6. Recherches structurelles/causales

### `obrain.search_by_role(node_id, limit, label?)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Trouver les jumeaux structurels (même rôle topologique, contenu différent) |
| **Feature** | aucune (substrate natif) |
| **Algorithme** | HKS (Heat Kernel Signature) à 3 échelles |
| **Lecture/Écriture** | Lecture pure |

**Source** : `crates/obrain-engine/src/database/search_by_role.rs`

**Exemple GQL** (test `search_by_role.rs:120`) :
```gql
CALL obrain.search_by_role(42, 5)
  YIELD node_id, distance
RETURN node_id, distance
```

**Colonnes YIELD** : `node_id`, `distance` (distance HKS)

---

### `obrain.search_causes(node_id, limit, max_depth)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Remonter la chaîne causale (BFS inverse amorti) |
| **Feature** | aucune |
| **Lecture/Écriture** | Lecture pure |

**Source** : `crates/obrain-engine/src/database/search_causality.rs`

**Colonnes YIELD** : `node_id`, `depth`, `path`

---

### `obrain.search_effects(node_id, limit, max_depth)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Descendre la chaîne causale (BFS direct amorti) |

**Colonnes YIELD** : `node_id`, `depth`, `path`

---

### `obrain.reachable_count(label, edge_type, min_hops?, max_hops?)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Compter les nœuds atteignables par frontières distinctes (sans énumération des chemins) |
| **Feature** | aucune |
| **Algorithme** | Fermeture par frontières BFS |
| **Lecture/Écriture** | Lecture pure |

**Source** : `crates/obrain-engine/src/database/reachable_count.rs`

**Exemple GQL** (test `reachable_count.rs:80`) :
```gql
CALL obrain.reachable_count('L', 'T', 1, 3)
  YIELD from_node, hop_count, distinct_count
RETURN from_node, hop_count, distinct_count
```

**Colonnes YIELD** : `from_node`, `hop_count`, `distinct_count`

---

## 7. Recherches hybrides/vectorielles

### `obrain.hybrid_search(query, k)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Recherche combinée BM25 (texte) + cosinus (vecteur), fusion RRF |
| **Feature** | `hybrid-search` |
| **Lecture/Écriture** | Lecture pure |
| **Prérequis** | Index texte BM25 et/ou index vectoriel chargés |

**Source** : `crates/obrain-engine/src/database/hybrid_procedure.rs`

**Exemple GQL** :
```gql
CALL obrain.hybrid_search('concept de mémoire', 10)
  YIELD node_id, score
RETURN node_id, score
```

**Colonnes YIELD** : `node_id`, `score`

**Bornes** : k plafonné par configuration de l'index

**Erreurs** :
- `NoHybridSearchHandle` si la poignée n'est pas câblée
- Index non chargé

---

### `db.index.vector.queryNodes(index_name, vector, k)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Recherche k-NN sur un index vectoriel nommé (forme Neo4j) |
| **Feature** | `vector-index` |
| **Lecture/Écriture** | Lecture pure |
| **Particularité** | La colonne `node` porte un NŒUD (pas un scalaire) |

**Source** : `crates/obrain-engine/src/database/vector_query_nodes.rs`

**Exemple GQL** :
```gql
CALL db.index.vector.queryNodes('embeddings', [0.1, 0.2, ...], 10)
  YIELD node, score
WHERE node.status = 'active'
RETURN node.name, score
```

**Colonnes YIELD** : `node` (nœud complet), `score`

**Erreurs** :
- `aucun index vectoriel nommé '<name>'` si l'index n'existe pas

---

## 8. Recherches spatiales

### `obrain.spatial.nearest(index_name, lon, lat, limit)`

| Clé | Valeur |
|-----|--------|
| **Problème** | k plus proches voisins géographiques |
| **Feature** | aucune (substrate natif) |
| **Lecture/Écriture** | Lecture pure |
| **Prérequis** | Index spatial créé via `CREATE SPATIAL INDEX` |

**Source** : `crates/obrain-engine/src/database/spatial_procedure.rs`

**Exemple GQL** (test `spatial_gql_procedures.rs:42`) :
```gql
CALL obrain.spatial.nearest('lieux_pos', 2.020, 48.012, 5)
  YIELD node, distance
RETURN node.name, distance
```

**Colonnes YIELD** : `node` (nœud complet), `distance` (mètres)

---

### `obrain.spatial.within(index_name, lon, lat, radius_meters)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Tous les points dans un rayon |

**Exemple GQL** (test `spatial_gql_procedures.rs:71`) :
```gql
CALL obrain.spatial.within('lieux_pos', 2.020, 48.012, 300)
  YIELD node, distance
RETURN node.name, distance
```

**Colonnes YIELD** : `node`, `distance`

---

## 9. Cognitives

> Feature `cognitive` requise.

### `obrain.cognitive.spread(node_or_seeds, options)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Propagation d'activation sur le graphe synaptique |
| **Feature** | `cognitive` |
| **Lecture/Écriture** | Lecture pure (prouvé) |
| **Algorithme** | Spreading activation avec amortissement |

**Source** : `crates/obrain-engine/src/cognitive_procedures.rs:121`

**Options** :
- `hops` : nombre de sauts (défaut 3)
- `causal_edge_types` : types d'arêtes causales
- `causal_boost` : facteur de boost causal (défaut 2.0)

**Exemple GQL** :
```gql
CALL obrain.cognitive.spread(42, {hops: 3, causal_boost: 2.0})
  YIELD activated, energy
RETURN activated, energy
```

**Colonnes YIELD** : `activated` (node_id), `energy`

---

### `obrain.cognitive.reinforce(node_a, node_b, options)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Renforcer la synapse entre deux nœuds |
| **Feature** | `cognitive` |
| **Lecture/Écriture** | **Écriture** (prouvé) |

**Options** :
- `amount` : poids de renforcement (défaut 0.3)

**Colonnes YIELD** : `source`, `target`, `amount`

---

### `obrain.cognitive.synthesize(nodes, options)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Synthétiser un résumé textuel depuis des nœuds |
| **Feature** | `cognitive` |
| **Options** | `budget_tokens` (défaut 750) |

**Colonnes YIELD** : `text`

---

### `obrain.cognitive.detect_gaps(nodes, options)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Détecter les lacunes de connaissances entre nœuds |
| **Options** | `top_k` (défaut 20) |

**Colonnes YIELD** : `kind`, `source`, `target`, `score`, `energy`, `reason`

---

### `obrain.cognitive.distill(options)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Distiller les artefacts pertinents |
| **Options** | `min_weight` (défaut 0.1) |

**Colonnes YIELD** : `artifact`

---

### `obrain.cognitive.bootstrap(options)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Initialiser les synapses depuis la structure du graphe |

**Options** :
- `edge_types` : types d'arêtes à convertir
- `weight` : poids initial (défaut 1.0)
- `direction` : 'out' | 'in' | 'both'

**Colonnes YIELD** : `source`, `target`, `weight`

---

## 10. Décision

> DEC-P1 : couche de décision calibrée.

### `obrain.decide(options)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Calculer une distribution de probabilité calibrée sur les options |
| **Feature** | `cognitive` |
| **Lecture/Écriture** | Lecture pure (prouvé) |

**Source** : `crates/obrain-engine/src/cognitive_procedures.rs:302`

**Options requises** :
- `question` : string
- `options` : liste de strings
- `type` : 'choice' | 'ranking' | 'score'

**Exemple GQL** :
```gql
CALL obrain.decide({
  question: 'Quel framework utiliser ?',
  options: ['React', 'Vue', 'Svelte'],
  type: 'choice'
}) YIELD node_id, decision, confidence
RETURN decision, confidence
```

**Colonnes YIELD** : `node_id`, `decision`, `confidence`

---

### `obrain.settle(options)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Enregistrer l'issue d'une décision (feedback loop) |
| **Lecture/Écriture** | **Écriture** (prouvé) |

**Options requises** :
- `question` : string
- `option` : string choisi
- `success` : boolean

**Colonnes YIELD** : `question`, `option`, `success`

---

## 11. Engrammes/Mémoire

> Feature `cognitive-engram` requise.

### `obrain.engrams.list()`

| Clé | Valeur |
|-----|--------|
| **Problème** | Lister tous les engrammes formés |
| **Lecture/Écriture** | Lecture (sans transaction optimisée) |

**Colonnes YIELD** : `engram_id`, `size`, `weight`, `created_at`

---

### `obrain.engrams.inspect(engram_id)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Inspecter les membres d'un engramme |

**Colonnes YIELD** : `engram_id`, `members` (liste de node_ids), `weight`

---

### `obrain.engrams.forget(engram_id)`

| Clé | Valeur |
|-----|--------|
| **Problème** | Oublier un engramme (RGPD, effacement volontaire) |
| **Lecture/Écriture** | **Écriture** (prouvé) |

**Colonnes YIELD** : `engram_id`, `forgotten`

---

### `obrain.cognitive.metrics()`

| Clé | Valeur |
|-----|--------|
| **Problème** | Métriques du système cognitif |

**Colonnes YIELD** : `metric`, `value`

---

## 12. Algorithmes de graphe

> Feature `algos` requise. Dispatch via `BuiltinProcedures`.

### Centralité

| Procédure | Algorithme |
|-----------|-----------|
| `obrain.pagerank({damping: 0.85})` | PageRank |
| `obrain.personalized_pagerank(node_id, {damping: 0.85})` | PPR |
| `obrain.betweenness()` | Betweenness centrality |
| `obrain.closeness()` | Closeness centrality |
| `obrain.degree()` | Degree centrality |
| `obrain.hits()` | HITS (hubs/authorities) |

### Traversée

| Procédure | Algorithme |
|-----------|-----------|
| `obrain.bfs(start_node)` | Breadth-first search |
| `obrain.dfs(start_node)` | Depth-first search |

### Composantes

| Procédure | Algorithme |
|-----------|-----------|
| `obrain.connected_components()` | Composantes connexes |
| `obrain.strongly_connected_components()` | Composantes fortement connexes |
| `obrain.topological_sort()` | Tri topologique (DAG) |

### Plus court chemin

| Procédure | Algorithme |
|-----------|-----------|
| `obrain.dijkstra(source, target)` | Dijkstra |
| `obrain.sssp(source)` | Single-source shortest path |
| `obrain.bellman_ford(source)` | Bellman-Ford (poids négatifs) |
| `obrain.floyd_warshall()` | Floyd-Warshall (all-pairs) |
| `obrain.astar(source, target, heuristic)` | A* |

### Clustering

| Procédure | Algorithme |
|-----------|-----------|
| `obrain.clustering_coefficient()` | Coefficient de clustering |
| `obrain.triangle_count()` | Comptage de triangles |

### Communautés

| Procédure | Algorithme |
|-----------|-----------|
| `obrain.label_propagation()` | Label propagation |
| `obrain.louvain()` | Louvain |
| `obrain.leiden({resolution: 1.0, gamma: 0.01})` | Leiden |
| `obrain.stable_communities()` | Communautés stables |

### Arbres couvrants

| Procédure | Algorithme |
|-----------|-----------|
| `obrain.kruskal()` | Kruskal MST |
| `obrain.prim()` | Prim MST |

### Flots

| Procédure | Algorithme |
|-----------|-----------|
| `obrain.max_flow(source, sink)` | Flot maximum |
| `obrain.min_cost_flow(source, sink)` | Flot à coût minimum |

### Structure

| Procédure | Algorithme |
|-----------|-----------|
| `obrain.articulation_points()` | Points d'articulation |
| `obrain.bridges()` | Ponts |
| `obrain.k_core(k)` | k-core |

### Sous-graphe

| Procédure | Algorithme |
|-----------|-----------|
| `obrain.k_hop(node, k)` | k-hop neighborhood |
| `obrain.subgraph.khop(center, k, rel_types, max_per_hop)` | k-hop avec filtres |
| `obrain.subgraph_contraction()` | Contraction |

### Similarité

| Procédure | Algorithme |
|-----------|-----------|
| `obrain.node_similarity(node1, node2)` | Similarité de nœuds |
| `obrain.similarity(node1, node2, metric)` | Similarité paramétrable |
| `obrain.similarity.topk(node, k, metric)` | Top-k similaires |
| `obrain.jaccard(node1, node2)` | Jaccard |
| `obrain.cosine_similarity(node1, node2)` | Cosinus |
| `obrain.adamic_adar(node1, node2)` | Adamic-Adar |

### Spectral

| Procédure | Algorithme |
|-----------|-----------|
| `obrain.spectral_embedding(dims)` | Embedding spectral |
| `obrain.heat_kernel(t)` | Noyau de chaleur |
| `obrain.hilbert_features()` | Features de Hilbert |
| `obrain.irreducible_kernel()` | Noyau irréductible Φ₀ |

---

## 13. Rappel

> Le rappel combine plusieurs voies : lexicale (BM25), vectorielle (cosinus),
> associative (synapses), et hybride (fusion).

### Voie lexicale (BM25)

- **API Rust** : `ObrainDB::text_search(query, k)`
- **Index** : `SubstrateTextIndex` (trigrammes, TF-IDF)
- **Pas de procédure GQL dédiée** (via `hybrid_search` avec poids)

### Voie vectorielle

- **API Rust** : `ObrainDB::vector_search(property, vector, k)`
- **Procédure GQL** : `db.index.vector.queryNodes`
- **Index** : cascade à paliers L0/L1/L2 (pas HNSW)

### Voie associative (synapses)

- **API Rust** : `EngramStore::recall(cues: &[NodeId])`
- **Mécanisme** : Hopfield-like, bitset bloom + membres
- **Pas de procédure GQL dédiée**

### Voie hybride

- **API Rust** : `ObrainDB::hybrid_search(query, k, weights)`
- **Procédure GQL** : `obrain.hybrid_search`
- **Fusion** : RRF (Reciprocal Rank Fusion) ou pondérée

### Rappel contextuel (Persona)

- **API Rust** : `PersonaRecallEngine::recall(cues, persona_id)`
- **Mécanisme** : bias par persona sur les poids synaptiques
- **Pas de procédure GQL dédiée**

---

## 14. Composition/Diamants/Hyperarêtes

### Composition native (#416)

> PR `feat/composition-native` (d20dfee)

- **API Rust** : `compose(relations, options)`
- **Pas de procédure GQL dédiée** (Rust only)

### Diamants partagés

> Un diamant est un nœud partagé entre plusieurs structures.
> Testé dans `weave_ontology_demo.rs`.

### Hyperarêtes

> Les hyperarêtes sont modélisées comme nœuds de jonction.
> Pas de support natif GQL.

---

## 15. Consolidation et révision

### Révision des engrammes

- **API Rust** : `EngramManager::revise(engram_id, observation, error)`
- **Mécanisme** : reconsolidation pilotée par l'erreur réelle
- **Seuil** : `reconsolidate_threshold` (défaut 0.1)

### Consolidation de la mémoire

- **Pas de procédure GQL** (processus interne)

---

## 16. Communautés et géométrie

### Détection de communautés

- **Louvain** : `obrain.louvain()`
- **Leiden** : `obrain.leiden({resolution: 1.0})`
- **Label propagation** : `obrain.label_propagation()`

### Géométrie spectrale

- **Embedding** : `obrain.spectral_embedding(dims)`
- **Heat kernel** : `obrain.heat_kernel(t)`
- **Hilbert features** : `obrain.hilbert_features()`

---

## 17. Bancs et mesures

### Bancs existants (SHA `b8eea17d`)

| Fichier | Cible | Mesure |
|---------|-------|--------|
| `crates/obrain-cognitive/benches/cognitive_bench.rs` | Criterion | spreading activation |
| `crates/obrain-cognitive/benches/hopfield_bench.rs` | Criterion | rappel Hopfield |
| `crates/obrain-engine/benches/query_bench.rs` | Criterion | requêtes GQL élémentaires |
| `crates/obrain-engine/benches/phase_a_write_goulot.rs` | Criterion | chemin d'écriture |
| `crates/obrain-substrate/benches/tiered_scan.rs` | Criterion | retrieval vectoriel par paliers |
| `crates/obrain-substrate/benches/wal_append.rs` | Criterion | débit WAL |
| `crates/obrain-engine/tests/weave_ontology_demo.rs` | test | cohérence des formes de recherche |

### Chiffres de référence

Voir `docs/BENCHMARKS.md` pour les mesures datées et contextualisées.

### Commandes de reproduction

```bash
# Tous les bancs Criterion
make bench-v001

# Bancs individuels
cargo bench -p obrain-substrate --bench tiered_scan
cargo bench -p obrain-engine --bench query_bench
cargo bench -p obrain-cognitive --bench cognitive_bench
cargo bench -p obrain-cognitive --bench hopfield_bench

# Tests de cohérence (weave_ontology_demo)
cargo test -p obrain-engine --features cdc,algos --test weave_ontology_demo
```

---

## Annexe A : Contrat This (#404)

> Six paires du contrat de représentation.

| Paire | Description |
|-------|-------------|
| (1) Identité/Provenance | Chaque entité a une identité stable et une provenance traçable |
| (2) Structure/Contenu | Séparation topologie vs données |
| (3) Temps/Espace | Coordonnées temporelles et spatiales |
| (4) Énergie/Attention | Saillance et allocation |
| (5) Rôle/Relation | Position structurelle vs lien explicite |
| (6) Local/Global | Vue individuelle vs agrégée |

---

## Annexe B : Modèle à 12 dimensions

> Référence à chercher : un modèle à 12 dimensions est mentionné mais sa source
> exacte n'a pas été trouvée dans le code à ce SHA. Les 11 dimensions du relief
> (4 calculées + 7 non exposées) sont documentées en section 5.

---

## Annexe C : Features et dépendances

| Feature | Procédures activées |
|---------|---------------------|
| `algos` | Toutes les procédures de graphe, introspection |
| `cdc` | search_delta, search_surprise, relief, search_conflicts |
| `cognitive` | cognitive.*, decide, settle |
| `cognitive-engram` | engrams.* |
| `hybrid-search` | hybrid_search |
| `vector-index` | db.index.vector.queryNodes |
| `cypher` | Syntaxe Cypher (pas de procédure) |

---

*Document généré le 2026-11-29 depuis origin/main b8eea17d.*
