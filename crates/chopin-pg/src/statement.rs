//! Implicit statement caching with LRU eviction.
//!
//! Each connection maintains its own local cache — no synchronization needed.
//! Entries are keyed by the **complete SQL text** together with the declared
//! parameter type OIDs, and a lookup compares the whole key, so a statement
//! can never be confused with another one (no hash-collision risk), and the
//! same SQL bound with different parameter types gets its own prepared
//! statement.  When the cache exceeds `max_capacity`, the least-recently-used
//! entry is evicted and a Close message should be sent to the server.

use crate::codec::ColumnDesc;
use crate::protocol::FormatCode;
use crate::types::has_binary_decoder;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

/// Default maximum number of cached statements before LRU eviction kicks in.
const DEFAULT_MAX_CAPACITY: usize = 256;

/// FNV-1a: fast for the short-to-medium keys (SQL text) of the cache.  Only
/// used to pick a bucket — keys are always compared in full.
struct FnvHasher(u64);

impl Default for FnvHasher {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for FnvHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
}

/// A prepared statement as the connection uses it: its server-side name,
/// its result columns (each with the format it is requested in) and the
/// matching result-format codes for Bind.  Cheap to clone.
#[derive(Debug, Clone)]
pub struct PreparedStatement {
    pub(crate) name: Arc<str>,
    pub(crate) columns: Arc<Vec<ColumnDesc>>,
    pub(crate) result_formats: Arc<[i16]>,
}

impl PreparedStatement {
    /// Build from the RowDescription returned by Describe (empty for
    /// NoData).  Each column whose type has a binary decoder is requested in
    /// binary format, every other column in text format — so values of
    /// types the driver cannot decode in binary (ranges, money, geometric
    /// types, records, …) arrive as the server's text rendering.
    pub(crate) fn new(name: Arc<str>, mut columns: Vec<ColumnDesc>) -> Self {
        for col in &mut columns {
            col.format_code = if has_binary_decoder(col.type_oid) {
                FormatCode::Binary
            } else {
                FormatCode::Text
            };
        }
        let all = |f: FormatCode| columns.iter().all(|c| c.format_code == f);
        // One code applies to every column; otherwise one code per column.
        let result_formats: Arc<[i16]> = if columns.is_empty() {
            Arc::from(&[][..])
        } else if all(FormatCode::Binary) {
            Arc::from(&[1][..])
        } else if all(FormatCode::Text) {
            Arc::from(&[0][..])
        } else {
            columns.iter().map(|c| c.format_code as i16).collect()
        };
        Self {
            name,
            columns: Arc::new(columns),
            result_formats,
        }
    }

    /// The server-side statement name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The result columns (empty for a statement that returns no rows).
    pub fn columns(&self) -> &[ColumnDesc] {
        &self.columns
    }
}

/// Statistics for the statement cache.
#[derive(Debug, Clone, Default)]
pub struct CacheStats {
    /// Number of cache hits (statement already parsed on server).
    pub hits: u64,
    /// Number of cache misses (statement sent to server for parsing).
    pub misses: u64,
    /// Number of LRU evictions.
    pub evictions: u64,
    /// Current number of cached statements.
    pub size: usize,
    /// Maximum capacity before eviction.
    pub capacity: usize,
}

/// A cached prepared statement.
#[derive(Debug, Clone)]
pub struct CachedStatement {
    stmt: PreparedStatement,
    /// Declared parameter type OIDs (part of the cache key).
    param_oids: Box<[u32]>,
    /// Monotonic access counter for LRU ordering.
    access_tick: u64,
}

/// Implicit statement cache: maps (SQL text, parameter type OIDs) →
/// prepared statement.
///
/// This is local to each connection (worker-local), so no synchronization needed.
/// Uses LRU eviction when the cache exceeds `max_capacity`.
pub struct StatementCache {
    /// SQL text → the statements prepared for it, one per distinct list of
    /// declared parameter types (almost always exactly one).
    cache: HashMap<String, Vec<CachedStatement>, BuildHasherDefault<FnvHasher>>,
    /// Total number of cached statements.
    len: usize,
    counter: u64,
    /// Monotonic tick counter — incremented on every access.
    tick: u64,
    /// Maximum number of entries before LRU eviction.
    max_capacity: usize,
    /// Cumulative cache hits.
    hits: u64,
    /// Cumulative cache misses.
    misses: u64,
    /// Cumulative LRU evictions.
    evictions: u64,
}

/// A reference to a cached or new statement.
pub struct Statement {
    /// Statement name on the server.
    pub name: String,
    /// Whether this was freshly parsed (needs Parse + Describe).
    pub is_new: bool,
    /// Cached column descriptions (if previously executed).
    pub columns: Option<Vec<ColumnDesc>>,
}

/// Info about an evicted statement, so the caller can send a Close message.
#[derive(Debug)]
pub struct EvictedStatement {
    /// The server-side statement name that should be closed.
    pub name: String,
}

impl Default for StatementCache {
    fn default() -> Self {
        Self::new()
    }
}

impl StatementCache {
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_MAX_CAPACITY)
    }

    /// Create a cache with a custom maximum capacity.
    pub fn with_capacity(max_capacity: usize) -> Self {
        Self {
            cache: HashMap::with_capacity_and_hasher(max_capacity.min(256), Default::default()),
            len: 0,
            counter: 0,
            tick: 0,
            max_capacity,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    /// Set the maximum capacity. Does not immediately evict.
    pub fn set_max_capacity(&mut self, max_capacity: usize) {
        self.max_capacity = max_capacity;
    }

    /// Get the maximum capacity.
    pub fn max_capacity(&self) -> usize {
        self.max_capacity
    }

    /// Look up the statement prepared for `sql` with the declared parameter
    /// types `param_oids` (counting a cache hit or miss).  Allocation-free.
    pub(crate) fn lookup(&mut self, sql: &str, param_oids: &[u32]) -> Option<PreparedStatement> {
        self.tick += 1;
        let tick = self.tick;
        let found = self
            .cache
            .get_mut(sql)
            .and_then(|bucket| bucket.iter_mut().find(|e| *e.param_oids == *param_oids));
        match found {
            Some(entry) => {
                entry.access_tick = tick;
                self.hits += 1;
                Some(entry.stmt.clone())
            }
            None => {
                self.misses += 1;
                None
            }
        }
    }

    /// A fresh statement name, never handed out before by this cache.
    pub(crate) fn next_name(&mut self) -> Arc<str> {
        let name = format!("s{}", self.counter);
        self.counter += 1;
        Arc::from(name)
    }

    /// Cache `stmt` as the statement for (`sql`, `param_oids`), evicting the
    /// least-recently-used entry when the cache is full.
    ///
    /// Returns the name of the statement that left the cache (the evicted
    /// one, or a different statement previously cached under the same key),
    /// which the caller must close on the server.
    pub(crate) fn insert_prepared(
        &mut self,
        sql: &str,
        param_oids: &[u32],
        stmt: PreparedStatement,
    ) -> Option<Arc<str>> {
        self.tick += 1;
        let tick = self.tick;
        if let Some(entry) = self
            .cache
            .get_mut(sql)
            .and_then(|bucket| bucket.iter_mut().find(|e| *e.param_oids == *param_oids))
        {
            let old = std::mem::replace(&mut entry.stmt, stmt);
            entry.access_tick = tick;
            return (old.name != entry.stmt.name).then_some(old.name);
        }

        let evicted = if self.len >= self.max_capacity {
            self.evict_lru()
        } else {
            None
        };
        let entry = CachedStatement {
            stmt,
            param_oids: param_oids.into(),
            access_tick: tick,
        };
        match self.cache.get_mut(sql) {
            Some(bucket) => bucket.push(entry),
            None => {
                self.cache.insert(sql.to_owned(), vec![entry]);
            }
        }
        self.len += 1;
        evicted
    }

    /// Look up or create a statement for the given SQL (without declared
    /// parameter types).
    /// Returns a Statement reference indicating whether it's new or cached.
    pub fn get_or_create(&mut self, sql: &str) -> Statement {
        match self.lookup(sql, &[]) {
            Some(stmt) => Statement {
                name: stmt.name.to_string(),
                is_new: false,
                columns: (!stmt.columns.is_empty()).then(|| stmt.columns.to_vec()),
            },
            None => Statement {
                name: self.next_name().to_string(),
                is_new: true,
                columns: None,
            },
        }
    }

    /// Cache a statement (without declared parameter types) after
    /// successful Parse + Describe.
    /// Returns an evicted statement name if the cache was full.
    pub fn insert(
        &mut self,
        sql: &str,
        name: String,
        _param_count: usize,
        columns: Option<Vec<ColumnDesc>>,
    ) -> Option<EvictedStatement> {
        let stmt = PreparedStatement::new(Arc::from(name), columns.unwrap_or_default());
        self.insert_prepared(sql, &[], stmt)
            .map(|name| EvictedStatement {
                name: name.to_string(),
            })
    }

    /// Evict the least-recently-used entry. Returns its name for Close.
    fn evict_lru(&mut self) -> Option<Arc<str>> {
        let (sql, index) = self
            .cache
            .iter()
            .flat_map(|(sql, bucket)| {
                bucket
                    .iter()
                    .enumerate()
                    .map(move |(i, e)| (e.access_tick, sql, i))
            })
            .min_by_key(|(tick, _, _)| *tick)
            .map(|(_, sql, i)| (sql.clone(), i))?;
        let removed = self.remove_at(&sql, index)?;
        self.evictions += 1;
        Some(removed.stmt.name)
    }

    fn remove_at(&mut self, sql: &str, index: usize) -> Option<CachedStatement> {
        let bucket = self.cache.get_mut(sql)?;
        if index >= bucket.len() {
            return None;
        }
        let removed = bucket.swap_remove(index);
        if bucket.is_empty() {
            self.cache.remove(sql);
        }
        self.len -= 1;
        Some(removed)
    }

    /// Remove the entry for `sql` if it is cached under the server-side
    /// name `name` (e.g. because the server reported it stale or missing).
    /// Returns `true` if an entry was removed.
    pub fn invalidate(&mut self, sql: &str, name: &str) -> bool {
        let index = self
            .cache
            .get(sql)
            .and_then(|bucket| bucket.iter().position(|e| &*e.stmt.name == name));
        index.and_then(|i| self.remove_at(sql, i)).is_some()
    }

    /// Update the cached RowDescription for a statement.
    pub fn update_columns(&mut self, sql: &str, columns: Vec<ColumnDesc>) {
        if let Some(bucket) = self.cache.get_mut(sql) {
            for entry in bucket {
                entry.stmt = PreparedStatement::new(Arc::clone(&entry.stmt.name), columns.clone());
            }
        }
    }

    /// Number of cached statements.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Clear all cached statements.
    ///
    /// NOTE: The statement name counter is NOT reset to zero.  This prevents
    /// name collisions with server-side prepared statements that might still
    /// exist (e.g. when `DEALLOCATE ALL` hasn't been sent yet).
    pub fn clear(&mut self) {
        self.cache.clear();
        self.len = 0;
        // Intentionally keep self.counter so new names don't collide with
        // stale server-side statements.
        self.tick = 0;
    }

    /// Return the names of all cached statements (for server-side Close).
    pub fn cached_names(&self) -> Vec<String> {
        self.cache
            .values()
            .flatten()
            .map(|c| c.stmt.name.to_string())
            .collect()
    }

    /// Return cumulative cache statistics.
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
            size: self.len,
            capacity: self.max_capacity,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cache_basic() {
        let mut cache = StatementCache::new();
        let stmt = cache.get_or_create("SELECT 1");
        assert!(stmt.is_new);
        assert_eq!(stmt.name, "s0");

        cache.insert("SELECT 1", "s0".to_string(), 0, None);
        let stmt2 = cache.get_or_create("SELECT 1");
        assert!(!stmt2.is_new);
        assert_eq!(stmt2.name, "s0");
    }

    #[test]
    fn test_cache_lru_eviction() {
        let mut cache = StatementCache::with_capacity(3);

        // Fill cache to capacity
        cache.insert("SELECT 1", "s0".to_string(), 0, None);
        cache.insert("SELECT 2", "s1".to_string(), 0, None);
        cache.insert("SELECT 3", "s2".to_string(), 0, None);
        assert_eq!(cache.len(), 3);

        // Access "SELECT 1" to make it recently used
        let _ = cache.get_or_create("SELECT 1");

        // Insert a 4th — should evict "SELECT 2" (oldest access_tick)
        let evicted = cache.insert("SELECT 4", "s3".to_string(), 0, None);
        assert!(evicted.is_some());
        assert_eq!(evicted.unwrap().name, "s1"); // s1 = "SELECT 2"
        assert_eq!(cache.len(), 3);

        // "SELECT 2" should be gone, "SELECT 1" still present
        let stmt = cache.get_or_create("SELECT 2");
        assert!(stmt.is_new);
        let stmt = cache.get_or_create("SELECT 1");
        assert!(!stmt.is_new);
    }

    #[test]
    fn test_cache_no_eviction_under_capacity() {
        let mut cache = StatementCache::with_capacity(10);
        let evicted = cache.insert("SELECT 1", "s0".to_string(), 0, None);
        assert!(evicted.is_none());
        let evicted = cache.insert("SELECT 2", "s1".to_string(), 0, None);
        assert!(evicted.is_none());
    }

    #[test]
    fn test_cache_clear() {
        let mut cache = StatementCache::new();
        // Use get_or_create to properly advance the counter (counter only
        // increments in get_or_create, not in insert).
        let s0 = cache.get_or_create("SELECT 1"); // counter → 1, name = "s0"
        cache.insert("SELECT 1", s0.name, 0, None);
        let s1 = cache.get_or_create("SELECT 2"); // counter → 2, name = "s1"
        cache.insert("SELECT 2", s1.name, 0, None);
        assert_eq!(cache.len(), 2);
        cache.clear(); // clears entries but preserves counter = 2
        assert_eq!(cache.len(), 0);
        assert!(cache.is_empty());

        // Counter should NOT reset — new names start after last used counter
        let stmt = cache.get_or_create("SELECT 3");
        assert!(stmt.is_new);
        assert_eq!(stmt.name, "s2"); // s2, not s0!
    }

    // ─── cached_names() ───────────────────────────────────────────────────────

    #[test]
    fn test_cached_names_empty() {
        let cache = StatementCache::new();
        let names = cache.cached_names();
        assert!(names.is_empty());
    }

    #[test]
    fn test_cached_names_after_inserts() {
        let mut cache = StatementCache::new();
        cache.insert("SELECT 1", "s0".to_string(), 0, None);
        cache.insert("SELECT 2", "s1".to_string(), 0, None);
        cache.insert("SELECT 3", "s2".to_string(), 0, None);
        let mut names = cache.cached_names();
        names.sort(); // HashMap order is non-deterministic
        assert_eq!(names, vec!["s0", "s1", "s2"]);
    }

    #[test]
    fn test_cached_names_clear_then_empty() {
        let mut cache = StatementCache::new();
        cache.insert("SELECT 1", "s0".to_string(), 0, None);
        cache.clear();
        assert!(cache.cached_names().is_empty());
    }

    // ─── update_columns() ────────────────────────────────────────────────────

    #[test]
    fn test_update_columns_existing_statement() {
        use crate::codec::ColumnDesc;
        use crate::protocol::FormatCode;
        let mut cache = StatementCache::new();
        cache.insert("SELECT 1", "s0".to_string(), 0, None);
        // Initially no columns
        let stmt = cache.get_or_create("SELECT 1");
        assert!(stmt.columns.is_none());
        // Update columns
        let cols = vec![ColumnDesc {
            name: "id".to_string(),
            table_oid: 0,
            col_attr: 0,
            type_oid: 23,
            type_size: 4,
            type_modifier: -1,
            format_code: FormatCode::Text,
        }];
        cache.update_columns("SELECT 1", cols);
        let stmt2 = cache.get_or_create("SELECT 1");
        assert!(!stmt2.is_new);
        assert!(stmt2.columns.is_some());
        let cached_cols = stmt2.columns.unwrap();
        assert_eq!(cached_cols[0].name, "id");
    }

    #[test]
    fn test_update_columns_missing_statement_no_panic() {
        let mut cache = StatementCache::new();
        // update_columns on a key that doesn't exist — must not panic
        cache.update_columns("SELECT nonexistent", vec![]);
        // cache remains empty (no insertion)
        assert_eq!(cache.len(), 0);
    }

    // ─── set_max_capacity() ──────────────────────────────────────────────────

    #[test]
    fn test_set_max_capacity_reduces_future_capacity() {
        let mut cache = StatementCache::with_capacity(10);
        assert_eq!(cache.max_capacity(), 10);
        cache.set_max_capacity(3);
        assert_eq!(cache.max_capacity(), 3);
    }

    #[test]
    fn test_set_max_capacity_to_one_evicts_on_next_insert() {
        let mut cache = StatementCache::with_capacity(1);
        cache.insert("SELECT 1", "s0".to_string(), 0, None);
        assert_eq!(cache.len(), 1);
        // A second insert should evict the first
        let evicted = cache.insert("SELECT 2", "s1".to_string(), 0, None);
        assert!(evicted.is_some(), "Should evict when over capacity");
        assert_eq!(cache.len(), 1);
    }

    // ─── Counter preservation — reliability ──────────────────────────────────

    #[test]
    fn test_counter_never_resets_across_clears() {
        let mut cache = StatementCache::new();
        // Fill via get_or_create (which advances the counter) then clear 3 times.
        for i in 0..3 {
            let sql = format!("SELECT {}", i);
            let stmt = cache.get_or_create(&sql); // advances counter each round
            cache.insert(&sql, stmt.name, 0, None);
            cache.clear(); // clears entries, keeps counter
        }
        // Counter should be >= 3, definitely not 0
        let stmt = cache.get_or_create("SELECT final");
        assert!(stmt.is_new);
        // Name should be s3 or higher — never s0 again after clears
        let counter: u32 = stmt.name.trim_start_matches('s').parse().unwrap();
        assert!(
            counter >= 3,
            "Counter should not reset to 0 after clear — got {}",
            stmt.name
        );
    }

    #[test]
    fn test_counter_strictly_increases() {
        let mut cache = StatementCache::new();
        let s0 = cache.get_or_create("SELECT 0");
        cache.insert("SELECT 0", s0.name.clone(), 0, None);
        let s1 = cache.get_or_create("SELECT 1");
        cache.insert("SELECT 1", s1.name.clone(), 0, None);
        let s2 = cache.get_or_create("SELECT 2");
        // Names should be s0, s1, s2
        assert_eq!(s0.name, "s0");
        assert_eq!(s1.name, "s1");
        assert_eq!(s2.name, "s2");
    }

    // ─── Hash consistency — reliability ──────────────────────────────────────

    #[test]
    fn test_same_sql_always_hits_cache() {
        let mut cache = StatementCache::new();
        let sql = "SELECT id, name FROM users WHERE id = $1";
        cache.insert(sql, "s0".to_string(), 1, None);
        // 100 lookups should all be cache hits
        for _ in 0..100 {
            let stmt = cache.get_or_create(sql);
            assert!(!stmt.is_new, "repeat lookup should be a cache hit");
            assert_eq!(stmt.name, "s0");
        }
    }

    #[test]
    fn test_different_sql_different_cache_entry() {
        let mut cache = StatementCache::new();
        let stmt_a = cache.get_or_create("SELECT 1");
        cache.insert("SELECT 1", stmt_a.name.clone(), 0, None);
        let stmt_b = cache.get_or_create("SELECT 2");
        cache.insert("SELECT 2", stmt_b.name.clone(), 0, None);
        assert_ne!(stmt_a.name, stmt_b.name);
        // Both still in cache afterwards
        let hit_a = cache.get_or_create("SELECT 1");
        let hit_b = cache.get_or_create("SELECT 2");
        assert!(!hit_a.is_new);
        assert!(!hit_b.is_new);
    }

    #[test]
    fn test_whitespace_difference_creates_separate_entry() {
        // "SELECT 1" and "SELECT  1" (extra space) should be separate cache entries
        let mut cache = StatementCache::new();
        let a = cache.get_or_create("SELECT 1");
        cache.insert("SELECT 1", a.name.clone(), 0, None);
        let b = cache.get_or_create("SELECT  1");
        assert!(
            b.is_new,
            "SQL with different whitespace should be a new statement"
        );
        assert_ne!(a.name, b.name);
    }

    // ─── LRU ordering — scalability ──────────────────────────────────────────

    #[test]
    fn test_lru_evicts_true_lru_not_fifo() {
        let mut cache = StatementCache::with_capacity(3);
        cache.insert("A", "s0".to_string(), 0, None);
        cache.insert("B", "s1".to_string(), 0, None);
        cache.insert("C", "s2".to_string(), 0, None);
        // Access A and C — makes B the least recently used
        let _ = cache.get_or_create("A");
        let _ = cache.get_or_create("C");
        // Insert D — should evict B (LRU)
        let evicted = cache.insert("D", "s3".to_string(), 0, None);
        assert!(evicted.is_some());
        assert_eq!(
            evicted.unwrap().name,
            "s1",
            "B (s1) should be evicted as LRU"
        );
        // A and C still accessible
        assert!(!cache.get_or_create("A").is_new);
        assert!(!cache.get_or_create("C").is_new);
        // B is gone
        assert!(cache.get_or_create("B").is_new);
    }

    #[test]
    fn test_insert_same_key_no_eviction() {
        let mut cache = StatementCache::with_capacity(2);
        cache.insert("SELECT 1", "s0".to_string(), 0, None);
        cache.insert("SELECT 2", "s1".to_string(), 0, None);
        // Re-inserting existing key should not trigger eviction
        let evicted = cache.insert("SELECT 1", "s0".to_string(), 1, None);
        assert!(
            evicted.is_none(),
            "Re-inserting an existing key should not evict"
        );
        assert_eq!(cache.len(), 2);
    }

    // ─── Scale: large cache ───────────────────────────────────────────────────

    #[test]
    fn test_large_cache_stays_under_capacity() {
        let capacity = 256;
        let mut cache = StatementCache::with_capacity(capacity);
        // Insert 300 different statements — cache should not exceed capacity
        for i in 0..300 {
            let sql = format!("SELECT {} FROM t", i);
            let name = format!("s{}", i);
            cache.insert(&sql, name, 0, None);
        }
        assert!(
            cache.len() <= capacity,
            "Cache exceeded capacity: {}",
            cache.len()
        );
    }

    #[test]
    fn test_cache_len_is_empty_consistent() {
        let mut cache = StatementCache::new();
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);
        cache.insert("SELECT 1", "s0".to_string(), 0, None);
        assert!(!cache.is_empty());
        assert_eq!(cache.len(), 1);
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn test_cache_invalidate_only_matching_name() {
        let mut cache = StatementCache::new();
        let first = cache.get_or_create("SELECT 1");
        cache.insert("SELECT 1", first.name.clone(), 0, None);
        // Wrong name (the entry was re-prepared meanwhile): kept.
        assert!(!cache.invalidate("SELECT 1", "s9"));
        assert!(!cache.invalidate("SELECT 2", &first.name));
        assert_eq!(cache.len(), 1);
        assert!(cache.invalidate("SELECT 1", &first.name));
        assert!(cache.is_empty());
        // The next lookup is a miss with a fresh name.
        let stmt = cache.get_or_create("SELECT 1");
        assert!(stmt.is_new);
        assert_ne!(stmt.name, first.name);
    }

    // ─── Typed keys ───────────────────────────────────────────────────────────

    fn col(type_oid: u32) -> ColumnDesc {
        ColumnDesc {
            name: "c".to_string(),
            table_oid: 0,
            col_attr: 0,
            type_oid,
            type_size: -1,
            type_modifier: -1,
            format_code: FormatCode::Text,
        }
    }

    #[test]
    fn test_param_types_are_part_of_the_key() {
        let mut cache = StatementCache::new();
        let sql = "SELECT $1::int8";
        let a = PreparedStatement::new(cache.next_name(), vec![]);
        let b = PreparedStatement::new(cache.next_name(), vec![]);
        assert!(cache.insert_prepared(sql, &[23], a.clone()).is_none());
        assert!(cache.insert_prepared(sql, &[20], b.clone()).is_none());
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.lookup(sql, &[23]).unwrap().name, a.name);
        assert_eq!(cache.lookup(sql, &[20]).unwrap().name, b.name);
        assert!(cache.lookup(sql, &[]).is_none());
        assert!(cache.lookup(sql, &[23, 23]).is_none());
        // Replacing a key returns the displaced statement for closing.
        let c = PreparedStatement::new(cache.next_name(), vec![]);
        assert_eq!(cache.insert_prepared(sql, &[23], c.clone()), Some(a.name));
        assert_eq!(cache.len(), 2);
        assert!(cache.invalidate(sql, &b.name));
        assert!(cache.invalidate(sql, &c.name));
        assert!(cache.is_empty());
    }

    #[test]
    fn test_lookup_compares_the_full_sql_text() {
        let mut cache = StatementCache::new();
        let stmt = PreparedStatement::new(cache.next_name(), vec![]);
        cache.insert_prepared("SELECT 1", &[], stmt);
        assert!(cache.lookup("SELECT 1", &[]).is_some());
        for other in ["SELECT 1 ", "select 1", "SELECT 2", ""] {
            assert!(cache.lookup(other, &[]).is_none(), "{:?}", other);
        }
    }

    #[test]
    fn test_lru_eviction_across_variants() {
        let mut cache = StatementCache::with_capacity(2);
        let s0 = PreparedStatement::new(cache.next_name(), vec![]);
        let s1 = PreparedStatement::new(cache.next_name(), vec![]);
        let s2 = PreparedStatement::new(cache.next_name(), vec![]);
        cache.insert_prepared("Q", &[23], s0.clone());
        cache.insert_prepared("Q", &[20], s1);
        cache.lookup("Q", &[23]);
        assert_eq!(cache.insert_prepared("R", &[], s2), Some(Arc::from("s1")));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.lookup("Q", &[23]).unwrap().name, s0.name);
    }

    #[test]
    fn test_result_formats_follow_binary_decoders() {
        use crate::types::oid;
        let none = PreparedStatement::new(Arc::from("s"), vec![]);
        assert!(none.result_formats.is_empty());
        let all_binary =
            PreparedStatement::new(Arc::from("s"), vec![col(oid::INT4), col(oid::TEXT)]);
        assert_eq!(&*all_binary.result_formats, &[1]);
        assert!(
            all_binary
                .columns
                .iter()
                .all(|c| c.format_code == FormatCode::Binary)
        );
        let all_text = PreparedStatement::new(Arc::from("s"), vec![col(oid::INT4RANGE)]);
        assert_eq!(&*all_text.result_formats, &[0]);
        let mixed = PreparedStatement::new(
            Arc::from("s"),
            vec![col(oid::INT4), col(oid::DATERANGE), col(790 /* money */)],
        );
        assert_eq!(&*mixed.result_formats, &[1, 0, 0]);
        assert_eq!(mixed.columns[1].format_code, FormatCode::Text);
    }
}
