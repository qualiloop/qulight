//! The Qulight Observability catalog: a small SQLite file with projects and API keys.
//!
//! API keys are random 256-bit tokens shown once when created. Only a BLAKE3 hash (keyed by a fixed context string) is
//! stored, so a copy of the catalog does not leak usable keys. Because the tokens are
//! random and long, a fast hash is enough; a password hash would add cost on every request
//! and no safety. Each stored hash records which algorithm made it (`hash_alg`), so the
//! hash can be replaced later: new keys get the new algorithm, a lookup hashes the
//! presented key once per algorithm still in use, and keys of an older algorithm keep working
//! until revoked. Keys made by builds from before the rename to Qulight (prefix `pl_`, hashed
//! with the old context string) no longer match: `hash_alg` 1 now means the context
//! string below, and the prefix is `ql_`.

use std::fmt;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};

/// Prefix of every API key, so keys are easy to spot in configs and secret scanners.
pub const KEY_PREFIX: &str = "ql_";
/// Random bytes in a key (hex encoded after the prefix): 256 bits.
const KEY_RANDOM_BYTES: usize = 32;
/// Characters of a key kept in clear for listing (prefix plus 8 hex characters).
const KEY_DISPLAY_LEN: usize = 11;
/// Context string for the key hash.
const KEY_HASH_CONTEXT: &str = "qulight observability 2026-12 api key v1";
/// `api_keys.hash_alg` of [`hash_key`]: BLAKE3 in key derivation mode with
/// [`KEY_HASH_CONTEXT`], 32 bytes. Keys hashed with the context string of pre-rename builds
/// do not match it.
const KEY_HASH_BLAKE3_V1: i64 = 1;
/// Longest key accepted for lookup; anything longer cannot be a key.
const MAX_KEY_LEN: usize = 128;

const SCHEMA_VERSION: i64 = 3;
const SCHEMA_V1: &str = "
CREATE TABLE projects (
    id          INTEGER PRIMARY KEY,
    name        TEXT NOT NULL UNIQUE,
    created_at  INTEGER NOT NULL
);
CREATE TABLE api_keys (
    id          INTEGER PRIMARY KEY,
    project_id  INTEGER NOT NULL REFERENCES projects(id),
    key_hash    BLOB NOT NULL UNIQUE,
    key_prefix  TEXT NOT NULL,
    label       TEXT NOT NULL DEFAULT '',
    created_at  INTEGER NOT NULL,
    revoked_at  INTEGER
);
CREATE INDEX api_keys_project ON api_keys(project_id);
";
/// Version 2: what a key may do. Keys made before it keep their old power (send data).
const SCHEMA_V2: &str = "
ALTER TABLE api_keys ADD COLUMN scope TEXT NOT NULL DEFAULT 'ingest';
";
/// Version 3: which algorithm made `key_hash`. Existing rows were all made by
/// [`KEY_HASH_BLAKE3_V1`], which is the default.
const SCHEMA_V3: &str = "
ALTER TABLE api_keys ADD COLUMN hash_alg INTEGER NOT NULL DEFAULT 1;
";

/// What a key may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Send data only (the default, for keys in application configs).
    Ingest,
    /// Read data only (query and export API).
    Read,
    /// Send and read.
    Full,
    /// Send, read and delete data. A build from before this scope reads it as
    /// [`Scope::Ingest`], so an older server never lets such a key read or delete.
    Admin,
}

impl Scope {
    /// The name used on the command line and in the catalog.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ingest => "ingest",
            Self::Read => "read",
            Self::Full => "full",
            Self::Admin => "admin",
        }
    }

    /// Parses [`Scope::as_str`] names.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "ingest" => Some(Self::Ingest),
            "read" => Some(Self::Read),
            "full" => Some(Self::Full),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }

    /// Whether the key may send data.
    #[must_use]
    pub fn can_ingest(self) -> bool {
        matches!(self, Self::Ingest | Self::Full | Self::Admin)
    }

    /// Whether the key may read data.
    #[must_use]
    pub fn can_read(self) -> bool {
        matches!(self, Self::Read | Self::Full | Self::Admin)
    }

    /// Whether the key may delete data.
    #[must_use]
    pub fn can_delete(self) -> bool {
        self == Self::Admin
    }
}

/// The part of a key kept in clear for listing (`ql_` and 8 hex characters), to name the
/// key in logs. Never more of the secret.
#[must_use]
pub fn key_display(secret: &str) -> &str {
    secret.get(..KEY_DISPLAY_LEN).unwrap_or("")
}

/// A project: the unit that owns data and keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    /// Catalog id, stored with every record.
    pub id: i64,
    /// Unique name.
    pub name: String,
}

/// A newly created key. `secret` is the only copy of the key in clear.
#[derive(Debug, Clone)]
pub struct NewKey {
    /// Key id, used to revoke it.
    pub id: i64,
    /// Project the key writes to.
    pub project: Project,
    /// The key itself.
    pub secret: String,
}

/// A key as listed: never the secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInfo {
    /// Key id.
    pub id: i64,
    /// Project name.
    pub project: String,
    /// The first characters of the key.
    pub prefix: String,
    /// Free text label.
    pub label: String,
    /// What the key may do.
    pub scope: Scope,
    /// Creation time, Unix seconds.
    pub created_at: i64,
    /// Revocation time, Unix seconds, if revoked.
    pub revoked_at: Option<i64>,
}

/// Catalog errors.
#[derive(Debug)]
pub enum CatalogError {
    /// SQLite failed.
    Sqlite(rusqlite::Error),
    /// The operating system random source failed.
    Random(String),
    /// A project name that is not allowed.
    InvalidName(String),
    /// The catalog was written by a newer version.
    NewerSchema(i64),
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(e) => write!(f, "catalog: {e}"),
            Self::Random(e) => write!(f, "catalog: no random bytes from the system: {e}"),
            Self::InvalidName(name) => write!(
                f,
                "project name '{name}' is not allowed: use 1 to 64 lowercase letters, digits, '-' or '_', starting with a letter or digit"
            ),
            Self::NewerSchema(v) => write!(
                f,
                "catalog schema version {v} is newer than this binary understands ({SCHEMA_VERSION})"
            ),
        }
    }
}

impl std::error::Error for CatalogError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(e) => Some(e),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for CatalogError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}

/// Checks a project name: 1 to 64 of `[a-z0-9_-]`, starting with a letter or digit.
#[must_use]
pub fn valid_project_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn hash_key(secret: &str) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_derive_key(KEY_HASH_CONTEXT);
    hasher.update(secret.as_bytes());
    *hasher.finalize().as_bytes()
}

fn new_secret() -> Result<String, CatalogError> {
    let mut random = [0u8; KEY_RANDOM_BYTES];
    getrandom::fill(&mut random).map_err(|e| CatalogError::Random(e.to_string()))?;
    let mut secret = String::with_capacity(KEY_PREFIX.len() + KEY_RANDOM_BYTES * 2);
    secret.push_str(KEY_PREFIX);
    for b in random {
        secret.push(char::from(b"0123456789abcdef"[usize::from(b >> 4)]));
        secret.push(char::from(b"0123456789abcdef"[usize::from(b & 0x0f)]));
    }
    Ok(secret)
}

/// The catalog. One connection behind a mutex: catalog calls are short and rare.
#[derive(Debug)]
pub struct Catalog {
    conn: Mutex<Connection>,
}

impl Catalog {
    /// Opens or creates the catalog file and brings its schema up to date.
    ///
    /// # Errors
    ///
    /// [`CatalogError::Sqlite`] when SQLite fails. Also [`CatalogError::NewerSchema`] for a catalog from a newer version.
    pub fn open(path: &Path) -> Result<Self, CatalogError> {
        // On Unix, create a new catalog owner-only (0600). SQLite gives its -wal and -shm
        // files the mode of the database file, so they follow. An existing file is kept as
        // it is; a failure here surfaces from the open below.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path);
        }
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    /// An in-memory catalog, for tests.
    ///
    /// # Errors
    ///
    /// [`CatalogError::Sqlite`] when SQLite fails.
    pub fn open_in_memory() -> Result<Self, CatalogError> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self, CatalogError> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // WAL so the CLI can add keys while the server reads; FULL because key changes are
        // rare and must survive a power cut; a 2 MiB page cache is plenty for this table.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "cache_size", -2048)?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(CatalogError::NewerSchema(version));
        }
        let steps = [SCHEMA_V1, SCHEMA_V2, SCHEMA_V3];
        let first = usize::try_from(version).unwrap_or(0);
        if first < steps.len() {
            conn.execute_batch(&format!(
                "BEGIN IMMEDIATE; {} PRAGMA user_version = {SCHEMA_VERSION}; COMMIT;",
                steps[first..].concat()
            ))?;
        }
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns the project with this name, creating it when missing.
    ///
    /// # Errors
    ///
    /// [`CatalogError::Sqlite`] when SQLite fails. Also [`CatalogError::InvalidName`] for a bad name.
    pub fn ensure_project(&self, name: &str) -> Result<Project, CatalogError> {
        if !valid_project_name(name) {
            return Err(CatalogError::InvalidName(name.to_owned()));
        }
        let conn = self.conn();
        conn.execute(
            "INSERT INTO projects (name, created_at) VALUES (?1, ?2) ON CONFLICT(name) DO NOTHING",
            params![name, now_secs()],
        )?;
        let id = conn.query_row("SELECT id FROM projects WHERE name = ?1", [name], |r| {
            r.get(0)
        })?;
        Ok(Project {
            id,
            name: name.to_owned(),
        })
    }

    /// Looks up a project by name.
    ///
    /// # Errors
    ///
    /// [`CatalogError::Sqlite`] when SQLite fails.
    pub fn project(&self, name: &str) -> Result<Option<Project>, CatalogError> {
        let conn = self.conn();
        let id: Option<i64> = conn
            .query_row("SELECT id FROM projects WHERE name = ?1", [name], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(id.map(|id| Project {
            id,
            name: name.to_owned(),
        }))
    }

    /// All projects, by name.
    ///
    /// # Errors
    ///
    /// [`CatalogError::Sqlite`] when SQLite fails.
    pub fn projects(&self) -> Result<Vec<Project>, CatalogError> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT id, name FROM projects ORDER BY name")?;
        let rows = stmt.query_map([], |r| {
            Ok(Project {
                id: r.get(0)?,
                name: r.get(1)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Creates a key for the project (creating the project when missing).
    ///
    /// # Errors
    ///
    /// [`CatalogError::Sqlite`] when SQLite fails. Also [`CatalogError::InvalidName`] for a bad project name and
    /// [`CatalogError::Random`] when the system has no random bytes.
    pub fn create_key(&self, project: &str, label: &str) -> Result<NewKey, CatalogError> {
        self.create_scoped_key(project, label, Scope::Ingest)
    }

    /// Creates a key with the given scope for the project (creating the project when
    /// missing).
    ///
    /// # Errors
    ///
    /// As for [`Catalog::create_key`].
    pub fn create_scoped_key(
        &self,
        project: &str,
        label: &str,
        scope: Scope,
    ) -> Result<NewKey, CatalogError> {
        let project = self.ensure_project(project)?;
        let secret = new_secret()?;
        let conn = self.conn();
        conn.execute(
            "INSERT INTO api_keys (project_id, key_hash, key_prefix, label, created_at, scope, hash_alg)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                project.id,
                hash_key(&secret).as_slice(),
                &secret[..KEY_DISPLAY_LEN],
                label,
                now_secs(),
                scope.as_str(),
                KEY_HASH_BLAKE3_V1
            ],
        )?;
        Ok(NewKey {
            id: conn.last_insert_rowid(),
            project,
            secret,
        })
    }

    /// Lists every key, newest first.
    ///
    /// # Errors
    ///
    /// [`CatalogError::Sqlite`] when SQLite fails.
    pub fn keys(&self) -> Result<Vec<KeyInfo>, CatalogError> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT k.id, p.name, k.key_prefix, k.label, k.created_at, k.revoked_at, k.scope
             FROM api_keys k JOIN projects p ON p.id = k.project_id
             ORDER BY k.id DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(KeyInfo {
                id: r.get(0)?,
                project: r.get(1)?,
                prefix: r.get(2)?,
                label: r.get(3)?,
                created_at: r.get(4)?,
                revoked_at: r.get(5)?,
                scope: Scope::parse(&r.get::<_, String>(6)?).unwrap_or(Scope::Ingest),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Revokes a key. Returns false when no active key has this id.
    ///
    /// # Errors
    ///
    /// [`CatalogError::Sqlite`] when SQLite fails.
    pub fn revoke_key(&self, id: i64) -> Result<bool, CatalogError> {
        let changed = self.conn().execute(
            "UPDATE api_keys SET revoked_at = ?2 WHERE id = ?1 AND revoked_at IS NULL",
            params![id, now_secs()],
        )?;
        Ok(changed > 0)
    }

    /// Number of active (not revoked) keys.
    ///
    /// # Errors
    ///
    /// [`CatalogError::Sqlite`] when SQLite fails.
    pub fn active_key_count(&self) -> Result<u64, CatalogError> {
        let n: i64 = self.conn().query_row(
            "SELECT count(*) FROM api_keys WHERE revoked_at IS NULL",
            [],
            |r| r.get(0),
        )?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    /// Returns the project an active key that may send data belongs to, or `None` for an
    /// unknown or revoked key, or a read-only key.
    ///
    /// # Errors
    ///
    /// [`CatalogError::Sqlite`] when SQLite fails.
    pub fn authenticate(&self, secret: &str) -> Result<Option<Project>, CatalogError> {
        Ok(self
            .authenticate_key(secret)?
            .filter(|(_, scope)| scope.can_ingest())
            .map(|(p, _)| p))
    }

    /// Returns the project and scope of an active key, or `None` for an unknown or
    /// revoked key.
    ///
    /// # Errors
    ///
    /// [`CatalogError::Sqlite`] when SQLite fails.
    pub fn authenticate_key(&self, secret: &str) -> Result<Option<(Project, Scope)>, CatalogError> {
        if secret.len() > MAX_KEY_LEN || !secret.starts_with(KEY_PREFIX) {
            return Ok(None);
        }
        // One algorithm so far. When another is added, hash the key with each algorithm
        // still present in the table and look up each (hash, algorithm) pair.
        let hash = hash_key(secret);
        let conn = self.conn();
        let found = conn
            .prepare_cached(
                "SELECT p.id, p.name, k.scope FROM api_keys k JOIN projects p ON p.id = k.project_id
                 WHERE k.key_hash = ?1 AND k.hash_alg = ?2 AND k.revoked_at IS NULL",
            )?
            .query_row(params![hash.as_slice(), KEY_HASH_BLAKE3_V1], |r| {
                Ok((
                    Project {
                        id: r.get(0)?,
                        name: r.get(1)?,
                    },
                    Scope::parse(&r.get::<_, String>(2)?).unwrap_or(Scope::Ingest),
                ))
            })
            .optional()?;
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code fails loudly")]
    use super::*;

    #[test]
    fn project_names() {
        for ok in ["default", "a", "my-app_2", "0x"] {
            assert!(valid_project_name(ok), "{ok}");
        }
        for bad in [
            "",
            "-x",
            "_x",
            "Upper",
            "white space",
            "dot.ted",
            &"a".repeat(65),
        ] {
            assert!(!valid_project_name(bad), "{bad}");
        }
    }

    #[test]
    fn keys_authenticate_until_revoked() {
        let cat = Catalog::open_in_memory().unwrap();
        let key = cat.create_key("app", "laptop").unwrap();
        assert!(key.secret.starts_with(KEY_PREFIX));
        assert_eq!(
            key.secret.len(),
            KEY_PREFIX.len() + 64,
            "256 random bits, hex"
        );
        let project = cat.authenticate(&key.secret).unwrap().unwrap();
        assert_eq!(project.name, "app");
        assert_eq!(project, key.project);

        assert_eq!(cat.authenticate("ql_nope").unwrap(), None);
        assert_eq!(cat.authenticate("").unwrap(), None);
        assert_eq!(cat.authenticate(&"ql_x".repeat(100)).unwrap(), None);

        assert_eq!(cat.active_key_count().unwrap(), 1);
        assert!(cat.revoke_key(key.id).unwrap());
        assert!(!cat.revoke_key(key.id).unwrap());
        assert_eq!(cat.authenticate(&key.secret).unwrap(), None);
        assert_eq!(cat.active_key_count().unwrap(), 0);
    }

    #[test]
    fn secrets_are_not_stored() {
        let cat = Catalog::open_in_memory().unwrap();
        let key = cat.create_key("app", "").unwrap();
        let listed = cat.keys().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].prefix, &key.secret[..KEY_DISPLAY_LEN]);
        let stored: Vec<u8> = cat
            .conn()
            .query_row("SELECT key_hash FROM api_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored.len(), 32);
        assert!(!String::from_utf8_lossy(&stored).contains(&key.secret[KEY_DISPLAY_LEN..]));
    }

    #[test]
    fn keys_are_unique_and_per_project() {
        let cat = Catalog::open_in_memory().unwrap();
        let a = cat.create_key("a", "").unwrap();
        let b = cat.create_key("b", "").unwrap();
        assert_ne!(a.secret, b.secret);
        assert_eq!(cat.authenticate(&b.secret).unwrap().unwrap().name, "b");
        assert_eq!(cat.projects().unwrap().len(), 2);
        assert_eq!(cat.ensure_project("a").unwrap().id, a.project.id);
        assert!(matches!(
            cat.create_key("Bad Name", ""),
            Err(CatalogError::InvalidName(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_new_catalog_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("catalog.db");
        Catalog::open(&path).unwrap().create_key("app", "").unwrap();
        for name in ["catalog.db", "catalog.db-wal", "catalog.db-shm"] {
            let p = tmp.path().join(name);
            if p.exists() {
                let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "{name}");
            }
        }
    }

    #[test]
    fn scopes_limit_what_a_key_does() {
        let cat = Catalog::open_in_memory().unwrap();
        let ingest = cat.create_key("app", "").unwrap();
        let read = cat.create_scoped_key("app", "", Scope::Read).unwrap();
        let full = cat.create_scoped_key("app", "", Scope::Full).unwrap();
        // Read-only keys cannot send data.
        assert!(cat.authenticate(&ingest.secret).unwrap().is_some());
        assert!(cat.authenticate(&read.secret).unwrap().is_none());
        assert!(cat.authenticate(&full.secret).unwrap().is_some());
        let scope = |k: &NewKey| cat.authenticate_key(&k.secret).unwrap().unwrap().1;
        assert_eq!(scope(&ingest), Scope::Ingest);
        assert_eq!(scope(&read), Scope::Read);
        assert_eq!(scope(&full), Scope::Full);
        assert!(!Scope::Ingest.can_read() && Scope::Read.can_read() && Scope::Full.can_read());
        let listed: Vec<Scope> = cat.keys().unwrap().into_iter().map(|k| k.scope).collect();
        assert_eq!(listed, [Scope::Full, Scope::Read, Scope::Ingest]);
        // Only admin keys delete; they also send and read.
        let admin = cat.create_scoped_key("app", "", Scope::Admin).unwrap();
        assert_eq!(scope(&admin), Scope::Admin);
        assert!(cat.authenticate(&admin.secret).unwrap().is_some());
        assert!(Scope::Admin.can_read() && Scope::Admin.can_delete());
        assert!(
            ![Scope::Ingest, Scope::Read, Scope::Full]
                .iter()
                .any(|s| s.can_delete())
        );
        assert_eq!(Scope::parse("admin"), Some(Scope::Admin));
        assert_eq!(key_display(&admin.secret), &admin.secret[..KEY_DISPLAY_LEN]);
        assert_eq!(key_display("ql_"), "");
    }

    #[test]
    fn version_1_catalogs_are_upgraded() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("catalog.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!("{SCHEMA_V1} PRAGMA user_version = 1;"))
                .unwrap();
            conn.execute(
                "INSERT INTO projects (name, created_at) VALUES ('app', 0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO api_keys (project_id, key_hash, key_prefix, created_at) VALUES (1, ?1, 'ql_old', 0)",
                [hash_key("ql_old_secret").as_slice()],
            )
            .unwrap();
        }
        let cat = Catalog::open(&path).unwrap();
        let (p, scope) = cat.authenticate_key("ql_old_secret").unwrap().unwrap();
        assert_eq!((p.name.as_str(), scope), ("app", Scope::Ingest));
    }

    /// A catalog as the schema 2 statements wrote it (192-bit keys, no `hash_alg`), with keys
    /// hashed by the current context string. It upgrades and its keys keep working.
    #[test]
    fn version_2_catalogs_with_192_bit_keys_are_upgraded() {
        const V2_KEY: &str = "ql_000102030405060708090a0b0c0d0e0f1011121314151617";
        // BLAKE3 derive_key(KEY_HASH_CONTEXT, V2_KEY): pins the stored hash format.
        const V2_HASH: &str = "9576ac3f17373d4513b9bd7467a6048d0c7ae8bb8d26d78c326673694c1b3324";
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("catalog.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!("{SCHEMA_V1} {SCHEMA_V2} PRAGMA user_version = 2;"))
                .unwrap();
            conn.execute(
                "INSERT INTO projects (name, created_at) VALUES ('app', 0)",
                [],
            )
            .unwrap();
            let hash: Vec<u8> = (0..32)
                .map(|i| u8::from_str_radix(&V2_HASH[2 * i..2 * i + 2], 16).unwrap())
                .collect();
            conn.execute(
                "INSERT INTO api_keys (project_id, key_hash, key_prefix, created_at, scope)
                 VALUES (1, ?1, 'ql_00010203', 0, 'read')",
                [hash],
            )
            .unwrap();
        }
        let cat = Catalog::open(&path).unwrap();
        let (p, scope) = cat.authenticate_key(V2_KEY).unwrap().unwrap();
        assert_eq!((p.name.as_str(), scope), ("app", Scope::Read));
        let alg: i64 = cat
            .conn()
            .query_row("SELECT hash_alg FROM api_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(alg, KEY_HASH_BLAKE3_V1);
        let version: i64 = cat
            .conn()
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        // A new key next to the old one is 256-bit and recorded with its algorithm.
        let new = cat.create_key("app", "").unwrap();
        assert_eq!(new.secret.len(), KEY_PREFIX.len() + 64);
        assert!(cat.authenticate(&new.secret).unwrap().is_some());
        // A row claiming an unknown algorithm is not matched by a BLAKE3 lookup.
        cat.conn()
            .execute(
                "UPDATE api_keys SET hash_alg = 99 WHERE key_prefix = 'ql_00010203'",
                [],
            )
            .unwrap();
        assert!(cat.authenticate_key(V2_KEY).unwrap().is_none());
    }

    #[test]
    fn reopening_keeps_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("catalog.db");
        let secret = Catalog::open(&path)
            .unwrap()
            .create_key("app", "")
            .unwrap()
            .secret;
        let cat = Catalog::open(&path).unwrap();
        assert_eq!(cat.authenticate(&secret).unwrap().unwrap().name, "app");
    }
}
