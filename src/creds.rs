//! Reading the sign-ins the harnesses store. to11y only reads them: it
//! never refreshes a token or writes a login back.

use std::fmt;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use aes_gcm::aead::consts::U16;
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::aes::Aes256;
use aes_gcm::{AesGcm, Nonce};
use graviola::hashing::{Hash, Sha256};
use serde_json::Value;

use crate::base64::{self, Alphabet};
use crate::dbus;
use crate::env::Env;
use crate::model::{Harness, Unavailable};

const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// A token or identifier. It can't be printed by accident.
pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// Where a sign-in was read from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Source {
    File,
    Keyring,
    /// A file whose key is in the keyring.
    EncryptedFile,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::File => "file",
            Source::Keyring => "keyring",
            Source::EncryptedFile => "encrypted_file",
        }
    }
}

#[derive(Debug)]
pub struct Login {
    pub token: Secret,
    /// The ChatGPT account a Codex token belongs to.
    pub account: Option<Secret>,
    /// Unix seconds.
    pub expires_at: Option<i64>,
    pub plan: Option<String>,
    pub tier: Option<String>,
    pub source: Source,
}

impl Login {
    /// Whether the token is gone, or will be within `margin` seconds.
    pub fn expires_within(&self, now: i64, margin: i64) -> bool {
        self.expires_at.is_some_and(|at| at <= now + margin)
    }
}

/// The parts of the system keyring that to11y uses.
pub trait Keyring: Send + Sync {
    /// The secret of the one item with these attributes, if there is one.
    fn find(&self, attributes: &[(&str, &str)]) -> Result<Option<Vec<u8>>, Unavailable>;

    /// Whether this is the macOS Keychain. Only there do Claude Code and
    /// Droid keep a sign-in in the keyring, and only there do all
    /// Antigravity profiles share one item.
    fn keychain(&self) -> bool {
        false
    }

    /// Whether this session can't show an unlock prompt, as a Mac's
    /// can't over SSH. Nothing run there can raise one.
    fn no_prompt(&self) -> bool {
        false
    }
}

/// The Secret Service on the session bus. It never unlocks anything, so it
/// never prompts.
pub struct SecretService {
    pub address: Option<String>,
}

impl Keyring for SecretService {
    fn find(&self, attributes: &[(&str, &str)]) -> Result<Option<Vec<u8>>, Unavailable> {
        let address = self.address.as_deref().ok_or(Unavailable::KeyringMissing)?;
        match dbus::lookup(address, attributes) {
            Ok(dbus::Lookup::Found(secret)) => Ok(Some(secret)),
            Ok(dbus::Lookup::Missing) => Ok(None),
            Ok(dbus::Lookup::Locked) => Err(Unavailable::KeyringLocked),
            Err(dbus::Error::NoBus | dbus::Error::NoService) => Err(Unavailable::KeyringMissing),
            Err(error) => Err(Unavailable::Failed(format!(
                "The keyring couldn't be read: {error}."
            ))),
        }
    }
}

/// How long `security` may take to answer. It is a backstop: `find` asks
/// whether the keychain is unlocked first, so only the short race between
/// that answer and the read, or some other wait, can reach it.
pub const KEYCHAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// What macOS says about the Keychain and the session before `security`
/// runs. Neither question reads an item, so neither can raise a dialog.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct KeychainState {
    /// Whether the login keychain is unlocked. `None` when it can't be
    /// told.
    pub unlocked: Option<bool>,
    /// Whether this process's security session can show a dialog, which an
    /// SSH session can't. `None` when it can't be told.
    pub graphic: Option<bool>,
}

impl KeychainState {
    /// Asks the Security framework. Off macOS nothing can be told.
    pub fn ask() -> Self {
        #[cfg(target_os = "macos")]
        {
            KeychainState {
                unlocked: macos::login_keychain_unlocked(),
                graphic: macos::graphic_access(),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            KeychainState::default()
        }
    }

    /// `TO11Y_KEYCHAIN_STATE`: comma-separated words, `locked` or
    /// `unlocked`, and `graphic` or `no-graphic`. A fact left out can't be
    /// told. Any other word makes the whole value invalid.
    pub fn parse(text: &str) -> Option<Self> {
        let mut state = KeychainState::default();
        for word in text.split(',').map(str::trim) {
            match word {
                "locked" => state.unlocked = Some(false),
                "unlocked" => state.unlocked = Some(true),
                "graphic" => state.graphic = Some(true),
                "no-graphic" => state.graphic = Some(false),
                _ => return None,
            }
        }
        Some(state)
    }

    /// Whether running `security` can't raise a dialog: the keychain is
    /// unlocked, or nothing can be told about it but the session has no
    /// way to show one. A keychain whose lock can't be read counts as
    /// locked wherever a dialog could show.
    fn readable(self) -> bool {
        match self.unlocked {
            Some(unlocked) => unlocked,
            None => self.graphic == Some(false),
        }
    }
}

/// The two questions to the Security framework. It is linked directly,
/// with no crate in between.
#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{c_char, c_void};

    /// `kSecUnlockStateStatus` in a `SecKeychainStatus`.
    const UNLOCKED: u32 = 1;
    /// `callerSecuritySession`: the session of the calling process.
    const CALLER_SESSION: u32 = u32::MAX;
    /// `sessionHasGraphicAccess` in `SessionAttributeBits`.
    const GRAPHIC_ACCESS: u32 = 0x0010;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SecKeychainOpen(path: *const c_char, keychain: *mut *mut c_void) -> i32;
        fn SecKeychainGetStatus(keychain: *mut c_void, status: *mut u32) -> i32;
        fn SessionGetInfo(session: u32, id: *mut u32, attributes: *mut u32) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(object: *const c_void);
    }

    /// Asks about the login keychain, opened by name, not the default
    /// keychain. The harnesses' items live in the login keychain, and
    /// `security` asks to unlock that one. The default keychain can be
    /// set to another, which could be unlocked while the login keychain
    /// is locked. The framework finds `login.keychain` under
    /// `~/Library/Keychains`, the `-db` file included. Opening only makes
    /// a reference, and the status reads no item.
    pub fn login_keychain_unlocked() -> Option<bool> {
        let mut keychain = std::ptr::null_mut();
        let mut status = 0;
        // SAFETY: the path is a NUL-terminated literal, both out pointers
        // are valid for the call, and the reference that SecKeychainOpen
        // makes is released once, after its last use.
        let result = unsafe {
            if SecKeychainOpen(c"login.keychain".as_ptr(), &mut keychain) != 0 || keychain.is_null()
            {
                return None;
            }
            let result = SecKeychainGetStatus(keychain, &mut status);
            CFRelease(keychain);
            result
        };
        (result == 0).then_some(status & UNLOCKED != 0)
    }

    /// Whether the caller's security session can show a dialog. A desktop
    /// session can; one started over SSH can't.
    pub fn graphic_access() -> Option<bool> {
        let (mut id, mut attributes) = (0, 0);
        // SAFETY: both out pointers are valid for the call.
        let result = unsafe { SessionGetInfo(CALLER_SESSION, &mut id, &mut attributes) };
        (result == 0).then_some(attributes & GRAPHIC_ACCESS != 0)
    }
}

/// The macOS Keychain, read by running `security`. The harnesses store
/// their items with that program, so the items trust it and it reads them
/// without a dialog. Reading them in-process is refused.
pub struct Keychain {
    pub program: PathBuf,
    pub timeout: Duration,
    /// Answers in place of the Security framework's: in tests, and in
    /// debug builds from `TO11Y_KEYCHAIN_STATE`. `None` asks the framework,
    /// which release builds always do.
    pub state: Option<KeychainState>,
    /// Set once `security` says the session allows no prompt. It counts
    /// only when the framework can't tell.
    pub no_prompt: AtomicBool,
}

impl Keychain {
    fn state(&self) -> KeychainState {
        self.state.unwrap_or_else(KeychainState::ask)
    }
}

impl Keyring for Keychain {
    /// `find-generic-password -s <service> -a <account> -w`, which prints
    /// the secret. Only the names are on the command line. `service` is
    /// required; `account`, which Go's keyring library calls `username`, is
    /// left out when it isn't given.
    ///
    /// On a locked keychain in a desktop session `security` doesn't exit:
    /// it raises an unlock dialog, which stays on screen after `security`
    /// is stopped. So the framework is asked first, and `security` isn't
    /// started on a locked keychain. Over SSH, where no dialog can show,
    /// `security` exits 36 on a locked keychain, and 44 anywhere for no
    /// such item. One that doesn't answer in time is stopped and counts as
    /// locked.
    fn find(&self, attributes: &[(&str, &str)]) -> Result<Option<Vec<u8>>, Unavailable> {
        let value = |names: &[&str]| {
            attributes
                .iter()
                .find(|(name, _)| names.contains(name))
                .map(|(_, value)| *value)
        };
        let Some(service) = value(&["service"]) else {
            return Ok(None);
        };
        if !self.state().readable() {
            return Err(Unavailable::KeyringLocked);
        }
        let failed = |what: &str| {
            Unavailable::Failed(format!("The keyring couldn't be read: security {what}."))
        };
        let mut command = Command::new(&self.program);
        command.args(["find-generic-password", "-s", service]);
        if let Some(account) = value(&["account", "username"]) {
            command.args(["-a", account]);
        }
        let mut child = command
            .arg("-w")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| failed("couldn't be started"))?;
        let mut stdout = child.stdout.take().expect("stdout is piped");
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = (&mut stdout).take(MAX_FILE_BYTES).read_to_end(&mut out);
            let _ = send.send(out);
        });
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if started.elapsed() < self.timeout => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Unavailable::KeyringLocked);
                }
            }
        };
        match status.code() {
            Some(0) => {
                let mut secret = receive
                    .recv_timeout(Duration::from_secs(1))
                    .map_err(|_| failed("didn't finish its answer"))?;
                if secret.last() == Some(&b'\n') {
                    secret.pop();
                }
                Ok(Some(secret))
            }
            Some(44) => Ok(None),
            Some(36) => {
                self.no_prompt.store(true, Ordering::Relaxed);
                Err(Unavailable::KeyringLocked)
            }
            _ => Err(failed(&format!("failed with {status}"))),
        }
    }

    fn no_prompt(&self) -> bool {
        match self.state().graphic {
            Some(graphic) => !graphic,
            None => self.no_prompt.load(Ordering::Relaxed),
        }
    }

    fn keychain(&self) -> bool {
        true
    }
}

/// The stored sign-in for a harness, without checking whether it has
/// expired.
pub fn login(harness: Harness, env: &Env, keyring: &dyn Keyring) -> Result<Login, Unavailable> {
    match harness {
        Harness::ClaudeCode => claude(env, keyring),
        Harness::Codex => codex(env),
        Harness::Droid => droid(env, keyring),
        Harness::Antigravity => antigravity(env, keyring),
    }
}

/// Claude Code's sign-in: `.credentials.json` in its config directory, and
/// on macOS its Keychain item, which holds the same JSON. When both can be
/// read, the one that stays good longest counts, and a tie goes to the
/// Keychain. A locked Keychain is never passed over for the file.
pub fn claude(env: &Env, keyring: &dyn Keyring) -> Result<Login, Unavailable> {
    let dir = env.claude_dir().ok_or(Unavailable::NotInstalled)?;
    let file = read_json(
        &dir.join(".credentials.json"),
        &dir,
        "Claude Code's credentials",
    )
    .and_then(|json| claude_login(&json, Source::File));
    if !keyring.keychain() {
        return file;
    }
    let service = claude_service(env);
    let mut attributes = vec![("service", service.as_str())];
    if let Some(user) = &env.user {
        attributes.push(("account", user));
    }
    let Some(raw) = keyring.find(&attributes)? else {
        return file;
    };
    let item = serde_json::from_slice(&raw)
        .map_err(|_| {
            Unavailable::Failed("Claude Code's Keychain item isn't valid JSON.".to_owned())
        })
        .and_then(|json| claude_login(&json, Source::Keyring));
    match (item, file) {
        (Ok(item), Ok(file)) if file.expires_at > item.expires_at => Ok(file),
        (Err(_), Ok(file)) => Ok(file),
        (item, _) => item,
    }
}

/// The service name of Claude Code's Keychain item. Each config directory
/// named by `CLAUDE_CONFIG_DIR` has its own: the name ends in the first 8
/// hex digits of the SHA-256 of the variable's value, as written. An
/// unset variable has the plain name.
///
/// Claude Code first puts the value in Unicode NFC, which to11y doesn't,
/// so a decomposed non-ASCII path isn't found.
fn claude_service(env: &Env) -> String {
    const SERVICE: &str = "Claude Code-credentials";
    let Some(dir) = &env.claude_config_dir else {
        return SERVICE.to_owned();
    };
    let hash = Sha256::hash(dir.as_os_str().as_bytes());
    let digits: String = hash.as_ref()[..4]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{SERVICE}-{digits}")
}

/// `{"claudeAiOauth": {"accessToken", "expiresAt", ...}}`, from the file or
/// the Keychain.
fn claude_login(json: &Value, source: Source) -> Result<Login, Unavailable> {
    let oauth = &json["claudeAiOauth"];
    let token = oauth["accessToken"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or(Unavailable::NotSignedIn)?;
    Ok(Login {
        token: Secret(token.to_owned()),
        account: None,
        expires_at: oauth["expiresAt"].as_i64().map(|ms| ms.div_euclid(1000)),
        plan: text(&oauth["subscriptionType"]),
        tier: text(&oauth["rateLimitTier"]),
        source,
    })
}

/// `auth.json` in Codex's home directory. Only a ChatGPT sign-in has
/// subscription limits.
pub fn codex(env: &Env) -> Result<Login, Unavailable> {
    let dir = env.codex_dir().ok_or(Unavailable::NotInstalled)?;
    let json = read_json(&dir.join("auth.json"), &dir, "Codex's auth.json")?;
    let api_key = matches!(json["auth_mode"].as_str(), Some("apikey" | "api_key"))
        || (json["tokens"].is_null() && json["OPENAI_API_KEY"].is_string());
    if api_key {
        return Err(Unavailable::Unsupported(
            "Codex is signed in with an API key, which has no subscription limits.".to_owned(),
        ));
    }
    let tokens = &json["tokens"];
    let token = tokens["access_token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or(Unavailable::NotSignedIn)?;
    Ok(Login {
        token: Secret(token.to_owned()),
        account: tokens["account_id"]
            .as_str()
            .map(|account| Secret(account.to_owned())),
        expires_at: jwt_expiry(token),
        plan: None,
        tier: None,
        source: Source::File,
    })
}

/// Droid's sign-in, from whichever of its stores it wrote last:
/// `~/.factory/auth.v2.keyring`, whose key is in the system keyring, or
/// `auth.v2.file`, whose key is in `auth.v2.key` beside it. When both were
/// written at once, the keyring store counts. A newer store that can't be
/// read is a failure, never a reason to use the older one.
///
/// On macOS the keyring store is `auth.v2.loginkeychain`, whose key Droid
/// files through `security` under another account name. Droid can also
/// write `auth.v2.keyring` there, with a key it files itself. to11y reads
/// only what was filed through `security`, so when that store is the
/// newest, that is a failure.
pub fn droid(env: &Env, keyring: &dyn Keyring) -> Result<Login, Unavailable> {
    let dir = env.factory_dir().ok_or(Unavailable::NotInstalled)?;
    let modified = |name: &str| {
        std::fs::metadata(dir.join(name))
            .and_then(|meta| meta.modified())
            .ok()
    };
    let (store, account) = if keyring.keychain() {
        ("auth.v2.loginkeychain", "auth-encryption-key-security-cli")
    } else {
        ("auth.v2.keyring", "auth-encryption-key")
    };
    let written = (modified(store), modified("auth.v2.file"));
    if keyring.keychain() && modified("auth.v2.keyring") > written.0.max(written.1) {
        return Err(Unavailable::Failed(
            "Droid's newest sign-in is in a Keychain item that to11y doesn't read.".to_owned(),
        ));
    }
    let in_keyring = match written {
        (None, None) if !dir.is_dir() => return Err(Unavailable::NotInstalled),
        (None, None) => return Err(Unavailable::NotSignedIn),
        (Some(keyring), Some(file)) => keyring >= file,
        (keyring, _) => keyring.is_some(),
    };
    let unreadable = || Unavailable::Failed("Droid's stored sign-in couldn't be read.".to_owned());
    let (sealed, key, source) = if in_keyring {
        let sealed = read_capped(&dir.join(store)).map_err(|_| unreadable())?;
        let key = keyring
            .find(&[("service", "Factory CLI"), ("account", account)])?
            .ok_or(Unavailable::NotSignedIn)?;
        (sealed, key, Source::EncryptedFile)
    } else {
        let sealed = read_capped(&dir.join("auth.v2.file")).map_err(|_| unreadable())?;
        let key = read_capped(&dir.join("auth.v2.key")).map_err(|_| {
            Unavailable::Failed("Droid's stored sign-in has no readable key.".to_owned())
        })?;
        (sealed, key, Source::File)
    };
    let plain = decrypt_factory(&sealed, &key).ok_or_else(|| {
        Unavailable::Failed("Droid's stored sign-in couldn't be decrypted.".to_owned())
    })?;
    let json: Value = serde_json::from_slice(&plain)
        .map_err(|_| Unavailable::Failed("Droid's stored sign-in isn't JSON.".to_owned()))?;
    let token = json["access_token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or(Unavailable::NotSignedIn)?;
    Ok(Login {
        token: Secret(token.to_owned()),
        account: None,
        expires_at: jwt_expiry(token),
        plan: None,
        tier: None,
        source,
    })
}

/// Antigravity's sign-in: the keyring item its Go keyring library writes,
/// or `antigravity-oauth-token` in one of the CLI's folders, which agy uses
/// when there is no keyring and T3 Code's agy always uses on Linux. Of
/// those it can read, the one that stays good longest counts. A locked
/// keyring is never passed over, since agy could unlock it with a prompt.
/// When `GEMINI_HOME` is isolated, only token files under it are read and
/// the keyring is never touched.
///
/// The macOS Keychain is the exception twice. agy keeps one item there
/// whatever `GEMINI_HOME` says, so an isolated profile reads it too. And
/// over SSH it is locked with no way to prompt, where agy signs in from its
/// token file, so there a token file counts and the lock is reported only
/// when there is none.
pub fn antigravity(env: &Env, keyring: &dyn Keyring) -> Result<Login, Unavailable> {
    let bad = || Unavailable::Failed("Antigravity's stored sign-in couldn't be read.".to_owned());
    let mut logins = Vec::new();
    let mut damaged = false;
    let isolated = env.antigravity_isolated();
    let missing = if isolated && !keyring.keychain() {
        None
    } else {
        match keyring.find(&[("service", "gemini"), ("username", "antigravity")]) {
            Ok(Some(raw)) => {
                match strip_go_keyring(&raw).map(|json| antigravity_login(&json, Source::Keyring)) {
                    Some(Ok(login)) => logins.push(login),
                    _ => damaged = true,
                }
                None
            }
            Ok(None) => None,
            Err(Unavailable::KeyringMissing) => Some(Unavailable::KeyringMissing),
            Err(Unavailable::KeyringLocked) if keyring.no_prompt() => {
                Some(Unavailable::KeyringLocked)
            }
            Err(other) => return Err(other),
        }
    };
    let dirs = env.antigravity_cli_dirs();
    for dir in &dirs {
        match read_capped(&dir.join("antigravity-oauth-token")) {
            Ok(bytes) => match antigravity_login(&bytes, Source::File) {
                Ok(login) => logins.push(login),
                Err(_) => damaged = true,
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => damaged = true,
        }
    }
    // An expiry that can't be read counts as the oldest. A tie goes to the
    // keyring, then to the folders in order.
    if let Some(login) = logins
        .into_iter()
        .rev()
        .max_by_key(|login| login.expires_at.unwrap_or(i64::MIN))
    {
        return Ok(login);
    }
    if matches!(missing, Some(Unavailable::KeyringLocked)) {
        return Err(Unavailable::KeyringLocked);
    }
    if damaged {
        return Err(bad());
    }
    if isolated {
        let exists = env.gemini_home.as_ref().is_some_and(|dir| dir.is_dir())
            || dirs.iter().any(|dir| dir.is_dir());
        return Err(if exists {
            Unavailable::NotSignedIn
        } else {
            Unavailable::NotInstalled
        });
    }
    let installed = env.antigravity_dir().is_some_and(|dir| dir.is_dir())
        || dirs.iter().any(|dir| dir.is_dir())
        || env.find_program("agy").is_some();
    Err(match missing {
        Some(why) => why,
        None if installed => Unavailable::NotSignedIn,
        None => Unavailable::NotInstalled,
    })
}

/// `{"token": {"access_token", "expiry"}}`, from the keyring or the file.
/// Nothing else in it is kept.
fn antigravity_login(bytes: &[u8], source: Source) -> Result<Login, Unavailable> {
    let json: Value = serde_json::from_slice(bytes).map_err(|_| {
        Unavailable::Failed("Antigravity's stored sign-in couldn't be read.".to_owned())
    })?;
    let token = json["token"]["access_token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or(Unavailable::NotSignedIn)?;
    Ok(Login {
        token: Secret(token.to_owned()),
        account: None,
        expires_at: json["token"]["expiry"]
            .as_str()
            .and_then(crate::time::parse),
        plan: None,
        tier: None,
        source,
    })
}

fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

fn read_capped(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_FILE_BYTES)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// A JSON login file. A missing file means not signed in, or not installed
/// when its directory is missing too.
fn read_json(path: &Path, dir: &Path, what: &str) -> Result<Value, Unavailable> {
    let bytes = match read_capped(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(if dir.is_dir() {
                Unavailable::NotSignedIn
            } else {
                Unavailable::NotInstalled
            });
        }
        Err(_) => {
            return Err(Unavailable::Failed(format!(
                "{what} file couldn't be read."
            )));
        }
    };
    serde_json::from_slice(&bytes)
        .map_err(|_| Unavailable::Failed(format!("{what} file isn't valid JSON.")))
}

/// The `exp` claim of a JWT, without checking its signature. No other
/// claim is kept.
pub fn jwt_expiry(token: &str) -> Option<i64> {
    let payload = token.split('.').nth(1)?;
    let json: Value = serde_json::from_slice(&base64::decode(payload, Alphabet::UrlSafe)?).ok()?;
    json["exp"]
        .as_i64()
        .or_else(|| json["exp"].as_f64().map(|exp| exp as i64))
}

/// Factory's `base64(iv):base64(tag):base64(ciphertext)`, sealed with
/// AES-256-GCM under a 16-byte nonce. The key is base64 text.
pub fn decrypt_factory(sealed: &[u8], key: &[u8]) -> Option<Vec<u8>> {
    let key = base64::decode(std::str::from_utf8(key).ok()?.trim(), Alphabet::Standard)?;
    let parts = std::str::from_utf8(sealed)
        .ok()?
        .trim()
        .split(':')
        .map(|part| base64::decode(part, Alphabet::Standard))
        .collect::<Option<Vec<_>>>()?;
    let [iv, tag, ciphertext] = parts.as_slice() else {
        return None;
    };
    if tag.len() != 16 {
        return None;
    }
    let cipher = AesGcm::<Aes256, U16>::new_from_slice(&key).ok()?;
    let nonce = Nonce::<U16>::try_from(iv.as_slice()).ok()?;
    let mut message = ciphertext.clone();
    message.extend_from_slice(tag);
    cipher.decrypt(&nonce, message.as_slice()).ok()
}

/// Go's keyring library may store a value as `go-keyring-base64:` and its
/// base64. Other values are stored as they are.
pub fn strip_go_keyring(raw: &[u8]) -> Option<Vec<u8>> {
    const PREFIX: &[u8] = b"go-keyring-base64:";
    match raw.strip_prefix(PREFIX) {
        Some(rest) => base64::decode(std::str::from_utf8(rest).ok()?.trim(), Alphabet::Standard),
        None => Some(raw.to_vec()),
    }
}

/// An item's attributes and its secret.
#[cfg(test)]
type Item = (Vec<(String, String)>, Vec<u8>);

/// A keyring in memory, for tests. It can act locked, and it can act as
/// the macOS Keychain.
#[cfg(test)]
#[derive(Default)]
pub struct MemoryKeyring {
    pub items: Vec<Item>,
    pub locked: bool,
    pub keychain: bool,
    pub no_prompt: bool,
}

#[cfg(test)]
impl MemoryKeyring {
    pub fn with(mut self, attributes: &[(&str, &str)], secret: &[u8]) -> Self {
        let attributes = attributes
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        self.items.push((attributes, secret.to_vec()));
        self
    }
}

#[cfg(test)]
impl Keyring for MemoryKeyring {
    fn find(&self, attributes: &[(&str, &str)]) -> Result<Option<Vec<u8>>, Unavailable> {
        let found = self.items.iter().find(|(item, _)| {
            attributes
                .iter()
                .all(|(k, v)| item.iter().any(|(ik, iv)| ik == k && iv == v))
        });
        match found {
            Some(_) if self.locked => Err(Unavailable::KeyringLocked),
            Some((_, secret)) => Ok(Some(secret.clone())),
            None => Ok(None),
        }
    }

    fn keychain(&self) -> bool {
        self.keychain
    }

    fn no_prompt(&self) -> bool {
        self.no_prompt
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    // Made with Node's crypto module, so the crate under test isn't its
    // own oracle. The token in it is a synthetic JWT.
    const FACTORY_KEY: &str = "AQgPFh0kKzI5QEdOVVxjanF4f4aNlJuiqbC3vsXM09o=";
    const FACTORY_FILE: &str = "//z59vPw7ern5OHe29jV0g==:9GCQma2nO3+ql5WjSqTfEA==:CsTg3T79CGmsYjlFZd00IISUYiwx686lKe57tsiM0xskYaYbhyjm8howAemLCIFT8eEVPxsTOyXRpbeX7f/yxqxL3M6OOsOvEyKbyvpyksWTqeDCUp8MVBDRzvqY3kNmYfzHPLmx0ThH3uzijgb36JOapdRoYuiF8wjqNjPhiauwOUPOP5n9XNQz3etfdy7Qog0H2srHZJmMyU21Nkh2xOiAwfKq2Q0scypH7iumVaFxKXIyN6LReYbmQ1kLek/RPpJtPJcnHweD5JrgLa6eyuZFOV06ix0p00bVpvU=";
    const JWT: &str = "eyJhbGciOiJub25lIn0.eyJleHAiOjE3OTU0NDc4NzAsInN1YiI6InVzZXItZml4dHVyZSIsImVtYWlsIjoiZml4dHVyZS11c2VyQGV4YW1wbGUuaW52YWxpZCJ9.c2ln";
    const FACTORY: [(&str, &str); 2] = [
        ("service", "Factory CLI"),
        ("account", "auth-encryption-key"),
    ];
    const GEMINI: [(&str, &str); 2] = [("service", "gemini"), ("username", "antigravity")];

    /// A temporary home directory.
    struct Home(TempDir);

    impl Home {
        fn new(name: &str) -> Self {
            Home(TempDir::new(&format!("creds-{name}")))
        }

        fn write(&self, relative: &str, text: &str) -> &Self {
            self.0.write(relative, text);
            self
        }

        fn env(&self) -> Env {
            Env {
                home: Some(self.0.path().to_owned()),
                ..Env::default()
            }
        }
    }

    #[test]
    fn a_factory_blob_decrypts_to_its_json() {
        let plain = decrypt_factory(FACTORY_FILE.as_bytes(), FACTORY_KEY.as_bytes()).unwrap();
        let json: Value = serde_json::from_slice(&plain).unwrap();
        assert_eq!(json["access_token"], JWT);
    }

    #[test]
    fn a_tampered_factory_blob_does_not_decrypt() {
        let mut file = FACTORY_FILE.as_bytes().to_vec();
        let last = file.len() - 2;
        file[last] = if file[last] == b'A' { b'B' } else { b'A' };
        assert_eq!(decrypt_factory(&file, FACTORY_KEY.as_bytes()), None);
        assert_eq!(decrypt_factory(b"abc:def", FACTORY_KEY.as_bytes()), None);
    }

    #[test]
    fn a_jwt_gives_only_its_expiry() {
        assert_eq!(jwt_expiry(JWT), Some(1_795_447_870));
        assert_eq!(jwt_expiry("not-a-jwt"), None);
        assert_eq!(jwt_expiry("a.!!!.c"), None);
    }

    #[test]
    fn the_go_keyring_prefix_is_stripped() {
        assert_eq!(strip_go_keyring(b"go-keyring-base64:e30=").unwrap(), b"{}");
        assert_eq!(strip_go_keyring(b"{}").unwrap(), b"{}");
        assert_eq!(strip_go_keyring(b"go-keyring-base64:!"), None);
    }

    #[test]
    fn a_droid_login_comes_from_the_file_and_the_keyring() {
        let home = Home::new("droid");
        home.write(".factory/auth.v2.keyring", FACTORY_FILE);
        let keyring = MemoryKeyring::default().with(&FACTORY, FACTORY_KEY.as_bytes());
        let login = droid(&home.env(), &keyring).unwrap();
        assert_eq!(login.token.expose(), JWT);
        assert_eq!(login.expires_at, Some(1_795_447_870));
        assert_eq!(login.source, Source::EncryptedFile);
    }

    #[test]
    fn a_locked_keyring_is_reported_without_a_prompt() {
        let home = Home::new("locked");
        home.write(".factory/auth.v2.keyring", FACTORY_FILE);
        let keyring = MemoryKeyring {
            locked: true,
            ..MemoryKeyring::default()
        }
        .with(&FACTORY, FACTORY_KEY.as_bytes())
        .with(&GEMINI, b"{}");
        assert_eq!(
            droid(&home.env(), &keyring).unwrap_err(),
            Unavailable::KeyringLocked
        );
        assert_eq!(
            antigravity(&home.env(), &keyring).unwrap_err(),
            Unavailable::KeyringLocked
        );
    }

    #[test]
    fn droid_is_not_installed_without_its_directory() {
        let home = Home::new("no-droid");
        let keyring = MemoryKeyring::default();
        assert_eq!(
            droid(&home.env(), &keyring).unwrap_err(),
            Unavailable::NotInstalled
        );
        home.write(".factory/settings.json", "{}");
        assert_eq!(
            droid(&home.env(), &keyring).unwrap_err(),
            Unavailable::NotSignedIn
        );
        home.write(".factory/auth.v2.file", "x");
        assert!(matches!(
            droid(&home.env(), &keyring),
            Err(Unavailable::Failed(_))
        ));
    }

    /// Sets the mtime of `relative` under `home`, in Unix seconds.
    fn touch(home: &Home, relative: &str, at: i64) {
        crate::tokens::tests::touch(&home.0.path().join(relative), at);
    }

    #[test]
    fn a_droid_file_sign_in_is_decrypted_with_the_key_beside_it() {
        let home = Home::new("droid-file");
        home.write(".factory/auth.v2.file", FACTORY_FILE)
            .write(".factory/auth.v2.key", &format!("{FACTORY_KEY}\n"));
        let login = droid(&home.env(), &MemoryKeyring::default()).unwrap();
        assert_eq!(login.token.expose(), JWT);
        assert_eq!(login.source, Source::File);
        let text = format!("{login:?}");
        assert!(!text.contains(FACTORY_KEY), "{text}");
    }

    #[test]
    fn a_droid_file_sign_in_without_its_key_is_a_failure() {
        let home = Home::new("droid-no-key");
        home.write(".factory/auth.v2.file", FACTORY_FILE);
        let keyring = MemoryKeyring::default().with(&FACTORY, FACTORY_KEY.as_bytes());
        assert!(matches!(
            droid(&home.env(), &keyring),
            Err(Unavailable::Failed(_))
        ));
    }

    #[test]
    fn the_droid_store_written_last_counts() {
        let home = Home::new("droid-newer");
        home.write(".factory/auth.v2.keyring", "damaged")
            .write(".factory/auth.v2.file", FACTORY_FILE)
            .write(".factory/auth.v2.key", FACTORY_KEY);
        let keyring = MemoryKeyring::default().with(&FACTORY, FACTORY_KEY.as_bytes());
        touch(&home, ".factory/auth.v2.keyring", 1_000);
        touch(&home, ".factory/auth.v2.file", 2_000);
        assert_eq!(droid(&home.env(), &keyring).unwrap().source, Source::File);
        // Equal times go to the keyring store, which can't be decrypted.
        touch(&home, ".factory/auth.v2.keyring", 2_000);
        assert!(matches!(
            droid(&home.env(), &keyring),
            Err(Unavailable::Failed(_))
        ));
        home.write(".factory/auth.v2.keyring", FACTORY_FILE)
            .write(".factory/auth.v2.file", "damaged");
        touch(&home, ".factory/auth.v2.keyring", 3_000);
        touch(&home, ".factory/auth.v2.file", 2_000);
        let login = droid(&home.env(), &keyring).unwrap();
        assert_eq!(login.source, Source::EncryptedFile);
    }

    #[test]
    fn a_locked_keyring_stays_locked_when_an_older_file_store_exists() {
        let home = Home::new("droid-locked-file");
        home.write(".factory/auth.v2.keyring", FACTORY_FILE)
            .write(".factory/auth.v2.file", FACTORY_FILE)
            .write(".factory/auth.v2.key", FACTORY_KEY);
        touch(&home, ".factory/auth.v2.file", 1_000);
        touch(&home, ".factory/auth.v2.keyring", 2_000);
        let keyring = MemoryKeyring {
            locked: true,
            ..MemoryKeyring::default()
        }
        .with(&FACTORY, FACTORY_KEY.as_bytes());
        assert_eq!(
            droid(&home.env(), &keyring).unwrap_err(),
            Unavailable::KeyringLocked
        );
    }

    #[test]
    fn a_claude_login_has_its_plan_and_expiry_in_seconds() {
        let home = Home::new("claude");
        home.write(
            ".claude/.credentials.json",
            r#"{"claudeAiOauth":{"accessToken":"tok","expiresAt":1795447870123,"subscriptionType":"max","rateLimitTier":"default_claude_max_20x"}}"#,
        );
        let login = claude(&home.env(), &MemoryKeyring::default()).unwrap();
        assert_eq!(login.token.expose(), "tok");
        assert_eq!(login.expires_at, Some(1_795_447_870));
        assert_eq!(login.plan.as_deref(), Some("max"));
        assert_eq!(login.tier.as_deref(), Some("default_claude_max_20x"));
        assert!(login.expires_within(1_795_447_870, 0));
        assert!(!login.expires_within(1_795_447_869, 0));
    }

    #[test]
    fn claude_without_a_credentials_file_is_not_signed_in() {
        let home = Home::new("claude-empty");
        let none = MemoryKeyring::default();
        let claude = |home: &Home| claude(&home.env(), &none);
        assert_eq!(claude(&home).unwrap_err(), Unavailable::NotInstalled);
        home.write(".claude/settings.json", "{}");
        assert_eq!(claude(&home).unwrap_err(), Unavailable::NotSignedIn);
        home.write(".claude/.credentials.json", "{");
        assert!(matches!(claude(&home), Err(Unavailable::Failed(_))));
    }

    #[test]
    fn a_codex_api_key_sign_in_is_unsupported() {
        let home = Home::new("codex");
        home.write(
            ".codex/auth.json",
            r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk"}"#,
        );
        assert!(matches!(
            codex(&home.env()),
            Err(Unavailable::Unsupported(_))
        ));
        home.write(
            ".codex/auth.json",
            &format!(r#"{{"auth_mode":"chatgpt","tokens":{{"access_token":"{JWT}","account_id":"acct"}}}}"#),
        );
        let login = codex(&home.env()).unwrap();
        assert_eq!(login.account.unwrap().expose(), "acct");
        assert_eq!(login.expires_at, Some(1_795_447_870));
    }

    #[test]
    fn an_antigravity_login_reads_the_go_keyring_item() {
        let home = Home::new("agy");
        let item = r#"{"token":{"access_token":"ya29","expiry":"2026-11-23T15:31:10.123456789+01:00"},"auth_method":"oauth"}"#;
        let encoded = format!("go-keyring-base64:{}", encode(item.as_bytes()));
        let keyring = MemoryKeyring::default().with(&GEMINI, encoded.as_bytes());
        let login = antigravity(&home.env(), &keyring).unwrap();
        assert_eq!(login.token.expose(), "ya29");
        assert_eq!(login.expires_at, Some(1_795_444_270));
        let empty = MemoryKeyring::default();
        assert_eq!(
            antigravity(&home.env(), &empty).unwrap_err(),
            Unavailable::NotInstalled
        );
    }

    const AGY_TOKEN: &str = ".gemini/antigravity-cli/antigravity-oauth-token";

    #[test]
    fn without_a_keyring_item_antigravity_reads_its_token_file() {
        let home = Home::new("agy-file");
        home.write(
            AGY_TOKEN,
            r#"{"token":{"access_token":"ya29-file","refresh_token":"secret-refresh","expiry":"2026-11-23T14:31:10Z"}}"#,
        );
        for keyring in [
            MemoryKeyring::default(),
            MemoryKeyring::default().with(&FACTORY, b"other"),
        ] {
            let login = antigravity(&home.env(), &keyring).unwrap();
            assert_eq!(login.token.expose(), "ya29-file");
            assert_eq!(login.expires_at, Some(1_795_444_270));
            assert_eq!(login.source, Source::File);
            assert!(!format!("{login:?}").contains("secret-refresh"));
        }
        let none = SecretService { address: None };
        assert_eq!(
            antigravity(&home.env(), &none).unwrap().source,
            Source::File
        );
    }

    fn agy_token(access: &str, expiry: &str) -> String {
        format!(r#"{{"token":{{"access_token":"{access}","expiry":"{expiry}"}}}}"#)
    }

    #[test]
    fn the_antigravity_sign_in_that_stays_good_longest_counts() {
        let home = Home::new("agy-both");
        let keyring_item = agy_token("ya29-keyring", "2026-11-23T15:00:00Z");
        let keyring = MemoryKeyring::default().with(&GEMINI, keyring_item.as_bytes());
        home.write(AGY_TOKEN, &agy_token("ya29-file", "2026-11-23T15:00:00Z"));
        let login = antigravity(&home.env(), &keyring).unwrap();
        assert_eq!(
            login.token.expose(),
            "ya29-keyring",
            "a tie goes to the keyring"
        );
        home.write(AGY_TOKEN, &agy_token("ya29-file", "2026-11-23T16:00:00Z"));
        let login = antigravity(&home.env(), &keyring).unwrap();
        assert_eq!(login.token.expose(), "ya29-file");
        assert_eq!(login.source, Source::File);
    }

    #[test]
    fn an_isolated_gemini_home_ignores_the_keyring_and_home_gemini() {
        let home = Home::new("agy-t3");
        // Newer tokens in both the keyring and ~/.gemini must be ignored when
        // GEMINI_HOME points elsewhere.
        home.write(AGY_TOKEN, &agy_token("ya29-plain", "2026-11-25T17:40:51Z"))
            .write(
                "t3/profile/antigravity-acp/antigravity-oauth-token",
                &agy_token("ya29-t3", "2026-11-23T22:42:39.129679963+01:00"),
            );
        let env = Env {
            gemini_home: Some(home.0.path().join("t3/profile")),
            ..home.env()
        };
        let newer_keyring = MemoryKeyring::default().with(
            &GEMINI,
            agy_token("ya29-keyring", "2026-11-26T00:00:00Z").as_bytes(),
        );
        let login = antigravity(&env, &newer_keyring).unwrap();
        assert_eq!(login.token.expose(), "ya29-t3");
        assert_eq!(login.expires_at, Some(1_795_470_159));
        assert_eq!(login.source, Source::File);

        // A locked keyring must not block an isolated profile either.
        let locked = MemoryKeyring {
            locked: true,
            ..MemoryKeyring::default()
        }
        .with(&GEMINI, b"{}");
        assert_eq!(
            antigravity(&env, &locked).unwrap().token.expose(),
            "ya29-t3"
        );

        // Without GEMINI_HOME, the plain agy folder and keyring are read.
        let none = SecretService { address: None };
        let login = antigravity(&home.env(), &none).unwrap();
        assert_eq!(login.token.expose(), "ya29-plain");
    }

    #[test]
    fn an_isolated_gemini_home_without_a_token_never_reports_keyring_errors() {
        let home = Home::new("agy-isolated-empty");
        home.write(AGY_TOKEN, &agy_token("ya29-plain", "2026-11-25T00:00:00Z"))
            .write(".gemini/antigravity/state", "");
        let missing_dir = home.0.path().join("t3/missing");
        let env = Env {
            gemini_home: Some(missing_dir.clone()),
            ..home.env()
        };
        let locked = MemoryKeyring {
            locked: true,
            ..MemoryKeyring::default()
        }
        .with(&GEMINI, b"{}");
        let none = SecretService { address: None };
        assert_eq!(
            antigravity(&env, &locked).unwrap_err(),
            Unavailable::NotInstalled
        );
        assert_eq!(
            antigravity(&env, &none).unwrap_err(),
            Unavailable::NotInstalled
        );
        std::fs::create_dir_all(&missing_dir).unwrap();
        assert_eq!(
            antigravity(&env, &locked).unwrap_err(),
            Unavailable::NotSignedIn
        );
        assert_eq!(
            antigravity(&env, &none).unwrap_err(),
            Unavailable::NotSignedIn
        );
    }

    #[test]
    fn factory_home_overrides_the_default_droid_folder() {
        let home = Home::new("droid-factory-home");
        home.write("alt/auth.v2.file", FACTORY_FILE)
            .write("alt/auth.v2.key", FACTORY_KEY);
        let keyring = MemoryKeyring::default();
        assert_eq!(
            droid(&home.env(), &keyring).unwrap_err(),
            Unavailable::NotInstalled
        );
        let env = Env {
            factory_home: Some(home.0.path().join("alt")),
            ..home.env()
        };
        let login = droid(&env, &keyring).unwrap();
        assert_eq!(login.token.expose(), JWT);
        assert_eq!(login.source, Source::File);
    }

    #[test]
    fn a_damaged_antigravity_file_is_passed_over_for_a_good_one() {
        let home = Home::new("agy-damaged");
        home.write(AGY_TOKEN, "{").write(
            ".gemini/antigravity-acp/antigravity-oauth-token",
            &agy_token("ya29-acp", "2026-11-23T15:00:00Z"),
        );
        let none = SecretService { address: None };
        assert_eq!(
            antigravity(&home.env(), &none).unwrap().token.expose(),
            "ya29-acp"
        );
    }

    #[test]
    fn a_locked_keyring_is_never_passed_over_for_a_file() {
        let home = Home::new("agy-locked-file");
        home.write(AGY_TOKEN, &agy_token("ya29-file", "2026-11-23T16:00:00Z"));
        let locked = MemoryKeyring {
            locked: true,
            ..MemoryKeyring::default()
        }
        .with(&GEMINI, b"{}");
        assert_eq!(
            antigravity(&home.env(), &locked).unwrap_err(),
            Unavailable::KeyringLocked
        );
    }

    #[test]
    fn without_a_keyring_or_a_token_file_antigravity_says_which() {
        let home = Home::new("agy-none");
        let none = SecretService { address: None };
        assert_eq!(
            antigravity(&home.env(), &none).unwrap_err(),
            Unavailable::KeyringMissing
        );
        home.write(AGY_TOKEN, "{");
        assert!(matches!(
            antigravity(&home.env(), &none),
            Err(Unavailable::Failed(_))
        ));
    }

    const UNLOCKED_DESKTOP: KeychainState = KeychainState {
        unlocked: Some(true),
        graphic: Some(true),
    };

    /// An unlocked Keychain in a desktop session, whose `security` is a
    /// shell script with this body.
    fn keychain(home: &Home, body: &str) -> Keychain {
        Keychain {
            program: home.0.script("bin/security", body),
            timeout: Duration::from_secs(5),
            state: Some(UNLOCKED_DESKTOP),
            no_prompt: AtomicBool::new(false),
        }
    }

    #[test]
    fn the_keychain_asks_security_for_the_item_and_drops_its_newline() {
        let home = Home::new("keychain-read");
        let keychain = keychain(
            &home,
            r#"printf '%s\n' "$*" > "$0.args"; echo '{"a": "b c"}'"#,
        );
        let asked = || std::fs::read_to_string(home.0.path().join("bin/security.args")).unwrap();
        let secret = keychain
            .find(&[("service", "Some Service"), ("account", "someone")])
            .unwrap();
        assert_eq!(secret.as_deref(), Some(br#"{"a": "b c"}"#.as_slice()));
        assert_eq!(
            asked(),
            "find-generic-password -s Some Service -a someone -w\n"
        );
        // Go's keyring library calls the account a username.
        keychain.find(&GEMINI).unwrap();
        assert_eq!(
            asked(),
            "find-generic-password -s gemini -a antigravity -w\n"
        );
        keychain.find(&[("service", "gemini")]).unwrap();
        assert_eq!(asked(), "find-generic-password -s gemini -w\n");
        assert!(keychain.keychain());
    }

    #[test]
    fn security_exit_statuses_say_missing_locked_or_failed() {
        let home = Home::new("keychain-status");
        let find = |body: &str| keychain(&home, body).find(&GEMINI);
        assert_eq!(find("exit 44"), Ok(None));
        // Exit 36 means no dialog can show, which counts only when the
        // session itself can't be asked.
        let locked = |graphic: Option<bool>| {
            let keychain = Keychain {
                state: Some(KeychainState {
                    unlocked: Some(true),
                    graphic,
                }),
                ..keychain(&home, "echo no; exit 36")
            };
            assert_eq!(keychain.find(&GEMINI), Err(Unavailable::KeyringLocked));
            keychain.no_prompt()
        };
        assert!(locked(None));
        assert!(!locked(Some(true)));
        let failed = find("echo secret-value; exit 1").unwrap_err();
        assert!(matches!(&failed, Unavailable::Failed(why) if !why.contains("secret-value")));
        assert!(matches!(find("exit 152"), Err(Unavailable::Failed(_))));
        let missing = Keychain {
            program: home.0.path().join("bin/no-such-program"),
            ..keychain(&home, "")
        };
        assert!(matches!(missing.find(&GEMINI), Err(Unavailable::Failed(_))));
    }

    #[test]
    fn a_keychain_that_may_be_locked_where_a_dialog_can_show_never_starts_security() {
        let home = Home::new("keychain-locked");
        let calls = home.0.path().join("bin/security.calls");
        let keychain = |unlocked, graphic| Keychain {
            state: Some(KeychainState { unlocked, graphic }),
            ..keychain(&home, r#"echo called >> "$0.calls"; exit 36"#)
        };
        for (unlocked, graphic) in [
            (Some(false), Some(true)),
            (Some(false), None),
            (None, Some(true)),
            (None, None),
            // Over SSH the lock is known too, so `security` isn't needed.
            (Some(false), Some(false)),
        ] {
            let keychain = keychain(unlocked, graphic);
            let started = Instant::now();
            assert_eq!(keychain.find(&GEMINI), Err(Unavailable::KeyringLocked));
            assert!(started.elapsed() < Duration::from_secs(1));
            assert!(!calls.exists(), "{unlocked:?} {graphic:?}");
            assert_eq!(keychain.no_prompt(), graphic == Some(false));
        }
        // With no dialog possible, an unknown lock is safe to ask about.
        let ssh = keychain(None, Some(false));
        assert_eq!(ssh.find(&GEMINI), Err(Unavailable::KeyringLocked));
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), "called\n");
        assert!(ssh.no_prompt());
    }

    #[test]
    fn a_security_that_does_not_answer_is_stopped_and_counts_as_locked() {
        let home = Home::new("keychain-slow");
        let slow = Keychain {
            timeout: Duration::from_millis(200),
            ..keychain(&home, "exec sleep 30")
        };
        let started = Instant::now();
        assert_eq!(slow.find(&GEMINI), Err(Unavailable::KeyringLocked));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// A memory keyring that acts as the macOS Keychain.
    fn mac() -> MemoryKeyring {
        MemoryKeyring {
            keychain: true,
            ..MemoryKeyring::default()
        }
    }

    fn claude_json(token: &str, expires_ms: i64) -> String {
        format!(
            r#"{{"claudeAiOauth":{{"accessToken":"{token}","expiresAt":{expires_ms},"subscriptionType":"max"}}}}"#
        )
    }

    const CLAUDE_ITEM: [(&str, &str); 2] = [
        ("service", "Claude Code-credentials"),
        ("account", "someone"),
    ];

    fn mac_env(home: &Home) -> Env {
        Env {
            user: Some("someone".to_owned()),
            ..home.env()
        }
    }

    #[test]
    fn on_macos_claude_code_signs_in_from_its_keychain_item() {
        let home = Home::new("claude-keychain");
        let item = claude_json("tok-keychain", 1_795_447_870_000);
        let keychain = mac().with(&CLAUDE_ITEM, item.as_bytes());
        // No `~/.claude` at all: the item alone is a sign-in.
        let login = claude(&mac_env(&home), &keychain).unwrap();
        assert_eq!(login.token.expose(), "tok-keychain");
        assert_eq!(login.expires_at, Some(1_795_447_870));
        assert_eq!(login.plan.as_deref(), Some("max"));
        assert_eq!(login.source, Source::Keyring);
        // Without a login name, the service alone finds it.
        assert!(claude(&home.env(), &keychain).is_ok());
        // Another user's item, or no item, is no sign-in.
        let other = Env {
            user: Some("other".to_owned()),
            ..home.env()
        };
        assert_eq!(
            claude(&other, &keychain).unwrap_err(),
            Unavailable::NotInstalled
        );
        home.write(".claude/settings.json", "{}");
        assert_eq!(
            claude(&mac_env(&home), &mac()).unwrap_err(),
            Unavailable::NotSignedIn
        );
    }

    #[test]
    fn the_claude_sign_in_that_stays_good_longest_counts() {
        let home = Home::new("claude-both");
        let item = claude_json("tok-keychain", 2_000_000);
        let keychain = mac().with(&CLAUDE_ITEM, item.as_bytes());
        let file = |token_expiry: i64| {
            home.write(
                ".claude/.credentials.json",
                &claude_json("tok-file", token_expiry),
            );
            claude(&mac_env(&home), &keychain).unwrap()
        };
        assert_eq!(file(1_000_000).token.expose(), "tok-keychain");
        assert_eq!(
            file(2_000_000).source,
            Source::Keyring,
            "a tie goes to the Keychain"
        );
        assert_eq!(file(3_000_000).token.expose(), "tok-file");
        // A damaged one is passed over for a good one, either way round.
        home.write(".claude/.credentials.json", "{");
        assert_eq!(
            claude(&mac_env(&home), &keychain).unwrap().source,
            Source::Keyring
        );
        home.write(
            ".claude/.credentials.json",
            &claude_json("tok-file", 1_000_000),
        );
        let damaged = mac().with(&CLAUDE_ITEM, b"{");
        assert_eq!(
            claude(&mac_env(&home), &damaged).unwrap().source,
            Source::File
        );
        home.write(".claude/.credentials.json", "{}");
        assert!(matches!(
            claude(&mac_env(&home), &damaged),
            Err(Unavailable::Failed(_))
        ));
    }

    #[test]
    fn a_locked_keychain_is_never_passed_over_for_the_claude_file() {
        let home = Home::new("claude-locked");
        home.write(
            ".claude/.credentials.json",
            &claude_json("tok-file", 3_000_000),
        );
        let locked = MemoryKeyring {
            locked: true,
            ..mac()
        }
        .with(&CLAUDE_ITEM, b"{}");
        assert_eq!(
            claude(&mac_env(&home), &locked).unwrap_err(),
            Unavailable::KeyringLocked
        );
    }

    #[test]
    fn off_macos_claude_code_never_asks_the_keyring() {
        let home = Home::new("claude-linux");
        let item = claude_json("tok-keyring", 2_000_000);
        // A locked keyring with the item would be an error if it were asked.
        let keyring = MemoryKeyring {
            locked: true,
            ..MemoryKeyring::default()
        }
        .with(&CLAUDE_ITEM, item.as_bytes());
        home.write(".claude/settings.json", "{}");
        assert_eq!(
            claude(&mac_env(&home), &keyring).unwrap_err(),
            Unavailable::NotSignedIn
        );
    }

    // What Claude Code 2.1.346 asked `security` for with `CLAUDE_CONFIG_DIR`
    // set to each of these, so the crate under test isn't its own oracle.
    #[test]
    fn each_claude_config_dir_has_its_own_keychain_item() {
        let service = |dir: Option<&str>| {
            claude_service(&Env {
                claude_config_dir: dir.map(PathBuf::from),
                ..Env::default()
            })
        };
        assert_eq!(service(None), "Claude Code-credentials");
        assert_eq!(
            service(Some("/tmp/to11y-oracle/claude-work")),
            "Claude Code-credentials-0ba477c4"
        );
        assert_eq!(
            service(Some("/tmp/to11y-oracle/claude-work/")),
            "Claude Code-credentials-4f7653da"
        );
        assert_eq!(
            service(Some("/tmp/to11y-oracle/årsredovisning")),
            "Claude Code-credentials-808d0ada"
        );
        // A profile never reads the plain item, or another profile's.
        let home = Home::new("claude-config-dir");
        let plain = claude_json("tok-plain", 2_000_000);
        let work = claude_json("tok-work", 1_000_000);
        let keychain = mac().with(&CLAUDE_ITEM, plain.as_bytes()).with(
            &[
                ("service", "Claude Code-credentials-0ba477c4"),
                ("account", "someone"),
            ],
            work.as_bytes(),
        );
        let env = |dir: &str| Env {
            claude_config_dir: Some(PathBuf::from(dir)),
            ..mac_env(&home)
        };
        let login = claude(&env("/tmp/to11y-oracle/claude-work"), &keychain).unwrap();
        assert_eq!(login.token.expose(), "tok-work");
        assert_eq!(
            claude(&env("/tmp/to11y-oracle/claude-other"), &keychain).unwrap_err(),
            Unavailable::NotInstalled
        );
    }

    #[test]
    fn on_macos_an_isolated_gemini_home_reads_the_one_keychain_item() {
        let home = Home::new("agy-t3-mac");
        std::fs::create_dir_all(home.0.path().join("t3/profile/antigravity-acp")).unwrap();
        let env = Env {
            gemini_home: Some(home.0.path().join("t3/profile")),
            ..home.env()
        };
        let item = agy_token("ya29-keychain", "2026-11-23T15:00:00Z");
        let encoded = format!("go-keyring-base64:{}", encode(item.as_bytes()));
        let keychain = mac().with(&GEMINI, encoded.as_bytes());
        let login = antigravity(&env, &keychain).unwrap();
        assert_eq!(login.token.expose(), "ya29-keychain");
        assert_eq!(login.source, Source::Keyring);
        // A token file under the profile still counts when it lasts longer.
        home.write(
            "t3/profile/antigravity-acp/antigravity-oauth-token",
            &agy_token("ya29-t3", "2026-11-23T16:00:00Z"),
        );
        assert_eq!(
            antigravity(&env, &keychain).unwrap().token.expose(),
            "ya29-t3"
        );
        // An empty Keychain leaves the profile as it is elsewhere.
        std::fs::remove_file(
            home.0
                .path()
                .join("t3/profile/antigravity-acp/antigravity-oauth-token"),
        )
        .unwrap();
        assert_eq!(
            antigravity(&env, &mac()).unwrap_err(),
            Unavailable::NotSignedIn
        );
        let locked = MemoryKeyring {
            locked: true,
            ..mac()
        }
        .with(&GEMINI, b"{}");
        assert_eq!(
            antigravity(&env, &locked).unwrap_err(),
            Unavailable::KeyringLocked
        );
    }

    #[test]
    fn where_a_mac_cant_prompt_a_token_file_stands_in_for_the_locked_keychain() {
        let home = Home::new("agy-ssh-mac");
        std::fs::create_dir_all(home.0.path().join(".gemini/antigravity-cli")).unwrap();
        let locked = |no_prompt| {
            MemoryKeyring {
                locked: true,
                no_prompt,
                ..mac()
            }
            .with(&GEMINI, b"{}")
        };
        // Without a token file the lock is still what is wrong.
        assert_eq!(
            antigravity(&home.env(), &locked(true)).unwrap_err(),
            Unavailable::KeyringLocked
        );
        home.write(AGY_TOKEN, &agy_token("ya29-file", "2026-11-23T16:00:00Z"));
        let login = antigravity(&home.env(), &locked(true)).unwrap();
        assert_eq!(login.token.expose(), "ya29-file");
        assert_eq!(login.source, Source::File);
        // In a desktop session agy could prompt, so the lock stands.
        assert_eq!(
            antigravity(&home.env(), &locked(false)).unwrap_err(),
            Unavailable::KeyringLocked
        );
    }

    #[test]
    fn over_ssh_the_antigravity_token_file_is_read_without_starting_security() {
        let home = Home::new("agy-ssh-security");
        home.write(AGY_TOKEN, &agy_token("ya29-file", "2026-11-23T16:00:00Z"));
        let calls = home.0.path().join("bin/security.calls");
        let locked = |graphic| Keychain {
            state: Some(KeychainState {
                unlocked: Some(false),
                graphic: Some(graphic),
            }),
            ..keychain(&home, r#"echo called >> "$0.calls"; exit 36"#)
        };
        let login = antigravity(&home.env(), &locked(false)).unwrap();
        assert_eq!(login.token.expose(), "ya29-file");
        assert_eq!(login.source, Source::File);
        // In a desktop session the lock is reported instead.
        assert_eq!(
            antigravity(&home.env(), &locked(true)).unwrap_err(),
            Unavailable::KeyringLocked
        );
        assert!(!calls.exists());
    }

    const FACTORY_MAC: [(&str, &str); 2] = [
        ("service", "Factory CLI"),
        ("account", "auth-encryption-key-security-cli"),
    ];

    #[test]
    fn on_macos_droid_signs_in_from_its_login_keychain_store() {
        let home = Home::new("droid-mac");
        home.write(".factory/auth.v2.loginkeychain", FACTORY_FILE);
        let keychain = mac().with(&FACTORY_MAC, FACTORY_KEY.as_bytes());
        let login = droid(&home.env(), &keychain).unwrap();
        assert_eq!(login.token.expose(), JWT);
        assert_eq!(login.source, Source::EncryptedFile);
        // The key Droid files itself is never asked for.
        let other_key = mac().with(&FACTORY, FACTORY_KEY.as_bytes());
        assert_eq!(
            droid(&home.env(), &other_key).unwrap_err(),
            Unavailable::NotSignedIn
        );
        // Off macOS that store means nothing.
        let linux = MemoryKeyring::default().with(&FACTORY_MAC, FACTORY_KEY.as_bytes());
        assert_eq!(
            droid(&home.env(), &linux).unwrap_err(),
            Unavailable::NotSignedIn
        );
    }

    #[test]
    fn on_macos_a_newer_store_droid_filed_itself_is_a_failure() {
        let home = Home::new("droid-mac-newer");
        home.write(".factory/auth.v2.loginkeychain", FACTORY_FILE)
            .write(".factory/auth.v2.keyring", FACTORY_FILE);
        let keychain = mac()
            .with(&FACTORY_MAC, FACTORY_KEY.as_bytes())
            .with(&FACTORY, FACTORY_KEY.as_bytes());
        touch(&home, ".factory/auth.v2.loginkeychain", 2_000);
        touch(&home, ".factory/auth.v2.keyring", 1_000);
        assert!(droid(&home.env(), &keychain).is_ok());
        touch(&home, ".factory/auth.v2.keyring", 3_000);
        assert!(matches!(
            droid(&home.env(), &keychain),
            Err(Unavailable::Failed(_))
        ));
        std::fs::remove_file(home.0.path().join(".factory/auth.v2.loginkeychain")).unwrap();
        assert!(matches!(
            droid(&home.env(), &keychain),
            Err(Unavailable::Failed(_))
        ));
    }

    #[test]
    fn secrets_do_not_print() {
        let login = Login {
            token: Secret("tok-secret".to_owned()),
            account: Some(Secret("acct-secret".to_owned())),
            expires_at: None,
            plan: None,
            tier: None,
            source: Source::File,
        };
        let text = format!("{login:?}");
        assert!(
            !text.contains("tok-secret") && !text.contains("acct-secret"),
            "{text}"
        );
    }

    fn encode(bytes: &[u8]) -> String {
        use ::base64::Engine;
        ::base64::engine::general_purpose::STANDARD.encode(bytes)
    }
}
