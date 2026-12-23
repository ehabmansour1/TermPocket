//! The sync key K of Upload/Get in the OS keychain (Windows Credential Manager, macOS keychain).
//!
//! The keychain holds K's stored form `v1.<kid>.<base64url(K)>` (tp-services `synckey`) under the
//! service of the pairing tokens and the user `sync:key`. The host reads it lazily (the file
//! services call [`load`] on their first sync action, never at start: a keychain prompt must not
//! appear at login) and hands it to tp-services, which keeps K in memory only. Nothing here logs
//! or returns the value in an error text.

use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::Serialize;

/// Keychain service: the same as the pairing tokens' (commands.rs uses this constant).
pub const SERVICE: &str = "TermPocket Desktop";
/// Keychain user of the sync key. Machine ids never contain ':' (machines.rs `check_id`), so it
/// never collides with a saved PC's token.
pub const KEY_USER: &str = "sync:key";

const DAMAGED: &str = "The sync key saved on this computer is damaged: enter the sync code from \
                       your other PC, or turn Upload/Get off and on again";

/// Serialises the key commands (create, set, rotate, forget): two windows must not race a
/// read-modify-write of the keychain entry.
static GATE: Mutex<()> = Mutex::new(());

/// What `sync_key_status` reports. `detail` is for windows of this computer only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyStatus {
    /// `set`, `none`, `locked` (the keychain refused or is unavailable) or `error` (damaged).
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl KeyStatus {
    fn new(state: &'static str, kid: Option<String>, detail: Option<String>) -> KeyStatus {
        KeyStatus { state, kid, detail }
    }
}

/// Holds the key commands' gate.
pub fn gate() -> MutexGuard<'static, ()> {
    GATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The stored form, or None when this computer has no sync key. Other keychain errors (locked,
/// access denied) are errors.
pub fn load() -> Result<Option<String>, String> {
    load_in(&entry()?)
}

/// Saves a stored form, after checking it (nothing reaches the keychain when it is not valid).
pub fn store(stored: &str) -> Result<(), String> {
    kid_of(stored)?;
    store_in(&entry()?, stored)
}

/// Removes the sync key; a missing one is fine.
pub fn forget() -> Result<(), String> {
    forget_in(&entry()?)
}

/// The key's state for the Welcome page (reads the keychain; never creates a key).
pub fn status() -> KeyStatus {
    match entry() {
        Ok(entry) => status_in(&entry),
        Err(e) => KeyStatus::new("locked", None, Some(e)),
    }
}

fn entry() -> Result<keyring::Entry, String> {
    keyring::Entry::new(SERVICE, KEY_USER).map_err(keychain_error)
}

fn keychain_error(e: keyring::Error) -> String {
    format!("Keychain error: {e}")
}

/// The kid of a stored form (16 hex), when tp-services recomputes it; else "damaged". The error
/// text never repeats the value.
pub fn kid_of(stored: &str) -> Result<String, String> {
    tp_services::kid_from_stored(stored).map_err(|_| DAMAGED.to_string())
}

fn load_in(entry: &keyring::Entry) -> Result<Option<String>, String> {
    match entry.get_password() {
        Ok(stored) => Ok(Some(stored)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(keychain_error(e)),
    }
}

fn store_in(entry: &keyring::Entry, stored: &str) -> Result<(), String> {
    entry.set_password(stored).map_err(keychain_error)
}

fn forget_in(entry: &keyring::Entry) -> Result<(), String> {
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(keychain_error(e)),
    }
}

/// The keychain refused access (locked, denied) or is not available right now: "Try again".
fn is_locked(e: &keyring::Error) -> bool {
    matches!(
        e,
        keyring::Error::NoStorageAccess(_) | keyring::Error::PlatformFailure(_)
    )
}

fn status_in(entry: &keyring::Entry) -> KeyStatus {
    match entry.get_password() {
        Ok(stored) => match kid_of(&stored) {
            Ok(kid) => KeyStatus::new("set", Some(kid), None),
            Err(text) => KeyStatus::new("error", None, Some(text)),
        },
        Err(keyring::Error::NoEntry) => KeyStatus::new("none", None, None),
        Err(e) if is_locked(&e) => KeyStatus::new("locked", None, Some(keychain_error(e))),
        // Not UTF-8, or a value the keychain cannot hand back: damaged, never shown.
        Err(_) => KeyStatus::new("error", None, Some(DAMAGED.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The §3.9 vector: K = 00 01 … 0f.
    const STORED: &str = "v1.bdf301efdecf499b.AAECAwQFBgcICQoLDA0ODw";
    const KID: &str = "bdf301efdecf499b";

    /// Every test uses keyring's mock store: never the real Credential Manager / keychain.
    fn mock_store() {
        keyring::set_default_credential_builder(keyring::mock::default_credential_builder());
    }

    #[test]
    fn names_do_not_collide_with_saved_pcs() {
        assert!(crate::machines::check_id(KEY_USER).is_err());
    }

    #[test]
    fn store_refuses_bad_values_first() {
        mock_store();
        let damaged_kid = "v1.0000000000000000.AAECAwQFBgcICQoLDA0ODw";
        for bad in ["", "v1", "v1..", "hello", damaged_kid] {
            let Err(text) = store(bad) else {
                panic!("a bad stored form was accepted");
            };
            assert_eq!(text, DAMAGED);
        }
        assert_eq!(kid_of(STORED).as_deref(), Ok(KID));
    }

    #[test]
    fn round_trip_on_one_entry() {
        mock_store();
        // keyring's mock keeps the password in the Entry value itself: one Entry for every step.
        let entry = keyring::Entry::new(SERVICE, KEY_USER).unwrap();
        assert_eq!(load_in(&entry).unwrap(), None);
        assert_eq!(status_in(&entry), KeyStatus::new("none", None, None));
        store_in(&entry, STORED).unwrap();
        assert_eq!(load_in(&entry).unwrap().as_deref(), Some(STORED));
        let status = status_in(&entry);
        assert_eq!(status, KeyStatus::new("set", Some(KID.into()), None));
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json, serde_json::json!({ "state": "set", "kid": KID }));
        forget_in(&entry).unwrap();
        assert_eq!(load_in(&entry).unwrap(), None);
        // Forgetting twice is fine.
        forget_in(&entry).unwrap();
    }

    #[test]
    fn damaged_and_locked_states() {
        mock_store();
        let entry = keyring::Entry::new(SERVICE, KEY_USER).unwrap();
        let damaged = "v1.0000000000000000.AAECAwQFBgcICQoLDA0ODw";
        store_in(&entry, damaged).unwrap();
        let status = status_in(&entry);
        assert_eq!(status.state, "error");
        assert_eq!(status.kid, None);
        let detail = status.detail.unwrap_or_default();
        assert!(!detail.contains("AAECAwQFBgcICQoLDA0ODw"));

        let mock: &keyring::mock::MockCredential = entry.get_credential().downcast_ref().unwrap();
        let denied = std::io::Error::other("denied");
        mock.set_error(keyring::Error::NoStorageAccess(Box::new(denied)));
        let status = status_in(&entry);
        assert_eq!(status.state, "locked");
        assert!(status
            .detail
            .unwrap_or_default()
            .starts_with("Keychain error: "));

        let busy = std::io::Error::other("busy");
        mock.set_error(keyring::Error::PlatformFailure(Box::new(busy)));
        assert!(load_in(&entry).is_err());
        // The error was used up: the damaged value is still there.
        assert_eq!(load_in(&entry).unwrap().as_deref(), Some(damaged));
    }
}
