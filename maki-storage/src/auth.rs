use std::collections::BTreeSet;
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufReader, ErrorKind};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::lock::Lock;
use crate::{PRIVATE_FILE_MODE, StateDir, StorageError, atomic_write_permissions};

const AUTH_DIR: &str = "auth";
/// Plugin providers keep their credentials apart from everything else under
/// [`AUTH_DIR`]: a plugin picks its own slug, and in a shared directory that
/// name could be `mcp-<server>` or a catalog provider's slug, the file maki
/// keeps somebody else's secret in.
const PLUGIN_AUTH_DIR: &str = "plugins";
/// What `maki serve --listen` keeps its key and token under.
const LISTEN_AUTH: &str = "maki-listen";
/// What a client of one keeps its secret under, with the host and the port behind it.
const REMOTE_AUTH: &str = "maki-remote-";
/// The mode bits of everybody but the owner.
#[cfg(unix)]
const OTHERS: u32 = 0o077;
const REFRESH_BUFFER_SECS: u64 = 60;
const LOCK_SUFFIX: &str = ".lock";
/// Refresh tokens rotate and a rotated one is single use, so two processes
/// refreshing at once leave the loser replaying a spent token, which providers
/// answer by revoking the whole family instead of failing the one call. Waiting
/// forever on a stuck holder would be worse than the race though, so a lock
/// that does not arrive in time is given up and the caller carries on as before.
const LOCK_WAIT: Duration = Duration::from_secs(30);
const LOCK_POLL: Duration = Duration::from_millis(50);
/// RFC 7591 §3.2.1: a `client_secret_expires_at` of 0 means the secret never
/// expires. Atlassian's MCP server registers clients this way.
const CLIENT_SECRET_NEVER_EXPIRES: u64 = 0;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OAuthTokens {
    pub access: String,
    pub refresh: String,
    pub expires: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

impl OAuthTokens {
    pub fn is_expired(&self) -> bool {
        now_millis() + REFRESH_BUFFER_SECS * 1000 >= self.expires
    }

    pub fn is_hard_expired(&self) -> bool {
        now_millis() >= self.expires
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct McpAuthData {
    pub server_url: String,
    pub tokens: Option<OAuthTokens>,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub client_secret_expires_at: Option<u64>,
    #[serde(default)]
    pub redirect_uri: Option<String>,
    /// Token endpoint pinned at interactive auth. Silent refresh reuses it
    /// instead of trusting fresh discovery, so a later-compromised server
    /// cannot redirect the refresh token and client secret elsewhere.
    #[serde(default)]
    pub token_endpoint: Option<String>,
    /// The auth server's RFC 8414 metadata as discovered at interactive auth,
    /// pinned for the same reason as `token_endpoint`. Records from before it
    /// existed fall back to discovery checked against `token_endpoint`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_server: Option<serde_json::Value>,
    /// The RFC 8707 resource named at interactive auth, which refreshes name
    /// again. Records from before it existed named the server URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProviderCredentials {
    pub api_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

impl ProviderCredentials {
    pub fn masked_api_key(&self) -> String {
        if self.api_key.len() > 8 {
            format!(
                "{}...{}",
                &self.api_key[..4],
                &self.api_key[self.api_key.len() - 4..]
            )
        } else {
            "****".to_string()
        }
    }
}

/// What `maki serve --listen` proves itself with, and what a client has to show it. All of it
/// in base64url. No `Debug`, so it ends up in no log.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListenAuth {
    /// PKCS #8.
    pub key: String,
    /// DER.
    pub certificate: String,
    pub token: String,
}

/// Every write replaces the token file, so the lock sits beside it under a name
/// no loader reads.
pub async fn lock_tokens_async(dir: &StateDir, provider: &str) -> Option<Lock> {
    let path = auth_path(dir, &format!("{provider}{LOCK_SUFFIX}"));
    Lock::acquire_within(&path, LOCK_WAIT, LOCK_POLL)
        .await
        .inspect_err(|e| warn!(provider, error = %e, "OAuth refresh lock not acquired"))
        .ok()
}

pub async fn lock_mcp_auth_async(dir: &StateDir, server_name: &str) -> Option<Lock> {
    lock_tokens_async(dir, &mcp_auth_name(server_name)).await
}

/// The cross-process half of [`lock_credentials_async`]: a plugin provider's
/// store, locked against every other maki process.
pub async fn lock_plugin_store_async(dir: &StateDir, slug: &str) -> Option<Lock> {
    let path = plugin_auth_path(dir, &format!("{slug}{LOCK_SUFFIX}"));
    Lock::acquire_within(&path, LOCK_WAIT, LOCK_POLL).await.ok()
}

/// The slugs this process currently holds the credential lock for.
static HELD_CREDENTIALS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// One provider's credential lock, re-entrant within this process and released
/// on drop.
///
/// A plugin's auth hook runs while the host already holds this lock, and the
/// whole reason the host owns the store is that such a hook can persist the
/// token it just minted. Taking the file lock again from inside it would park
/// the write until the hook times out, so a slug this process already holds
/// hands back a guard that locks nothing.
///
/// What that still guarantees is the part that matters: no *other process* can
/// be writing meanwhile, because the outermost guard holds the exclusive file
/// lock for as long as it lives, and the refresh gate single-flights the
/// refresh path per slug.
///
/// What it does not guarantee is in-process exclusion against a write from
/// somewhere else entirely -- a `login` hook, a timer, a user command -- which
/// takes the re-entrant guard and writes under the outer holder's lock. That
/// is safe rather than merely tolerated because every write replaces the file
/// in one atomic step, so the loser of such a race loses its whole write and
/// never half of it, and both values were minted by the same plugin.
pub struct CredentialLock {
    _outermost: Option<(Claim, Option<Lock>)>,
}

/// This process's hold on one slug, given back on drop, so neither an early
/// return, a panic inside a hook nor a wait cut short can leak it.
struct Claim(String);

impl Claim {
    fn take(slug: &str) -> Option<Self> {
        let claimed = HELD_CREDENTIALS.lock().unwrap().insert(slug.to_owned());
        claimed.then(|| Self(slug.to_owned()))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        HELD_CREDENTIALS.lock().unwrap().remove(&self.0);
    }
}

pub async fn lock_credentials_async(dir: &StateDir, slug: &str) -> CredentialLock {
    let Some(claim) = Claim::take(slug) else {
        return CredentialLock { _outermost: None };
    };
    let file = lock_plugin_store_async(dir, slug).await;
    CredentialLock {
        _outermost: Some((claim, file)),
    }
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn auth_path(dir: &StateDir, filename: &str) -> PathBuf {
    dir.path().join(AUTH_DIR).join(format!("{filename}.json"))
}

fn plugin_auth_path(dir: &StateDir, slug: &str) -> PathBuf {
    dir.path()
        .join(AUTH_DIR)
        .join(PLUGIN_AUTH_DIR)
        .join(format!("{slug}.json"))
}

fn load_auth<T: DeserializeOwned>(path: &Path) -> Option<T> {
    fs::read_to_string(path)
        .ok()
        .and_then(|d| serde_json::from_str(&d).ok())
}

async fn load_auth_async<T: DeserializeOwned>(path: &Path) -> Option<T> {
    tokio::fs::read_to_string(path)
        .await
        .ok()
        .and_then(|d| serde_json::from_str(&d).ok())
}

fn save_auth(path: &Path, data: &impl Serialize) -> Result<(), StorageError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(data)?;
    atomic_write_permissions(path, json.as_bytes(), PRIVATE_FILE_MODE)?;
    debug!(path = %path.display(), "auth data saved");
    Ok(())
}

fn delete_auth(path: &Path) -> Result<bool, StorageError> {
    if path.exists() {
        fs::remove_file(path)?;
        return Ok(true);
    }
    Ok(false)
}

pub fn load_tokens(dir: &StateDir, provider: &str) -> Option<OAuthTokens> {
    load_auth(&auth_path(dir, provider))
}

pub async fn load_tokens_async(dir: &StateDir, provider: &str) -> Option<OAuthTokens> {
    load_auth_async(&auth_path(dir, provider)).await
}

pub fn save_tokens(
    dir: &StateDir,
    provider: &str,
    tokens: &OAuthTokens,
) -> Result<(), StorageError> {
    save_auth(&auth_path(dir, provider), tokens)
}

pub fn delete_tokens(dir: &StateDir, provider: &str) -> Result<bool, StorageError> {
    delete_auth(&auth_path(dir, provider))
}

pub fn load_mcp_auth(dir: &StateDir, server_name: &str, expected_url: &str) -> Option<McpAuthData> {
    load_auth(&mcp_auth_path(dir, server_name)).filter(|data| mcp_auth_usable(data, expected_url))
}

pub async fn load_mcp_auth_async(
    dir: &StateDir,
    server_name: &str,
    expected_url: &str,
) -> Option<McpAuthData> {
    load_auth_async(&mcp_auth_path(dir, server_name))
        .await
        .filter(|data| mcp_auth_usable(data, expected_url))
}

fn mcp_auth_usable(data: &McpAuthData, expected_url: &str) -> bool {
    data.server_url == expected_url
        && data.client_secret_expires_at.is_none_or(|expires_at| {
            expires_at == CLIENT_SECRET_NEVER_EXPIRES || now_millis() / 1000 < expires_at
        })
}

pub fn save_mcp_auth(
    dir: &StateDir,
    server_name: &str,
    data: &McpAuthData,
) -> Result<(), StorageError> {
    save_auth(&mcp_auth_path(dir, server_name), data)
}

pub fn delete_mcp_auth(dir: &StateDir, server_name: &str) -> Result<bool, StorageError> {
    delete_auth(&mcp_auth_path(dir, server_name))
}

fn mcp_auth_path(dir: &StateDir, server_name: &str) -> PathBuf {
    auth_path(dir, &mcp_auth_name(server_name))
}

fn mcp_auth_name(server_name: &str) -> String {
    format!("mcp-{server_name}")
}

pub fn load_provider_credentials(dir: &StateDir, slug: &str) -> Option<ProviderCredentials> {
    load_auth(&auth_path(dir, slug))
}

pub fn save_provider_credentials(
    dir: &StateDir,
    slug: &str,
    creds: &ProviderCredentials,
) -> Result<(), StorageError> {
    save_auth(&auth_path(dir, slug), creds)
}

pub fn delete_provider_credentials(dir: &StateDir, slug: &str) -> Result<bool, StorageError> {
    delete_auth(&auth_path(dir, slug))
}

pub fn listen_auth_path(dir: &StateDir) -> PathBuf {
    auth_path(dir, LISTEN_AUTH)
}

/// `None` before the first one was saved. A file that others can read is an error, since one of
/// them may have what it holds, and so is a broken one.
pub fn load_listen_auth(dir: &StateDir) -> Result<Option<ListenAuth>, StorageError> {
    load_guarded(listen_auth_path(dir))
}

pub fn save_listen_auth(dir: &StateDir, auth: &ListenAuth) -> Result<(), StorageError> {
    save_auth(&listen_auth_path(dir), auth)
}

/// The secret of the `maki serve --listen` at `host` and `port`, as [`load_listen_auth`].
pub fn load_remote_auth(
    dir: &StateDir,
    host: &str,
    port: u16,
) -> Result<Option<String>, StorageError> {
    load_guarded(remote_auth_path(dir, host, port))
}

pub fn save_remote_auth(
    dir: &StateDir,
    host: &str,
    port: u16,
    secret: &str,
) -> Result<(), StorageError> {
    save_auth(&remote_auth_path(dir, host, port), &secret)
}

/// `host` is a name or an IP address, so no slash is in it.
fn remote_auth_path(dir: &StateDir, host: &str, port: u16) -> PathBuf {
    auth_path(dir, &format!("{REMOTE_AUTH}{host}:{port}"))
}

fn load_guarded<T: DeserializeOwned>(path: PathBuf) -> Result<Option<T>, StorageError> {
    let file = match File::open(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        opened => opened?,
    };
    #[cfg(unix)]
    if file.metadata()?.permissions().mode() & OTHERS != 0 {
        return Err(StorageError::OpenToOthers(path));
    }
    Ok(Some(serde_json::from_reader(BufReader::new(file))?))
}

/// Whatever a plugin provider decided its credentials are.
///
/// No schema, so a plugin gets the object back exactly as it wrote it. An
/// object rather than any JSON value so a later version of the plugin has
/// somewhere to add a field. Lives under [`PLUGIN_AUTH_DIR`], so no slug a
/// plugin can choose addresses a file maki writes for anything else.
pub type PluginAuthData = serde_json::Map<String, serde_json::Value>;

pub fn load_plugin_auth(dir: &StateDir, slug: &str) -> Option<PluginAuthData> {
    load_auth(&plugin_auth_path(dir, slug))
}

pub async fn load_plugin_auth_async(dir: &StateDir, slug: &str) -> Option<PluginAuthData> {
    load_auth_async(&plugin_auth_path(dir, slug)).await
}

/// A fingerprint of what a plugin stored, or `None` when it stored nothing.
/// A process compares two of these to notice that another one swapped the
/// credentials. Hashing means it never keeps a second copy of the secret.
pub async fn plugin_auth_stamp_async(dir: &StateDir, slug: &str) -> Option<u64> {
    let bytes = tokio::fs::read(plugin_auth_path(dir, slug)).await.ok()?;
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    Some(hasher.finish())
}

pub fn save_plugin_auth(
    dir: &StateDir,
    slug: &str,
    data: &PluginAuthData,
) -> Result<(), StorageError> {
    save_auth(&plugin_auth_path(dir, slug), data)
}

pub fn delete_plugin_auth(dir: &StateDir, slug: &str) -> Result<bool, StorageError> {
    delete_auth(&plugin_auth_path(dir, slug))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::poll;
    use tempfile::TempDir;
    use test_case::test_case;

    const TEST_URL: &str = "https://mcp.example.com";
    const PLUGIN_SLUG: &str = "acme";
    const WAITING_SLUG: &str = "acme-waiting";
    const NO_STORE_LOCK: &str = "the plugin store lock could not be taken";
    const PLUGIN_TOKEN_KEY: &str = "access_token";
    const PLUGIN_TOKEN: &str = "tok-1";
    const MCP_SERVER: &str = "github";
    const NOT_REFUSED: &str = "a file that is no good was taken";
    const BOX: &str = "box";
    const PORT: u16 = 7777;
    const SECRET: &str = "s3cret";

    fn listen_auth() -> ListenAuth {
        ListenAuth {
            key: "key".into(),
            certificate: "certificate".into(),
            token: "token".into(),
        }
    }

    #[test]
    fn listen_auth_is_kept_for_its_owner_alone() {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        assert!(load_listen_auth(&dir).unwrap().is_none());

        save_listen_auth(&dir, &listen_auth()).unwrap();

        assert!(load_listen_auth(&dir).unwrap() == Some(listen_auth()));
        #[cfg(unix)]
        {
            let metadata = fs::metadata(auth_path(&dir, LISTEN_AUTH)).unwrap();
            assert_eq!(metadata.permissions().mode() & 0o777, PRIVATE_FILE_MODE);
        }
    }

    #[test]
    fn each_host_and_port_has_a_secret_of_its_own() {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());

        save_remote_auth(&dir, BOX, PORT, SECRET).unwrap();

        let kept = |host, port| load_remote_auth(&dir, host, port).unwrap();
        assert_eq!(kept(BOX, PORT).as_deref(), Some(SECRET));
        assert_eq!(kept(BOX, PORT + 1), None);
        assert_eq!(kept("other", PORT), None);
        #[cfg(unix)]
        {
            let metadata = fs::metadata(remote_auth_path(&dir, BOX, PORT)).unwrap();
            assert_eq!(metadata.permissions().mode() & 0o777, PRIVATE_FILE_MODE);
        }
    }

    #[cfg(unix)]
    #[test_case(0o640 ; "by_the_group")]
    #[test_case(0o604 ; "by_all")]
    #[test_case(0o620 ; "written_by_the_group")]
    fn listen_auth_that_others_can_reach_is_refused(mode: u32) {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        save_listen_auth(&dir, &listen_auth()).unwrap();
        let path = auth_path(&dir, LISTEN_AUTH);
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();

        let refused = load_listen_auth(&dir).err().expect(NOT_REFUSED);

        assert!(matches!(refused, StorageError::OpenToOthers(named) if named == path));
    }

    /// Else a start would put a new secret in its place, and nobody knew why he is locked out.
    #[test]
    fn broken_listen_auth_is_not_taken_for_none() {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        save_auth(&auth_path(&dir, LISTEN_AUTH), &PLUGIN_TOKEN).unwrap();

        let refused = load_listen_auth(&dir).err().expect(NOT_REFUSED);

        assert!(matches!(refused, StorageError::Json(_)));
    }

    fn test_mcp_data() -> McpAuthData {
        McpAuthData {
            server_url: TEST_URL.into(),
            tokens: None,
            client_id: "client-123".into(),
            client_secret: None,
            client_secret_expires_at: None,
            redirect_uri: None,
            token_endpoint: None,
            auth_server: None,
            resource: None,
        }
    }

    #[test_case(0,                              true  ; "epoch_is_expired")]
    #[test_case(now_millis() + 3_600_000,       false ; "future_is_valid")]
    fn token_expiry(expires: u64, expected: bool) {
        let tokens = OAuthTokens {
            access: "a".into(),
            refresh: "r".into(),
            expires,
            account_id: None,
        };
        assert_eq!(tokens.is_expired(), expected);
    }

    #[test]
    fn save_load_delete_round_trip() {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let tokens = OAuthTokens {
            access: "access_tok".into(),
            refresh: "refresh_tok".into(),
            expires: 9999999999,
            account_id: None,
        };
        save_tokens(&dir, "anthropic", &tokens).unwrap();

        let loaded = load_tokens(&dir, "anthropic").unwrap();
        assert_eq!(loaded.access, "access_tok");
        assert_eq!(loaded.refresh, "refresh_tok");
        assert_eq!(loaded.expires, 9999999999);

        #[cfg(unix)]
        {
            let metadata = fs::metadata(auth_path(&dir, "anthropic")).unwrap();
            assert_eq!(metadata.permissions().mode() & 0o777, PRIVATE_FILE_MODE);
        }

        assert!(delete_tokens(&dir, "anthropic").unwrap());
        assert!(load_tokens(&dir, "anthropic").is_none());
        assert!(!delete_tokens(&dir, "anthropic").unwrap());
    }

    /// The file is the plugin's to shape: no schema, so whatever object went in
    /// is the object that comes back.
    #[test]
    fn plugin_auth_keeps_the_object_as_written() {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let mut data = PluginAuthData::new();
        data.insert(PLUGIN_TOKEN_KEY.into(), serde_json::json!(PLUGIN_TOKEN));
        data.insert("nested".into(), serde_json::json!({ "any": [1, 2] }));
        save_plugin_auth(&dir, PLUGIN_SLUG, &data).unwrap();

        assert_eq!(load_plugin_auth(&dir, PLUGIN_SLUG).unwrap(), data);
    }

    /// A plugin names its own slug, so its store must not be where maki keeps
    /// an MCP server's tokens or a provider's key under that same name.
    #[test_case(&format!("mcp-{MCP_SERVER}") ; "an_mcp_server")]
    #[test_case(PLUGIN_SLUG                   ; "a_provider_key")]
    fn plugin_auth_cannot_reach_another_owners_file(slug: &str) {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        save_mcp_auth(&dir, MCP_SERVER, &test_mcp_data()).unwrap();
        let creds = ProviderCredentials {
            api_key: PLUGIN_TOKEN.into(),
            host: None,
        };
        save_provider_credentials(&dir, PLUGIN_SLUG, &creds).unwrap();

        assert!(load_plugin_auth(&dir, slug).is_none());
        assert!(!delete_plugin_auth(&dir, slug).unwrap());
    }

    /// What a plugin's auth hook does: it writes the store while the host
    /// already holds the same slug's lock. Taking the file lock a second time
    /// would park the write for [`LOCK_WAIT`], so the nested guard must hold no
    /// file, and must leave the slug to the outer one when it goes.
    #[tokio::test]
    async fn a_nested_credential_lock_takes_no_file_lock() {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let outer = lock_credentials_async(&dir, PLUGIN_SLUG).await;

        let nested = lock_credentials_async(&dir, PLUGIN_SLUG).await;
        assert!(nested._outermost.is_none());

        drop(nested);
        assert!(holds(PLUGIN_SLUG));
        drop(outer);
        assert!(!holds(PLUGIN_SLUG));
    }

    #[tokio::test]
    async fn a_credential_lock_dropped_while_waiting_gives_the_slug_back() {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let _other_process = lock_plugin_store_async(&dir, WAITING_SLUG)
            .await
            .expect(NO_STORE_LOCK);

        let mut waiting = Box::pin(lock_credentials_async(&dir, WAITING_SLUG));
        assert!(poll!(waiting.as_mut()).is_pending());
        assert!(holds(WAITING_SLUG));

        drop(waiting);
        assert!(!holds(WAITING_SLUG));
    }

    fn holds(slug: &str) -> bool {
        HELD_CREDENTIALS.lock().unwrap().contains(slug)
    }

    #[test]
    fn mcp_auth_round_trip() {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let data = McpAuthData {
            tokens: Some(OAuthTokens {
                access: "acc".into(),
                refresh: "ref".into(),
                expires: 9999999999,
                account_id: None,
            }),
            ..test_mcp_data()
        };
        save_mcp_auth(&dir, "srv", &data).unwrap();
        let loaded = load_mcp_auth(&dir, "srv", TEST_URL).unwrap();
        assert_eq!(loaded.client_id, "client-123");
        assert_eq!(loaded.tokens.unwrap().access, "acc");
    }

    #[test_case(
        test_mcp_data(),
        "https://other.example.com"
        ; "url_mismatch"
    )]
    #[test_case(
        McpAuthData {
            client_secret: Some("s".into()),
            client_secret_expires_at: Some(1),
            ..test_mcp_data()
        },
        TEST_URL
        ; "expired_client_secret"
    )]
    fn mcp_auth_load_returns_none(data: McpAuthData, lookup_url: &str) {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        save_mcp_auth(&dir, "srv", &data).unwrap();
        assert!(load_mcp_auth(&dir, "srv", lookup_url).is_none());
    }

    #[test_case(None ; "no_expiry")]
    #[test_case(Some(CLIENT_SECRET_NEVER_EXPIRES) ; "zero_never_expires")]
    #[test_case(Some(now_millis() / 1000 + 3_600) ; "future_expiry")]
    fn mcp_auth_load_keeps_unexpired_client(client_secret_expires_at: Option<u64>) {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let data = McpAuthData {
            client_secret_expires_at,
            ..test_mcp_data()
        };
        save_mcp_auth(&dir, "srv", &data).unwrap();
        assert!(load_mcp_auth(&dir, "srv", TEST_URL).is_some());
    }
}
