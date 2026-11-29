# Référence des formes GQL cognitives d'Obrain

> **SHA relu** : `e9566e8360d37a05f9508b6ff7637df0fcea7990` (origin/main, 2026-11-29,
> squash de #462, SHA de la parité) ; la relecture de `obrain.cognitive.search` (§ 9)
> est faite à `main` `d78494ea` (#460) ; les autres relectures citent leur propre SHA.
> **Révision du document** : r6 — § 1 seulement : le correctif #464 (noms canoniques du
> catalogue, `main` `c9512422`) est consigné sous l'observation historique de #451, sans
> nouveau chiffre de banc. r5 rejouait la **parité** sur `main` avec la correction de
> multiplicité CDC (#462) : **14 verts**. r4 avait ajouté la **première série chronométrée**
> (classe *exploratoire*), mesurée au SHA `f3812527`, brute archivée sous
> `docs/bench/` ; r3 avait aligné les exemples sur les **chaînes exactes jouées**
> par le banc.
>
> **Deux états à ne pas confondre.** (a) **Parité** : passage **identifiant** sur
> `main` `e9566e83` (tête de la branche `2db8bef4`, arbre propre) → **14 verts, 0 rouge**,
> 75,60 s ; avant #462, le passage identifiant `5bb19f98` donnait **11 verts, 3 rouges**
> (historique conservé plus bas), assertions inchangées entre les deux. (b) **Chrono** : 34
> séries au SHA identifiant `f3812527`, **mesurées avant** #462, sur les **familles
> indépendantes seulement** : elles ne portent pas sur le code corrigé et ne sont pas
> rejouées ici.
> Voir [§ Mesures](#mesures-état-au-29-11).

## Légende des statuts

| Statut | Sens exact |
|---|---|
| **TEST** | La requête GQL figure, mot pour mot ou à l'argument près, dans un test du dépôt (fichier cité). Elle n'est **pas rejouée** par cette référence. |
| **RELU** | Signature, colonnes et erreurs lues dans le code source cité ; aucune requête jouée, aucun test de dépôt ne la porte. |
| **BANC** | Jouée par `gql_formes_bench.rs` avec parité/oracle ; ne devient « jouée » qu'après une exécution consignée (voir Mesures). |
| **RUST** | Forme Rust seule : aucune procédure `CALL`. |

Aucune forme n'est étiquetée « exécutée » : ce mot est réservé aux lignes du
tableau de Mesures, une fois des données brutes archivées.

## Règles communes (dispatch relu : `planner/lpg/mutation.rs`, `plan_call_procedure`)

- **`CALL` exige la feature `algos`** (« CALL procedures require the 'algos' feature »). Une feature de famille s'y ajoute (colonne *Features*).
- Ordre de résolution : `obrain.procedures` → catalogue (`db.labels`…) → `projection.*` → `window_*` → `search_delta` → `search_surprise` → `relief` → `search_by_role` → `search_causes/effects` → `reachable_count` → `search_conflicts` → `hybrid_search` → `db.index.vector.queryNodes` → `spatial.*` → `cognitive.*`/`decide`/`settle`/`engrams.*` → procédures utilisateur du catalogue → registre d'algorithmes (`BuiltinProcedures`).
- Les familles « recherche » sont **exécutées à la planification** et rendues par un résultat statique ; `YIELD` se lie **par nom de colonne** (alias admis). Une colonne inconnue → `YIELD column 'x' not found (available: …)`.
- Procédure non résolue → `Unknown procedure: '<nom>'. Use CALL obrain.procedures() to list available procedures.`
- Lecture seule : `query/plan.rs:308-401` (`PROCEDURES_DE_LECTURE`) liste les procédures admises en session `open_read_only`. Y figurent : catalogue, `projection.list`, `cognitive.spread`, `decide`, `window_2d`, `window_2d_energy`, `search_delta`, `search_surprise`, `relief`, `search_by_role`, `search_conflicts`, `search_causes`, `search_effects`, `reachable_count`, `hybrid_search`, `db.index.vector.queryNodes`. **Absentes** (donc refusées en lecture seule, ou transaction payée) : `projection.create/drop`, `cognitive.reinforce/bootstrap/distill/search/detect_gaps/synthesize`, `settle`, `engrams.*`, `cognitive.metrics`, et **`obrain.spatial.nearest/within`** — ce dernier point est relevé dans la liste ; son comportement réel en session lecture seule **n'est pas vérifié** (à tester, voir Limites).
- Les arguments des familles CDC, `by_role`, causalité et fenêtre sont lus comme **littéraux entiers ≥ 0** (`LogicalExpression::Literal(Value::Int64)`). Une valeur d'un autre type → `… argument i (nom) must be a non-negative integer`.
- Résultat Rust : `QueryResult { columns, column_types, rows: Vec<Vec<Value>>, … }`. Entier = `Value::Int64`, flottant = `Value::Float64`, chaîne = `Value::String`.

---

## 1. Catalogue et introspection

| Forme | Colonnes | Features | Effet | Statut |
|---|---|---|---|---|
| `CALL obrain.procedures()` (alias `procedures`) | `name, description, parameters, output_columns` (toutes chaînes) | `algos` | Lecture | TEST `tests/vector_query_nodes_209_rouge.rs:83`, `procedure_qui_ecrit.rs:166` ; BANC (export brut) |
| `CALL db.labels()` / `obrain.labels()` | `label` | `algos` | Lecture | RELU `mutation.rs:1190` |
| `CALL db.relationshipTypes()` / `obrain.relationshipTypes()` | `relationshipType` | `algos` | Lecture | RELU `mutation.rs:1198` |
| `CALL db.propertyKeys()` / `obrain.propertyKeys()` | `propertyKey` | `algos` | Lecture | RELU `mutation.rs:1206` |

`obrain.procedures()` est la **seule source fiable** des noms, paramètres et colonnes des
algorithmes du registre (§ 12) : le banc en exporte la sortie brute à chaque exécution.
Hors registre, **seules** `hybrid_search`, `db.index.vector.queryNodes` et `spatial.*` y sont ajoutées (`procedures.rs:384-389`) — **confirmé par exécution** (`procedures_export`, passage de parité du 29/11 sur b4f086d7) : `search_delta`, `relief`, `window_2d`, `reachable_count`, `decide` répondent `false` à « listé par `obrain.procedures()` ».

**Défaut de catalogue mesuré** (même passage ; **historique** — corrigé par #464, voir
ci-dessous ; les numéros de ligne cités sont ceux de `main` `b4f086d7`) : quatre algorithmes sont listés sous un **double préfixe** — `obrain.obrain.heat_kernel_diffusion`, `obrain.obrain.hilbert_features`, `obrain.obrain.spectral_embedding`, `obrain.obrain.subgraph_contraction`. Cause lue : `register()` retire `obrain.` pour la **clé** (`procedures.rs:48`) mais `list()` reformate `format!("obrain.{}", algo.name())` sur le nom **non** dépouillé (`:146`). Ces quatre sont joignables par `CALL obrain.spectral_embedding(…)` (clé) mais annoncés sous un nom qui ne résout pas. Propriétaire : lot code. Autre doublon listé : `obrain.k_core` (`node_id, core_number, max_core`) et `obrain.kcore` (`node_id, value`). Les familles CDC (`search_*`, `relief`), `window_*`, `reachable_count`, `projection.*`, `cognitive.*`, `decide`, `settle` et `engrams.*` **ne figurent pas** dans `obrain.procedures()` : l'absence d'une procédure dans ce catalogue ne prouve pas qu'elle n'existe pas (à corriger côté moteur si l'on veut un catalogue honnête ; propriétaire : lot code).

**Correctif consigné — #464, squash `c951242253d5f613a808ba478d54a5465ef20094` sur `main`
(parent `2cfff7c7`, 29/11/2026), un seul fichier `crates/obrain-engine/src/procedures.rs`
(+106/−3).** `list()` (`procedures.rs:155` à ce SHA) annonce désormais `format!("obrain.{cle}")`
depuis la **clé** du registre — la même source que `register()` et `resolve_name` — et
`algo.name()` n'est plus une autorité pour un nom annoncé. Les quatre noms **canoniques**,
tels que `CALL obrain.procedures()` les rend et tels qu'un `CALL` les résout :
`obrain.heat_kernel_diffusion`, `obrain.hilbert_features`, `obrain.spectral_embedding`,
`obrain.subgraph_contraction`. Tri, descriptions, paramètres, `output_columns` et plan
d'appel inchangés.

*Preuve.* Témoin `procedures::tests::test_noms_annonces_derives_des_cles_et_resolvables`
(même module) : couverture 1:1 du registre, unicité, déterminisme sur deux relevés, un seul
préfixe `obrain.` par nom, résolution par `get()` avec **identité d'instance** (`Arc::ptr_eq`
contre l'entrée de la clé — ni alias ni homonyme), reconnaissance des quatre noms par
`est_algorithme_integre` (prédicat du planificateur), présence dans la sortie réelle de
`CALL obrain.procedures()`. **Rouge** sans le correctif (« double préfixe annoncé :
obrain.obrain.heat_kernel_diffusion », 1 failed), **vert** avec (28 passed, module complet),
`cargo test --locked -p obrain-engine --lib --features algos procedures::tests`.
CI de la PR sur la tête `fbb15083` (run `46280737411`, **22/22** jobs verts) : le témoin a
tourné `ok` dans les **deux profils** de tests — « Tests (features par défaut) » et « Tests
(toutes features) » — et dans le job « Couverture » (code neuf **2/2 lignes couvertes,
100 %**, seuil 95 % ; une ligne exécutable ajoutée sans donnée de couverture, avertissement
non bloquant du script) ; **aucune** occurrence de `obrain.obrain.` dans le journal complet
du run. Le blob fusionné de `procedures.rs` (`29e51e88`) est identique à celui de la tête
vérifiée. Aucun chiffre de banc n'est attaché à ce correctif : il ne change qu'une chaîne
annoncée, pas une exécution.

*Reste distinct, non traité par #464.* (a) Le doublon `obrain.k_core` / `obrain.kcore` :
deux clés réelles, deux jeux de colonnes — pas un défaut d'annonce. (b) La **découvrabilité
des familles spécialisées** — CDC (`search_*`, `relief`), `window_*`, `reachable_count`,
`projection.*`, `cognitive.*`, `decide`, `settle`, `engrams.*` — toujours **absentes** de
`obrain.procedures()` : la phrase ci-dessus reste exacte, le catalogue n'est pas encore
honnête sur ce point (propriétaire : lot code, sujet séparé). (c) Les `output_columns` des
quatre procédures restent la branche par défaut de `output_columns_for`, qui matche encore
`algo.name()`.

## 2. Projections (état global au processus)

`procedures.rs:415-562`. Le registre est un `OnceLock` **global au processus** : il est partagé par toutes les bases ouvertes dans le processus (limite, non testée ici).

| Forme | Arguments | Colonnes | Statut |
|---|---|---|---|
| `CALL obrain.projection.create(name, {node_labels:[…], edge_types:[…]})` | nom (chaîne littérale), map optionnelle ; clés inconnues **ignorées sans erreur** | `name, status` (`'created'`) | TEST `lecture_seule_moteur.rs:182` (drop) ; RELU |
| `CALL obrain.projection.drop(name)` | nom | non relues | RELU |
| `CALL obrain.projection.list()` | — | `name, node_labels, edge_types` (listes jointes par `", "` en une chaîne) | RELU |

Écriture : `create`/`drop`. Lecture : `list`. Erreurs : nom absent ou non chaîne (`first argument must be a projection name (string)`), nom déjà existant (message du registre).

## 3. Fenêtre 2D substrat (centralité × degré)

`window_procedures.rs`. Features : `algos`. Magasin : substrat (`requires a substrate-backed database` sinon). Lecture.

| Forme | Arguments | Colonnes |
|---|---|---|
| `CALL obrain.window_2d(community_id, c_lo, c_hi, d_lo, d_hi)` (alias `window_2d`) | `c_*` ≤ 65535 (u16), `d_*` ≤ 4294967295 (u32) | `node_id` |
| `CALL obrain.window_2d_energy(community_id, c_lo, c_hi, d_lo, d_hi, energy_min_q15)` | `energy_min_q15` ≤ 65535 (seuil Q1.15 saturé à 32767) | `node_id, energy` (Float64 dans [0,1]) |

Erreurs nommées : `centrality bounds must fit in u16 (0..=65535), got […]`, `degree bounds must fit in u32`, `energy_min_q15 must fit in u16`. Communauté inconnue → **résultat vide, sans erreur**.
Jumeau Rust : `ObrainDB::window_query_2d(u32,u16,u16,u32,u32) -> Vec<u64>` (`database/window.rs:30`).
Statut : **TEST** `tests/window_call_procedure.rs` (égalité CALL = méthode moteur) ; BANC (parité + chrono).

Chaînes exactes jouées par le banc (`window_parite`, sur base **fraîche** par communauté) :

```sql
CALL obrain.window_2d(7, 0, 65535, 0, 4294967295) YIELD node_id RETURN node_id
CALL obrain.window_2d(42, 0, 65535, 0, 4294967295) YIELD node_id RETURN node_id          -- communauté inconnue : 0 ligne, aucune erreur
CALL obrain.window_2d_energy(7, 0, 65535, 0, 4294967295, 20000) YIELD node_id, energy RETURN node_id, energy
CALL obrain.window_2d(7, 0, 70000, 0, 10) YIELD node_id RETURN node_id                    -- attendu : erreur « centrality bounds must fit in u16 »
```

## 4. Recherche temporelle sur le CDC

Features : `cdc` + `algos`. Prérequis : journal CDC attaché (`ObrainDB::open_substrate` : **TEST**) sinon `requires the CDC log (feature 'cdc' + persistor attaché)`. Fenêtre chaude bornée : `CDC_RELOAD_CAP = 100_000` (`cdc_persist.rs:112`).

| Forme | Arguments (positionnels) | Colonnes | Jumeau Rust |
|---|---|---|---|
| `obrain.search_delta(since_ms [, only_nodes, only_edges, limit])` | `only_*` booléens, `limit` défaut **10 000** | `entity_id, kind, timestamp` (`kind` ∈ `'create'`,`'update'`,`'delete'` ; id nœud **ou** arête en Int64) | `search_delta(since, only_nodes, only_edges) -> Vec<ChangeEvent>` (**non borné** : parité = tronquer au même `limit`) |
| `obrain.search_surprise(since_ms [, limit, signed])` | `signed` booléen | `node_id, activity, degree, expected, surprise` | `search_surprise(since, limit, signed)` |
| `obrain.search_conflicts(since_ms [, limit])` | — | `node_id, property, reversals` | `search_conflicts(since, limit)` |
| `obrain.relief(since_ms [, limit])` | — | `node_id, relief, novelty, recency, centrality, conflict` | `search_relief(since, limit)` |

- `search_surprise`, `relief` exigent **en plus** un substrat (`requires a substrate-backed database`).
- `search_conflicts` : compte les reversals A→B→A→… par couple (nœud, propriété) ; une valeur strictement monotone → 0 ligne. Tri par `reversals` décroissant. **TEST** `tests/search_conflicts.rs` (oracle naïf indépendant inclus).
- `search_delta` : **TEST** `tests/search_delta.rs` ; `search_surprise` : **TEST** `tests/search_surprise.rs` ; `relief` : **TEST** `tests/search_relief.rs`.
- Bornes d'erreur : argument non entier ≥ 0 → `obrain.<forme>(): argument i (nom) must be a non-negative integer`.
- Diff « ce qui a changé » : **la fenêtre est le CDC**, pas l'historique complet du magasin.

Chaînes exactes jouées par le banc (`delta_parite`, `surprise_relief_parite`) :

```sql
CALL obrain.search_delta(0, false, false, 100000) YIELD entity_id RETURN entity_id
CALL obrain.search_surprise(0, 1000000, false) YIELD node_id, activity, degree, expected, surprise RETURN node_id, activity, degree, expected, surprise
CALL obrain.search_surprise(0, 50, false) YIELD node_id RETURN node_id
CALL obrain.relief(0, 50) YIELD node_id, relief, novelty, recency, centrality, conflict RETURN node_id, relief, novelty, recency, centrality, conflict
CALL obrain.search_conflicts(0, 1000) YIELD node_id, property, reversals RETURN node_id, property, reversals
CALL obrain.search_conflicts(0, 2) YIELD node_id, reversals RETURN node_id, reversals
```

La forme `search_delta` à trois arguments (`(0, {nodes}, {edges})`, `limit` par défaut) est aussi jouée : le banc compare les deux voies à `limit` égal, `limit` devant tronquer la voie Rust non bornée.

## 5. Relief contextuel — les quatre dimensions réellement calculées

Source : `database/search_relief.rs` (en-tête). **Le relief a 11 dimensions nommées dans la doc du module ; 4 sont calculées, 7 n'ont aucun signal honnête et ne sont ni calculées ni rendues.**

`relief = θ_N·N + θ_T·T + θ_B·B − θ_X·X`, θ par défaut **fixes** `(0,35 ; 0,15 ; 0,25 ; 0,25)` (`RELIEF_DEFAULT_THETA`), **non paramétrables** à ce SHA (« phase 2 »).

| Dim | Signal | Normalisation ∈ [0,1] | Colonne |
|---|---|---|---|
| N nouveauté | `search_surprise` (z ≥ 0) | `max(0,z)/max_z` sur la fenêtre | `novelty` |
| T fraîcheur | dernière activité CDC du nœud | `(t_last − t_min)/(t_max − t_min)` | `recency` |
| B centralité de passage | degré (out+in) | `deg/max_deg` (nœuds actifs) | `centrality` |
| X contradiction (pénalité) | reversals de `search_conflicts` | `reversals/max_reversals` | `conflict` |

Non calculées, **absentes du résultat** (pas de colonne NULL : le module les « liste dans la doc ») : **E** preuve, **C** levier causal, **S** rôle, **G** but, **A** actionnabilité, **U** incertitude, **D** dépendance.

**Intervalle de `relief`** : chaque composante est dans [0,1], donc `relief ∈ [−0,25 ; +0,75]` (la pénalité peut le rendre négatif). `limit` : défaut `RELIEF_DEFAULT_LIMIT = 20`, plafond `RELIEF_MAX_LIMIT = 10 000` (constantes du module ; le plafonnement effectif de l'argument n'est pas relevé dans `execute_relief`).

> **À ne pas confondre** : (a) ce relief à 11 dimensions (4 calculées), (b) le graphe/ontologie du tissage `weave_ontology_demo` (§ 6), (c) les « six paires du contrat This (#404) » et (d) l'éventuel « autre modèle à 12 dimensions » : **(c) et (d) n'ont pas de source dans ce dépôt à ce SHA** (recherche textuelle `six paires`, `12 dimensions`, `#404` dans `docs/` et `crates/` : vide). Je ne les décris pas : leur source est à fournir par le propriétaire du contrat This ou par le lot d'exposition.

## 6. Structure, rôle, causalité, portée

| Forme | Arguments | Colonnes | Features / magasin | Jumeau Rust |
|---|---|---|---|---|
| `obrain.search_by_role(node_id [, limit, label])` | `label` chaîne, `null`/`false` = aucun | `node_id, distance` (Float64) | `algos`, substrat. Rôle structurel HKS à 3 échelles, invariant au contenu | `search_by_role(u64, usize, Option<&str>) -> Vec<RoleMatch{node_id,distance:f32}>` |
| `obrain.search_causes(node_id [, limit, depth])` | — | `node_id, level, score` | `algos`, substrat. BFS **inverse** | `search_causes(u64,usize,usize) -> Vec<CauseRow{node_id,level,score}>` |
| `obrain.search_effects(node_id [, limit, depth])` | — | `node_id, level, score` | idem, BFS **direct** | `search_effects(…)` |
| `obrain.reachable_count(from_label, edge_type [, min_hops, max_hops])` **ou** `({from_label, edge_type, min_hops, max_hops})` | `min_hops ≤ max_hops` sinon erreur nommée | `hop_count, distinct_count` | `algos`, substrat | `reachable_count(&str,&str,usize,usize) -> Vec<ReachableCountRow>` |

- `reachable_count` : **TEST** `tests/reachable_count.rs` — parité exacte avec `MATCH … RETURN count(DISTINCT d)` saut par saut, formes positionnelle et map. C'est l'oracle réutilisé par le banc.
- `search_by_role` : **TEST** `tests/search_by_role.rs`. `search_causes/effects` : ordre vérifié par `tests/weave_ontology_demo.rs` (`effects(X) = [Y, Z]`, `causes(Z) = [Y, X]`) ; la sémantique de `level` (0- ou 1-based) **n'est pas relevée** : le banc n'en suppose pas la valeur.
- Arguments non entiers → `… (node_id) must be a non-negative integer`.

Chaînes exactes jouées par le banc (`role_parite`, `causalite_chaine`, `reachable_oracle_match`) :

```sql
CALL obrain.search_by_role({id}, 10) YIELD node_id, distance RETURN node_id, distance
CALL obrain.search_causes({src}, 10, 3) YIELD node_id, level, score RETURN node_id, level, score
CALL obrain.search_effects({src}, 10, 3) YIELD node_id, level, score RETURN node_id, level, score
CALL obrain.reachable_count('P', 'T', 1, 3) YIELD hop_count, distinct_count RETURN hop_count, distinct_count
CALL obrain.reachable_count({from_label: 'P', edge_type: 'T', min_hops: 1, max_hops: 3}) YIELD hop_count, distinct_count RETURN hop_count, distinct_count
CALL obrain.reachable_count('P', 'T', 5, 3) YIELD hop_count RETURN hop_count   -- attendu : refus (min_hops > max_hops)
```

## 7. Recherche hybride et vectorielle

### `obrain.hybrid_search` — `database/hybrid_procedure.rs`

```text
CALL obrain.hybrid_search(label, text_property, vector_property, query_text
                          [, query_vector] [, {k, fusion, rrf_k, weights}])
YIELD node_id, score
```

- **4 à 6 arguments** (`attend 4 à 6 arguments`). `query_vector` : liste de nombres, `Value::Vector`, `null`, ou paramètre ; **sans vecteur, seul BM25 contribue**. Options (map **en dernier**, une seule) : `k` (défaut 10), `fusion` `'rrf'`(défaut)|`'weighted'`, `rrf_k` (défaut 60), `weights` (défaut `[0.5,0.5]`). Option inconnue → `option inconnue 'x' (admises : k, fusion, rrf_k, weights)`.
- Features : `hybrid-search` (⇒ `text-index` + `vector-index`) + `algos`. Prérequis : index texte sur `:label(text_property)` (`create_text_index`) ; index vectoriel sur `:label(vector_property)` dès qu'un vecteur est donné (`create_vector_index`). Un index **déclaré mais non chargé** est nommé, pas sauté. Lecture pure.
- Jumeau Rust : `ObrainDB::hybrid_search(label, text, vec_prop, query_text, Option<&[f32]>, k, Option<FusionMethod>) -> …` (`database/search.rs:525`) — **même poignée, même fusion**. L'API Rust est tolérante (fusionne ce qui existe), la procédure est stricte.
- Exemples **TEST** (`crates/obrain/tests/readme_examples.rs:411-480`, README.fr.md:104-111) :
  ```sql
  CALL obrain.hybrid_search('Doc', 'title', 'emb', 'Rust graph', [1.0, 0.0, 0.0], {k: 3}) YIELD node_id, score
  CALL obrain.hybrid_search('Doc', 'title', 'emb', 'Rust graph') YIELD node_id, score
  CALL obrain.hybrid_search('Doc', 'title', 'emb', 'Rust graph', [1.0, 0.0, 0.0], {k: 2}) YIELD node_id MATCH (n) WHERE id(n) = node_id RETURN n.title
  CALL obrain.hybrid_search('Doc', 'title', 'emb', 'Rust graph', [1.0, 0.0, 0.0], {k: 3, fusion: 'weighted', weights: [0.5, 0.5]}) YIELD node_id, score
  ```
- Chaîne exacte jouée par le banc (`hybride::hybrid_ablations`, k variable, vecteur présent ou absent) :
  ```sql
  CALL obrain.hybrid_search('Doc', 'title', 'emb', 'rust graph', [1.0, 0.0, 0.0], {k: 6}) YIELD node_id, score RETURN node_id, score
  CALL obrain.hybrid_search('Doc', 'title', 'emb', 'zzzqqq', [1.0, 0.0, 0.0], {k: 6}) YIELD node_id, score RETURN node_id, score
  ```
  Le banc compare **les résultats** à `ObrainDB::hybrid_search` (mêmes colonnes, mêmes candidats, même `k`) avant tout chrono.
- Limite connue (note PO « RAG topologique », 21/11) : `hybrid_search` **tronque chaque source à `2k`** avant fusion RRF (`rang 1-based`, `1/(60+rang)`) ; deux appels à `k` différents ne sont donc pas des préfixes l'un de l'autre.

### `db.index.vector.queryNodes` — `database/vector_query_nodes.rs`

```text
CALL db.index.vector.queryNodes(index_name, k, query_vector) YIELD node, score
```

- **Ordre des arguments : `(index_name, k, query_vector)`** — exactement 3 (`attend 3 arguments`). `k` entier strictement positif (un flottant entier est admis). `score` = **cosinus** (`1 − distance`), tri décroissant ; **pas** la normalisation Neo4j `(1+cos)/2`.
- Index **nommé** : `create_named_vector_index(nom, label, propriété, Some(dim), Some("cosine"), None, None)` (**TEST** `tests/vector_query_nodes_209.rs`, `lecture_seule_procedures_lecture.rs:48`). Nom inconnu → erreur qui **nomme** l'index (jamais un résultat vide).
- `node` porte un **nœud** (pas un scalaire) : `YIELD node AS n WHERE n.status = … RETURN n`. **Mesuré** (`vecteur_recall_oracle`, b4f086d7) : `RETURN node` rend le nœud **matérialisé** en `Value::Map` — `{_id: Int64, _labels: List, <propriétés…>}`, embedding compris —, pas un entier. Pour un identifiant seul, projeter `id(node)` ; un consommateur qui attend un scalaire doit le savoir (coût de matérialisation d'un vecteur par ligne non mesuré ici).
- Features : `vector-index` + `algos`. Lecture pure (liste de lecture seule). Jumeau Rust : `ObrainDB::vector_search` (même chemin `search::chercher_top_k`).
- Un index vectoriel n'indexe que des `Value::Vector` (pas des listes) — gotcha mesuré par PO.
- Chaîne exacte jouée par le banc (`hybride::vecteur_recall_oracle`, n = 1000 vecteurs de dim 16, 20 requêtes, oracle = cosinus force brute) :
  ```sql
  CALL db.index.vector.queryNodes('bench_emb', {k}, [{liste}]) YIELD node, score RETURN node, score
  CALL db.index.vector.queryNodes('inconnu', 3, [1.0, 0.0]) YIELD node RETURN node   -- attendu : erreur nommant l'index
  ```

## 8. Recherche spatiale

`database/spatial_procedure.rs`. Features : `algos` (l'index spatial est toujours compilé).

```text
CREATE INDEX lieux_pos FOR (n:Lieu) ON (n.pos) USING SPATIAL        -- DDL, TEST spatial_gql_procedures.rs:35
CALL obrain.spatial.nearest(index_name, lon, lat, k)        YIELD node, distance
CALL obrain.spatial.within (index_name, lon, lat, rayon_m)  YIELD node, distance
```

- **Exactement 4 arguments.** Latitude hors `[-90,90]` → `latitude … hors de [-90, 90]`. `k` : entier positif. Points stockés en `Value::List([lon, lat])` (Float64). `node` est un nœud ; `distance` Float64 en **mètres, distance de grand cercle, ordre croissant** (description de `obrain.procedures()`, `spatial_procedure.rs:1009`).
- Index inconnu → erreur qui le nomme. **TEST** `tests/spatial_gql_procedures.rs` (ordre croissant, premier voisin < 1 m).
- Note PO (21/11) : un identifiant d'index non déclaré **ne construit plus d'index implicite** ; une référence « sans index » de banc doit être prouvée comme un balayage (`distance(n.pos, point(..)) <= r` avec arguments inversés = balayage).
- Pas de jumeau Rust relevé dans ce passage (non cherché) : **parité Rust/GQL non établie** pour cette famille.
- Chaînes exactes jouées par le banc (`spatial_bornes`) :
  ```sql
  CREATE INDEX lieux_pos FOR (n:Lieu) ON (n.pos) USING SPATIAL
  CALL obrain.spatial.nearest('lieux_pos', 2.020, 48.012, 5) YIELD node, distance RETURN distance
  CALL obrain.spatial.within('lieux_pos', 2.020, 48.012, 300) YIELD node, distance RETURN distance
  CALL obrain.spatial.nearest('inexistant', 2.0, 48.0, 3) YIELD node RETURN node    -- attendu : erreur nommant l'index
  CALL obrain.spatial.nearest('lieux_pos', 2.0, 95.0, 3) YIELD node RETURN node      -- attendu : latitude hors [-90, 90]
  ```

## 9. Couche cognitive — `cognitive_procedures.rs`

Features : `cognitive` (+ `algos` pour `CALL`). Sans moteur cognitif attaché au planificateur, ces procédures ne sont pas résolues.

| Forme | Arguments | Colonnes | Effet |
|---|---|---|---|
| `obrain.cognitive.spread(seeds, {hops:3, causal_edge_types:[…], causal_boost:1.0})` | `seeds` = id entier **ou** liste d'ids (non vide) | `activated, energy` | **Lecture** (prouvée, liste lecture seule). Ne se propage que par les **synapses existantes** : sur une base importée sans co-activation, ne sort pas des graines (commentaire source) |
| `obrain.cognitive.reinforce(a, b, {amount})` | deux ids entiers | `source, target, amount` | **Écriture** |
| `obrain.cognitive.bootstrap({edge_types, weight, direction})` | map | `source, target, weight` (une branche rend `count`) | **Écriture** : crée une synapse par arête |
| `obrain.cognitive.distill({min_weight})` | map | `artifact` | non classée lecture |
| `obrain.cognitive.search({query_embedding, index_name, weights:{similarity,energy,topology,synapse}, limit})` | map ; `query_embedding` (liste de flottants non vide) et `index_name` (nom d'un index vectoriel nommé) **obligatoires** ; `weights` (défauts 0,3 / 0,3 / 0,3 / 0,1) et `limit` (défaut 10) optionnels | `node_id, score, signal_similarity, signal_energy, signal_topology, signal_synapse` | **RELU** au SHA `d78494ea` (#460) ; voir précisions ci-dessous |
| `obrain.cognitive.detect_gaps([ids], {top_k:20})` | **scope explicite obligatoire** (pas de balayage global) | `kind, node_a, node_b, score, detail` (`kind` ∈ `missing_link`, `dead_node`) | Lecture ; feature `cognitive-gap-detection` |
| `obrain.cognitive.synthesize([ids], {budget_tokens})` | liste d'ids, map | `text` | feature `cognitive-synthesis` |
| `obrain.decide({question, options:[…], type:'choice'})` | map ; `options` non vide | `node_id, decision, confidence` | **Lecture prouvée** (postérieur Beta, prior 0,5 sans preuve) ; feature `decision` |
| `obrain.settle({question, option, success, type, options})` | map | `question, option, success` | **Écriture** ; refusée en lecture seule ; feature `decision` |

**`obrain.cognitive.search` — état relu à `main` `d78494ea` (#460).** La procédure **relit ses arguments** et tire ses candidats d'un **index vectoriel nommé** (`IndexVectorielsNommes::chercher_par_nom`, le chemin de `db.index.vector.queryNodes`) : `signal_similarity = 1 − distance`, **borné à `[0,1]`** (`clamp(0.0, 1.0)`, vérifié à `d78494ea`), les six colonnes sont inchangées. Elle **refuse en le nommant** : `query_embedding` absent ou vide ; `index_name` absent ; session sans source d'index (feature `vector-index` non compilée, ou pas de base) ; nom d'index inconnu ; dimension incohérente. Un index **connu sans voisin** rend **zéro ligne sans erreur**. Le plongement passé par `CALL` est lu sous ses trois formes (liste d'expressions, `Value::List`, `Value::Vector`) y compris les composantes négatives. Énergie et synapses viennent du moteur cognitif attaché à la base, la topologie du `fabric_store` quand la feature est compilée : ces sources sont celles de la **base**, pas d'un graphe choisi par la requête. Ce document **ne rend aucune mesure** de cette procédure : les témoins `tests/cognitive_search_candidats.rs` et `tests/cognitive_search_refus.rs` existent sur `main`, ils n'ont pas été rejoués ici, et **aucun banc de #451 ne l'appelle**. Les statuts de ce passage sont donc **RELU**, pas exécutés ; ne pas la présenter comme un rappel mesuré. Avant `d78494ea` (relu à `48e7e345`), le code construisait `vector_candidates: Vec::new()` : cet état est **historique**, il ne décrit plus `main`.

Statut : `spread/reinforce/…` **TEST** `tests/cognitive_query_test.rs` (appel direct du dispatcher `try_execute_cognitive_procedure`, pas par `Session::execute`) ; `decide`/`settle` : colonnes et arguments **RELU** (aucun test GQL de session repéré dans ce passage).

## 10. Engrammes et mémoire

Features : `cognitive-engram` + `algos` (le test GQL est gaté `all(cognitive-engram, algos)`). Base ouverte avec `ObrainDB::open_substrate_observed` (chaîne observée CognitiveObserver → MutationBus → Scheduler → bridge) ; `db.cognitive_quiesce(durée)` avant de lire.

| Forme | Colonnes | Effet |
|---|---|---|
| `obrain.engrams.list()` | `id, strength, valence, precision, recall_count, horizon, …` (début de liste relu ; la suite n'est pas relevée) | non classée lecture |
| `obrain.engrams.inspect(id)` | idem | idem |
| `obrain.engrams.forget(id)` | `id, status, relations_removed` | **Écriture** (effacement) |
| `obrain.cognitive.metrics()` | 20 colonnes : `engrams_active, engrams_formed, engrams_decayed, engrams_recalled, engrams_crystallized, formations_attempted, recalls_attempted, recalls_successful, recalls_rejected, homeostasis_sweeps, prediction_errors_total, mean_strength, pheromone_entropy, max_pheromone_ratio, immune_fp_rate, immune_detector_count, avg_precision_beta, marks_evaluated, marks_applied, marks_suppressed` | non classée lecture |

**TEST** `tests/cognitive_engram_gql_test.rs` (3 tests, via `Session::execute`) ; `cognitive_engram_procedures_test.rs` (dispatcher direct).

Formes **Rust seules** (aucune procédure `CALL`) : `EngramManager::predict/revise/reconsolidate`, `EngramStore::recall(NodeId)` (cf. `obrain-cognitive/tests/engram_substrate_test.rs`), `PersonaRecallEngine::recall(&cues, Option<persona>)` (`persona_integration_test.rs`). Propriétaire : `obrain-cognitive`. Limites établies par la note PO du 25/11 : `reconsolidate` est additive ; `HebbianWithSurprise::should_form_engram` n'est pas idempotent ; `predict` = centroïde sur k=8 engrammes rappelés.

## 11. Rappel — ce que le GQL expose et ce qu'il n'expose pas

| Voie | Forme GQL | Constat |
|---|---|---|
| Lexical (BM25) | `hybrid_search` **sans vecteur** | BM25 seul (README). Aucune procédure BM25 distincte. |
| Vectoriel | `db.index.vector.queryNodes` ; `hybrid_search` avec vecteur | cosinus ; cascade à paliers (pas HNSW, décision PO `6f9602af`) |
| Hybride | `hybrid_search` | RRF ou pondéré |
| Associatif (synapses) | `obrain.cognitive.spread` | propage par synapses existantes uniquement |
| Associatif (engrammes) | — | **RUST seul** (`EngramStore::recall`) |
| Partiel (indices = ids de nœuds) | — | **RUST seul** (`PersonaRecallEngine::recall(&[NodeId], persona)`) ; chemin sans texte non mesuré (note PO 17/11) |
| Pipeline 4 signaux (vecteur, énergie, topologie, synapse) | `obrain.cognitive.search` | candidats vectoriels **câblés** à `d78494ea` via un index nommé (§ 9) ; non mesuré ici |

## 12. Algorithmes de graphe du registre (`BuiltinProcedures`)

Familles enregistrées (`procedures.rs:36-126`) — **les noms, paramètres et colonnes exacts ne sont pas recopiés ici** (r1 en avait deviné) : ils sont rendus par `CALL obrain.procedures()`, que le banc exporte en donnée brute.

PageRank, Betweenness, Closeness, Degree, HITS · BFS, DFS · composantes connexes / fortement connexes, tri topologique · Dijkstra, SSSP, Bellman-Ford, Floyd-Warshall, A* · coefficient de clustering, comptage de triangles · Label propagation, Louvain, Leiden, communautés stables · Kruskal, Prim · max-flow, min-cost-flow · points d'articulation, ponts, k-core · k-hop · similarité de nœuds, top-k similaires, Jaccard, cosinus, Adamic-Adar · PageRank personnalisé · noyau irréductible Φ₀ (graine fixe 0), plongement spectral, noyau de chaleur, features de Hilbert, contraction de sous-graphe.

Exemples dont les colonnes sont **TEST/README** : `CALL obrain.pagerank({damping: 0.85, max_iterations: 20})` ; `CALL obrain.louvain() YIELD node_id, community_id` ; `CALL obrain.pagerank() YIELD node_id AS id, score AS rank` (README.fr.md).

## 13. Composition, diamants, hyperarêtes

### 13.1 État de l'exposition

**Disponibilité actuelle.** Les quatre procédures sont **sur `main` et donc sur cette
branche** : #455 y est intégrée en squash **`6c517184c8c220151288b27307473877de8063ca`**
(vraie tête de PR avant fusion : `9957cf33`), héritée par le merge de `main` `e9566e83`.
Le blob de `crates/obrain-engine/src/composition_procedure.rs` est **identique**
(`6b2b9fca`) à celui de `4d6171ad` et à celui du squash ; la source et le contrat décrits
ci-dessous sont donc ceux qui sont présents ici.

**Historique des révisions de l'exposition.** Elle a été écrite au commit **`cf6864c3`**
(base `48e7e345`, lot `d5303629`), puis son **contrat** a été corrigé au commit
**`4d6171ad`**, tête de #455 à l'époque (**13/13 témoins ciblés verts** : coût réel de
`list`, pagination prouvée jusqu'à épuisement, erreurs requalifiées). Ces deux commits
sont des étapes d'historique de #455, pas des états à rejoindre. Ce qui n'est **pas** sur
cette branche, c'est le **banc de composition** (§ 13.2) : seules les procédures le sont.
Aucun banc de composition n'a été exécuté sur cette branche. Statut de chaque ligne :
**RELU au SHA** — source `crates/obrain-engine/src/composition_procedure.rs` et témoins
`crates/obrain-engine/tests/composition_gql.rs` (13 tests), lus à `4d6171ad`, dont le blob
de source est identique à celui du squash `6c517184` ; jamais édités.

| Forme | Arguments | Colonnes | Effet |
|---|---|---|---|
| `CALL obrain.composition.definition(id)` (alias `composition.definition`) | id de nœud, **arité exacte 1** | `kind, target, role, multiplicity, rel_type, src, dst, canonical_key, construction_state` | Lecture |
| `CALL obrain.composition.resolve(id)` | idem | `participant` (Int64) | Lecture |
| `CALL obrain.composition.key(id)` | idem | `node_id, canonical_key, construction_state` | Lecture |
| `CALL obrain.composition.list([limit[, offset]])` | 0 à 2 entiers ; défaut `limit` = **1000**, `offset` = 0 | `node_id, canonical_key, construction_state` | Lecture |

- **Feature** : `algos` seule (c'est elle qui arme `CALL` dans le planificateur) ; aucune
  feature de famille. **Magasin** : le `Arc<dyn GraphStore>` de la session, donc le graphe
  **actif** — une session sur un graphe nommé n'inventorie que ce graphe. Aucune poignée
  `ObrainDB` n'est nécessaire.
- **Arguments liés** : l'argument est un `LogicalExpression::Literal(Value::Int64)` ;
  la forme publiée est donc `$id` (paramètre lié résolu en littéral à la planification).
  Un id négatif ou non entier → erreur nommée ; deux arguments → `… takes exactly 1
  argument (the node ID of a knowledge), got 2` ; aucun → `… requires 1 argument`.
- **`definition` = définition DIRECTE** : une ligne `kind='member'` par membre,
  `kind='child'` par couple (cible, rôle) avec sa `multiplicity`, `kind='relation'` par
  occurrence relationnelle (`rel_type`, `src`, `dst`, `role`, `multiplicity`). Les
  colonnes non pertinentes d'un genre valent `Null`. **Aucune descente** : les
  participants des sous-connaissances n'y figurent pas.
- **`resolve` = projection TRANSITIVE** : les participants feuilles, **chaque nœud une
  fois** — un diamant (même sous-connaissance atteinte par deux chemins) n'est pas un
  cycle et ne duplique pas la ligne. Les deux lectures sont distinctes par construction :
  les confondre demande deux appels, pas une option.
- **`key`** : une ligne, clé structurelle + état de construction ; c'est la voie lisible
  quand la définition est **vide** (aucun membre, aucune sous-connaissance, aucune
  relation). La structure est **validée** (`read_spec`) avant d'être nommée : une clé
  persistée qui ne correspond pas au graphe est refusée (`KeyDivergence`).
- **`list`** : paginé (`limit` défaut **1000**, `offset` défaut 0 ; `limit=0` → aucune
  ligne ; `offset` au-delà de l'inventaire → vide). Un `LIMIT` écrit après le `CALL` ne
  bornerait rien : le résultat est calculé à la planification.
- **Ce que `list` coûte dépend du BACKEND, et ce n'est pas un détail** (corrigé à
  `4d6171ad`). `GraphStore::nodes_by_label_capped` a pour **défaut** `nodes_by_label`
  puis `truncate` : la borne porte alors sur les **lignes rendues**, pas sur le travail.
  Seul `SubstrateStore` surcharge, et **seulement quand son index de labels est actif** —
  il est **inactif en lecture seule et en écriture partagée**, où le coût redevient un
  balayage de slots jusqu'à `offset + limit`. Un wrapper qui ne surcharge pas (store de
  graphe nommé, `WalGraphStore`) retombe sur le défaut. Coût **propre à la procédure**,
  une fois l'énumération faite : `O(m log m)` de tri pour `m ≤ offset + limit`
  identifiants retenus, jamais un tri de tous les nœuds du graphe.
- **Ordre et pagination** : le tri est appliqué aux seuls identifiants retenus. Une page
  n'est donc comparable à la précédente que si le préfixe rendu par le backend est
  **stable et croissant** — vrai sur la surface livrée (ordre des slots = identifiants
  croissants), ce n'est **pas** un contrat du trait. Sur un backend dont l'énumération
  par label n'est pas ordonnée, `list` reste exact page par page mais la pagination
  n'est pas garantie complète. Le témoin de `4d6171ad` collecte **toutes** les pages
  jusqu'à épuisement et exige l'union exacte : ordre croissant, sans recouvrement ni
  trou.
- **Lecture seule** : les quatre noms sont classés LECTURE (`PROCEDURES_DE_LECTURE`) —
  une session `open_read_only` les exécute. **Aucune écriture n'est exposée** :
  `construct` n'est ni atomique ni sérialisé, l'état `complete` n'est pas une publication
  transactionnelle ; `obrain.composition.construire(…)` reste une procédure inconnue.
- **Découverte** : les quatre noms se déclarent dans `obrain.procedures()`
  (`lignes_procedures`), avec leurs paramètres et leurs colonnes — la liste ne les tait
  donc pas, et le renvoi « Use CALL obrain.procedures() » ne ment pas.
- **Erreurs nommées — au sens strict** (requalifié à `4d6171ad`) : `ResolveError` porte
  `nom()` et `Display`, et le nom de la variante ouvre le message
  (`Cycle (cycle de références: 1 -> 2 -> 1)`). Mais le **porteur GQL** est
  `Error::Internal(String)` : **le nom vit dans le TEXTE** du message, par convention de
  préfixe. Seul un appelant **Rust** de `Composition` obtient un `ResolveError` typé.
  Il ne faut donc **pas** dire que ces erreurs sont « triables sans analyse de texte » —
  c'est l'erreur que `cf6864c3` contenait et que `4d6171ad` corrige. Aucun code d'erreur
  typé n'est exposé au GQL.
- **Aucun coût mesuré ici** : ce qui précède sur `list` est une lecture de source (trait
  et implémentations), pas une mesure. La seule mesure de cette famille est la série
  exploratoire du banc, rattachée séparément ci-dessous.
- **Hyperarêtes** : le substrat stocke un simplex (`SimplexView { kind, flags, members }`,
  `DESIGN-composition.md`), mais **aucune forme GQL ne l'expose** à ce SHA. Non documenté
  comme forme.
- Les syntaxes GQL de chemins composés (#189) sont une autre chose :
  `chemin_nomme_compose_189.rs`, `semantique_chemins_composes_189.rs`.

### 13.2 Scénario exact du banc

**Écrit et exécuté** : branche `bench/composition-gql`, **tête mesurée `1f197574`**
(18 correctifs et archives au-dessus), base `cf6864c3`, fichier
`crates/obrain-engine/tests/banc_composition_gql.rs` — distinct de #455 et de cette PR,
parce que ce banc n'est pas sur cette branche (les procédures, elles, y sont : squash
`6c517184`). Parité **9/9** (dont le
garde-fou qui refuse de chronométrer sans `OBRAIN_MESURE_COMPOSITION`), puis mesure
**1/1** en release ; archive sous `docs/bench/2026-11-29-composition-1f197574/`.

Même base pour la voie Rust et la voie GQL, reprise du témoin `composition_gql.rs:157` :

```text
Nœuds (label "feuille")            : a1, a2, b1, racine
ka = Composition::construct(members={a1})
kb = Composition::construct(members={a2})
k  = Composition::construct(members={racine},
        children={(ka,"gauche",1), (ka,"droite",1), (kb,None,1)})
```

```sql
CALL obrain.composition.definition($id) YIELD kind, target, role, multiplicity, rel_type, src, dst, canonical_key, construction_state RETURN kind, target, role, multiplicity, rel_type, src, dst, canonical_key, construction_state
CALL obrain.composition.resolve($id) YIELD participant RETURN participant
CALL obrain.composition.key($id) YIELD node_id, canonical_key, construction_state RETURN node_id, canonical_key, construction_state
CALL obrain.composition.list(2) YIELD node_id RETURN node_id
CALL obrain.composition.list(2, 2) YIELD node_id RETURN node_id      -- pagination
CALL obrain.composition.list(0) YIELD node_id RETURN node_id         -- borne nulle
```

Oracles (voie Rust, **même base**) : `definition(k)` → 4 lignes (1 `member` + 3 `child`,
rôles `gauche` et `droite` distincts) ; `resolve(k)` → `{racine, a1, a2}` avec `a1`
**une seule fois** bien que `ka` soit référencé deux fois ; `key(k)` = `structural_key_of(k)`
et `construction_state_of(k)` ; `list` = les porteurs du label de connaissance, triés,
bornés. Négatifs : cycle → `Cycle (…)`, référence absente → nommée, clé divergente →
`KeyDivergence` ; arité : `definition(1, 2)` refusé.

**Plat vs factorisé** (à mesurer quand les quatre noms sont figés) : même participants
encodés (a) en graphe plat — nœuds + arêtes typées, sans référence de composition — et
(b) en compositions. Comparer **(1) fidélité** : l'ensemble rendu par `resolve` est
identique dans les deux encodages ; **(2) coût** : médiane/p95 de `resolve` (GQL et Rust) ;
**(3) taille** : lignes de `definition`, arêtes touchées. Le modèle natif est décrit dans
`DESIGN-composition.md` (simplex `members` + référence de composition).

> **Deux têtes, si le banc tourne sur un snapshot combiné** : la révision des procédures
> **et** la tête de la branche du banc. Les chiffres archivés valent pour `1f197574`
> (parent direct `fd108a6e`, au-dessus de la base d'exposition `cf6864c3`, antérieur aux corrections de contrat de `4d6171ad`) ; aucun n'a été
> mesuré sur le squash `6c517184` ni sur `main` `e9566e83`, et ne peut leur être attribué
> sans nouvelle mesure.

**Série mesurée, rattachée séparément** : le banc historique **`1f197574`**, dont le
**parent direct est `fd108a6e`** (lui-même au-dessus de la base d'exposition `cf6864c3`) — donc antérieur aux corrections de contrat de `4d6171ad`. Sa
série (8 formes, 200 répétitions, un modèle à trois participants) est archivée sous
`docs/bench/2026-11-29-composition-1f197574/` avec ses empreintes SHA-256 et ses quatre
limites écrites. Elle ne vaut que pour `1f197574` : `list` y est mesuré sous l'ancien
contrat, et le coût par backend décrit ci-dessus n'y est pas exercé.

## 14. Consolidation, révision, décision

- Révision : `EngramManager::revise*` / `reconsolidate` — **RUST seul**.
- Décision : `obrain.decide` (lecture) / `obrain.settle` (écriture), § 9.
- Consolidation de mémoire : aucune procédure.

## 15. Communautés, géométrie

Louvain / Leiden / label propagation / communautés stables et plongement spectral / noyau de chaleur / features de Hilbert / Φ₀ : procédures du registre (§ 12). Fenêtre 2D par communauté : § 3.

---

## Mesures (état au 29/11)

**Une série chronométrée existe : elle est EXPLORATOIRE et datée.** Mesurée le 29/11 au
SHA **`f3812527`** par le script versionné (`scripts/gql-formes-bench.sh chrono`), sur
10 familles sélectionnées, **code de retour 0**, 34 séries de chrono, charge 1 min
**1,49 → 1,97**. Classe **exploratoire** au sens du protocole § « classe d'une mesure » :
aucun seuil comparable n'était défini et l'hôte n'était pas déclaré stable — les valeurs
ci-dessous se citent **avec** leur charge et leur hôte, jamais comme une comparaison entre
SHA.

Conditions exactes (fichier archivé `docs/bench/2026-11-29-chrono-f3812527-contexte.txt`) :
hôte **DGX aarch64, Linux 6.17**, rustc 1.100.0, features `cdc,algos,hybrid-search`,
familles `delta_parite role_parite causalite_chaine reachable_oracle_match window_parite
spatial_bornes procedures_export hybride::hybrid_ablations hybride::vecteur_recall_oracle
ouverture_froide_chaude`. Bruts complets (34 séries + catégories `procedure`, `catalogue`,
`fidelite`, `classe`), **échantillons par série conservés** :
`docs/bench/2026-11-29-chrono-f3812527.jsonl` (identifiant de poste retiré, aucun chemin
personnel).

> **Aucun chiffre de cette série n'est comparable à un autre SHA**, ni entre hôtes : la
> classe est *exploratoire*, pas *comparable*. `premier_appel` = premier appel après
> construction de la base **dans le processus** ; le cache de pages de l'OS **n'est pas
> vidé** (ce n'est pas un froid disque). `p95_fiable = true` sur les 34 séries (n = 20 ou
> 200). La mémoire n'est pas mesurée.

| Forme | Mode | Taille | n | médiane (µs) | p95 (µs) |
|---|---|---:|---:|---:|---:|
| `gql:hybrid_search(texte+vecteur,k=6)` | premier_appel | 6 | 20 | 314 | 353 |
| `gql:hybrid_search(texte+vecteur,k=6)` | repete | 6 | 200 | 211 | 217 |
| `gql:queryNodes(k=10)` | premier_appel | 1000 | 20 | 1119 | 1164 |
| `gql:queryNodes(k=10)` | repete | 1000 | 200 | 386 | 938 |
| `gql:reachable_count(1..3)` | premier_appel | 200 | 20 | 448 | 516 |
| `gql:reachable_count(1..3)` | premier_appel | 2000 | 20 | 3632 | 3749 |
| `gql:reachable_count(1..3)` | repete | 200 | 200 | 325 | 328 |
| `gql:reachable_count(1..3)` | repete | 2000 | 200 | 3262 | 3269 |
| `gql:search_by_role` | premier_appel | 200 | 20 | 20518 | 22512 |
| `gql:search_by_role` | premier_appel | 2000 | 20 | 42663 | 45981 |
| `gql:search_by_role` | repete | 200 | 200 | 117 | 120 |
| `gql:search_by_role` | repete | 2000 | 200 | 158 | 161 |
| `gql:search_delta après réouverture` | ouverture_repetee | 2000 | 20 | 26055 | 26370 |
| `gql:search_delta(limit=100000)` | premier_appel | 200 | 20 | 2995 | 3101 |
| `gql:search_delta(limit=100000)` | premier_appel | 2000 | 20 | 28040 | 28564 |
| `gql:search_delta(limit=100000)` | repete | 200 | 200 | 227 | 230 |
| `gql:search_delta(limit=100000)` | repete | 2000 | 200 | 2014 | 2037 |
| `gql:search_effects(depth=3)` | premier_appel | 200 | 20 | 24.8 | 26.2 |
| `gql:search_effects(depth=3)` | repete | 200 | 200 | 3.5 | 3.7 |
| `gql:spatial.nearest(k=5)` | premier_appel | 1000 | 20 | 84.0 | 91.4 |
| `gql:spatial.nearest(k=5)` | repete | 1000 | 200 | 16.9 | 17.9 |
| `gql:window_2d(300/communauté)` | premier_appel | 900 | 20 | 100.0 | 126 |
| `gql:window_2d(300/communauté)` | repete | 900 | 200 | 49.8 | 53.2 |
| `match:count_distinct(3 sauts)` | premier_appel | 200 | 20 | 6593 | 6704 |
| `match:count_distinct(3 sauts)` | premier_appel | 2000 | 20 | 60554 | 61715 |
| `match:count_distinct(3 sauts)` | repete | 200 | 200 | 6241 | 6286 |
| `match:count_distinct(3 sauts)` | repete | 2000 | 200 | 59752 | 60220 |
| `open_substrate(réouverture, cache OS non vidé)` | ouverture_repetee | 2000 | 20 | 2549 | 2568 |
| `rust:hybrid_search(texte+vecteur,k=6)` | premier_appel | 6 | 20 | 214 | 220 |
| `rust:hybrid_search(texte+vecteur,k=6)` | repete | 6 | 200 | 202 | 205 |
| `rust:search_delta` | premier_appel | 200 | 20 | 2782 | 2886 |
| `rust:search_delta` | premier_appel | 2000 | 20 | 25474 | 26907 |
| `rust:search_delta` | repete | 200 | 200 | 49.8 | 50.9 |
| `rust:search_delta` | repete | 2000 | 200 | 416 | 422 |

**Ce que cette série dit, avec ses bornes** (lectures directes des lignes ci-dessus, même
hôte, même passage) :

- `search_delta` à 2 000 nœuds, répété : GQL **2 014 µs** (p95 2 037) contre **416 µs**
  (p95 422) pour la voie Rust — même troncature à `limit` égal. C'est la seule famille où
  l'écart GQL/Rust dépasse un ordre de grandeur (≈4,8×).
- `reachable_count` à 2 000 nœuds, répété : GQL **3 262 µs** contre **59 752 µs** pour la
  requête `MATCH … RETURN count(DISTINCT d)` équivalente — la procédure évite le parcours
  que la forme `MATCH` paie. Comparaison **entre deux algorithmes**, pas entre deux voies
  de la même requête.
- `hybrid_search` k = 6 répété : GQL **211 µs** contre **202 µs** en Rust (≈5 %).
- `search_by_role` : **20 518 µs** au premier appel (taille 200) contre **117 µs** répété —
  le premier appel paie la construction du noyau HKS, pas la requête.
- `queryNodes` k = 10 : médiane répétée **386 µs**, p95 **938 µs** (queue ≈2,4× la
  médiane) — le p95 importe plus que la médiane pour cette forme.
- Ouvertures : `open_substrate` (réouverture) **2 549 µs** ; `search_delta` sur la fenêtre
  relue **26 055 µs**. Cette dernière valeur a été relevée **avant** #462, quand
  `cdc_reouverture_parite` était rouge (réouverture non fidèle) ; elle n'est pas rejouée sur le moteur corrigé.
- `recall@10 = 1,0000` (n = 1000, dim 16, 20 requêtes ; `fidelite` dans le brut) — enregistré,
  aucun seuil imposé.
- Catalogue, export brut du même passage : `hybrid_search`, `db.index.vector.queryNodes`,
  `spatial.nearest`, `spatial.within` → `true` ; `search_delta`, `relief`, `window_2d`,
  `reachable_count`, `decide` → `false` (§ 1).

**Les trois écarts moteur ne sont pas dans cette série** : `chrono` ne sélectionne que les
familles indépendantes, et elle date d'avant #462. Elle ne mesure donc pas le moteur corrigé ;
la valeur de réouverture `search_delta` (26 055 µs) a été relevée sur le moteur d'**avant**
correction.

**Passage identifiant après #462** (arbre propre, `scripts/gql-formes-bench.sh parite`,
tête de branche `2db8bef4` rebasée sur `main` `e9566e83`, lancé 11:45:03Z, charge 1 min
29,6 avant lancement) : **14 verts, 0 échec, 0 ignoré**, 75,60 s de tests. Les assertions
sont celles du passage `5bb19f98`, inchangées (fichiers du banc identiques à `a6d95b76`).
Journal archivé : `docs/bench/2026-11-29-parite-2db8bef4.log`.

| Cas | Avant #462 (`5bb19f98`) | Après #462 (`2db8bef4`) |
|---|---|---|
| `conflicts_oracle` t=200 | 36/39 reversals | **39/39** (19 nœuds vus sur 19 attendus) |
| `conflicts_oracle` t=2000 | 21/28 (sonde, en mémoire) | **28/28** (14 sur 14) |
| `cdc_reouverture_parite` t=2000 | 12 178 sur 12 188 événements relus | **12 188 sur 12 188** |
| `surprise_relief_parite` | `relief` vert ; `search_surprise` en désaccord dès le rang 1 (177 contre 80) | **vert** : parité GQL = Rust, `relief` et `search_surprise` |

Ce que ce passage établit : sur `main` `e9566e83`, GQL = Rust sur ces formes et le
comptage de reversals égale l'oracle naïf, à 200 et 2000 nœuds, en mémoire et après
réouverture. Ce qu'il **n'établit pas** : quelle part revient à la multiplicité (#462) et
quelle part au tri déterministe des ex æquo de même milliseconde (#456, #457, déjà sur
`main`) — les correctifs n'ont pas été rejoués séparément sur `main` ; un diagnostic local
antérieur (multiplicité seule sur `cf15f187`, 14/14) ne les sépare pas non plus de #457. Ce
passage ne dit rien de la **durabilité** (aucun processus tué), ni du coût du correctif.

### Historique : passage `5bb19f98` avant #462

Passage identifiant du même banc avant correction (SHA `5bb19f98`) : **11 verts, 3 rouges**,
102,79 s de tests, assertions conservées. Conservé pour mémoire, il ne décrit plus l'état de
`main`.

| Rouge | Mesure au SHA identifiant | Ce qui n'est pas établi |
|---|---|---|
| `conflicts_oracle` | **36 reversals vus sur 39** (taille 200). L'écart n'est pas un simple sous-comptage : certains couples sont **sur-comptés** (nœud 223 : 4 contre 3 attendus ; 228 : 1 contre absent) et d'autres sous-comptés (227 : 3 contre 5 ; 220 : absent contre 2) | la cause (fenêtre CDC bornée, compaction, ordre de rejeu) — diagnostic non fait ici |
| `surprise_relief_parite` | `relief` **vert** (parité exacte au bit) ; pour `search_surprise`, le désaccord porte **dès le rang 1** (nœud 177 côté GQL, 80 côté Rust, taille 200) — ce n'est donc pas seulement l'ordre des ex æquo, contrairement à ce que le passage sur arbre sale laissait croire | si la fenêtre lue par les deux voies diffère, ou si le tri seul diverge — non tranché |
| `cdc_reouverture_parite` | après `close()` puis `open_substrate`, la fenêtre CDC relue rend **12 178 événements sur 12 188** : 10 événements perdus, donc un diff faux | la règle exacte de rechargement (`CDC_RELOAD_CAP`, rejeu WAL) — non tranchée |

**Sonde de cohérence CDC avant #462** (observation, aucun verdict, `sonde_coherence_cdc`,
passage `5bb19f98`) — elle donne au propriétaire du correctif de quoi trancher la cause. Reversals vus
sur les attendus, pour cinq lectures successives puis après réouverture :

| Taille | 5 lectures en mémoire | après `drop` + réouverture | après `close()` + réouverture |
|---|---|---|---|
| 200 | **24/39**, identique aux cinq lectures | **20/39** | **35/39** |
| 2000 | **21/28**, identique aux cinq lectures | **14/28** | **11/28** |

Trois faits que cette sonde établit : (a) en mémoire, le compte est **stable** (ni le
`flush_wal`, ni 500 ms d'attente, ni une lecture par `search_delta` ne le changent) ;
(b) la réouverture **change** le compte, dans les **deux sens** selon la manière de fermer —
`drop` baisse, `close()` fait monter au-dessus de la valeur en mémoire ; (c) le nombre
d'événements relus diffère lui aussi (1 403 contre 1 406 à taille 200). Le défaut n'est donc
pas un « manque d'événements » uniforme : c'est une **divergence entre la fenêtre en mémoire
et la fenêtre rechargée**. Après quoi la composition diffère, le tri de surprise aussi.

**Sonde de cohérence CDC après #462** (`2db8bef4`, mêmes sept lectures) : les sept donnent
le **même** compte, à 200 nœuds **39/39** reversals et 1 406 événements, à 2000 nœuds
**28/28** et 12 188 événements ; surprise et relief comptent 232 (200) et 2 032 (2000). En
mémoire, après `flush_wal`, après 500 ms, via `search_delta`, après `drop` et après `close()` :
la divergence mémoire/rechargement du tableau ci-dessus **n'apparaît plus**.

**Modifications postérieures au passage sur arbre sale, désormais rejouées** (le passage
identifiant les a exécutées) : verdict strict de `conflicts_oracle` déplacé en fin de test,
sonde d'ex æquo et de cohérence CDC, séparation réouverture/témoin, `window_parite` sur base
fraîche, `N_FROID` et marquage `p95_fiable`, script de recette par familles.

### Accès au calcul et classe d'une mesure

- **L'accès au calcul dépend uniquement du gouverneur existant** (`gate.sh exec`, non modifié). Le script de recette ne refuse jamais un lancement à cause de la charge.
- La charge 1 min est **relevée avant et après** et sert à **classer** la mesure, pas à l'interdire :
  - **exploratoire** (défaut) : ordre de grandeur, parité Rust/GQL ; **non comparable** entre exécutions ; à citer avec sa charge.
  - **comparable** : charge avant **et** après ≤ `SEUIL_COMPARABLE` (réglage propre à ce banc, défaut 2, `off` pour ne jamais l'attribuer), sur un hôte déclaré stable (`HOTE_STABLE`), même SHA, passes alternées. Seule une série comparable autorise une comparaison entre deux SHA ou deux hôtes.
- Le seuil de 2 est un paramètre de ce banc, **pas une règle utilisateur** ni une règle du gouverneur.

### Protocole (`scripts/gql-formes-bench.sh`)

1. `parite` : parité, oracles, bornes, sans chrono, sous `gate.sh exec`.
2. `chrono` : mêmes tests en `--release` avec chronométrage ; une ligne `"type":"classe"` clôt le fichier brut.
3. Chaque ligne brute (JSONL) porte : forme, mode (`premier_appel` / `repete`), taille de fixture, graine, SHA, hôte, features, charge avant, échantillons en ns, min / médiane / p95 / max. La mémoire n'est pas mesurée (champ `"non mesuree"`).
4. « À froid » = **premier appel après construction de la base** dans le processus ; le cache de pages de l'OS n'est **pas** vidé (ce n'est pas un froid disque). Les ouvertures de base sont mesurées à part (`ouverture_froide_chaude`).

### Table des formes couvertes par le banc

| Famille | Banc | Oracle / parité | État (passage de parité 29/11, `b4f086d7` + arbre sale, Mac, charge 1 min 60–130) |
|---|---|---|---|
| `obrain.procedures()` | `procedures_export` | export brut ; présence des noms de ce document | export brut archivé (`docs/bench/…f3812527.jsonl`, lignes `"catalogue"` et `"procedure"`) ; pas de série chrono (forme d'inventaire) |
| `search_conflicts` | `conflicts_oracle` | reversals exacts par comptage naïf ; GQL = Rust | **parité vérifiée** après #462 : **39/39** (200) et **28/28** (2000) reversals vus ; avant #462 (`5bb19f98`) : 36/39, rouge |
| `search_delta` | `delta_parite` | GQL = Rust à `limit` égal ; `only_nodes ⊎ only_edges = tout` | **parité vérifiée** (200 et 2000 nœuds) ; chrono (exploratoire, `f3812527`) : **2 014 µs** médiane / 2 037 p95 à 2 000 nœuds, contre 416 / 422 en Rust |
| `search_surprise` / `relief` | `surprise_relief_parite` | GQL = Rust ; `relief ∈ [−0,25 ; 0,75]`, composantes ∈ [0,1] | **parité vérifiée** après #462 (`2db8bef4`) : `relief` et `search_surprise` ; avant #462 (`5bb19f98`), `search_surprise` divergeait dès le rang 1, rouge |
| `search_by_role` | `role_parite` | GQL = Rust | **parité vérifiée** ; chrono (exploratoire, `f3812527`) : **20 518 µs** au premier appel (taille 200) contre **117 µs** répété |
| `search_causes/effects` | `causalite_chaine` | ordre exact sur chaîne `CAUSES` ; GQL = Rust | **ordre et parité vérifiés** ; chrono (exploratoire, `f3812527`) : **24,8 µs** premier appel / **3,5 µs** répété (taille 200) |
| `reachable_count` | `reachable_oracle_match` | GQL = Rust = `MATCH count(DISTINCT)` | **parité GQL = Rust = MATCH vérifiée** (positionnelle et map) ; chrono (exploratoire, `f3812527`) : **3 262 µs** à 2 000 nœuds contre **59 752 µs** pour `MATCH count(DISTINCT)` |
| composition (`definition`, `resolve`, `key`, `list`) | **écrit et exécuté** : branche `bench/composition-gql`, tête mesurée `1f197574` (parent `fd108a6e`), archive `47f1cf5f` — banc pas sur cette branche ; scénario en § 13.2 | GQL = Rust sur la même base : `definition` = `read_spec`, `resolve` = `Composition::resolve`, `key` = `structural_key_of`/`construction_state_of`, `list` = porteurs du label triés ; diamant (même référence, feuille comptée une fois) ; plat vs factorisé | banc de composition non exécuté sur cette branche : les procédures y sont (squash `6c517184`), pas le banc ; la mesure `1f197574` reste rattachée à son SHA |
| `window_2d` | `window_parite` | GQL = `window_query_2d` | **parité vérifiée**, seuil d'énergie vérifié ; chrono (exploratoire, `f3812527`) : **100 µs** premier appel / **49,8 µs** répété (900 nœuds) |
| `hybrid_search` | `hybride::hybrid_ablations` | top-1 exact ; ablations texte seul / vecteur seul / hybride ; GQL = Rust | **parité vérifiée** (texte, vecteur, hybride) ; chrono (exploratoire, `f3812527`) : k = 6, **211 µs** répété (GQL) contre **202 µs** (Rust) |
| `queryNodes` | `hybride::vecteur_recall_oracle` | recall@10 contre cosinus exact (force brute) | **recall@10 = 1,0000** (n = 1000, dim 16, 20 requêtes ; enregistré, aucun seuil) ; chrono (exploratoire, `f3812527`) : **1 119 µs** premier appel / **386 µs** médiane répétée (p95 938) |
| `spatial.*` | `spatial_bornes` | bornes seulement (pas d'oracle exact) | bornes vérifiées ; chrono (exploratoire, `f3812527`) : **84,0 µs** premier appel / **16,9 µs** répété (1 000 points, k = 5) |

## Reprises (formes non mesurables aujourd'hui, avec preuve)

| Forme | Preuve du blocage | Reprise |
|---|---|---|
| `cognitive.spread/search/decide/settle`, `engrams.*`, `cognitive.metrics` | demandent `open_substrate_observed` + `cognitive_quiesce` et des features `cognitive*`/`decision` ; non intégrées au banc de cette révision | banc dédié, feature `cognitive-engram,decision,algos` |
| `obrain.cognitive.search` | candidats vectoriels câblés à `d78494ea` (index nommé obligatoire, § 9) ; aucun banc de #451 ne l'appelle | banc dédié à écrire (index nommé créé, plongement, poids), classe de mesure à déclarer ; hors de cette PR |
| Composition / diamants | les quatre procédures sont sur cette branche via le squash de #455 `6c517184` (§ 13.1) ; le banc de composition ne l'est pas | banc sur sa propre branche (`bench/composition-gql`, mesuré à `1f197574`, parent `fd108a6e`) : scénario figé en § 13.2 ; une mesure sur le squash `6c517184` reste à faire ; propriétaire du raccord : lot `d5303629` |
| Rappel associatif et partiel | RUST seul (§ 11) | idem |
| Parité Rust/GQL de `spatial.*` | jumeau Rust non relevé | chercher l'API, sinon oracle force brute |
| `spatial.*` en session lecture seule | absent de `PROCEDURES_DE_LECTURE` | test dédié (un `open_read_only` + `CALL obrain.spatial.nearest`) |
| « Six paires » #404, « modèle à 12 dimensions » | aucune source dans le dépôt | source à fournir |
