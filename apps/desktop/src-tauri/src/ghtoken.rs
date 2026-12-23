//! The GitHub token of `git.github.*` in the OS keychain: tp-services' [`SecretStore`].
//!
//! The keychain holds the token under the service of the pairing tokens and the user
//! `github:token`. The file services read it lazily (on their first GitHub action, never at
//! start: a keychain prompt must not appear at login) and keep it in memory. Nothing here logs or
//! returns the value in an error text.

use tp_services::SecretStore;

use crate::synckey::SERVICE;

/// Keychain user of the GitHub token. Machine ids never contain ':' (machines.rs `check_id`), so
/// it never collides with a saved PC's token.
pub const TOKEN_USER: &str = "github:token";
/// The only name the services may ask for.
const NAME: &str = "github";

/// The OS keychain, as the services' secret store.
pub struct KeychainSecrets;

impl SecretStore for KeychainSecrets {
    fn load(&self, name: &str) -> Result<Option<String>, String> {
        load_in(&entry(name)?)
    }

    fn store(&self, name: &str, value: &str) -> Result<(), String> {
        store_in(&entry(name)?, value)
    }

    fn forget(&self, name: &str) -> Result<(), String> {
        forget_in(&entry(name)?)
    }
}

fn entry(name: &str) -> Result<keyring::Entry, String> {
    if name != NAME {
        return Err(format!("no keychain entry for {name}"));
    }
    keyring::Entry::new(SERVICE, TOKEN_USER).map_err(keychain_error)
}

fn keychain_error(e: keyring::Error) -> String {
    format!("Keychain error: {e}")
}

fn load_in(entry: &keyring::Entry) -> Result<Option<String>, String> {
    match entry.get_password() {
        Ok(token) => Ok(Some(token)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(keychain_error(e)),
    }
}

fn store_in(entry: &keyring::Entry, token: &str) -> Result<(), String> {
    entry.set_password(token).map_err(keychain_error)
}

fn forget_in(entry: &keyring::Entry) -> Result<(), String> {
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(keychain_error(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "test_token_00000000000000000000";

    /// Every test uses keyring's mock store: never the real Credential Manager / keychain.
    fn mock_store() {
        keyring::set_default_credential_builder(keyring::mock::default_credential_builder());
    }

    #[test]
    fn names_do_not_collide_with_saved_pcs() {
        assert!(crate::machines::check_id(TOKEN_USER).is_err());
        assert_ne!(TOKEN_USER, crate::synckey::KEY_USER);
    }

    #[test]
    fn only_the_github_name_is_kept() {
        mock_store();
        let store = KeychainSecrets;
        assert!(store.load("sync").is_err());
        assert!(store.store("other", TOKEN).is_err());
        assert!(store.forget("").is_err());
        let e = store.store("x", TOKEN).unwrap_err();
        assert!(!e.contains(TOKEN));
        assert!(entry(NAME).is_ok());
    }

    #[test]
    fn round_trip_on_one_entry() {
        mock_store();
        // keyring's mock keeps the password in the Entry value itself: one Entry for every step.
        let one = entry(NAME).unwrap();
        assert_eq!(load_in(&one).unwrap(), None);
        store_in(&one, TOKEN).unwrap();
        assert_eq!(load_in(&one).unwrap().as_deref(), Some(TOKEN));
        forget_in(&one).unwrap();
        assert_eq!(load_in(&one).unwrap(), None);
        // Forgetting twice is fine.
        forget_in(&one).unwrap();
    }
}
