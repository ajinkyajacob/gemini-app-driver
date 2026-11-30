pub mod cdp;
pub mod uia;

use std::collections::hash_map::DefaultHasher;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::error::{AuthState, DriverError, Result, SIGN_IN_HINT};
use crate::pacing::{PacingConfig, jitter, record_prompt, wait_for_prompt_gap, with_file_lock};

pub const DEFAULT_ASK_TIMEOUT_MS: u64 = 180_000;
pub const DEFAULT_READY_TIMEOUT_MS: u64 = 25_000;
pub const DEFAULT_LOGIN_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_OPEN_CONVERSATION_TIMEOUT_MS: u64 = 15_000;

pub fn normalize_text(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn is_sign_in_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("accounts.google.com") || lower.contains("/sign_in/")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    User,
    Model,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageDetail {
    pub alt: String,
    pub width: i32,
    pub height: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessage {
    pub role: MessageRole,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_details: Option<Vec<ImageDetail>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citations: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageSnapshot {
    pub url: String,
    pub conversation_id: Option<String>,
    pub notebook_id: Option<String>,
    pub editor_text: Option<String>,
    pub editor_empty: Option<bool>,
    pub editor_placeholder: Option<String>,
    pub streaming: bool,
    pub messages: Vec<ChatMessage>,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub mode_options: Vec<String>,
    pub account: Option<String>,
}

#[derive(Debug, Clone)]
pub struct BackendAuthSnapshot {
    pub state: AuthState,
    pub url: Option<String>,
    pub targets: Vec<String>,
    pub page: Option<PageSnapshot>,
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthStatusResult {
    pub state: AuthState,
    pub url: Option<String>,
    pub targets: Vec<String>,
    pub account: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    pub composer_ready: bool,
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginResult {
    pub signed_in: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<AuthState>,
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub hint: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AskOptions {
    pub timeout_ms: u64,
    pub new_chat: bool,
    pub mode: Option<String>,
    pub thinking: Option<String>,
    pub tools: Vec<String>,
    pub attachments: Vec<PathBuf>,
}

impl Default for AskOptions {
    fn default() -> Self {
        Self {
            timeout_ms: DEFAULT_ASK_TIMEOUT_MS,
            new_chat: false,
            mode: None,
            thinking: None,
            tools: Vec::new(),
            attachments: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AskResult {
    pub text: String,
    pub images: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_details: Option<Vec<ImageDetail>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub citations: Option<Vec<String>>,
    pub timed_out: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<bool>,
    pub url: String,
    pub conversation_id: Option<String>,
    pub notebook_id: Option<String>,
    pub streaming: bool,
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewChatResult {
    pub url: String,
    pub conversation_id: Option<String>,
    pub mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeResult {
    pub mode: Option<String>,
    pub options: Vec<String>,
    pub placeholder: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingInfo {
    pub level: Option<String>,
    pub options: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelOption {
    pub name: String,
    pub description: String,
    pub id: Option<String>,
    pub selected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsResult {
    pub current: Option<String>,
    pub pill: Option<String>,
    pub models: Vec<ModelOption>,
    pub thinking: ThinkingInfo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetModelResult {
    pub model: String,
    pub requested: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MenuItem {
    pub name: String,
    pub role: String,
    pub checked: Option<String>,
    pub disabled: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolsResult {
    pub tools: Vec<MenuItem>,
    pub more_tools: Vec<MenuItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetToolResult {
    pub tool: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachGroup {
    pub kind: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachResult {
    pub uploaded: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub documents: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachments: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub groups: Option<Vec<AttachGroup>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptResult {
    pub url: String,
    pub conversation_id: Option<String>,
    pub notebook_id: Option<String>,
    pub model: Option<String>,
    pub streaming: bool,
    pub messages: Vec<ChatMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationItem {
    pub id: String,
    pub title: String,
    pub href: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationsResult {
    pub conversations: Vec<ConversationItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenConversationResult {
    pub conversation: ConversationItem,
    pub messages: Vec<ChatMessage>,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotebookItem {
    pub id: String,
    pub title: String,
    pub href: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotebooksResult {
    pub current_notebook: Option<String>,
    pub notebooks: Vec<NotebookItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotebookChatItem {
    pub title: String,
    pub when: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotebookChatsResult {
    pub notebook_id: String,
    pub chats: Vec<NotebookChatItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenNotebookResult {
    pub notebook: NotebookItem,
    pub url: String,
    pub notebook_id: Option<String>,
    pub past_chats: Vec<NotebookChatItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenNotebookChatResult {
    pub url: String,
    pub conversation_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewNotebookResult {
    pub id: String,
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameNotebookResult {
    pub id: String,
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteNotebookResult {
    pub deleted: bool,
    pub id: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddToNotebookResult {
    pub moved: bool,
    pub notebook: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notebook_id: Option<String>,
    pub conversation_id: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StopResult {
    pub stopped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub streaming: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenshotSaved {
    pub path: PathBuf,
    pub bytes: usize,
}

#[allow(async_fn_in_trait)]
pub trait TransportBackend: Send + Sync {
    async fn snapshot(&self) -> Result<PageSnapshot>;
    async fn auth_snapshot(&self) -> Result<BackendAuthSnapshot>;
    async fn bring_to_front(&self) -> Result<bool>;
    async fn clear_composer(&self) -> Result<()>;
    async fn type_prompt(&self, prompt: &str, humanize: bool) -> Result<()>;
    async fn send_prompt_attempt(&self, attempt: usize) -> Result<()>;
    async fn navigate_new_chat(&self) -> Result<PageSnapshot>;
    async fn set_mode(&self, mode: &str) -> Result<ModeResult>;
    async fn models(&self) -> Result<ModelsResult>;
    async fn set_model(&self, name: &str) -> Result<SetModelResult>;
    async fn thinking(&self) -> Result<ThinkingInfo>;
    async fn set_thinking(&self, level: &str) -> Result<ThinkingInfo>;
    async fn tools(&self) -> Result<ToolsResult>;
    async fn set_tool(&self, name: &str, enabled: bool) -> Result<SetToolResult>;
    async fn attach_files(&self, files: &[PathBuf]) -> Result<AttachResult>;
    async fn conversations(&self, limit: usize) -> Result<ConversationsResult>;
    async fn open_conversation(&self, query: &str) -> Result<ConversationItem>;
    fn snapshot_poll_interval(&self) -> Duration {
        Duration::from_millis(350)
    }
    async fn notebooks(&self, limit: usize) -> Result<NotebooksResult>;
    async fn open_notebook(&self, query: &str) -> Result<OpenNotebookResult>;
    async fn notebook_chats(&self, notebook_id: &str) -> Result<NotebookChatsResult>;
    async fn open_notebook_chat(&self, title: &str) -> Result<OpenNotebookChatResult>;
    async fn new_notebook(&self, name: &str) -> Result<NewNotebookResult>;
    async fn rename_notebook(&self, name: &str) -> Result<RenameNotebookResult>;
    async fn delete_notebook(&self) -> Result<DeleteNotebookResult>;
    async fn add_to_notebook(&self, notebook: &str) -> Result<AddToNotebookResult>;
    async fn stop(&self) -> Result<StopResult>;
    async fn screenshot_bytes(&self) -> Result<Vec<u8>>;
    async fn extract_response_images(&self, _dir: &Path, _message_index: isize) -> Result<Vec<ImageDetail>> {
        Ok(Vec::new())
    }
    async fn screenshot_to_file(&self, target: &Path) -> Result<ScreenshotSaved> {
        let bytes = self.screenshot_bytes().await?;
        let resolved = std::path::absolute(target)?;
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&resolved, &bytes)?;
        Ok(ScreenshotSaved {
            path: resolved,
            bytes: bytes.len(),
        })
    }
    fn dispose(&self);
}

pub struct GeminiDriver<B: TransportBackend> {
    backend: B,
    pacing: PacingConfig,
    queue: Mutex<()>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
}

impl<B: TransportBackend> GeminiDriver<B> {
    pub fn new(backend: B, pacing: PacingConfig, log: Arc<dyn Fn(&str) + Send + Sync>) -> Self {
        Self {
            backend,
            pacing,
            queue: Mutex::new(()),
            log,
        }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    async fn read<F, Fut, T>(&self, task: F) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let _guard = self.queue.lock().await;
        task().await
    }

    async fn locked<F, Fut, T>(&self, task: F) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let _guard = self.queue.lock().await;
        with_file_lock(&self.pacing, 15 * 60 * 1000, task).await
    }

    async fn ready_impl(&self, timeout_ms: u64) -> Result<PageSnapshot> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let mut last_err: Option<DriverError> = None;

        while tokio::time::Instant::now() < deadline {
            match self.backend.snapshot().await {
                Ok(snap) => {
                    if is_sign_in_url(&snap.url) {
                        return Err(DriverError::sign_in_required(
                            format!("Gemini is asking for a Google sign-in ({}). {SIGN_IN_HINT}", snap.url),
                            Some(snap.url),
                        ));
                    }
                    if snap.editor_text.is_some() {
                        return Ok(snap);
                    }
                    last_err = Some(DriverError::Other(format!(
                        "Gemini page not ready (url: {}).",
                        snap.url
                    )));
                }
                Err(err @ DriverError::AuthRequired { .. }) => return Err(err),
                Err(err) => last_err = Some(err),
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }

        let detail = last_err.map(|e| e.to_string()).unwrap_or_default();
        Err(DriverError::Timeout(
            format!("Gemini composer did not appear. {detail}").trim().to_string(),
        ))
    }

    pub async fn snapshot(&self) -> Result<PageSnapshot> {
        self.read(|| self.backend.snapshot()).await
    }

    pub async fn ready(&self) -> Result<PageSnapshot> {
        self.read(|| self.ready_impl(DEFAULT_READY_TIMEOUT_MS)).await
    }

    async fn auth_status_impl(&self) -> AuthStatusResult {
        let auth = match self.backend.auth_snapshot().await {
            Ok(a) => a,
            Err(err) => {
                return AuthStatusResult {
                    state: AuthState::Unreachable,
                    url: None,
                    targets: Vec::new(),
                    account: None,
                    conversation_id: None,
                    composer_ready: false,
                    hint: Some(err.to_string()),
                };
            }
        };

        if auth.state != AuthState::SignedIn {
            let hint = auth.hint.or_else(|| {
                if auth.state == AuthState::SignInRequired {
                    Some(SIGN_IN_HINT.to_string())
                } else {
                    None
                }
            });
            return AuthStatusResult {
                state: auth.state,
                url: auth.url,
                targets: auth.targets,
                account: None,
                conversation_id: None,
                composer_ready: false,
                hint,
            };
        }

        if let Some(snap) = auth.page {
            return AuthStatusResult {
                state: AuthState::SignedIn,
                url: Some(snap.url),
                targets: auth.targets,
                account: snap.account,
                conversation_id: snap.conversation_id,
                composer_ready: snap.editor_text.is_some(),
                hint: None,
            };
        }

        match self.backend.snapshot().await {
            Ok(snap) => AuthStatusResult {
                state: AuthState::SignedIn,
                url: Some(snap.url),
                targets: auth.targets,
                account: snap.account,
                conversation_id: snap.conversation_id,
                composer_ready: snap.editor_text.is_some(),
                hint: None,
            },
            Err(err) => AuthStatusResult {
                state: AuthState::SignedIn,
                url: auth.url,
                targets: auth.targets,
                account: None,
                conversation_id: None,
                composer_ready: false,
                hint: Some(err.to_string()),
            },
        }
    }

    pub async fn auth_status(&self) -> Result<AuthStatusResult> {
        self.read(|| async { Ok(self.auth_status_impl().await) }).await
    }

    async fn login_impl(&self, timeout_ms: u64) -> Result<LoginResult> {
        let _ = self.backend.bring_to_front().await;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let mut last = self.auth_status_impl().await;

        while tokio::time::Instant::now() < deadline {
            last = self.auth_status_impl().await;
            if last.state == AuthState::SignedIn {
                match self.ready_impl(30_000).await {
                    Ok(snap) => {
                        return Ok(LoginResult {
                            signed_in: true,
                            state: None,
                            url: Some(snap.url),
                            account: snap.account,
                            hint: None,
                        });
                    }
                    Err(DriverError::AuthRequired { url, .. }) => {
                        last.state = AuthState::SignInRequired;
                        if url.is_some() {
                            last.url = url;
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }

        let hint = if last.state == AuthState::SignInRequired {
            SIGN_IN_HINT.to_string()
        } else {
            "Gemini page did not become usable in time.".to_string()
        };
        Ok(LoginResult {
            signed_in: false,
            state: Some(last.state),
            url: last.url,
            account: None,
            hint: Some(hint),
        })
    }

    pub async fn login(&self, timeout_ms: u64) -> Result<LoginResult> {
        self.locked(|| self.login_impl(timeout_ms)).await
    }

    async fn wait_for_sent(&self, baseline_messages: usize, timeout_ms: u64) -> Result<bool> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        while tokio::time::Instant::now() < deadline {
            let snap = self.backend.snapshot().await?;
            if snap.messages.len() > baseline_messages {
                return Ok(true);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Ok(false)
    }

    async fn wait_for_answer(
        &self,
        baseline_messages: usize,
        timeout_ms: u64,
        prompt: &str,
        before_notebook_id: Option<String>,
    ) -> Result<AskResult> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let mut last_text: Option<String> = None;
        let mut stable_since = tokio::time::Instant::now();
        let mut stopped_since: Option<tokio::time::Instant> = None;
        let mut snapshot: Option<PageSnapshot> = None;

        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(700)).await;
            let snap = self.backend.snapshot().await?;
            let last = snap.messages.last();
            let has_model_message =
                snap.messages.len() >= baseline_messages + 2 && last.map(|m| m.role) == Some(MessageRole::Model);
            let has_content = last
                .map(|m| !m.text.is_empty() || m.images.unwrap_or(0) > 0)
                .unwrap_or(false);

            if !has_model_message || !has_content {
                if !snap.streaming && snap.messages.len() > baseline_messages {
                    let since = *stopped_since.get_or_insert_with(tokio::time::Instant::now);
                    if since.elapsed() >= Duration::from_millis(6000) {
                        let (text, images) = if has_model_message {
                            let m = last.unwrap();
                            (m.text.clone(), m.images.unwrap_or(0))
                        } else {
                            (String::new(), 0)
                        };
                        return Ok(AskResult {
                            text,
                            images,
                            image_details: None,
                            citations: None,
                            timed_out: false,
                            stopped: Some(true),
                            url: snap.url,
                            conversation_id: snap.conversation_id,
                            notebook_id: snap.notebook_id.or(before_notebook_id),
                            streaming: false,
                            prompt: prompt.to_string(),
                        });
                    }
                } else {
                    stopped_since = None;
                }
                snapshot = Some(snap);
                continue;
            }

            stopped_since = None;
            let m = last.unwrap();
            if last_text.as_deref() != Some(m.text.as_str()) {
                last_text = Some(m.text.clone());
                stable_since = tokio::time::Instant::now();
            }

            if !snap.streaming && stable_since.elapsed() >= Duration::from_millis(1200) {
                return Ok(AskResult {
                    text: m.text.clone(),
                    images: m.images.unwrap_or(0),
                    image_details: m.image_details.clone(),
                    citations: m.citations.clone(),
                    timed_out: false,
                    stopped: None,
                    url: snap.url,
                    conversation_id: snap.conversation_id,
                    notebook_id: snap.notebook_id.or(before_notebook_id),
                    streaming: false,
                    prompt: prompt.to_string(),
                });
            }

            snapshot = Some(snap);
        }

        if let Some(snap) = snapshot
            && let Some(last) = snap.messages.last()
            && last.role == MessageRole::Model
            && (!last.text.is_empty() || last.images.unwrap_or(0) > 0)
        {
            return Ok(AskResult {
                text: last.text.clone(),
                images: last.images.unwrap_or(0),
                image_details: last.image_details.clone(),
                citations: last.citations.clone(),
                timed_out: true,
                stopped: None,
                url: snap.url,
                conversation_id: snap.conversation_id,
                notebook_id: snap.notebook_id.or(before_notebook_id),
                streaming: snap.streaming,
                prompt: prompt.to_string(),
            });
        }

        Err(DriverError::Timeout(format!(
            "Gemini did not return an answer within {}s.",
            (timeout_ms as f64 / 1000.0).round() as u64
        )))
    }

    async fn new_chat_impl(&self, mode: Option<&str>) -> Result<NewChatResult> {
        let snap = self.backend.navigate_new_chat().await?;
        let mut current = snap;
        if current.editor_text.is_none() {
            current = self.ready_impl(DEFAULT_READY_TIMEOUT_MS).await?;
        }
        if let Some(m) = mode {
            self.backend.set_mode(m).await?;
        }
        Ok(NewChatResult {
            url: current.url,
            conversation_id: current.conversation_id,
            mode: mode.map(|m| m.trim().to_ascii_lowercase()),
        })
    }

    pub async fn new_chat(&self, mode: Option<&str>) -> Result<NewChatResult> {
        self.locked(|| self.new_chat_impl(mode)).await
    }

    async fn attach_impl(&self, paths: &[PathBuf]) -> Result<AttachResult> {
        if paths.is_empty() {
            return Err(DriverError::InvalidInput("No files to attach.".to_string()));
        }
        let mut resolved = Vec::with_capacity(paths.len());
        for p in paths {
            let abs = std::path::absolute(p)?;
            if !abs.exists() {
                return Err(DriverError::InvalidInput(format!(
                    "File not found: {}",
                    abs.display()
                )));
            }
            resolved.push(abs);
        }
        self.backend.attach_files(&resolved).await
    }

    pub async fn attach(&self, paths: &[PathBuf]) -> Result<AttachResult> {
        self.locked(|| self.attach_impl(paths)).await
    }

    async fn ask_impl(&self, prompt: &str, opts: AskOptions) -> Result<AskResult> {
        if opts.new_chat {
            self.new_chat_impl(None).await?;
        }
        self.ready_impl(DEFAULT_READY_TIMEOUT_MS).await?;
        if let Some(mode) = opts.mode.as_deref() {
            self.backend.set_mode(mode).await?;
        }
        if let Some(thinking) = opts.thinking.as_deref() {
            self.backend.set_thinking(thinking).await?;
        }
        for tool in &opts.tools {
            self.backend.set_tool(tool, true).await?;
        }
        if !opts.attachments.is_empty() {
            self.attach_impl(&opts.attachments).await?;
        }

        let before = self.backend.snapshot().await?;
        self.backend.clear_composer().await?;
        self.backend.type_prompt(prompt, self.pacing.humanize).await?;

        let log = Arc::clone(&self.log);
        wait_for_prompt_gap(&self.pacing, move |line| log(line)).await?;
        tokio::time::sleep(Duration::from_millis(jitter(450, 0.8))).await;

        let mut sent = false;
        for attempt in 0..3 {
            if sent {
                break;
            }
            let _ = self.backend.send_prompt_attempt(attempt).await;
            sent = self.wait_for_sent(before.messages.len(), 8000).await?;
        }

        if !sent {
            return Err(DriverError::Other(
                "Gemini did not accept the prompt (no new user message appeared). The composer text was left in place."
                    .to_string(),
            ));
        }

        record_prompt(&self.pacing);
        let mut answer = self
            .wait_for_answer(before.messages.len(), opts.timeout_ms, prompt, before.notebook_id)
            .await?;
        if answer.images > 0 {
            let dir = self.pacing.state_dir.join("images");
            if let Ok(captured) = self.backend.extract_response_images(&dir, -1).await
                && !captured.is_empty()
            {
                answer.image_details = Some(captured);
            }
        }
        Ok(answer)
    }

    pub async fn ask(&self, prompt: &str, opts: AskOptions) -> Result<AskResult> {
        self.locked(|| self.ask_impl(prompt, opts)).await
    }

    pub async fn set_mode(&self, mode: &str) -> Result<ModeResult> {
        self.locked(|| self.backend.set_mode(mode)).await
    }

    pub async fn models(&self) -> Result<ModelsResult> {
        self.read(|| self.backend.models()).await
    }

    pub async fn set_model(&self, name: &str) -> Result<SetModelResult> {
        self.locked(|| self.backend.set_model(name)).await
    }

    pub async fn thinking(&self) -> Result<ThinkingInfo> {
        self.read(|| self.backend.thinking()).await
    }

    pub async fn set_thinking(&self, level: &str) -> Result<ThinkingInfo> {
        self.locked(|| self.backend.set_thinking(level)).await
    }

    pub async fn tools(&self) -> Result<ToolsResult> {
        self.read(|| self.backend.tools()).await
    }

    pub async fn set_tool(&self, name: &str, enabled: bool) -> Result<SetToolResult> {
        self.locked(|| self.backend.set_tool(name, enabled)).await
    }

    pub async fn transcript(&self) -> Result<TranscriptResult> {
        self.read(|| async {
            let mut snap = self.ready_impl(DEFAULT_READY_TIMEOUT_MS).await?;
            if let Some(last) = snap.messages.last_mut()
                && last.role == MessageRole::Model
                && last.images.unwrap_or(0) > 0
            {
                let dir = self.pacing.state_dir.join("images");
                if let Ok(captured) = self.backend.extract_response_images(&dir, -1).await
                    && !captured.is_empty()
                {
                    last.image_details = Some(captured);
                }
            }
            Ok(TranscriptResult {
                url: snap.url,
                conversation_id: snap.conversation_id,
                notebook_id: snap.notebook_id,
                model: snap.model,
                streaming: snap.streaming,
                messages: snap.messages,
            })
        })
        .await
    }

    pub async fn conversations(&self, limit: usize) -> Result<ConversationsResult> {
        self.read(|| async {
            self.ready_impl(DEFAULT_READY_TIMEOUT_MS).await?;
            self.backend.conversations(limit).await
        })
        .await
    }

    pub async fn open_conversation(&self, query: &str) -> Result<OpenConversationResult> {
        self.locked(|| async {
            let before = self.ready_impl(DEFAULT_READY_TIMEOUT_MS).await?;
            let found = self.backend.open_conversation(query).await?;
            let mut snap = self
                .settle_conversation(&before, &found, DEFAULT_OPEN_CONVERSATION_TIMEOUT_MS, false)
                .await?;
            if let Some(last) = snap.messages.last_mut()
                && last.role == MessageRole::Model
                && last.images.unwrap_or(0) > 0
            {
                let dir = self.pacing.state_dir.join("images");
                if let Ok(captured) = self.backend.extract_response_images(&dir, -1).await
                    && !captured.is_empty()
                {
                    last.image_details = Some(captured);
                }
            }
            Ok(OpenConversationResult {
                conversation: found,
                messages: snap.messages,
                url: snap.url,
            })
        })
        .await
    }

    async fn settle_conversation(
        &self,
        before: &PageSnapshot,
        found: &ConversationItem,
        timeout_ms: u64,
        require_editor: bool,
    ) -> Result<PageSnapshot> {
        let before_fp = SnapshotFingerprint::from_snapshot(before);
        let poll_interval = self.backend.snapshot_poll_interval();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);

        let mut prev_key: Option<SettleStateKey> = None;
        let mut stable_since: Option<tokio::time::Instant> = None;
        let mut first_poll = true;

        loop {
            let snap = self.backend.snapshot().await?;
            if is_sign_in_url(&snap.url) {
                return Err(DriverError::sign_in_required(
                    format!("Gemini is asking for a Google sign-in ({}). {SIGN_IN_HINT}", snap.url),
                    Some(snap.url),
                ));
            }

            let snap_fp = SnapshotFingerprint::from_snapshot(&snap);
            let target_matches = snap.conversation_id.as_deref() == Some(found.id.as_str());
            let stale_dom = before_fp.conversation_id.as_deref() != Some(found.id.as_str())
                && before_fp.msg_len > 0
                && snap_fp.same_messages(&before_fp);

            let empty_model_skeleton = snap.messages.last().is_some_and(|m| {
                m.role == MessageRole::Model && m.text.trim().is_empty() && m.images.unwrap_or(0) == 0
            });
            let editor_ok = !require_editor || snap.editor_text.is_some();

            if first_poll
                && before_fp.conversation_id.as_deref() == Some(found.id.as_str())
                && target_matches
                && snap_fp == before_fp
                && !snap.streaming
                && !empty_model_skeleton
                && editor_ok
            {
                return Ok(snap);
            }
            first_poll = false;

            let now = tokio::time::Instant::now();
            if target_matches && !stale_dom && !snap.streaming && !empty_model_skeleton && editor_ok {
                let key = SettleStateKey::from_snapshot(&snap);
                let since = if prev_key.as_ref() == Some(&key) {
                    stable_since.unwrap_or(now)
                } else {
                    prev_key = Some(key);
                    now
                };
                stable_since = Some(since);

                let quiesce_ms = match snap.messages.len() {
                    0 => 2500,
                    1 => 1600,
                    _ => 450,
                };
                if now.duration_since(since) >= Duration::from_millis(quiesce_ms) {
                    return Ok(snap);
                }
            } else {
                prev_key = None;
                stable_since = None;
            }

            if tokio::time::Instant::now() >= deadline {
                if snap.conversation_id.as_deref() == Some(found.id.as_str()) && !stale_dom {
                    return Ok(snap);
                }
                return Err(DriverError::Timeout(format!(
                    "Timed out waiting for conversation \"{}\" ({}) to open (current url: {}).",
                    found.title, found.id, snap.url
                )));
            }
            tokio::time::sleep(poll_interval).await;
        }
    }

    pub async fn notebooks(&self, limit: usize) -> Result<NotebooksResult> {
        self.read(|| async {
            self.page_impl(DEFAULT_READY_TIMEOUT_MS).await?;
            self.backend.notebooks(limit).await
        })
        .await
    }

    pub async fn open_notebook(&self, query: &str) -> Result<OpenNotebookResult> {
        self.locked(|| async {
            self.page_impl(DEFAULT_READY_TIMEOUT_MS).await?;
            self.backend.open_notebook(query).await
        })
        .await
    }

    async fn page_impl(&self, timeout_ms: u64) -> Result<PageSnapshot> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let mut last_err: Option<DriverError> = None;
        while tokio::time::Instant::now() < deadline {
            match self.backend.snapshot().await {
                Ok(snap) => {
                    if is_sign_in_url(&snap.url) {
                        return Err(DriverError::sign_in_required(
                            format!("Gemini is asking for a Google sign-in ({}). {SIGN_IN_HINT}", snap.url),
                            Some(snap.url),
                        ));
                    }
                    return Ok(snap);
                }
                Err(err @ DriverError::AuthRequired { .. }) => return Err(err),
                Err(err) => last_err = Some(err),
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        Err(DriverError::Timeout(
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "Gemini page did not load.".to_string()),
        ))
    }

    pub async fn notebook_chats(&self) -> Result<NotebookChatsResult> {
        self.read(|| async {
            let snap = self.page_impl(DEFAULT_READY_TIMEOUT_MS).await?;
            let notebook_id = snap.notebook_id.ok_or_else(|| {
                DriverError::InvalidInput("Open a notebook first (run open-notebook).".to_string())
            })?;
            self.backend.notebook_chats(&notebook_id).await
        })
        .await
    }

    pub async fn open_notebook_chat(&self, title: &str) -> Result<OpenNotebookChatResult> {
        self.locked(|| async {
            let snap = self.page_impl(DEFAULT_READY_TIMEOUT_MS).await?;
            if snap.notebook_id.is_none() {
                return Err(DriverError::InvalidInput(
                    "Open a notebook first (run open-notebook).".to_string(),
                ));
            }
            self.backend.open_notebook_chat(title).await
        })
        .await
    }

    pub async fn new_notebook(&self, name: &str) -> Result<NewNotebookResult> {
        self.locked(|| self.backend.new_notebook(name)).await
    }

    pub async fn rename_notebook(&self, name: &str) -> Result<RenameNotebookResult> {
        self.locked(|| self.backend.rename_notebook(name)).await
    }

    pub async fn delete_notebook(&self) -> Result<DeleteNotebookResult> {
        self.locked(|| self.backend.delete_notebook()).await
    }

    pub async fn add_to_notebook(
        &self,
        notebook: &str,
        conversation: Option<&str>,
    ) -> Result<AddToNotebookResult> {
        let nb = notebook.trim();
        if nb.is_empty() {
            return Err(DriverError::InvalidInput(
                "notebook name or id is required".to_string(),
            ));
        }
        let conv_opt = conversation.map(str::trim).filter(|s| !s.is_empty());
        self.locked(|| async {
            if let Some(conv) = conv_opt {
                let before = self.ready_impl(DEFAULT_READY_TIMEOUT_MS).await?;
                let found = self.backend.open_conversation(conv).await?;
                let _ = self
                    .settle_conversation(
                        &before,
                        &found,
                        DEFAULT_OPEN_CONVERSATION_TIMEOUT_MS,
                        false,
                    )
                    .await?;
            }
            self.backend.add_to_notebook(nb).await
        })
        .await
    }

    pub async fn stop(&self) -> Result<StopResult> {
        self.locked(|| self.backend.stop()).await
    }

    pub async fn screenshot_buffer(&self) -> Result<Vec<u8>> {
        self.read(|| self.backend.screenshot_bytes()).await
    }

    pub async fn screenshot_to(&self, target: &Path) -> Result<ScreenshotSaved> {
        self.read(|| self.backend.screenshot_to_file(target)).await
    }

    pub fn dispose(&self) {
        self.backend.dispose();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SnapshotFingerprint {
    conversation_id: Option<String>,
    msg_len: usize,
    first_hash: Option<u64>,
    last_hash: Option<u64>,
}

impl SnapshotFingerprint {
    fn from_snapshot(snap: &PageSnapshot) -> Self {
        Self {
            conversation_id: snap.conversation_id.clone(),
            msg_len: snap.messages.len(),
            first_hash: snap.messages.first().map(hash_message),
            last_hash: snap.messages.last().map(hash_message),
        }
    }

    fn same_messages(&self, other: &Self) -> bool {
        self.msg_len == other.msg_len
            && self.first_hash == other.first_hash
            && self.last_hash == other.last_hash
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SettleStateKey {
    conversation_id: Option<String>,
    msg_len: usize,
    last_text_len: usize,
    last_images: usize,
    streaming: bool,
}

impl SettleStateKey {
    fn from_snapshot(snap: &PageSnapshot) -> Self {
        let last = snap.messages.last();
        Self {
            conversation_id: snap.conversation_id.clone(),
            msg_len: snap.messages.len(),
            last_text_len: last.map(|m| m.text.len()).unwrap_or(0),
            last_images: last.and_then(|m| m.images).unwrap_or(0),
            streaming: snap.streaming,
        }
    }
}

fn hash_message(msg: &ChatMessage) -> u64 {
    let mut hasher = DefaultHasher::new();
    match msg.role {
        MessageRole::User => 0u8.hash(&mut hasher),
        MessageRole::Model => 1u8.hash(&mut hasher),
    }
    msg.images.unwrap_or(0).hash(&mut hasher);
    msg.text.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex as StdMutex;
    use tempfile::TempDir;

    struct MockBackend {
        snapshots: StdMutex<VecDeque<PageSnapshot>>,
    }

    impl MockBackend {
        fn with_snapshots(list: Vec<PageSnapshot>) -> Self {
            Self {
                snapshots: StdMutex::new(list.into()),
            }
        }
    }

    fn base_snap(messages: Vec<ChatMessage>, streaming: bool) -> PageSnapshot {
        PageSnapshot {
            url: "https://gemini.google.com/app/abc123".to_string(),
            conversation_id: Some("abc123".to_string()),
            notebook_id: None,
            editor_text: Some(String::new()),
            editor_empty: Some(true),
            editor_placeholder: Some("Ask Gemini".to_string()),
            streaming,
            messages,
            model: Some("Neon".to_string()),
            mode: None,
            mode_options: Vec::new(),
            account: Some("user@example.com".to_string()),
        }
    }

    impl TransportBackend for MockBackend {
        async fn snapshot(&self) -> Result<PageSnapshot> {
            let mut q = self.snapshots.lock().unwrap();
            if q.len() > 1 {
                Ok(q.pop_front().unwrap())
            } else {
                Ok(q.front().cloned().unwrap())
            }
        }
        async fn auth_snapshot(&self) -> Result<BackendAuthSnapshot> {
            unreachable!()
        }
        async fn bring_to_front(&self) -> Result<bool> {
            Ok(true)
        }
        async fn clear_composer(&self) -> Result<()> {
            Ok(())
        }
        async fn type_prompt(&self, _prompt: &str, _humanize: bool) -> Result<()> {
            Ok(())
        }
        async fn send_prompt_attempt(&self, _attempt: usize) -> Result<()> {
            Ok(())
        }
        async fn navigate_new_chat(&self) -> Result<PageSnapshot> {
            unreachable!()
        }
        async fn set_mode(&self, _mode: &str) -> Result<ModeResult> {
            unreachable!()
        }
        async fn models(&self) -> Result<ModelsResult> {
            unreachable!()
        }
        async fn set_model(&self, _name: &str) -> Result<SetModelResult> {
            unreachable!()
        }
        async fn thinking(&self) -> Result<ThinkingInfo> {
            unreachable!()
        }
        async fn set_thinking(&self, _level: &str) -> Result<ThinkingInfo> {
            unreachable!()
        }
        async fn tools(&self) -> Result<ToolsResult> {
            unreachable!()
        }
        async fn set_tool(&self, _name: &str, _enabled: bool) -> Result<SetToolResult> {
            unreachable!()
        }
        async fn attach_files(&self, _files: &[PathBuf]) -> Result<AttachResult> {
            unreachable!()
        }
        async fn conversations(&self, _limit: usize) -> Result<ConversationsResult> {
            unreachable!()
        }
        async fn open_conversation(&self, query: &str) -> Result<ConversationItem> {
            let id = if query.trim().is_empty() {
                "target123".to_string()
            } else {
                query.trim().to_string()
            };
            Ok(ConversationItem {
                id: id.clone(),
                title: format!("Chat {id}"),
                href: format!("/app/{id}"),
            })
        }
        async fn notebooks(&self, _limit: usize) -> Result<NotebooksResult> {
            unreachable!()
        }
        async fn open_notebook(&self, _query: &str) -> Result<OpenNotebookResult> {
            unreachable!()
        }
        async fn notebook_chats(&self, _notebook_id: &str) -> Result<NotebookChatsResult> {
            unreachable!()
        }
        async fn open_notebook_chat(&self, _title: &str) -> Result<OpenNotebookChatResult> {
            unreachable!()
        }
        async fn new_notebook(&self, _name: &str) -> Result<NewNotebookResult> {
            unreachable!()
        }
        async fn rename_notebook(&self, _name: &str) -> Result<RenameNotebookResult> {
            unreachable!()
        }
        async fn delete_notebook(&self) -> Result<DeleteNotebookResult> {
            unreachable!()
        }
        async fn add_to_notebook(&self, _notebook: &str) -> Result<AddToNotebookResult> {
            unreachable!()
        }
        async fn stop(&self) -> Result<StopResult> {
            unreachable!()
        }
        async fn screenshot_bytes(&self) -> Result<Vec<u8>> {
            Ok(vec![1, 2, 3])
        }
        fn dispose(&self) {}
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_answer_returns_once_text_stabilizes_after_streaming() {
        let tmp = TempDir::new().unwrap();
        let mut cfg = PacingConfig::with_state_dir(tmp.path().to_path_buf());
        cfg.humanize = false;

        let backend = MockBackend::with_snapshots(vec![
            base_snap(
                vec![
                    ChatMessage { role: MessageRole::User, text: "hi".into(), images: None, image_details: None, citations: None },
                    ChatMessage { role: MessageRole::Model, text: "hel".into(), images: Some(0), image_details: None, citations: None },
                ],
                true,
            ),
            base_snap(
                vec![
                    ChatMessage { role: MessageRole::User, text: "hi".into(), images: None, image_details: None, citations: None },
                    ChatMessage { role: MessageRole::Model, text: "hello".into(), images: Some(0), image_details: None, citations: None },
                ],
                false,
            ),
        ]);
        let driver = GeminiDriver::new(backend, cfg, Arc::new(|_| {}));
        let res = driver.wait_for_answer(0, 10_000, "hi", None).await.unwrap();
        assert_eq!(res.text, "hello");
        assert!(!res.timed_out);
        assert_eq!(res.stopped, None);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_answer_detects_stopped_empty_response() {
        let tmp = TempDir::new().unwrap();
        let mut cfg = PacingConfig::with_state_dir(tmp.path().to_path_buf());
        cfg.humanize = false;

        let backend = MockBackend::with_snapshots(vec![base_snap(
            vec![ChatMessage { role: MessageRole::User, text: "hi".into(), images: None, image_details: None, citations: None }],
            false,
        )]);
        let driver = GeminiDriver::new(backend, cfg, Arc::new(|_| {}));
        let res = driver.wait_for_answer(0, 20_000, "hi", None).await.unwrap();
        assert_eq!(res.text, "");
        assert_eq!(res.stopped, Some(true));
        assert!(!res.timed_out);
    }

    #[test]
    fn normalize_text_collapses_whitespace() {
        assert_eq!(normalize_text("  hello\n\t world  "), "hello world");
    }

    fn snap_for(id: Option<&str>, messages: Vec<ChatMessage>, streaming: bool) -> PageSnapshot {
        PageSnapshot {
            url: match id {
                Some(v) => format!("https://gemini.google.com/app/{v}"),
                None => "https://gemini.google.com/app".to_string(),
            },
            conversation_id: id.map(ToOwned::to_owned),
            notebook_id: None,
            editor_text: Some(String::new()),
            editor_empty: Some(true),
            editor_placeholder: Some("Ask Gemini".to_string()),
            streaming,
            messages,
            model: Some("Neon".to_string()),
            mode: None,
            mode_options: Vec::new(),
            account: Some("user@example.com".to_string()),
        }
    }

    fn user_msg(text: &str) -> ChatMessage {
        ChatMessage {
            role: MessageRole::User,
            text: text.into(),
            images: None,
            image_details: None,
            citations: None,
        }
    }

    fn model_msg(text: &str) -> ChatMessage {
        ChatMessage {
            role: MessageRole::Model,
            text: text.into(),
            images: Some(0),
            image_details: None,
            citations: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn open_conversation_rejects_stale_dom_until_target_messages_load() {
        let tmp = TempDir::new().unwrap();
        let mut cfg = PacingConfig::with_state_dir(tmp.path().to_path_buf());
        cfg.humanize = false;

        let old_msgs = vec![user_msg("old q"), model_msg("old a")];
        let new_msgs = vec![user_msg("new q"), model_msg("new a")];
        let backend = MockBackend::with_snapshots(vec![
            snap_for(Some("old1"), old_msgs.clone(), false),
            snap_for(Some("target123"), old_msgs, false),
            snap_for(Some("target123"), new_msgs, false),
        ]);
        let driver = GeminiDriver::new(backend, cfg, Arc::new(|_| {}));
        let res = driver.open_conversation("target123").await.unwrap();
        assert_eq!(res.conversation.id, "target123");
        assert_eq!(res.messages.len(), 2);
        assert_eq!(res.messages[0].text, "new q");
        assert_eq!(res.messages[1].text, "new a");
    }

    #[tokio::test(start_paused = true)]
    async fn open_conversation_waits_past_600ms_for_slow_model_reply() {
        let tmp = TempDir::new().unwrap();
        let mut cfg = PacingConfig::with_state_dir(tmp.path().to_path_buf());
        cfg.humanize = false;

        // ready_impl (before) + 3 polls (1050ms > 600ms) with only user bubble, then model reply mounts.
        let one_msg = vec![user_msg("slow question")];
        let two_msgs = vec![user_msg("slow question"), model_msg("delayed answer")];
        let backend = MockBackend::with_snapshots(vec![
            snap_for(None, Vec::new(), false),
            snap_for(Some("target123"), one_msg.clone(), false),
            snap_for(Some("target123"), one_msg.clone(), false),
            snap_for(Some("target123"), one_msg, false),
            snap_for(Some("target123"), two_msgs, false),
        ]);
        let driver = GeminiDriver::new(backend, cfg, Arc::new(|_| {}));
        let res = driver.open_conversation("target123").await.unwrap();
        assert_eq!(res.messages.len(), 2);
        assert_eq!(res.messages[1].text, "delayed answer");
    }

    #[tokio::test(start_paused = true)]
    async fn open_conversation_settles_genuine_single_message_chat_quickly() {
        let tmp = TempDir::new().unwrap();
        let mut cfg = PacingConfig::with_state_dir(tmp.path().to_path_buf());
        cfg.humanize = false;

        let backend = MockBackend::with_snapshots(vec![
            snap_for(None, Vec::new(), false),
            snap_for(Some("single1"), vec![user_msg("only user")], false),
        ]);
        let driver = GeminiDriver::new(backend, cfg, Arc::new(|_| {}));
        let start = tokio::time::Instant::now();
        let res = driver.open_conversation("single1").await.unwrap();
        let elapsed = start.elapsed();
        assert_eq!(res.messages.len(), 1);
        assert!(elapsed >= Duration::from_millis(1500));
        assert!(elapsed < Duration::from_secs(4));
    }

    #[tokio::test(start_paused = true)]
    async fn open_conversation_waits_for_streaming_and_empty_model_skeleton() {
        let tmp = TempDir::new().unwrap();
        let mut cfg = PacingConfig::with_state_dir(tmp.path().to_path_buf());
        cfg.humanize = false;

        let backend = MockBackend::with_snapshots(vec![
            snap_for(None, Vec::new(), false),
            snap_for(Some("target123"), vec![user_msg("q"), model_msg("")], true),
            snap_for(Some("target123"), vec![user_msg("q"), model_msg("")], false),
            snap_for(Some("target123"), vec![user_msg("q"), model_msg("final text")], false),
        ]);
        let driver = GeminiDriver::new(backend, cfg, Arc::new(|_| {}));
        let res = driver.open_conversation("target123").await.unwrap();
        assert_eq!(res.messages.len(), 2);
        assert_eq!(res.messages[1].text, "final text");
    }

    #[tokio::test(start_paused = true)]
    async fn open_conversation_errors_when_target_id_never_appears() {
        let tmp = TempDir::new().unwrap();
        let mut cfg = PacingConfig::with_state_dir(tmp.path().to_path_buf());
        cfg.humanize = false;

        let backend = MockBackend::with_snapshots(vec![snap_for(Some("other"), Vec::new(), false)]);
        let driver = GeminiDriver::new(backend, cfg, Arc::new(|_| {}));
        let err = driver.open_conversation("target123").await.unwrap_err();
        assert!(matches!(err, DriverError::Timeout(_)));
        assert!(err.to_string().contains("target123"));
    }
}
