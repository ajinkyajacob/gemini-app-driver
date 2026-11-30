use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;

use crate::driver::cdp::{
    CdpBackend, assert_port_available, is_cdp_alive, list_targets, wait_for_cdp,
};
use crate::driver::uia::{UiaBackend, is_uia_alive, wait_for_uia};
use crate::driver::{
    AddToNotebookResult, AskOptions, AskResult, AttachResult, AuthStatusResult, ConversationsResult,
    DeleteNotebookResult, GeminiDriver, LoginResult, ModeResult, ModelsResult, NewChatResult,
    NewNotebookResult, NotebookChatsResult, NotebooksResult, OpenConversationResult,
    OpenNotebookChatResult, OpenNotebookResult, PageSnapshot, RenameNotebookResult,
    ScreenshotSaved, SetModelResult, SetToolResult, StopResult, ThinkingInfo, ToolsResult,
    TranscriptResult,
};
use crate::error::{AuthState, DriverError, Result};
use crate::guard::{GuardState, GuardStatus, apply_guard_for, guard_status_for, restore_guard_for};
use crate::pacing::{PacingConfig, PacingInfo, pacing_info};
use crate::paths::{InstallInfo, resolve_install};
use crate::process::{
    Transport, ensure_clean_asar_for_integrity, is_running, launch_cdp, launch_normal, launch_uia,
    quit_app, resolve_transport,
};

pub enum AnyDriver {
    Cdp(GeminiDriver<CdpBackend>),
    Uia(GeminiDriver<UiaBackend>),
}

impl AnyDriver {
    pub fn create(transport: Transport, port: u16, log: Arc<dyn Fn(&str) + Send + Sync>) -> Self {
        let pacing = PacingConfig::from_env();
        match transport {
            Transport::Cdp => Self::Cdp(GeminiDriver::new(CdpBackend::new(port), pacing, log)),
            Transport::Uia => Self::Uia(GeminiDriver::new(UiaBackend::new(), pacing, log)),
        }
    }

    pub async fn snapshot(&self) -> Result<PageSnapshot> {
        match self {
            Self::Cdp(d) => d.snapshot().await,
            Self::Uia(d) => d.snapshot().await,
        }
    }

    pub async fn auth_status(&self) -> Result<AuthStatusResult> {
        match self {
            Self::Cdp(d) => d.auth_status().await,
            Self::Uia(d) => d.auth_status().await,
        }
    }

    pub async fn login(&self, timeout_ms: u64) -> Result<LoginResult> {
        match self {
            Self::Cdp(d) => d.login(timeout_ms).await,
            Self::Uia(d) => d.login(timeout_ms).await,
        }
    }

    pub async fn ask(&self, prompt: &str, opts: AskOptions) -> Result<AskResult> {
        match self {
            Self::Cdp(d) => d.ask(prompt, opts).await,
            Self::Uia(d) => d.ask(prompt, opts).await,
        }
    }

    pub async fn new_chat(&self, mode: Option<&str>) -> Result<NewChatResult> {
        match self {
            Self::Cdp(d) => d.new_chat(mode).await,
            Self::Uia(d) => d.new_chat(mode).await,
        }
    }

    pub async fn set_mode(&self, mode: &str) -> Result<ModeResult> {
        match self {
            Self::Cdp(d) => d.set_mode(mode).await,
            Self::Uia(d) => d.set_mode(mode).await,
        }
    }

    pub async fn models(&self) -> Result<ModelsResult> {
        match self {
            Self::Cdp(d) => d.models().await,
            Self::Uia(d) => d.models().await,
        }
    }

    pub async fn set_model(&self, name: &str) -> Result<SetModelResult> {
        match self {
            Self::Cdp(d) => d.set_model(name).await,
            Self::Uia(d) => d.set_model(name).await,
        }
    }

    pub async fn thinking(&self) -> Result<ThinkingInfo> {
        match self {
            Self::Cdp(d) => d.thinking().await,
            Self::Uia(d) => d.thinking().await,
        }
    }

    pub async fn set_thinking(&self, level: &str) -> Result<ThinkingInfo> {
        match self {
            Self::Cdp(d) => d.set_thinking(level).await,
            Self::Uia(d) => d.set_thinking(level).await,
        }
    }

    pub async fn tools(&self) -> Result<ToolsResult> {
        match self {
            Self::Cdp(d) => d.tools().await,
            Self::Uia(d) => d.tools().await,
        }
    }

    pub async fn set_tool(&self, name: &str, enabled: bool) -> Result<SetToolResult> {
        match self {
            Self::Cdp(d) => d.set_tool(name, enabled).await,
            Self::Uia(d) => d.set_tool(name, enabled).await,
        }
    }

    pub async fn attach(&self, paths: &[PathBuf]) -> Result<AttachResult> {
        match self {
            Self::Cdp(d) => d.attach(paths).await,
            Self::Uia(d) => d.attach(paths).await,
        }
    }

    pub async fn transcript(&self) -> Result<TranscriptResult> {
        match self {
            Self::Cdp(d) => d.transcript().await,
            Self::Uia(d) => d.transcript().await,
        }
    }

    pub async fn conversations(&self, limit: usize) -> Result<ConversationsResult> {
        match self {
            Self::Cdp(d) => d.conversations(limit).await,
            Self::Uia(d) => d.conversations(limit).await,
        }
    }

    pub async fn open_conversation(&self, query: &str) -> Result<OpenConversationResult> {
        match self {
            Self::Cdp(d) => d.open_conversation(query).await,
            Self::Uia(d) => d.open_conversation(query).await,
        }
    }

    pub async fn notebooks(&self, limit: usize) -> Result<NotebooksResult> {
        match self {
            Self::Cdp(d) => d.notebooks(limit).await,
            Self::Uia(d) => d.notebooks(limit).await,
        }
    }

    pub async fn open_notebook(&self, query: &str) -> Result<OpenNotebookResult> {
        match self {
            Self::Cdp(d) => d.open_notebook(query).await,
            Self::Uia(d) => d.open_notebook(query).await,
        }
    }

    pub async fn notebook_chats(&self) -> Result<NotebookChatsResult> {
        match self {
            Self::Cdp(d) => d.notebook_chats().await,
            Self::Uia(d) => d.notebook_chats().await,
        }
    }

    pub async fn open_notebook_chat(&self, title: &str) -> Result<OpenNotebookChatResult> {
        match self {
            Self::Cdp(d) => d.open_notebook_chat(title).await,
            Self::Uia(d) => d.open_notebook_chat(title).await,
        }
    }

    pub async fn new_notebook(&self, name: &str) -> Result<NewNotebookResult> {
        match self {
            Self::Cdp(d) => d.new_notebook(name).await,
            Self::Uia(d) => d.new_notebook(name).await,
        }
    }

    pub async fn rename_notebook(&self, name: &str) -> Result<RenameNotebookResult> {
        match self {
            Self::Cdp(d) => d.rename_notebook(name).await,
            Self::Uia(d) => d.rename_notebook(name).await,
        }
    }

    pub async fn delete_notebook(&self) -> Result<DeleteNotebookResult> {
        match self {
            Self::Cdp(d) => d.delete_notebook().await,
            Self::Uia(d) => d.delete_notebook().await,
        }
    }

    pub async fn add_to_notebook(
        &self,
        notebook: &str,
        conversation: Option<&str>,
    ) -> Result<AddToNotebookResult> {
        match self {
            Self::Cdp(d) => d.add_to_notebook(notebook, conversation).await,
            Self::Uia(d) => d.add_to_notebook(notebook, conversation).await,
        }
    }

    pub async fn stop(&self) -> Result<StopResult> {
        match self {
            Self::Cdp(d) => d.stop().await,
            Self::Uia(d) => d.stop().await,
        }
    }

    pub async fn screenshot_buffer(&self) -> Result<Vec<u8>> {
        match self {
            Self::Cdp(d) => d.screenshot_buffer().await,
            Self::Uia(d) => d.screenshot_buffer().await,
        }
    }

    pub async fn screenshot_to(&self, target: &Path) -> Result<ScreenshotSaved> {
        match self {
            Self::Cdp(d) => d.screenshot_to(target).await,
            Self::Uia(d) => d.screenshot_to(target).await,
        }
    }

    pub fn dispose(&self) {
        match self {
            Self::Cdp(d) => d.dispose(),
            Self::Uia(d) => d.dispose(),
        }
    }
}

pub struct EnsureSession {
    pub transport: Transport,
    pub port: u16,
    pub restarted: bool,
    pub install: InstallInfo,
    pub guard: GuardStatus,
    pub auth: AuthState,
    pub url: Option<String>,
}

pub struct SetupSession {
    pub transport: Transport,
    pub port: u16,
    pub install: InstallInfo,
    pub guard: GuardStatus,
    pub auth: AuthState,
    pub url: Option<String>,
}

pub struct RestoreSession {
    pub changed: bool,
    pub state: GuardState,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusAuthSummary {
    pub state: AuthState,
    pub account: Option<String>,
    pub url: Option<String>,
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusPageSummary {
    pub url: String,
    pub conversation_id: Option<String>,
    pub notebook_id: Option<String>,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub mode_options: Vec<String>,
    pub streaming: bool,
    pub messages: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub composer_empty: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusReport {
    pub installed_version: String,
    pub install_root: PathBuf,
    pub transport: Transport,
    pub integrity_protected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patched: Option<bool>,
    pub guard_state: GuardState,
    pub running: bool,
    pub cdp: bool,
    pub uia: bool,
    pub port: u16,
    pub pacing: PacingInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<StatusAuthSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<StatusPageSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_error: Option<String>,
}

pub async fn collect_status(
    port: u16,
    include_patched: bool,
    include_composer_empty: bool,
    log: Arc<dyn Fn(&str) + Send + Sync>,
) -> Result<StatusReport> {
    let install = resolve_install()?;
    let guard = guard_status_for(&install)?;
    let transport = resolve_transport(&guard);
    let running = is_running();
    let cdp = if transport == Transport::Cdp {
        is_cdp_alive(port).await
    } else {
        false
    };
    let uia = if running { is_uia_alive().await } else { false };
    let active_transport = if cdp {
        Transport::Cdp
    } else if uia {
        Transport::Uia
    } else {
        transport
    };

    let mut report = StatusReport {
        installed_version: install.version.clone(),
        install_root: install.root.clone(),
        transport: active_transport,
        integrity_protected: guard.integrity_protected,
        patched: if include_patched {
            Some(guard.state == GuardState::Patched)
        } else {
            None
        },
        guard_state: guard.state,
        running,
        cdp,
        uia,
        port,
        pacing: pacing_info(),
        auth: None,
        page: None,
        page_error: None,
    };

    if !cdp && !uia {
        return Ok(report);
    }

    let driver = AnyDriver::create(if cdp { Transport::Cdp } else { Transport::Uia }, port, log);
    let auth = match driver.auth_status().await {
        Ok(a) => a,
        Err(err) => AuthStatusResult {
            state: AuthState::Unknown,
            url: None,
            targets: Vec::new(),
            account: None,
            conversation_id: None,
            composer_ready: false,
            hint: Some(err.to_string()),
        },
    };
    let auth_state = auth.state.clone();
    report.auth = Some(StatusAuthSummary {
        state: auth.state,
        account: auth.account,
        url: auth.url,
        hint: auth.hint,
    });

    if auth_state == AuthState::SignedIn {
        match driver.snapshot().await {
            Ok(snap) => {
                report.page = Some(StatusPageSummary {
                    url: snap.url,
                    conversation_id: snap.conversation_id,
                    notebook_id: snap.notebook_id,
                    model: snap.model,
                    mode: snap.mode,
                    mode_options: snap.mode_options,
                    streaming: snap.streaming,
                    messages: snap.messages.len(),
                    composer_empty: if include_composer_empty {
                        snap.editor_empty
                    } else {
                        None
                    },
                });
            }
            Err(err) => {
                if include_patched {
                    report.page_error = Some(err.to_string());
                }
            }
        }
    }
    driver.dispose();
    Ok(report)
}

async fn get_cdp_auth_state(port: u16) -> (AuthState, Option<String>) {
    match list_targets(port).await {
        Ok(targets) => {
            let classified = crate::driver::cdp::classify_targets(targets);
            let state = crate::driver::cdp::auth_from_targets(&classified);
            let url = classified
                .gemini
                .or(classified.sign_in)
                .or(classified.accounts)
                .map(|t| t.url);
            (state, url)
        }
        Err(_) => (AuthState::Unreachable, None),
    }
}

async fn get_uia_auth_state() -> (AuthState, Option<String>) {
    let backend = UiaBackend::new();
    let res = match backend.auth_snapshot().await {
        Ok(snap) => (snap.state, snap.url),
        Err(_) => (AuthState::Unreachable, None),
    };
    use crate::driver::TransportBackend;
    backend.dispose();
    res
}

pub async fn ensure_driver<F>(port: u16, restart: bool, mut log: F) -> Result<EnsureSession>
where
    F: FnMut(&str),
{
    let install = resolve_install()?;
    let guard = guard_status_for(&install)?;
    let transport = resolve_transport(&guard);

    if transport != Transport::Uia && is_cdp_alive(port).await {
        let (auth, url) = get_cdp_auth_state(port).await;
        return Ok(EnsureSession {
            transport: Transport::Cdp,
            port,
            restarted: false,
            install,
            guard,
            auth,
            url,
        });
    }

    if transport == Transport::Uia {
        ensure_clean_asar_for_integrity(&install, &guard, &mut log).await?;
        let (live_state, live_url) = get_uia_auth_state().await;
        if live_state == AuthState::SignedIn || live_state == AuthState::SignInRequired {
            return Ok(EnsureSession {
                transport: Transport::Uia,
                port,
                restarted: false,
                guard: guard_status_for(&install)?,
                install,
                auth: live_state,
                url: live_url,
            });
        }

        if !restart {
            return Err(DriverError::Process(
                "Gemini desktop window is not ready for UIA. Run \"setup\" to start Gemini."
                    .to_string(),
            ));
        }

        if is_running() {
            // The app is already up; a fresh launch would spawn another window that
            // steals focus (and can race a batch that is already running). Wait for the
            // existing window to become automatable instead.
            if let Ok((auth, url)) = wait_for_uia(8_000).await {
                return Ok(EnsureSession {
                    transport: Transport::Uia,
                    port,
                    restarted: false,
                    guard: guard_status_for(&install)?,
                    install,
                    auth,
                    url,
                });
            }
            log("restarting Gemini with UI Automation enabled");
            quit_app(Duration::from_secs(15)).await?;
        } else {
            log("starting Gemini with UI Automation enabled");
        }

        launch_uia(&install)?;
        let (auth, url) = wait_for_uia(45_000).await?;
        return Ok(EnsureSession {
            transport: Transport::Uia,
            port,
            restarted: true,
            guard: guard_status_for(&install)?,
            install,
            auth,
            url,
        });
    }

    if guard.integrity_protected {
        apply_guard_for(&install)?;
    }

    if !restart {
        return Err(DriverError::Process(
            "Gemini is not exposing a DevTools endpoint. Run \"setup\" to restart it in debug mode."
                .to_string(),
        ));
    }

    assert_port_available(port).await?;

    if is_running() {
        log("restarting Gemini with remote debugging enabled");
        quit_app(Duration::from_secs(15)).await?;
    } else {
        log("starting Gemini with remote debugging enabled");
    }

    let applied = apply_guard_for(&install)?;
    if applied.changed {
        log(&format!("patched app.asar for v{}", install.version));
    }

    launch_cdp(port, &install)?;
    let (_, target, auth) = wait_for_cdp(port, 45_000).await?;
    Ok(EnsureSession {
        transport: Transport::Cdp,
        port,
        restarted: true,
        guard: guard_status_for(&install)?,
        install,
        auth,
        url: Some(target.url),
    })
}

pub async fn setup<F>(port: u16, mut log: F) -> Result<SetupSession>
where
    F: FnMut(&str),
{
    let install = resolve_install()?;
    let guard = guard_status_for(&install)?;
    let transport = resolve_transport(&guard);

    if transport == Transport::Uia {
        ensure_clean_asar_for_integrity(&install, &guard, &mut log).await?;
        let (live_state, live_url) = get_uia_auth_state().await;
        if live_state == AuthState::SignedIn || live_state == AuthState::SignInRequired {
            return Ok(SetupSession {
                transport: Transport::Uia,
                port,
                guard: guard_status_for(&install)?,
                install,
                auth: live_state,
                url: live_url,
            });
        }
        if is_running() {
            quit_app(Duration::from_secs(15)).await?;
        }
        launch_uia(&install)?;
        let (auth, url) = wait_for_uia(45_000).await?;
        return Ok(SetupSession {
            transport: Transport::Uia,
            port,
            guard: guard_status_for(&install)?,
            install,
            auth,
            url,
        });
    }

    if guard.integrity_protected || guard.state == GuardState::Unknown {
        apply_guard_for(&install)?;
    }
    if !is_cdp_alive(port).await {
        assert_port_available(port).await?;
    }
    quit_app(Duration::from_secs(15)).await?;
    let _applied = apply_guard_for(&install)?;
    launch_cdp(port, &install)?;
    let (_, target, auth) = wait_for_cdp(port, 45_000).await?;
    Ok(SetupSession {
        transport: Transport::Cdp,
        port,
        guard: guard_status_for(&install)?,
        install,
        auth,
        url: Some(target.url),
    })
}

pub async fn restore<F>(port: u16, restart: bool, mut log: F) -> Result<RestoreSession>
where
    F: FnMut(&str),
{
    let install = resolve_install()?;
    quit_app(Duration::from_secs(15)).await?;
    let res = restore_guard_for(&install)?;
    if restart {
        launch_normal(&install)?;
        log(if res.changed {
            "restored original app.asar and restarted Gemini normally"
        } else {
            "restarted Gemini normally"
        });
    }
    Ok(RestoreSession {
        changed: res.changed,
        state: res.state,
        port,
    })
}
