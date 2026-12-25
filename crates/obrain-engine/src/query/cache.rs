//! Query cache for parsed and planned queries.
//!
//! This module provides an LRU cache for query plans to avoid repeated
//! parsing and optimization of frequently executed queries.
//!
//! ## Cache Levels
//!
//! - **Parsed cache**: Caches logical plans after translation (language-specific parsing)
//! - **Optimized cache**: Caches logical plans after optimization
//!
//! ## Usage
//!
//! ```no_run
//! use obrain_engine::query::cache::{QueryCache, CacheKey};
//! use obrain_engine::query::processor::QueryLanguage;
//! use obrain_engine::query::plan::{LogicalPlan, LogicalOperator};
//!
//! let cache = QueryCache::new(1000);
//! let cache_key = CacheKey::new("MATCH (n) RETURN n", QueryLanguage::Gql);
//!
//! // Check cache first
//! if let Some(plan) = cache.get_optimized(&cache_key) {
//!     // use cached plan
//! }
//!
//! // Parse and optimize, then cache
//! let plan = LogicalPlan::new(LogicalOperator::Empty);
//! cache.put_optimized(cache_key, plan);
//! ```

use parking_lot::Mutex;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering};
// Horloge de la seule entrée de cache qui en dépend (`CacheEntry::last_accessed`,
// « not available on WASM ») : son usage est déjà gaté, l'import doit l'être
// aussi, sinon la cible wasm signale un import inutilisé.
#[cfg(not(target_arch = "wasm32"))]
use web_time::Instant;

use crate::query::plan::LogicalPlan;
use crate::query::processor::QueryLanguage;

/// Cache key combining query text, language, and active graph.
#[derive(Clone, Eq, PartialEq, Hash)]
pub struct CacheKey {
    /// The query string, as written (see [`normalize_query`]).
    query: String,
    /// The query language.
    language: QueryLanguage,
    /// Active graph name (`None` = default graph).
    graph: Option<String>,
}

impl CacheKey {
    /// Creates a new cache key for the default graph.
    #[must_use]
    pub fn new(query: impl Into<String>, language: QueryLanguage) -> Self {
        Self {
            query: normalize_query(&query.into()),
            language,
            graph: None,
        }
    }

    /// Creates a cache key scoped to a specific graph.
    #[must_use]
    pub fn with_graph(
        query: impl Into<String>,
        language: QueryLanguage,
        graph: Option<String>,
    ) -> Self {
        Self {
            query: normalize_query(&query.into()),
            language,
            graph,
        }
    }

    /// Returns the query string.
    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Returns the query language.
    #[must_use]
    pub fn language(&self) -> QueryLanguage {
        self.language
    }
}

/// Le texte qui sert de clé : celui de la requête, aux blancs des deux bouts près.
///
/// Les blancs intérieurs sont gardés tels quels. Les réduire à un espace confondait deux
/// requêtes qui ne diffèrent que dans un littéral (`'a  b'` et `'a b'`), ou par le retour à la
/// ligne qui ferme un commentaire : la seconde recevait le plan de la première, donc sa
/// réponse. Savoir où un blanc compte demande l'analyse lexicale de chaque langage ; deux
/// écritures d'une même requête coûtent une entrée de cache de plus, rien d'autre.
fn normalize_query(query: &str) -> String {
    query.trim().to_string()
}

/// Entry in the cache with metadata.
struct CacheEntry<T> {
    /// The cached value.
    value: T,
    /// Number of times this entry was accessed.
    access_count: u64,
    /// Last access time (not available on WASM).
    #[cfg(not(target_arch = "wasm32"))]
    last_accessed: Instant,
}

impl<T: Clone> CacheEntry<T> {
    fn new(value: T) -> Self {
        Self {
            value,
            access_count: 0,
            #[cfg(not(target_arch = "wasm32"))]
            last_accessed: Instant::now(),
        }
    }

    fn access(&mut self) -> T {
        self.access_count += 1;
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.last_accessed = Instant::now();
        }
        self.value.clone()
    }
}

/// LRU cache implementation.
struct LruCache<K, V> {
    /// The cache storage.
    entries: HashMap<K, CacheEntry<V>>,
    /// Maximum number of entries.
    capacity: usize,
    /// Order of access (for LRU eviction).
    access_order: Vec<K>,
}

impl<K: Clone + Eq + Hash, V: Clone> LruCache<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::with_capacity(capacity),
            capacity,
            access_order: Vec::with_capacity(capacity),
        }
    }

    fn get(&mut self, key: &K) -> Option<V> {
        let entry = self.entries.get_mut(key)?;
        // La clé passe à la fin de l'ordre d'accès, où sont les plus récentes. C'est par là
        // qu'on la cherche : une requête rejouée y est déjà, et n'a pas à bouger. Cherchée par
        // le début, elle coûtait une comparaison par entrée du cache, puis une copie de son texte.
        let dernier = self.access_order.len().saturating_sub(1);
        if let Some(pos) = self.access_order.iter().rposition(|k| k == key)
            && pos != dernier
        {
            let cle = self.access_order.remove(pos);
            self.access_order.push(cle);
        }
        Some(entry.access())
    }

    /// Range `value` sous `key`. Rend ce qui sort du cache : l'entrée la plus ancienne s'il
    /// était plein, et la valeur que `key` avait déjà. À l'appelant de les libérer.
    #[must_use]
    fn put(&mut self, key: K, value: V) -> [Option<(K, V)>; 2] {
        // Evict if at capacity
        let evincee = if self.entries.len() >= self.capacity && !self.entries.contains_key(&key) {
            self.evict_lru()
        } else {
            None
        };

        // Remove from current position in access order
        if let Some(pos) = self.access_order.iter().position(|k| k == &key) {
            self.access_order.remove(pos);
        }

        // Add to end (most recently used)
        self.access_order.push(key.clone());
        let remplacee = (self.entries.insert(key, CacheEntry::new(value)))
            .and_then(|entree| Some((self.access_order.last()?.clone(), entree.value)));
        [evincee, remplacee]
    }

    #[must_use]
    fn evict_lru(&mut self) -> Option<(K, V)> {
        let key = self.access_order.first().cloned()?;
        self.access_order.remove(0);
        let entree = self.entries.remove(&key)?;
        Some((key, entree.value))
    }

    /// Vide le cache, et rend ce qu'il tenait. À l'appelant de le libérer.
    #[must_use]
    fn clear(&mut self) -> Vec<(K, V)> {
        self.access_order.clear();
        (self.entries.drain())
            .map(|(cle, entree)| (cle, entree.value))
            .collect()
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn remove(&mut self, key: &K) -> Option<V> {
        if let Some(pos) = self.access_order.iter().position(|k| k == key) {
            self.access_order.remove(pos);
        }
        self.entries.remove(key).map(|e| e.value)
    }

    /// Estimates heap memory used by this cache (map buckets + access order vec).
    fn heap_memory_bytes(&self) -> usize {
        let entry_size = std::mem::size_of::<K>() + std::mem::size_of::<CacheEntry<V>>() + 1;
        let map_bytes = self.entries.capacity() * entry_size;
        let vec_bytes = self.access_order.capacity() * std::mem::size_of::<K>();
        map_bytes + vec_bytes
    }
}

/// Query cache for parsed and optimized plans.
pub struct QueryCache {
    /// Cache for parsed (translated) logical plans.
    parsed_cache: Mutex<LruCache<CacheKey, LogicalPlan>>,
    /// Cache for optimized logical plans.
    optimized_cache: Mutex<LruCache<CacheKey, LogicalPlan>>,
    /// Cache hit count for parsed plans.
    parsed_hits: AtomicU64,
    /// Cache miss count for parsed plans.
    parsed_misses: AtomicU64,
    /// Cache hit count for optimized plans.
    optimized_hits: AtomicU64,
    /// Cache miss count for optimized plans.
    optimized_misses: AtomicU64,
    /// Number of times the cache was invalidated (cleared due to DDL).
    invalidations: AtomicU64,
    /// Whether caching is enabled.
    enabled: bool,
}

impl QueryCache {
    /// Creates a new query cache with the specified capacity.
    ///
    /// The capacity is shared between parsed and optimized caches
    /// (each gets half the capacity).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let half_capacity = capacity / 2;
        Self {
            parsed_cache: Mutex::new(LruCache::new(half_capacity.max(1))),
            optimized_cache: Mutex::new(LruCache::new(half_capacity.max(1))),
            parsed_hits: AtomicU64::new(0),
            parsed_misses: AtomicU64::new(0),
            optimized_hits: AtomicU64::new(0),
            optimized_misses: AtomicU64::new(0),
            invalidations: AtomicU64::new(0),
            enabled: true,
        }
    }

    /// Creates a disabled cache (for testing or when caching is not desired).
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            parsed_cache: Mutex::new(LruCache::new(0)),
            optimized_cache: Mutex::new(LruCache::new(0)),
            parsed_hits: AtomicU64::new(0),
            parsed_misses: AtomicU64::new(0),
            optimized_hits: AtomicU64::new(0),
            optimized_misses: AtomicU64::new(0),
            invalidations: AtomicU64::new(0),
            enabled: false,
        }
    }

    /// Returns whether caching is enabled.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Gets a parsed plan from the cache.
    pub fn get_parsed(&self, key: &CacheKey) -> Option<LogicalPlan> {
        if !self.enabled {
            return None;
        }

        let result = self.parsed_cache.lock().get(key);
        if result.is_some() {
            self.parsed_hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.parsed_misses.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    /// Puts a parsed plan into the cache.
    pub fn put_parsed(&self, key: CacheKey, plan: LogicalPlan) {
        if !self.enabled {
            return;
        }
        let sortis = self.parsed_cache.lock().put(key, plan);
        liberer(sortis.into_iter().flatten());
    }

    /// Gets an optimized plan from the cache.
    pub fn get_optimized(&self, key: &CacheKey) -> Option<LogicalPlan> {
        if !self.enabled {
            return None;
        }

        let result = self.optimized_cache.lock().get(key);
        if result.is_some() {
            self.optimized_hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.optimized_misses.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    /// Puts an optimized plan into the cache.
    pub fn put_optimized(&self, key: CacheKey, plan: LogicalPlan) {
        if !self.enabled {
            return;
        }
        let sortis = self.optimized_cache.lock().put(key, plan);
        liberer(sortis.into_iter().flatten());
    }

    /// Invalidates a specific query from both caches.
    pub fn invalidate(&self, key: &CacheKey) {
        let analyse = self.parsed_cache.lock().remove(key);
        let optimise = self.optimized_cache.lock().remove(key);
        liberer((analyse.into_iter().chain(optimise)).map(|plan| (key.clone(), plan)));
    }

    /// Clears all cached entries and increments the invalidation counter
    /// (only when the cache was non-empty).
    pub fn clear(&self) {
        let had_entries =
            self.parsed_cache.lock().len() > 0 || self.optimized_cache.lock().len() > 0;
        let analyses = self.parsed_cache.lock().clear();
        let optimises = self.optimized_cache.lock().clear();
        liberer(analyses.into_iter().chain(optimises));
        if had_entries {
            self.invalidations.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Returns cache statistics.
    #[must_use]
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            parsed_size: self.parsed_cache.lock().len(),
            optimized_size: self.optimized_cache.lock().len(),
            parsed_hits: self.parsed_hits.load(Ordering::Relaxed),
            parsed_misses: self.parsed_misses.load(Ordering::Relaxed),
            optimized_hits: self.optimized_hits.load(Ordering::Relaxed),
            optimized_misses: self.optimized_misses.load(Ordering::Relaxed),
            invalidations: self.invalidations.load(Ordering::Relaxed),
        }
    }

    /// Estimates heap memory used by both caches.
    #[must_use]
    pub fn heap_memory_bytes(&self) -> (usize, usize, usize) {
        let parsed = self.parsed_cache.lock();
        let optimized = self.optimized_cache.lock();
        let parsed_bytes = parsed.heap_memory_bytes();
        let optimized_bytes = optimized.heap_memory_bytes();
        let count = parsed.len() + optimized.len();
        (parsed_bytes, optimized_bytes, count)
    }

    /// Resets hit/miss counters and invalidation counter.
    pub fn reset_stats(&self) {
        self.parsed_hits.store(0, Ordering::Relaxed);
        self.parsed_misses.store(0, Ordering::Relaxed);
        self.optimized_hits.store(0, Ordering::Relaxed);
        self.optimized_misses.store(0, Ordering::Relaxed);
        self.invalidations.store(0, Ordering::Relaxed);
    }
}

/// Un plan profond se libère par récursion. Sur le fil qui ferme la base, il lui faut la même
/// pile qu'à la requête qui l'a bâti (obrain#586).
impl Drop for QueryCache {
    fn drop(&mut self) {
        let analyses = self.parsed_cache.get_mut().clear();
        let optimises = self.optimized_cache.get_mut().clear();
        liberer(analyses.into_iter().chain(optimises));
    }
}

/// Libère des plans sortis du cache, chacun sur une pile à la mesure de sa requête
/// (obrain#586) : celui qui l'évince n'a peut-être que la pile d'une requête courte.
fn liberer(sortis: impl IntoIterator<Item = (CacheKey, LogicalPlan)>) {
    for (cle, plan) in sortis {
        crate::query::pile::a_la_mesure(&cle.query, cle.language.into(), || drop(plan));
    }
}

impl Default for QueryCache {
    fn default() -> Self {
        // Default capacity of 1000 queries
        Self::new(1000)
    }
}

/// Cache statistics.
#[derive(Debug, Clone)]
pub struct CacheStats {
    /// Number of entries in parsed cache.
    pub parsed_size: usize,
    /// Number of entries in optimized cache.
    pub optimized_size: usize,
    /// Number of parsed cache hits.
    pub parsed_hits: u64,
    /// Number of parsed cache misses.
    pub parsed_misses: u64,
    /// Number of optimized cache hits.
    pub optimized_hits: u64,
    /// Number of optimized cache misses.
    pub optimized_misses: u64,
    /// Number of times the cache was invalidated (cleared due to DDL).
    pub invalidations: u64,
}

impl CacheStats {
    /// Returns the hit rate for parsed cache (0.0 to 1.0).
    #[must_use]
    pub fn parsed_hit_rate(&self) -> f64 {
        let total = self.parsed_hits + self.parsed_misses;
        if total == 0 {
            0.0
        } else {
            self.parsed_hits as f64 / total as f64
        }
    }

    /// Returns the hit rate for optimized cache (0.0 to 1.0).
    #[must_use]
    pub fn optimized_hit_rate(&self) -> f64 {
        let total = self.optimized_hits + self.optimized_misses;
        if total == 0 {
            0.0
        } else {
            self.optimized_hits as f64 / total as f64
        }
    }

    /// Returns the total cache size.
    #[must_use]
    pub fn total_size(&self) -> usize {
        self.parsed_size + self.optimized_size
    }

    /// Returns the total hit rate.
    #[must_use]
    pub fn total_hit_rate(&self) -> f64 {
        let total_hits = self.parsed_hits + self.optimized_hits;
        let total_misses = self.parsed_misses + self.optimized_misses;
        let total = total_hits + total_misses;
        if total == 0 {
            0.0
        } else {
            total_hits as f64 / total as f64
        }
    }
}

/// A caching wrapper for the query processor.
///
/// This type wraps a query processor and adds caching capabilities.
/// Use this for production deployments where query caching is beneficial.
pub struct CachingQueryProcessor<P> {
    /// The underlying processor.
    processor: P,
    /// The query cache.
    cache: QueryCache,
}

impl<P> CachingQueryProcessor<P> {
    /// Creates a new caching processor.
    pub fn new(processor: P, cache: QueryCache) -> Self {
        Self { processor, cache }
    }

    /// Creates a new caching processor with default cache settings.
    pub fn with_default_cache(processor: P) -> Self {
        Self::new(processor, QueryCache::default())
    }

    /// Returns a reference to the cache.
    #[must_use]
    pub fn cache(&self) -> &QueryCache {
        &self.cache
    }

    /// Returns a reference to the underlying processor.
    #[must_use]
    pub fn processor(&self) -> &P {
        &self.processor
    }

    /// Returns cache statistics.
    #[must_use]
    pub fn stats(&self) -> CacheStats {
        self.cache.stats()
    }

    /// Clears the cache.
    pub fn clear_cache(&self) {
        self.cache.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_language() -> QueryLanguage {
        QueryLanguage::Gql
    }

    #[test]
    fn test_cache_key_normalization() {
        let cle = |texte: &str| CacheKey::new(texte, test_language());
        // Les blancs des deux bouts ne comptent pas.
        assert!(cle("  MATCH (n) RETURN n\n") == cle("MATCH (n) RETURN n"));
        assert_eq!(cle("\tRETURN 1 ").query(), "RETURN 1");
        // Ceux d'un littéral comptent : ce sont deux requêtes.
        assert!(cle("RETURN 'a  b'") != cle("RETURN 'a b'"));
        assert!(
            cle("MATCH (n) WHERE n.nom = \"a\tb\" RETURN n")
                != cle("MATCH (n) WHERE n.nom = \"a b\" RETURN n")
        );
        assert!(cle("MATCH (n:`A  B`) RETURN n") != cle("MATCH (n:`A B`) RETURN n"));
        // Le retour à la ligne qui ferme un commentaire aussi.
        assert!(cle("RETURN 1 // un\n AS x") != cle("RETURN 1 // un AS x"));
        // Hors de ces cas, deux écritures d'une requête sont deux clés : on ne devine pas.
        assert!(cle("MATCH  (n)  RETURN n") != cle("MATCH (n) RETURN n"));
        // La langue et le graphe distinguent toujours deux clés de même texte.
        let ailleurs = CacheKey::with_graph("RETURN 1", test_language(), Some("g".to_string()));
        assert!(ailleurs != cle("RETURN 1"));
        assert_eq!(ailleurs.language(), test_language());
    }

    /// La seule valeur de la première ligne.
    fn valeur(resultat: &crate::database::QueryResult) -> obrain_common::types::Value {
        resultat.rows[0][0].clone()
    }

    /// Deux requêtes qui ne diffèrent que par les blancs d'un littéral rendaient la même
    /// réponse, celle de la première jouée : `count` valait 0 pour un nœud qui existe.
    #[test]
    fn deux_litteraux_differents_ont_chacun_leur_reponse() {
        use obrain_common::types::Value;
        let db = crate::ObrainDB::new_in_memory();
        let session = db.session();
        session
            .execute("INSERT (:N {nom: 'a b'}), (:N {nom: 'a b'}), (:N {nom: 'a  b'})")
            .unwrap();
        let joue = |texte: &str| valeur(&session.execute(texte).unwrap());
        assert_eq!(
            joue("MATCH (n:N {nom: 'a  b'}) RETURN count(n)"),
            Value::Int64(1)
        );
        assert_eq!(
            joue("MATCH (n:N {nom: 'a b'}) RETURN count(n)"),
            Value::Int64(2)
        );
        assert_eq!(
            joue("MATCH (n:N {nom: 'a   b'}) RETURN count(n)"),
            Value::Int64(0)
        );
        assert_eq!(joue("RETURN 'x  y'"), Value::from("x  y"));
        assert_eq!(joue("RETURN 'x y'"), Value::from("x y"));
        // Rejouée telle quelle, une requête retrouve son plan, et sa réponse.
        let avant = db.query_cache().stats().optimized_hits;
        assert_eq!(
            joue("MATCH (n:N {nom: 'a b'}) RETURN count(n)"),
            Value::Int64(2)
        );
        assert_eq!(joue("  RETURN 'x  y'\n"), Value::from("x  y"));
        assert_eq!(db.query_cache().stats().optimized_hits, avant + 2);
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn deux_litteraux_differents_en_cypher() {
        use obrain_common::types::Value;
        let db = crate::ObrainDB::new_in_memory();
        let session = db.session();
        let joue = |texte: &str| session.execute_cypher(texte).unwrap();
        assert_eq!(valeur(&joue("RETURN \"x  y\" AS s")), Value::from("x  y"));
        assert_eq!(valeur(&joue("RETURN \"x y\" AS s")), Value::from("x y"));
        // Le retour à la ligne ferme le commentaire : `AS x` nomme la colonne, ou n'est pas lu.
        assert_eq!(joue("RETURN 1 // un\n AS x").columns, ["x"]);
        assert_ne!(joue("RETURN 1 // un AS x").columns, ["x"]);
    }

    #[cfg(feature = "sql-pgq")]
    #[test]
    fn deux_litteraux_differents_en_sql() {
        let db = crate::ObrainDB::new_in_memory();
        let session = db.session();
        session
            .execute("INSERT (:P {g: 'a  b'}), (:P {g: 'a b'}), (:P {g: 'a b'})")
            .unwrap();
        let lignes = |g: &str| {
            let texte =
                format!("SELECT * FROM GRAPH_TABLE (MATCH (n:P {{g: '{g}'}}) COLUMNS (n.g AS g))");
            session.execute_sql(&texte).unwrap().rows.len()
        };
        assert_eq!((lignes("a  b"), lignes("a b"), lignes("a   b")), (1, 2, 0));
    }

    /// Une requête à paramètres n'était jamais mise en cache : son texte était analysé à
    /// chaque appel. Sa traduction est gardée ; ses valeurs sont posées après, à chaque appel.
    #[test]
    fn une_requete_a_parametres_garde_sa_traduction_pas_ses_valeurs() {
        use obrain_common::types::Value;
        let db = crate::ObrainDB::new_in_memory();
        let session = db.session();
        let avec = |id: i64| HashMap::from([("id".to_string(), Value::Int64(id))]);
        let ecrit = "INSERT (:N {id: $id})";
        for id in [1, 2, 3] {
            session.execute_with_params(ecrit, avec(id)).unwrap();
        }
        let lit = "MATCH (n:N) WHERE n.id >= $id RETURN count(n)";
        let compte = |id: i64| valeur(&session.execute_with_params(lit, avec(id)).unwrap());
        let avant = db.query_cache().stats();
        let comptes = [compte(1), compte(3), compte(4), compte(2)];
        assert_eq!(comptes, [3, 1, 0, 2].map(Value::Int64));
        let apres = db.query_cache().stats();
        assert_eq!(apres.parsed_misses - avant.parsed_misses, 1);
        assert_eq!(apres.parsed_hits - avant.parsed_hits, 3);
        // Les trois écritures ont partagé une traduction, pas une valeur.
        assert_eq!(avant.parsed_hits, 2);
        // Un littéral distingue deux textes ici aussi.
        let texte = |nom: &str| format!("MATCH (n:N) WHERE n.id = $id RETURN '{nom}'");
        let rendu = |nom: &str| valeur(&session.execute_with_params(&texte(nom), avec(1)).unwrap());
        assert_eq!(rendu("a  b"), Value::from("a  b"));
        assert_eq!(rendu("a b"), Value::from("a b"));
        // Une requête refusée n'entre pas dans le cache, et le reste à chaque appel.
        let taille = db.query_cache().stats().parsed_size;
        for _ in 0..2 {
            assert!(
                session
                    .execute_with_params("MATCH (n RETURN n", avec(1))
                    .is_err()
            );
        }
        assert_eq!(db.query_cache().stats().parsed_size, taille);
        // Vidé, le cache retraduit.
        db.clear_plan_cache();
        assert_eq!(compte(2), Value::Int64(2));
        assert_eq!(db.query_cache().stats().parsed_size, 1);
    }

    /// Relire une entrée la met à l'abri de l'éviction, qu'elle soit la plus récente ou non.
    #[test]
    fn une_entree_relue_est_la_derniere_a_sortir() {
        let mut cache: LruCache<&str, u8> = LruCache::new(3);
        for (cle, valeur) in [("a", 1), ("b", 2), ("c", 3)] {
            // Rien ne sort tant que le cache n'est pas plein.
            assert_eq!(cache.put(cle, valeur), [None, None]);
        }
        // `c` est déjà la plus récente : l'ordre ne change pas. Puis `a` le devient.
        assert_eq!(cache.get(&"c"), Some(3));
        assert_eq!(cache.access_order, ["a", "b", "c"]);
        assert_eq!(cache.get(&"a"), Some(1));
        assert_eq!(cache.access_order, ["b", "c", "a"]);
        assert_eq!(cache.get(&"absente"), None);
        // La plus ancienne sort : `b`, que personne n'a relue. Elle est rendue à l'appelant.
        assert_eq!(cache.put("d", 4), [Some(("b", 2)), None]);
        assert_eq!((cache.get(&"b"), cache.get(&"a")), (None, Some(1)));
        assert_eq!(cache.access_order, ["c", "d", "a"]);
        assert_eq!(cache.len(), 3);
        // Une valeur remplacée est rendue aussi, puis tout ce que le cache tenait.
        assert_eq!(cache.put("d", 5), [None, Some(("d", 4))]);
        let mut reste = cache.clear();
        reste.sort_unstable();
        assert_eq!(reste, [("a", 1), ("c", 3), ("d", 5)]);
        assert_eq!((cache.len(), cache.access_order.len()), (0, 0));
    }

    #[test]
    fn test_cache_basic_operations() {
        let cache = QueryCache::new(10);
        let key = CacheKey::new("MATCH (n) RETURN n", test_language());

        // Create a simple logical plan for testing
        use crate::query::plan::{LogicalOperator, LogicalPlan};
        let plan = LogicalPlan::new(LogicalOperator::Empty);

        // Initially empty
        assert!(cache.get_parsed(&key).is_none());

        // Put and get
        cache.put_parsed(key.clone(), plan.clone());
        assert!(cache.get_parsed(&key).is_some());

        // Stats
        let stats = cache.stats();
        assert_eq!(stats.parsed_size, 1);
        assert_eq!(stats.parsed_hits, 1);
        assert_eq!(stats.parsed_misses, 1);
    }

    #[test]
    fn test_cache_lru_eviction() {
        let cache = QueryCache::new(4); // 2 entries per cache level

        use crate::query::plan::{LogicalOperator, LogicalPlan};

        // Add 3 entries to parsed cache (capacity is 2)
        for i in 0..3 {
            let key = CacheKey::new(format!("QUERY {}", i), test_language());
            cache.put_parsed(key, LogicalPlan::new(LogicalOperator::Empty));
        }

        // First entry should be evicted
        let key0 = CacheKey::new("QUERY 0", test_language());
        assert!(cache.get_parsed(&key0).is_none());

        // Entry 1 and 2 should still be present
        let key1 = CacheKey::new("QUERY 1", test_language());
        let key2 = CacheKey::new("QUERY 2", test_language());
        assert!(cache.get_parsed(&key1).is_some());
        assert!(cache.get_parsed(&key2).is_some());
    }

    #[test]
    fn test_cache_invalidation() {
        let cache = QueryCache::new(10);
        let key = CacheKey::new("MATCH (n) RETURN n", test_language());

        use crate::query::plan::{LogicalOperator, LogicalPlan};
        let plan = LogicalPlan::new(LogicalOperator::Empty);

        cache.put_parsed(key.clone(), plan.clone());
        cache.put_optimized(key.clone(), plan);

        assert!(cache.get_parsed(&key).is_some());
        assert!(cache.get_optimized(&key).is_some());

        // Invalidate
        cache.invalidate(&key);

        // Clear stats from previous gets
        cache.reset_stats();

        assert!(cache.get_parsed(&key).is_none());
        assert!(cache.get_optimized(&key).is_none());
    }

    #[test]
    fn test_cache_disabled() {
        let cache = QueryCache::disabled();
        let key = CacheKey::new("MATCH (n) RETURN n", test_language());

        use crate::query::plan::{LogicalOperator, LogicalPlan};
        let plan = LogicalPlan::new(LogicalOperator::Empty);

        // Should not store anything
        cache.put_parsed(key.clone(), plan);
        assert!(cache.get_parsed(&key).is_none());

        // Stats should be zero
        let stats = cache.stats();
        assert_eq!(stats.parsed_size, 0);
    }

    #[test]
    fn test_cache_stats() {
        let cache = QueryCache::new(10);

        use crate::query::plan::{LogicalOperator, LogicalPlan};

        let key1 = CacheKey::new("QUERY 1", test_language());
        let key2 = CacheKey::new("QUERY 2", test_language());
        let plan = LogicalPlan::new(LogicalOperator::Empty);

        // Miss
        cache.get_optimized(&key1);

        // Put and hit
        cache.put_optimized(key1.clone(), plan);
        cache.get_optimized(&key1);
        cache.get_optimized(&key1);

        // Another miss
        cache.get_optimized(&key2);

        let stats = cache.stats();
        assert_eq!(stats.optimized_hits, 2);
        assert_eq!(stats.optimized_misses, 2);
        assert!((stats.optimized_hit_rate() - 0.5).abs() < 0.01);
    }
}
