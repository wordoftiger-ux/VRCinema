//! The addresses (an IPv4 address or an IPv6 /64, as the HTTP layer's limit key) that logged in
//! to the remote panel with the right password: they stay exempt from the all-addresses failure
//! ceiling for [`KEEP_MS`], so a flood of wrong passwords from elsewhere cannot lock out the owner.

use rusqlite::{Connection, params};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS known_logins (
  key TEXT PRIMARY KEY,
  at_ms INTEGER NOT NULL
);
";

/// 30 days.
pub const KEEP_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// Most addresses kept.
const MAX_ROWS: i64 = 500;

/// Notes a right-password login of `key` at `now_ms`.
pub fn remember(conn: &Connection, key: &str, now_ms: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO known_logins (key, at_ms) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET at_ms = excluded.at_ms",
        params![key, now_ms],
    )?;
    conn.execute(
        "DELETE FROM known_logins WHERE at_ms < ?1
            OR key NOT IN (SELECT key FROM known_logins ORDER BY at_ms DESC LIMIT ?2)",
        params![now_ms - KEEP_MS, MAX_ROWS],
    )?;
    Ok(())
}

/// Whether `key` logged in within the last [`KEEP_MS`].
pub fn is_known(conn: &Connection, key: &str, now_ms: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) FROM known_logins WHERE key = ?1 AND at_ms >= ?2",
        params![key, now_ms - KEEP_MS],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
}
