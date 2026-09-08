use std::{
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use uuid::Uuid;

use crate::{
    error::{Error, Result},
    event::ProgressEvent,
    session,
};

const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const AUTH_BASE: &str = "https://auth.openai.com";
const DEVICE_URL: &str = "https://auth.openai.com/codex/device";
const DEVICE_CALLBACK: &str = "https://auth.openai.com/deviceauth/callback";

#[derive(Clone, Debug)]
pub struct CodexAccess {
    pub access_token: String,
    pub account_id: Option<String>,
}

pub fn codex_home() -> Result<PathBuf> {
    match std::env::var_os("CODEX_HOME") {
        Some(path) => Ok(PathBuf::from(path)),
        None => {
            let home = std::env::var_os("HOME")
                .ok_or_else(|| Error::Message("neither CODEX_HOME nor HOME is set".into()))?;
            Ok(PathBuf::from(home).join(".codex"))
        }
    }
}

pub async fn access() -> Result<CodexAccess> {
    let home = codex_home()?;
    let path = home.join("auth.json");
    let _lock = AuthLock::acquire(&home.join("auth.json.lm.lock")).await?;
    let bytes = std::fs::read(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Error::Message(
                "Codex OAuth credentials were not found; run `lm auth login codex`".into(),
            )
        } else {
            Error::io("read", &path, error)
        }
    })?;
    let mut document: Value = serde_json::from_slice(&bytes).map_err(|error| {
        Error::Message(format!(
            "invalid Codex credentials {}: {error}",
            path.display()
        ))
    })?;
    validate_auth_mode(&document)?;

    if should_refresh(&document) {
        refresh(&mut document).await?;
        save_auth(&home, &path, &document)?;
    }
    extract_access(&document)
}

pub async fn login(progress: &UnboundedSender<ProgressEvent>) -> Result<()> {
    let client = http_client()?;
    let response = client
        .post(format!("{AUTH_BASE}/api/accounts/deviceauth/usercode"))
        .json(&json!({ "client_id": CLIENT_ID }))
        .send()
        .await
        .map_err(|error| Error::Message(format!("start Codex login: {error}")))?;
    if !response.status().is_success() {
        return Err(Error::Message(format!(
            "start Codex login: server returned {}",
            response.status()
        )));
    }
    let code: DeviceCode = response
        .json()
        .await
        .map_err(|error| Error::Message(format!("decode Codex login response: {error}")))?;
    let interval = code.interval.parse::<u64>().unwrap_or(5).clamp(1, 30);

    let _ = progress.send(ProgressEvent::AuthDeviceCode {
        url: DEVICE_URL.to_owned(),
        code: code.user_code.clone(),
    });
    let _ = progress.send(ProgressEvent::AuthWaiting);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15 * 60);
    let authorization = loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(Error::Message(
                "Codex login timed out after 15 minutes".into(),
            ));
        }
        tokio::time::sleep(Duration::from_secs(interval)).await;
        let response = client
            .post(format!("{AUTH_BASE}/api/accounts/deviceauth/token"))
            .json(&json!({
                "device_auth_id": code.device_auth_id,
                "user_code": code.user_code,
            }))
            .send()
            .await
            .map_err(|error| Error::Message(format!("poll Codex login: {error}")))?;
        if response.status() == StatusCode::FORBIDDEN || response.status() == StatusCode::NOT_FOUND
        {
            continue;
        }
        if !response.status().is_success() {
            let status = response.status();
            let body = response.json::<Value>().await.unwrap_or(Value::Null);
            let pending = body
                .get("error")
                .and_then(Value::as_str)
                .is_some_and(|error| {
                    matches!(error, "deviceauth_authorization_pending" | "slow_down")
                });
            if pending {
                continue;
            }
            return Err(Error::Message(format!(
                "poll Codex login: server returned {status}"
            )));
        }
        break response
            .json::<DeviceAuthorization>()
            .await
            .map_err(|error| Error::Message(format!("decode Codex authorization: {error}")))?;
    };

    let response = client
        .post(format!("{AUTH_BASE}/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", CLIENT_ID),
            ("code", authorization.authorization_code.as_str()),
            ("code_verifier", authorization.code_verifier.as_str()),
            ("redirect_uri", DEVICE_CALLBACK),
        ])
        .send()
        .await
        .map_err(|error| Error::Message(format!("complete Codex login: {error}")))?;
    if !response.status().is_success() {
        return Err(Error::Message(format!(
            "complete Codex login: server returned {}",
            response.status()
        )));
    }
    let tokens: TokenResponse = response
        .json()
        .await
        .map_err(|error| Error::Message(format!("decode Codex tokens: {error}")))?;
    let access_token = tokens
        .access_token
        .ok_or_else(|| Error::Message("Codex login returned no access token".into()))?;
    let refresh_token = tokens
        .refresh_token
        .ok_or_else(|| Error::Message("Codex login returned no refresh token".into()))?;
    let account_id = tokens
        .id_token
        .as_deref()
        .and_then(account_id_claim)
        .or_else(|| account_id_claim(&access_token));

    let home = codex_home()?;
    let path = home.join("auth.json");
    let _lock = AuthLock::acquire(&home.join("auth.json.lm.lock")).await?;
    let mut document = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let object = document.as_object_mut().expect("checked object");
    object.insert("auth_mode".into(), Value::String("chatgpt".into()));
    object.insert("OPENAI_API_KEY".into(), Value::Null);
    object.insert(
        "tokens".into(),
        json!({
            "id_token": tokens.id_token,
            "access_token": access_token,
            "refresh_token": refresh_token,
            "account_id": account_id,
        }),
    );
    object.insert("last_refresh".into(), Value::String(session::now()));
    save_auth(&home, &path, &document)
}

fn validate_auth_mode(document: &Value) -> Result<()> {
    if let Some(mode) = document.get("auth_mode").and_then(Value::as_str)
        && mode != "chatgpt"
    {
        return Err(Error::Message(format!(
            "Codex credentials use unsupported auth mode {mode:?}; OAuth requires `chatgpt`"
        )));
    }
    Ok(())
}

fn extract_access(document: &Value) -> Result<CodexAccess> {
    let tokens = document
        .get("tokens")
        .and_then(Value::as_object)
        .ok_or_else(|| Error::Message("Codex credentials contain no OAuth tokens".into()))?;
    let access_token = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Error::Message("Codex credentials contain no access token".into()))?
        .to_owned();
    let account_id = tokens
        .get("account_id")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            tokens
                .get("id_token")
                .and_then(Value::as_str)
                .and_then(account_id_claim)
        })
        .or_else(|| account_id_claim(&access_token));
    Ok(CodexAccess {
        access_token,
        account_id,
    })
}

fn should_refresh(document: &Value) -> bool {
    let access = document
        .pointer("/tokens/access_token")
        .and_then(Value::as_str);
    if let Some(expiry) = access.and_then(expiry_claim) {
        return expiry <= Utc::now().timestamp() + 5 * 60;
    }
    let last_refresh = document
        .get("last_refresh")
        .and_then(Value::as_str)
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|time| time.with_timezone(&Utc));
    last_refresh.is_none_or(|time| Utc::now() - time >= ChronoDuration::days(8))
}

async fn refresh(document: &mut Value) -> Result<()> {
    let refresh_token = document
        .pointer("/tokens/refresh_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Error::Message("Codex OAuth token expired and no refresh token is available; run `lm auth login codex`".into()))?
        .to_owned();
    let response = http_client()?
        .post(format!("{AUTH_BASE}/oauth/token"))
        .json(&json!({
            "client_id": CLIENT_ID,
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
        }))
        .send()
        .await
        .map_err(|error| Error::Message(format!("refresh Codex login: {error}")))?;
    if !response.status().is_success() {
        return Err(Error::Message(format!(
            "refresh Codex login: server returned {}; run `lm auth login codex`",
            response.status()
        )));
    }
    let replacement: TokenResponse = response
        .json()
        .await
        .map_err(|error| Error::Message(format!("decode refreshed Codex tokens: {error}")))?;
    let tokens = document
        .get_mut("tokens")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| Error::Message("Codex credentials contain no OAuth tokens".into()))?;
    if let Some(value) = replacement.access_token {
        tokens.insert("access_token".into(), Value::String(value));
    }
    if let Some(value) = replacement.refresh_token {
        tokens.insert("refresh_token".into(), Value::String(value));
    }
    if let Some(value) = replacement.id_token {
        if let Some(account) = account_id_claim(&value) {
            tokens.insert("account_id".into(), Value::String(account));
        }
        tokens.insert("id_token".into(), Value::String(value));
    }
    document
        .as_object_mut()
        .ok_or_else(|| Error::Message("Codex credentials are not a JSON object".into()))?
        .insert("last_refresh".into(), Value::String(session::now()));
    Ok(())
}

fn expiry_claim(token: &str) -> Option<i64> {
    jwt_claims(token)?.get("exp")?.as_i64()
}

fn account_id_claim(token: &str) -> Option<String> {
    let claims = jwt_claims(token)?;
    claims
        .pointer("/https:~1~1api.openai.com~1auth/chatgpt_account_id")
        .or_else(|| claims.get("https://api.openai.com/auth.chatgpt_account_id"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

fn jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(format!("lm/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|error| Error::Message(format!("build HTTP client: {error}")))
}

fn save_auth(home: &Path, path: &Path, document: &Value) -> Result<()> {
    std::fs::create_dir_all(home).map_err(|error| Error::io("create", home, error))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| Error::io("set permissions on", home, error))?;
    }
    let temporary = home.join(format!(".auth.{}.tmp", Uuid::new_v4()));
    let encoded = serde_json::to_vec_pretty(document)
        .map_err(|error| Error::Message(format!("serialize Codex credentials: {error}")))?;
    let result = (|| {
        std::fs::write(&temporary, encoded)
            .map_err(|error| Error::io("write", &temporary, error))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))
                .map_err(|error| Error::io("set permissions on", &temporary, error))?;
        }
        File::open(&temporary)
            .and_then(|file| file.sync_all())
            .map_err(|error| Error::io("flush", &temporary, error))?;
        std::fs::rename(&temporary, path).map_err(|error| Error::io("replace", path, error))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

#[derive(Deserialize)]
struct DeviceCode {
    device_auth_id: String,
    user_code: String,
    interval: String,
}

#[derive(Deserialize)]
struct DeviceAuthorization {
    authorization_code: String,
    code_verifier: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    id_token: Option<String>,
}

struct AuthLock(File);

impl AuthLock {
    async fn acquire(path: &Path) -> Result<Self> {
        use std::os::fd::AsRawFd;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| Error::io("create", parent, error))?;
        }
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let file = options
            .open(path)
            .map_err(|error| Error::io("open", path, error))?;
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Self(file));
            }
            let error = std::io::Error::last_os_error();
            match error.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                _ => return Err(Error::io("lock", path, error)),
            }
        }
    }
}

impl Drop for AuthLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(claims: Value) -> String {
        format!(
            "header.{}.signature",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
        )
    }

    #[test]
    fn extracts_codex_account_claim() {
        let jwt = token(json!({
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "account-123"
            }
        }));
        assert_eq!(account_id_claim(&jwt).as_deref(), Some("account-123"));
    }

    #[test]
    fn refreshes_tokens_near_expiry() {
        let jwt = token(json!({ "exp": Utc::now().timestamp() + 60 }));
        let document = json!({ "tokens": { "access_token": jwt } });
        assert!(should_refresh(&document));
    }
}
