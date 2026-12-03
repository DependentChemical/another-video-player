//! The key-value table that remembers how Flatline was left behind.
//!
//! # Layer 1 of the isolation ladder
//!
//! This module owns the *behaviour* Flatline keeps between runs: the order
//! the playlist list is shown in, the geometry of the window. It is not the
//! user's preference file; that one lives in the `settings` crate and is
//! edited by hand.
//!
//! The table is a plain key-value store, so a new remembered behaviour is a
//! new key and nothing else. The keys live with the capability that owns
//! them, which keeps this crate from knowing what the window is.

use database::Database;
use rusqlite::{OptionalExtension, params};

use crate::Error;

/// The table the remembered behaviour lives in.
const APP_SETTINGS_TABLE: &str = "app_settings";

/// The key the order of the playlist list is stored under.
pub const PLAYLIST_SORT_KEY: &str = "playlist.sort";

/// A key-value store for the behaviour Flatline keeps between runs.
#[derive(Debug, Clone)]
pub struct AppSettings {
    db: Database,
}

impl AppSettings {
    /// Opens the store on `db`, creating the table when it is not there yet.
    ///
    /// The handle is shared with the rest of the library, so the store and
    /// the queue talk to one `app.db` without opening the file twice.
    pub fn open(db: Database) -> Result<AppSettings, Error> {
        db.with_connection(|connection| {
            connection.execute_batch(&format!(
                "CREATE TABLE IF NOT EXISTS {APP_SETTINGS_TABLE} (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                );"
            ))
        })
        .map_err(Error::from)?;
        Ok(AppSettings { db })
    }

    /// The value stored under `key`, when there is one.
    ///
    /// A store that cannot be read has no value to give, so a broken
    /// database reads as an empty store rather than as an error.
    pub fn get(&self, key: &str) -> Option<String> {
        self.db
            .try_with_connection(|connection| {
                connection
                    .query_row(
                        &format!("SELECT value FROM {APP_SETTINGS_TABLE} WHERE key = ?1"),
                        params![key],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
            })
            .ok()
            .flatten()
    }

    /// Stores `value` under `key`, replacing what was there before.
    pub fn set(&self, key: &str, value: &str) -> Result<(), Error> {
        self.db
            .with_connection(|connection| {
                connection.execute(
                    &format!(
                        "INSERT INTO {APP_SETTINGS_TABLE} (key, value) VALUES (?1, ?2)
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value"
                    ),
                    params![key, value],
                )?;
                Ok(())
            })
            .map_err(Error::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> AppSettings {
        let db = database::Database::in_memory().expect("an in-memory database opens");
        AppSettings::open(db).expect("the store opens")
    }

    #[test]
    fn an_unknown_key_has_no_value() {
        let store = store();
        assert_eq!(store.get("nothing.here"), None);
    }

    #[test]
    fn a_value_is_kept_and_replaced() {
        let store = store();
        store.set("a.key", "first").expect("the value is stored");
        assert_eq!(store.get("a.key").as_deref(), Some("first"));

        store.set("a.key", "second").expect("the value is replaced");
        assert_eq!(store.get("a.key").as_deref(), Some("second"));
    }

    #[test]
    fn the_store_survives_a_reopen() {
        let db = database::Database::in_memory().expect("an in-memory database opens");
        {
            let store = AppSettings::open(db.clone()).expect("the store opens");
            store.set(PLAYLIST_SORT_KEY, "name_desc").expect("the value is stored");
        }

        let reopened = AppSettings::open(db).expect("the store opens again");
        assert_eq!(reopened.get(PLAYLIST_SORT_KEY).as_deref(), Some("name_desc"));
    }
}
