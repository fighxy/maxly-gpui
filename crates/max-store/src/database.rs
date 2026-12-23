use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::{Result, StoreError};

/// A raw 256-bit SQLCipher key. Wiped from memory when dropped.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct DbKey([u8; 32]);

impl DbKey {
    /// A new random key from the OS random generator.
    pub fn generate() -> Result<DbKey> {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|e| StoreError::Secrets(format!("random key: {e}")))?;
        Ok(DbKey(key))
    }

    /// A key from its stored bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<DbKey> {
        let key: [u8; 32] = bytes.try_into().map_err(|_| {
            StoreError::Secrets(format!("database key has {} bytes, not 32", bytes.len()))
        })?;
        Ok(DbKey(key))
    }

    /// The bytes to store.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// SQLCipher raw key syntax `x'..64 hex..'`: used as is, no key derivation.
    fn pragma_value(&self) -> String {
        let mut s = String::with_capacity(67);
        s.push_str("x'");
        for b in self.0 {
            let _ = write!(s, "{b:02x}");
        }
        s.push('\'');
        s
    }
}

impl std::fmt::Debug for DbKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DbKey(..)")
    }
}

/// Schema versions; each entry upgrades from the previous `user_version`.
const MIGRATIONS: &[&str] = &[
    // 1: key-value store for small profile values (identity, settings).
    "CREATE TABLE kv (key TEXT PRIMARY KEY NOT NULL, value BLOB NOT NULL) STRICT;",
];

fn like_prefix(prefix: &str) -> String {
    let mut pattern = String::with_capacity(prefix.len() + 1);
    for c in prefix.chars() {
        if matches!(c, '\\' | '%' | '_') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern.push('%');
    pattern
}

/// An open SQLCipher database.
pub struct Database {
    conn: Connection,
    path: PathBuf,
}

impl Database {
    /// Open or create the database at `path` with `key`. Fails with
    /// [`StoreError::WrongKey`] when the key does not match an existing file.
    pub fn open(path: &Path, key: &DbKey) -> Result<Database> {
        let conn = Connection::open(path)?;
        // The cache opens its own connection to the same file; wait for brief write locks
        // instead of failing with SQLITE_BUSY.
        conn.busy_timeout(Duration::from_secs(5))?;
        // SQLCipher logs decryption failures to stderr by default; errors reach the caller.
        conn.pragma_update(None, "cipher_log_level", "NONE")?;
        let mut value = key.pragma_value();
        let keyed = conn.pragma_update(None, "key", &value);
        value.zeroize();
        keyed?;
        // The first read proves the key: a wrong key reads as "file is not a database".
        if let Err(e) = conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
            r.get::<_, i64>(0)
        }) {
            return Err(match e {
                rusqlite::Error::SqliteFailure(f, _)
                    if f.code == rusqlite::ErrorCode::NotADatabase =>
                {
                    StoreError::WrongKey(path.display().to_string())
                }
                other => other.into(),
            });
        }
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let mut db = Database {
            conn,
            path: path.to_path_buf(),
        };
        db.migrate()?;
        Ok(db)
    }

    fn migrate(&mut self) -> Result<()> {
        let current: i64 = self
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?;
        let supported = MIGRATIONS.len() as i64;
        if current > supported {
            return Err(StoreError::SchemaTooNew {
                found: current,
                supported,
            });
        }
        for (i, sql) in MIGRATIONS
            .iter()
            .enumerate()
            .skip(usize::try_from(current).unwrap_or(0))
        {
            let tx = self.conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", i as i64 + 1)?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Schema version of the open file.
    pub fn schema_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    /// The SQLCipher library version.
    pub fn cipher_version(&self) -> Result<String> {
        Ok(self
            .conn
            .query_row("PRAGMA cipher_version", [], |r| r.get(0))?)
    }

    /// Path of the file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read a value stored with [`Database::put`].
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let raw: Option<Vec<u8>> = self
            .conn
            .query_row("SELECT value FROM kv WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()?;
        raw.map(|bytes| {
            serde_json::from_slice(&bytes).map_err(|e| StoreError::Value {
                key: key.to_string(),
                message: e.to_string(),
            })
        })
        .transpose()
    }

    /// Store a value as JSON under `key`, replacing any previous one.
    pub fn put<T: Serialize + ?Sized>(&self, key: &str, value: &T) -> Result<()> {
        let bytes = serde_json::to_vec(value).map_err(|e| StoreError::Value {
            key: key.to_string(),
            message: e.to_string(),
        })?;
        self.conn.execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, bytes],
        )?;
        Ok(())
    }

    /// Remove a value; removing a missing one is not an error.
    pub fn remove(&self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM kv WHERE key = ?1", params![key])?;
        Ok(())
    }

    /// Remove every value whose key starts with `prefix`; returns how many were removed.
    pub fn remove_prefix(&self, prefix: &str) -> Result<usize> {
        let pattern = like_prefix(prefix);
        let removed = self.conn.execute(
            "DELETE FROM kv WHERE key LIKE ?1 ESCAPE '\\'",
            params![pattern],
        )?;
        Ok(removed)
    }

    /// Keys starting with `prefix`, sorted.
    pub fn keys_with_prefix(&self, prefix: &str) -> Result<Vec<String>> {
        let pattern = like_prefix(prefix);
        let mut stmt = self
            .conn
            .prepare("SELECT key FROM kv WHERE key LIKE ?1 ESCAPE '\\' ORDER BY key")?;
        let rows = stmt.query_map(params![pattern], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Number of keys starting with `prefix` and their total JSON payload size in bytes.
    pub fn count_and_size(&self, prefix: &str) -> Result<(u64, u64)> {
        let pattern = like_prefix(prefix);
        let (count, size): (i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(LENGTH(value)), 0) FROM kv WHERE key LIKE ?1 ESCAPE '\\'",
            params![pattern],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((
            u64::try_from(count).unwrap_or(0),
            u64::try_from(size).unwrap_or(0),
        ))
    }

    /// The connection, for crates that add their own tables.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");
        (dir, path)
    }

    #[test]
    fn stores_and_reopens() {
        let (_dir, path) = temp_db();
        let key = DbKey::generate().unwrap();
        {
            let db = Database::open(&path, &key).unwrap();
            assert!(db.cipher_version().unwrap().starts_with('4'));
            db.put("answer", &42u32).unwrap();
            db.put("answer", &43u32).unwrap();
        }
        let db = Database::open(&path, &key).unwrap();
        assert_eq!(db.get::<u32>("answer").unwrap(), Some(43));
        assert_eq!(db.get::<u32>("missing").unwrap(), None);
        db.remove("answer").unwrap();
        assert_eq!(db.get::<u32>("answer").unwrap(), None);
        assert_eq!(db.schema_version().unwrap(), MIGRATIONS.len() as i64);
    }

    #[test]
    fn removes_keys_by_prefix() {
        let (_dir, path) = temp_db();
        let db = Database::open(&path, &DbKey::generate().unwrap()).unwrap();
        db.put("cache.chats", &1u32).unwrap();
        db.put("cache.history.1", &2u32).unwrap();
        db.put("cache_other", &3u32).unwrap();
        db.put("identity", &4u32).unwrap();
        assert_eq!(db.remove_prefix("cache.").unwrap(), 2);
        assert_eq!(db.get::<u32>("cache.chats").unwrap(), None);
        assert_eq!(db.get::<u32>("cache_other").unwrap(), Some(3));
        assert_eq!(db.get::<u32>("identity").unwrap(), Some(4));
    }

    #[test]
    fn counts_sizes_and_lists_keys_by_prefix() {
        let (_dir, path) = temp_db();
        let db = Database::open(&path, &DbKey::generate().unwrap()).unwrap();
        db.put("cache.history.1", &"abcd").unwrap();
        db.put("cache.history.2", &"ef").unwrap();
        db.put("cache.chats", &1u32).unwrap();
        db.put("other", &"xyz").unwrap();
        assert_eq!(
            db.keys_with_prefix("cache.history.").unwrap(),
            vec!["cache.history.1".to_string(), "cache.history.2".to_string()]
        );
        let (count, size) = db.count_and_size("cache.history.").unwrap();
        assert_eq!(count, 2);
        // JSON strings include their quotes: "abcd" (6) + "ef" (4).
        assert_eq!(size, 10);
        assert_eq!(db.count_and_size("cache.history.").unwrap().0, 2);
        assert!(db.keys_with_prefix("missing").unwrap().is_empty());
        // Wildcards in a prefix are literal, not SQL LIKE patterns.
        db.put("a_b", &1u32).unwrap();
        db.put("axb", &1u32).unwrap();
        assert_eq!(db.keys_with_prefix("a_").unwrap(), vec!["a_b".to_string()]);
    }

    #[test]
    fn wrong_key_is_refused() {
        let (_dir, path) = temp_db();
        Database::open(&path, &DbKey::generate().unwrap())
            .unwrap()
            .put("x", &1)
            .unwrap();
        let err = Database::open(&path, &DbKey::generate().unwrap())
            .err()
            .unwrap();
        assert!(matches!(err, StoreError::WrongKey(_)), "{err:?}");
    }

    #[test]
    fn file_is_not_plain_sqlite() {
        let (_dir, path) = temp_db();
        let db = Database::open(&path, &DbKey::generate().unwrap()).unwrap();
        db.put("secret", "visible?").unwrap();
        drop(db);
        let bytes = std::fs::read(&path).unwrap();
        assert!(!bytes.starts_with(b"SQLite format 3\0"));
        assert!(!bytes.windows(8).any(|w| w == b"visible?"));
    }

    #[test]
    fn newer_schema_is_refused() {
        let (_dir, path) = temp_db();
        let key = DbKey::generate().unwrap();
        let db = Database::open(&path, &key).unwrap();
        db.connection()
            .pragma_update(None, "user_version", 99)
            .unwrap();
        drop(db);
        let err = Database::open(&path, &key).err().unwrap();
        assert!(
            matches!(err, StoreError::SchemaTooNew { found: 99, .. }),
            "{err:?}"
        );
    }

    #[test]
    fn key_roundtrip_and_debug_hides_it() {
        let key = DbKey::generate().unwrap();
        assert_eq!(DbKey::from_bytes(key.as_bytes()).unwrap(), key);
        assert!(DbKey::from_bytes(&[0u8; 16]).is_err());
        assert_eq!(format!("{key:?}"), "DbKey(..)");
        assert_eq!(key.pragma_value().len(), 67);
    }
}
