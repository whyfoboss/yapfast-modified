//! The Discord tokens live in the OS credential store, next to Yapfast's Matrix
//! session, and never in `discord-accounts.json`. Only non-secret account
//! summaries (id, display name, username, avatar URL, active id) are kept on
//! disk. So does the key [`crate::cache`] encrypts its files with.

use std::{
    collections::HashMap,
    io::Write,
    path::PathBuf,
    sync::{Mutex, OnceLock},
};

use anyhow::{Result, anyhow, bail};
use keyring::Entry;
use serde::{Deserialize, Serialize};

const SERVICE: &str = "io.github.yapfast.Yapfast";
/// Legacy single-account Discord token entry in the OS credential store.
const ACCOUNT: &str = "discord-token";
/// Where the first probe kept the token; moved to `ACCOUNT` when read.
const EARLIER_ACCOUNT: &str = "discord-probe-token";
/// Prefix for per-account Discord token entries (`discord-token:<user_id>`).
const ACCOUNT_PREFIX: &str = "discord-token:";
/// The key of the files [`crate::cache`] keeps, in hex.
const CACHE_KEY: &str = "discord-cache-key";

static INDEX_FILE: Mutex<Option<PathBuf>> = Mutex::new(None);
static INDEX_IO_LOCK: Mutex<()> = Mutex::new(());

/// Non-secret metadata for a saved Discord account on this device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedAccount {
    pub id: String,
    pub name: String,
    pub username: String,
    #[serde(default)]
    pub avatar: Option<String>,
}

impl SavedAccount {
    pub fn avatar_url(&self) -> String {
        let value = self.avatar.as_deref().unwrap_or_default();
        let cdn = crate::ready::cdn();
        if (value.starts_with("https://cdn.discordapp.com/")
            || value.starts_with(&format!("{cdn}/")))
            && url::Url::parse(value).is_ok()
        {
            return value.to_owned();
        }
        let hash = value.strip_prefix("a_").unwrap_or(value);
        let legacy = (!hash.is_empty() && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then_some(value);
        crate::ready::avatar(&self.id, legacy)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct AccountIndex {
    #[serde(default)]
    active: Option<String>,
    #[serde(default)]
    accounts: Vec<SavedAccount>,
}

#[derive(Default)]
struct TestStore {
    active: Option<String>,
    accounts: Vec<SavedAccount>,
    tokens: HashMap<String, String>,
    legacy_token: Option<String>,
}

fn account_entry_name(user_id: &str) -> Result<String> {
    let trimmed = user_id.trim();
    if trimmed.is_empty()
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("invalid Discord user id");
    }
    Ok(format!("{ACCOUNT_PREFIX}{trimmed}"))
}

fn named(account: &str) -> Result<Entry> {
    Entry::new(SERVICE, account).map_err(|_| anyhow!("could not access the OS credential store"))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod mock_keyring {
    use super::*;

    #[derive(Default)]
    pub(super) struct State {
        pub(super) enabled: bool,
        pub(super) fail_read: bool,
        pub(super) fail_write: bool,
        pub(super) fail_delete: bool,
        pub(super) entries: HashMap<String, String>,
    }

    pub(super) fn state() -> &'static Mutex<State> {
        static STATE: OnceLock<Mutex<State>> = OnceLock::new();
        STATE.get_or_init(Default::default)
    }
}

fn keyring_get(account: &str) -> Result<Option<String>> {
    #[cfg(test)]
    {
        let mock = lock(mock_keyring::state());
        if mock.enabled {
            if mock.fail_read {
                bail!("could not read the token from the OS credential store");
            }
            return Ok(mock.entries.get(account).cloned());
        }
    }
    match named(account)?.get_password() {
        Ok(token) => Ok(Some(token)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(_) => bail!("could not read the token from the OS credential store"),
    }
}

fn keyring_set(account: &str, secret: &str) -> Result<()> {
    #[cfg(test)]
    {
        let mut mock = lock(mock_keyring::state());
        if mock.enabled {
            if mock.fail_write {
                bail!("could not save the token in the OS credential store");
            }
            mock.entries.insert(account.to_owned(), secret.to_owned());
            return Ok(());
        }
    }
    named(account)?
        .set_password(secret)
        .map_err(|_| anyhow!("could not save the token in the OS credential store"))
}

fn keyring_delete(account: &str) -> Result<()> {
    #[cfg(test)]
    {
        let mut mock = lock(mock_keyring::state());
        if mock.enabled {
            if mock.fail_delete {
                bail!("could not remove the token from the OS credential store");
            }
            mock.entries.remove(account);
            return Ok(());
        }
    }
    match named(account)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(_) => bail!("could not remove the token from the OS credential store"),
    }
}

/// Remembers where the non-secret multi-account metadata file lives
/// (`<root>/discord-accounts.json`).
pub fn keep_in(file: PathBuf) {
    *lock(&INDEX_FILE) = Some(file);
}

fn index_path() -> Option<PathBuf> {
    lock(&INDEX_FILE).clone()
}

fn read_index_unlocked() -> AccountIndex {
    read_index_for_update().unwrap_or_default()
}

fn read_index_for_update() -> Result<AccountIndex> {
    let Some(path) = index_path() else {
        return Ok(AccountIndex::default());
    };
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(AccountIndex::default()),
        Err(error) => Err(error.into()),
    }
}

fn write_index_unlocked(index: &AccountIndex) -> Result<()> {
    let Some(path) = index_path() else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_vec_pretty(index)?;
    let partial = path.with_extension("partial");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&partial)?;
    file.write_all(&data)?;
    file.flush()?;
    drop(file);
    std::fs::rename(&partial, &path)?;
    Ok(())
}

/// With the test server, the link lasts while Yapfast runs. It starts linked
/// as Alice with [`crate::client::TEST_TOKEN`], unless `YAPFAST_DISCORD_TEST_UNLINKED`
/// is set.
fn test_store() -> &'static Mutex<TestStore> {
    static STORE: OnceLock<Mutex<TestStore>> = OnceLock::new();
    STORE.get_or_init(|| {
        let unlinked = std::env::var_os("YAPFAST_DISCORD_TEST_UNLINKED").is_some();
        if unlinked {
            Mutex::new(TestStore::default())
        } else {
            let alice = SavedAccount {
                id: "1400000000000000001".to_owned(),
                name: "Alice".to_owned(),
                username: "alice".to_owned(),
                avatar: None,
            };
            let mut tokens = HashMap::new();
            tokens.insert(alice.id.clone(), crate::client::TEST_TOKEN.to_owned());
            Mutex::new(TestStore {
                active: Some(alice.id.clone()),
                accounts: vec![alice],
                tokens,
                legacy_token: None,
            })
        }
    })
}

/// No Discord account is linked on this device, which [`load`] says rather
/// than failing.
#[derive(Debug)]
pub struct NotLinked;

impl std::fmt::Display for NotLinked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no Discord account is linked")
    }
}

impl std::error::Error for NotLinked {}

fn upsert_account(index: &mut AccountIndex, account: SavedAccount) {
    if let Some(existing) = index.accounts.iter_mut().find(|a| a.id == account.id) {
        *existing = account;
    } else {
        index.accounts.push(account);
    }
}

/// Returns `(saved_accounts, active_account_id)` without secrets.
pub fn list_accounts() -> (Vec<SavedAccount>, Option<String>) {
    if crate::client::test_server().is_some() {
        let store = lock(test_store());
        return (store.accounts.clone(), store.active.clone());
    }
    let _guard = lock(&INDEX_IO_LOCK);
    let index = read_index_unlocked();
    (index.accounts, index.active)
}

/// Returns the active account ID if one is recorded in the multi-account index.
pub fn active_account() -> Option<String> {
    list_accounts().1
}

/// Stores `token` in the OS credential store for `account`, adds/updates
/// `account` in the index, and sets it active. Fails cleanly before touching
/// the index or previous tokens if writing to the keyring fails.
pub fn store_account(
    account: SavedAccount,
    token: &str,
) -> Result<(Vec<SavedAccount>, Option<String>)> {
    store_linked_account(account, token, true)
}

/// Saves a verified link and activates it only for an initial sign-in.
pub fn store_linked_account(
    account: SavedAccount,
    token: &str,
    activate: bool,
) -> Result<(Vec<SavedAccount>, Option<String>)> {
    let token = clean(token)?;
    let entry_name = account_entry_name(&account.id)?;
    if crate::client::test_server().is_some() {
        let mut store = lock(test_store());
        let id = account.id.clone();
        store.tokens.insert(id.clone(), token);
        if let Some(existing) = store.accounts.iter_mut().find(|a| a.id == id) {
            *existing = account;
        } else {
            store.accounts.push(account);
        }
        if activate {
            store.active = Some(id);
        }
        return Ok((store.accounts.clone(), store.active.clone()));
    }
    let _guard = lock(&INDEX_IO_LOCK);
    let mut index = read_index_for_update()?;
    let previous = keyring_get(&entry_name)?;
    keyring_set(&entry_name, &token)?;
    let id = account.id.clone();
    upsert_account(&mut index, account);
    if activate {
        index.active = Some(id);
    }
    if let Err(error) = write_index_unlocked(&index) {
        let rollback = match previous {
            Some(previous) => keyring_set(&entry_name, &previous),
            None => keyring_delete(&entry_name),
        };
        if let Err(error) = rollback {
            tracing::warn!(%error, "could not roll back the Discord credential");
        }
        return Err(error);
    }
    Ok((index.accounts, index.active))
}

/// Migrates a single legacy `"discord-token"` entry into `"discord-token:<id>"`
/// once `READY` identifies the signed-in user. Never removes the legacy entry
/// unless writing the new keyring entry and index both succeed.
pub fn migrate_legacy_account(
    account: SavedAccount,
    token: &str,
) -> Result<(Vec<SavedAccount>, Option<String>)> {
    let token = clean(token)?;
    let entry_name = account_entry_name(&account.id)?;
    if crate::client::test_server().is_some() {
        return store_account(account, &token);
    }
    let _guard = lock(&INDEX_IO_LOCK);
    let mut index = read_index_unlocked();
    let already =
        index.accounts.iter().any(|a| a.id == account.id) && keyring_get(&entry_name)?.is_some();
    if !already {
        keyring_set(&entry_name, &token)?;
        let id = account.id.clone();
        upsert_account(&mut index, account);
        if index.active.is_none() {
            index.active = Some(id);
        }
        write_index_unlocked(&index)?;
        let _ = keyring_delete(ACCOUNT);
        let _ = keyring_delete(EARLIER_ACCOUNT);
    } else {
        upsert_account(&mut index, account);
        write_index_unlocked(&index)?;
    }
    Ok((index.accounts, index.active))
}

/// Updates cached display name / username / avatar metadata for an already saved
/// account if any field changed.
pub fn update_account_profile(
    account: SavedAccount,
) -> Option<(Vec<SavedAccount>, Option<String>)> {
    if crate::client::test_server().is_some() {
        let mut store = lock(test_store());
        let existing = store.accounts.iter_mut().find(|a| a.id == account.id)?;
        if *existing != account {
            *existing = account;
        }
        return Some((store.accounts.clone(), store.active.clone()));
    }
    let _guard = lock(&INDEX_IO_LOCK);
    let mut index = read_index_unlocked();
    let existing = index.accounts.iter_mut().find(|a| a.id == account.id)?;
    if *existing == account {
        return None;
    }
    *existing = account;
    let _ = write_index_unlocked(&index);
    Some((index.accounts, index.active))
}

/// Marks `user_id` as the active saved Discord account.
pub fn set_active(user_id: &str) -> Result<()> {
    let _ = account_entry_name(user_id)?;
    if crate::client::test_server().is_some() {
        let mut store = lock(test_store());
        if !store.accounts.iter().any(|a| a.id == user_id) {
            bail!("that Discord account is not saved on this device");
        }
        store.active = Some(user_id.to_owned());
        return Ok(());
    }
    let _guard = lock(&INDEX_IO_LOCK);
    let mut index = read_index_for_update()?;
    if !index.accounts.iter().any(|a| a.id == user_id) {
        bail!("that Discord account is not saved on this device");
    }
    index.active = Some(user_id.to_owned());
    write_index_unlocked(&index)?;
    Ok(())
}

/// Loads the token for `user_id` from the OS credential store without changing
/// which account is active.
pub fn load_account(user_id: &str) -> Result<String> {
    let entry_name = account_entry_name(user_id)?;
    if crate::client::test_server().is_some() {
        let store = lock(test_store());
        return store
            .tokens
            .get(user_id)
            .cloned()
            .ok_or_else(|| NotLinked.into());
    }
    if let Some(token) = keyring_get(&entry_name)? {
        return Ok(token);
    }
    let _guard = lock(&INDEX_IO_LOCK);
    let index = read_index_unlocked();
    if index.accounts.len() <= 1
        && index.active.as_deref() == Some(user_id)
        && let Some(token) = keyring_get(ACCOUNT)?
    {
        return Ok(token);
    }
    Err(NotLinked.into())
}

/// Removes `user_id` from the keyring, deletes its isolated cache directory,
/// and updates the active account pointer. Returns `(remaining_accounts, new_active)`.
pub fn remove_account(user_id: &str) -> Result<(Vec<SavedAccount>, Option<String>)> {
    remove_account_checked(user_id, None)
}

/// Refuses removal when the account which would become active no longer
/// matches the credential the caller checked.
pub fn remove_account_with_replacement(
    user_id: &str,
    replacement: Option<&str>,
) -> Result<(Vec<SavedAccount>, Option<String>)> {
    remove_account_checked(user_id, Some(replacement))
}

fn remove_account_checked(
    user_id: &str,
    replacement: Option<Option<&str>>,
) -> Result<(Vec<SavedAccount>, Option<String>)> {
    let active_after_removal = |accounts: &[SavedAccount], active: Option<&str>| {
        let next = if active == Some(user_id) {
            accounts
                .iter()
                .find(|a| a.id != user_id)
                .map(|a| a.id.clone())
        } else {
            active.map(str::to_owned)
        };
        if let Some(expected) = replacement {
            anyhow::ensure!(
                next.as_deref() == expected,
                "saved Discord accounts changed"
            );
        }
        Ok::<_, anyhow::Error>(next)
    };
    let entry_name = account_entry_name(user_id)?;
    if crate::client::test_server().is_some() {
        let mut store = lock(test_store());
        let next = active_after_removal(&store.accounts, store.active.as_deref())?;
        store.tokens.remove(user_id);
        store.accounts.retain(|a| a.id != user_id);
        store.active = next;
        if store.accounts.is_empty() {
            store.legacy_token = None;
        }
        crate::cache::forget_account(user_id);
        return Ok((store.accounts.clone(), store.active.clone()));
    }
    let _guard = lock(&INDEX_IO_LOCK);
    let mut index = read_index_for_update()?;
    index.active = active_after_removal(&index.accounts, index.active.as_deref())?;
    let previous = keyring_get(&entry_name)?;
    keyring_delete(&entry_name)?;
    index.accounts.retain(|a| a.id != user_id);
    if let Err(error) = write_index_unlocked(&index) {
        if let Some(previous) = previous
            && let Err(rollback) = keyring_set(&entry_name, &previous)
        {
            tracing::warn!(%rollback, "could not restore the Discord credential");
        }
        return Err(error);
    }
    if index.accounts.is_empty() {
        let _ = keyring_delete(ACCOUNT);
        let _ = keyring_delete(EARLIER_ACCOUNT);
    }
    crate::cache::forget_account(user_id);
    Ok((index.accounts, index.active))
}

/// Stores `token` for the currently active account (or legacy single-account
/// entry if no multi-account index entry is active yet).
pub fn store(token: &str) -> Result<()> {
    let token = clean(token)?;
    if crate::client::test_server().is_some() {
        let mut store = lock(test_store());
        if let Some(active) = store.active.clone() {
            store.tokens.insert(active, token);
        } else {
            store.legacy_token = Some(token);
        }
        return Ok(());
    }
    let active = active_account();
    if let Some(id) = active
        && let Ok(entry_name) = account_entry_name(&id)
    {
        return keyring_set(&entry_name, &token);
    }
    keyring_set(ACCOUNT, &token)
}

/// Replace the credential that this request used, even if the user has
/// switched accounts. A late response must never recreate a removed login.
pub(crate) fn store_refreshed(id: Option<&str>, previous: &str, token: &str) -> Result<()> {
    let token = clean(token)?;
    if crate::client::test_server().is_some() {
        let mut store = lock(test_store());
        let active = store.active.clone();
        if let Some(known) = id
            .or(active.as_deref())
            .and_then(|id| store.tokens.get_mut(id))
        {
            if known == previous {
                *known = token;
            }
        } else if store.active.is_none() && store.legacy_token.as_deref() == Some(previous) {
            store.legacy_token = Some(token);
        }
        return Ok(());
    }
    let _guard = lock(&INDEX_IO_LOCK);
    let index = read_index_for_update()?;
    if let Some(id) = id.or(index.active.as_deref())
        && index.accounts.iter().any(|account| account.id == id)
    {
        let entry = account_entry_name(id)?;
        match keyring_get(&entry)? {
            Some(known) if known == previous => return keyring_set(&entry, &token),
            Some(_) => return Ok(()),
            None if index.accounts.len() == 1 && index.active.as_deref() == Some(id) => {}
            None => return Ok(()),
        }
    } else if index.active.is_some() {
        return Ok(());
    }
    if keyring_get(ACCOUNT)?.as_deref() == Some(previous) {
        keyring_set(ACCOUNT, &token)?;
    }
    Ok(())
}

/// Loads the active Discord account's token, migrating an older probe entry
/// if present.
pub fn load() -> Result<String> {
    if crate::client::test_server().is_some() {
        let store = lock(test_store());
        if let Some(active) = &store.active
            && let Some(token) = store.tokens.get(active)
        {
            return Ok(token.clone());
        }
        return store.legacy_token.clone().ok_or_else(|| NotLinked.into());
    }
    if let Some(active) = active_account()
        && let Ok(entry_name) = account_entry_name(&active)
        && let Some(token) = keyring_get(&entry_name)?
    {
        return Ok(token);
    }
    if let Some(token) = keyring_get(ACCOUNT)? {
        return Ok(token);
    }
    if let Some(token) = keyring_get(EARLIER_ACCOUNT)? {
        keyring_set(ACCOUNT, &token)?;
        let _ = keyring_delete(EARLIER_ACCOUNT);
        return Ok(token);
    }
    Err(NotLinked.into())
}

/// The key [`crate::cache`] encrypts its files with, made the first time.
/// With the test server, always the same one, so what a run kept shows in
/// the next, as with Discord.
pub(crate) fn cache_key() -> Result<crate::cache::Key> {
    if crate::client::test_server().is_some() {
        return Ok([7; 32]);
    }
    if let Some(hex) = keyring_get(CACHE_KEY)?
        && let Some(key) = crate::cache::read_key(&hex)
    {
        return Ok(key);
    }
    // None yet, or one that isn't a key: what it encrypted can't be read.
    let key = crate::cache::new_key();
    keyring_set(CACHE_KEY, &crate::cache::write_key(&key))?;
    Ok(key)
}

/// Forgets the currently active Discord account (or all accounts when unlinking
/// from a single legacy session).
pub fn forget() -> Result<()> {
    if let Some(active) = active_account() {
        let _ = remove_account(&active)?;
        return Ok(());
    }
    crate::cache::forget();
    if crate::client::test_server().is_some() {
        let mut store = lock(test_store());
        store.active = None;
        store.accounts.clear();
        store.tokens.clear();
        store.legacy_token = None;
        return Ok(());
    }
    for account in [ACCOUNT, EARLIER_ACCOUNT, CACHE_KEY] {
        keyring_delete(account)?;
    }
    Ok(())
}

/// Accept the header value as copied from browser developer tools, with or
/// without surrounding quotes or whitespace.
pub fn clean(token: &str) -> Result<String> {
    let token = token.trim().trim_matches(['"', '\'']).trim();
    if token.is_empty() || token.contains(char::is_whitespace) {
        bail!("That doesn't look like a Discord token.");
    }
    Ok(token.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockGuard {
        _dir: tempfile::TempDir,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    fn setup_mock() -> MockGuard {
        let _lock = lock(&crate::cache::TEST_LOCK);
        let dir = tempfile::tempdir().unwrap();
        keep_in(dir.path().join("discord-accounts.json"));
        crate::cache::keep_in(dir.path().join("discord-account.json"));
        crate::cache::set_account(None);
        {
            let mut mock = lock(mock_keyring::state());
            *mock = mock_keyring::State {
                enabled: true,
                ..Default::default()
            };
        }
        MockGuard { _dir: dir, _lock }
    }

    impl Drop for MockGuard {
        fn drop(&mut self) {
            *lock(mock_keyring::state()) = mock_keyring::State::default();
            *lock(&INDEX_FILE) = None;
            crate::cache::set_account(None);
        }
    }

    #[test]
    fn cleans_copied_header_values() {
        assert_eq!(clean("  \"abc.def.ghi\"\n").unwrap(), "abc.def.ghi");
        assert!(clean("   ").is_err());
        assert!(clean("Bearer abc").is_err());
    }

    #[test]
    fn saved_avatar_accepts_full_urls_and_legacy_hashes() {
        let mut account = SavedAccount {
            id: "1400000000000000001".into(),
            name: "Alice".into(),
            username: "alice".into(),
            avatar: None,
        };
        assert!(account.avatar_url().contains("/embed/avatars/"));
        account.avatar = Some("a_cafe".into());
        assert!(
            account
                .avatar_url()
                .contains("/avatars/1400000000000000001/a_cafe")
        );
        let url = "https://cdn.discordapp.com/avatars/1400000000000000001/a_cafe.webp?size=64";
        account.avatar = Some(url.into());
        assert_eq!(account.avatar_url(), url);
        account.avatar = Some("https://example.invalid/avatar.png".into());
        assert!(account.avatar_url().contains("/embed/avatars/"));
    }

    #[test]
    fn linking_and_index_failures_preserve_the_active_credential() {
        let guard = setup_mock();
        let account = |id: &str| SavedAccount {
            id: id.into(),
            name: id.into(),
            username: id.into(),
            avatar: None,
        };
        store_linked_account(account("100"), "old-alice", true).unwrap();
        store_linked_account(account("200"), "saved-bob", false).unwrap();
        store_linked_account(account("200"), "updated-bob", false).unwrap();
        assert_eq!(list_accounts().0.len(), 2);
        assert_eq!(load().unwrap(), "old-alice");
        assert_eq!(load_account("200").unwrap(), "updated-bob");
        assert!(remove_account_with_replacement("100", None).is_err());
        assert_eq!(active_account().as_deref(), Some("100"));
        assert_eq!(load_account("100").unwrap(), "old-alice");
        std::fs::create_dir(guard._dir.path().join("discord-accounts.partial")).unwrap();
        assert!(store_linked_account(account("100"), "new-alice", false).is_err());
        assert!(store_linked_account(account("300"), "new-account", false).is_err());
        assert!(set_active("200").is_err());
        assert!(remove_account("100").is_err());
        assert_eq!(active_account().as_deref(), Some("100"));
        assert_eq!(load().unwrap(), "old-alice");
        assert!(load_account("300").is_err());
    }

    #[test]
    fn account_token_rotation_keeps_the_owner_and_does_not_restore_removed_credentials() {
        let _guard = setup_mock();
        let account = |id: &str, name: &str| SavedAccount {
            id: id.into(),
            name: name.into(),
            username: name.to_lowercase(),
            avatar: None,
        };
        store_linked_account(account("100", "Alice"), "fixture-alice", true).unwrap();
        store_linked_account(account("200", "Bob"), "fixture-bob", false).unwrap();
        set_active("200").unwrap();

        store_refreshed(Some("100"), "fixture-alice", "fixture-alice-new").unwrap();
        store_refreshed(Some("100"), "fixture-alice", "fixture-stale-response").unwrap();
        assert_eq!(load_account("100").unwrap(), "fixture-alice-new");
        assert_eq!(load().unwrap(), "fixture-bob");
        let (accounts, active) = update_account_profile(account("100", "UpdatedAlice")).unwrap();
        assert_eq!(active.as_deref(), Some("200"));
        assert!(
            accounts
                .iter()
                .any(|entry| entry.id == "100" && entry.username == "updatedalice")
        );

        remove_account("100").unwrap();
        store_refreshed(Some("100"), "fixture-alice-new", "fixture-late-response").unwrap();
        assert!(load_account("100").is_err());
        assert_eq!(load().unwrap(), "fixture-bob");
    }

    #[test]
    fn keyring_write_failure_preserves_existing_accounts_and_legacy_migration() {
        let _guard = setup_mock();
        keyring_set(ACCOUNT, "legacy-token-1").unwrap();
        assert_eq!(load().unwrap(), "legacy-token-1");

        // Fail keyring write during migration -> legacy entry stays intact and no index entry appears.
        lock(mock_keyring::state()).fail_write = true;
        let acc1 = SavedAccount {
            id: "100".into(),
            name: "Alice".into(),
            username: "alice".into(),
            avatar: None,
        };
        assert!(migrate_legacy_account(acc1.clone(), "legacy-token-1").is_err());
        assert_eq!(
            keyring_get(ACCOUNT).unwrap().as_deref(),
            Some("legacy-token-1")
        );
        assert!(list_accounts().0.is_empty());

        // Succeed migration -> legacy entry deleted, scoped entry stored.
        lock(mock_keyring::state()).fail_write = false;
        let (accounts, active) = migrate_legacy_account(acc1.clone(), "legacy-token-1").unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(active.as_deref(), Some("100"));
        assert_eq!(keyring_get(ACCOUNT).unwrap(), None);
        assert_eq!(load_account("100").unwrap(), "legacy-token-1");

        // Fail keyring write when adding 2nd account -> active account stays 100 and its token stays untouched.
        lock(mock_keyring::state()).fail_write = true;
        let acc2 = SavedAccount {
            id: "200".into(),
            name: "Bob".into(),
            username: "bob".into(),
            avatar: None,
        };
        assert!(store_account(acc2.clone(), "token-2").is_err());
        assert_eq!(active_account().as_deref(), Some("100"));
        assert_eq!(load().unwrap(), "legacy-token-1");

        // Succeed adding 2nd account, then simulate keyring read error on load_account.
        lock(mock_keyring::state()).fail_write = false;
        store_account(acc2, "token-2").unwrap();
        assert_eq!(active_account().as_deref(), Some("200"));
        assert_eq!(load_account("100").unwrap(), "legacy-token-1");
        assert_eq!(load_account("200").unwrap(), "token-2");

        lock(mock_keyring::state()).fail_read = true;
        assert!(load_account("100").is_err());
        lock(mock_keyring::state()).fail_read = false;

        // Remove non-active account keeps active untouched.
        let (remaining, new_active) = remove_account("100").unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(new_active.as_deref(), Some("200"));
        assert_eq!(load().unwrap(), "token-2");
    }
}
