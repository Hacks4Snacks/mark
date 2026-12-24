use std::time::Duration;

use copilot_sdk::rpc::ModelPolicyState;
use copilot_sdk::{
    Client, ClientMode, ClientOptions, CreateSessionOptions, LogLevel, RuntimeConnection,
    SpawnedProcessOptions,
};
use reqwest::redirect::Policy;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, timeout, timeout_at};

use crate::config::CopilotConfig;

pub(super) const OFFLINE: &str =
    "Cannot reach GitHub Copilot. Check your connection and try again.";
pub(super) const EXPIRED: &str = "GitHub authorization expired. Sign in again.";
const POLICY: &str = "Copilot access was denied. Check your plan and organization policy.";
const QUOTA: &str = "GitHub Copilot usage limit reached. Check your plan or try again later.";
const CONFIG: &str = "Check the GitHub App client ID and enable device flow for the app.";
const RUNTIME: &str =
    "Copilot runtime unavailable. Check MARK_COPILOT_RUNTIME and the SDK version.";

#[derive(Deserialize)]
struct Device {
    device_code: String,
    user_code: String,
    interval: u64,
    expires_in: u64,
}

#[derive(Deserialize)]
struct TokenResponse {
    error: Option<String>,
    interval: Option<u64>,
    access_token: Option<String>,
    expires_in: Option<u64>,
}

impl TokenResponse {
    fn resolve(self, interval: &mut u64) -> Result<Option<(String, Duration)>, &'static str> {
        match self.error.as_deref() {
            Some("authorization_pending") => Ok(None),
            Some("slow_down") => {
                *interval = interval.saturating_add(5).max(self.interval.unwrap_or(0));
                Ok(None)
            }
            Some("access_denied") => Err("GitHub sign-in was denied."),
            Some("expired_token" | "incorrect_device_code") => Err(EXPIRED),
            Some(_) => Err(CONFIG),
            None => {
                let token = self
                    .access_token
                    .filter(|value| !value.is_empty())
                    .ok_or(CONFIG)?;
                let seconds = self.expires_in.unwrap_or(28800).min(28800);
                if seconds == 0 {
                    return Err(EXPIRED);
                }
                Ok(Some((token, Duration::from_secs(seconds))))
            }
        }
    }
}

async fn authorize(
    client_id: &str,
    events: &mpsc::Sender<Value>,
) -> Result<(String, Duration), &'static str> {
    let http = reqwest::Client::builder()
        .user_agent("Mark")
        .https_only(true)
        .redirect(Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| OFFLINE)?;
    let device: Device = http
        .post("https://github.com/login/device/code")
        .header("Accept", "application/json")
        .form(&[("client_id", client_id)])
        .send()
        .await
        .map_err(|_| OFFLINE)?
        .json()
        .await
        .map_err(|_| CONFIG)?;
    let expires = Instant::now() + Duration::from_secs(device.expires_in.min(900));
    let mut interval = device.interval.max(1);
    events
        .send(json!({"type":"device", "user_code":device.user_code}))
        .await
        .map_err(|_| EXPIRED)?;
    timeout_at(expires, async {
        loop {
            sleep(Duration::from_secs(interval.min(901))).await;
            let response: TokenResponse = http
                .post("https://github.com/login/oauth/access_token")
                .header("Accept", "application/json")
                .form(&[
                    ("client_id", client_id),
                    ("device_code", device.device_code.as_str()),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ])
                .send()
                .await
                .map_err(|_| OFFLINE)?
                .json()
                .await
                .map_err(|_| OFFLINE)?;
            if let Some(access) = response.resolve(&mut interval)? {
                return Ok(access);
            }
        }
    })
    .await
    .map_err(|_| EXPIRED)?
}

pub(super) fn sanitize(error: copilot_sdk::Error) -> &'static str {
    failure(error.message().unwrap_or_default())
}

pub(super) fn failure(message: &str) -> &'static str {
    let text = message.to_ascii_lowercase();
    let contains = |terms: &[&str]| terms.iter().any(|term| text.contains(term));
    if contains(&[
        "quota",
        "rate_limit",
        "rate limit",
        "429",
        "usage limit",
        "402",
    ]) {
        QUOTA
    } else if contains(&[
        "401",
        "unauthenticated",
        "not authenticated",
        "unauthorized",
        "expired",
    ]) {
        EXPIRED
    } else if contains(&[
        "denied",
        "policy",
        "forbidden",
        "403",
        "subscription",
        "entitlement",
    ]) {
        POLICY
    } else if contains(&[
        "connect",
        "offline",
        "timeout",
        "network",
        "dns",
        "fetch failed",
    ]) {
        OFFLINE
    } else {
        "GitHub Copilot could not complete the request. Try again or start a new chat."
    }
}

pub(super) struct Account {
    pub client: Client,
    pub home: tempfile::TempDir,
    pub expires: Instant,
    pub login: String,
    pub plan: String,
    pub remaining: Option<f64>,
}

impl Drop for Account {
    fn drop(&mut self) {
        self.client.force_stop();
    }
}

pub(super) fn options() -> CreateSessionOptions {
    CreateSessionOptions::default()
        .with_model("auto")
        .with_permissions(|policy| policy.deny_all_permissions())
        .with_tools(|tools| tools.with_available_tools(Vec::<String>::new()))
        .with_github(|github| {
            github
                .with_telemetry_enabled(false)
                .with_fetch_managed_settings(true)
        })
        .with_events(|events| events.with_streaming(true))
}

impl Account {
    pub async fn connect(
        cfg: &CopilotConfig,
        events: &mpsc::Sender<Value>,
    ) -> Result<Self, &'static str> {
        let (token, lifetime) = authorize(&cfg.client_id, events).await?;
        let expires = Instant::now() + lifetime;
        let home = tempfile::tempdir().map_err(|_| RUNTIME)?;
        let process = SpawnedProcessOptions::new()
            .with_program(cfg.runtime.clone())
            .with_working_directory(home.path())
            .with_env([("HOME", home.path()), ("USERPROFILE", home.path())])
            .with_owned(|owned| owned.with_base_directory(home.path()));
        let settings = ClientOptions::new(ClientMode::Empty)
            .with_runtime(RuntimeConnection::SpawnedStdio(process))
            .with_observability(|options| {
                options
                    .with_disable_client_telemetry(true)
                    .with_log_level(LogLevel::None)
            })
            .with_github(|github| github.with_use_logged_in_user(false).with_token(token));
        timeout(Duration::from_secs(45), async move {
            let client = Client::start(settings).await.map_err(|_| RUNTIME)?;
            let session = client
                .create_session(options().with_working_directory(home.path()))
                .await
                .map_err(sanitize)?;
            let status = session
                .rpc()
                .git_hub_auth()
                .get_status()
                .await
                .map_err(sanitize)?;
            if !status.is_authenticated {
                return Err(EXPIRED);
            }
            let login = status
                .login
                .filter(|name| !name.is_empty())
                .ok_or(EXPIRED)?;
            let plan = status
                .copilot_plan
                .filter(|name| !matches!(name.as_str(), "" | "none" | "unknown"))
                .ok_or(POLICY)?;
            let models = client.list_models().await.map_err(sanitize)?;
            if !models.iter().any(|model| {
                model.policy.as_ref().is_none_or(|policy| {
                    matches!(
                        policy.state,
                        ModelPolicyState::Enabled | ModelPolicyState::Unconfigured
                    )
                })
            }) {
                return Err(POLICY);
            }
            let quota = client.rpc().account().get_quota().await.map_err(sanitize)?;
            let chat = quota
                .quota_snapshots
                .get("chat")
                .filter(|snapshot| !snapshot.is_unlimited_entitlement);
            if chat.is_some_and(|snapshot| {
                snapshot.remaining_percentage <= 0.0
                    && !snapshot.usage_allowed_with_exhausted_quota
                    && !snapshot.overage_allowed_with_exhausted_quota
            }) {
                return Err(QUOTA);
            }
            session.disconnect().await.map_err(sanitize)?;
            Ok(Self {
                client,
                home,
                expires,
                login,
                plan,
                remaining: chat.map(|snapshot| snapshot.remaining_percentage),
            })
        })
        .await
        .map_err(|_| OFFLINE)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_flow_backoff_denials_and_expiry() {
        let mut interval = 5;
        let mut response = |value| {
            serde_json::from_value::<TokenResponse>(value)
                .unwrap()
                .resolve(&mut interval)
        };
        assert_eq!(response(json!({"error":"authorization_pending"})), Ok(None));
        assert_eq!(
            response(json!({"error":"slow_down","interval":12})),
            Ok(None)
        );
        assert!(response(json!({"error":"access_denied"})).is_err());
        assert_eq!(response(json!({"error":"expired_token"})), Err(EXPIRED));
        assert_eq!(
            response(json!({"access_token":"synthetic", "expires_in":60})),
            Ok(Some(("synthetic".into(), Duration::from_secs(60))))
        );
        assert_eq!(interval, 12);
    }

    #[test]
    fn no_tools_before_approval_or_raw_provider_errors() {
        let config = options();
        assert!(config.tools.available_tools.unwrap().is_empty());
        assert!(config.tools.definitions.is_none());
        assert_eq!(config.events.streaming, Some(true));
        assert_eq!(failure("403 policy private details"), POLICY);
        assert_eq!(failure("429 quota private details"), QUOTA);
        assert_eq!(failure("401 private details"), EXPIRED);
        assert!(!failure("other private details").contains("private"));
    }
}
