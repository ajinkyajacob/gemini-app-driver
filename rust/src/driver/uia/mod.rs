pub mod actions;
pub mod screenshot;
pub mod tree;
pub mod worker;

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use crate::driver::uia::worker::{UiaOp, UiaReply, UiaWorkerHandle};
use crate::driver::{
    AddToNotebookResult, AttachResult, BackendAuthSnapshot, ConversationItem, ConversationsResult,
    DeleteNotebookResult, ImageDetail, ModeResult, ModelsResult, NewNotebookResult,
    NotebookChatsResult, NotebooksResult, OpenNotebookChatResult, OpenNotebookResult, PageSnapshot,
    RenameNotebookResult, SetModelResult, SetToolResult, StopResult, ThinkingInfo, ToolsResult,
    TransportBackend, is_sign_in_url, normalize_text,
};
use crate::error::{AuthState, DriverError, Result};
use crate::pacing::jitter;

const DEFAULT_UIA_TIMEOUT_MS: u64 = 45_000;

pub struct UiaBackend {
    worker: Mutex<Option<UiaWorkerHandle>>,
}

impl Default for UiaBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl UiaBackend {
    pub fn new() -> Self {
        Self {
            worker: Mutex::new(None),
        }
    }

    fn handle(&self) -> UiaWorkerHandle {
        let mut guard = self.worker.lock().unwrap();
        if let Some(ref h) = *guard {
            return h.clone();
        }
        let h = UiaWorkerHandle::spawn();
        *guard = Some(h.clone());
        h
    }

    async fn call(&self, op: UiaOp, timeout_ms: u64) -> Result<UiaReply> {
        let h = self.handle();
        h.call(op, timeout_ms).await
    }

    async fn raw_snapshot(&self) -> Result<BackendAuthSnapshot> {
        match self.call(UiaOp::SnapshotRaw, DEFAULT_UIA_TIMEOUT_MS).await? {
            UiaReply::AuthSnapshot(s) => Ok(s),
            _ => unreachable!("unexpected UIA reply for SnapshotRaw"),
        }
    }
}

pub async fn is_uia_alive() -> bool {
    let handle = UiaWorkerHandle::spawn();
    let Ok(UiaReply::Probe(probe)) = handle.call(UiaOp::Probe, 8000).await else {
        return false;
    };
    if !probe.found {
        return false;
    }
    probe.docs.iter().any(|doc| {
        let u = doc.url.to_ascii_lowercase();
        u.starts_with("https://gemini.google.com")
            || u.starts_with("https://accounts.google.com")
            || u.contains("/sign_in/")
    })
}

pub async fn wait_for_uia(timeout_ms: u64) -> Result<(AuthState, Option<String>)> {
    if crate::process::is_screen_locked() {
        return Err(DriverError::Other(
            "Windows screen is locked (LogonUI.exe active); unlock the desktop so UI Automation can access the Gemini window.".to_string(),
        ));
    }
    let handle = UiaWorkerHandle::spawn();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut last_err: Option<String> = None;

    while tokio::time::Instant::now() < deadline {
        match handle.call(UiaOp::SnapshotRaw, 8000).await {
            Ok(UiaReply::AuthSnapshot(snap)) => {
                if snap.state == AuthState::SignedIn || snap.state == AuthState::SignInRequired {
                    return Ok((snap.state, snap.url));
                }
                last_err = Some("Gemini window is still loading.".to_string());
            }
            Ok(_) => {}
            Err(err) => last_err = Some(err.to_string()),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    let detail = last_err.unwrap_or_default();
    Err(DriverError::Timeout(format!(
        "Timed out waiting for Gemini UI Automation to become ready. {detail} If Gemini is asking you to sign in, sign in once in the app window, then run \"login\" (or retry)."
    )))
}

impl TransportBackend for UiaBackend {
    async fn snapshot(&self) -> Result<PageSnapshot> {
        match self.call(UiaOp::Snapshot, DEFAULT_UIA_TIMEOUT_MS).await? {
            UiaReply::Snapshot(s) => Ok(s),
            _ => unreachable!("unexpected UIA reply for Snapshot"),
        }
    }

    async fn auth_snapshot(&self) -> Result<BackendAuthSnapshot> {
        self.raw_snapshot().await
    }

    async fn bring_to_front(&self) -> Result<bool> {
        match self.call(UiaOp::BringToFront, DEFAULT_UIA_TIMEOUT_MS).await? {
            UiaReply::Bool(b) => Ok(b),
            _ => unreachable!("unexpected UIA reply for BringToFront"),
        }
    }

    async fn clear_composer(&self) -> Result<()> {
        match self
            .call(
                UiaOp::SetPrompt {
                    text: String::new(),
                },
                DEFAULT_UIA_TIMEOUT_MS,
            )
            .await?
        {
            UiaReply::SetPrompt(info) => {
                if info.editor_empty {
                    Ok(())
                } else {
                    Err(DriverError::Other(
                        "Could not clear the Gemini composer before typing.".to_string(),
                    ))
                }
            }
            _ => unreachable!("unexpected UIA reply for SetPrompt"),
        }
    }

    async fn type_prompt(&self, prompt: &str, humanize: bool) -> Result<()> {
        let info = match self
            .call(
                UiaOp::SetPrompt {
                    text: prompt.to_string(),
                },
                DEFAULT_UIA_TIMEOUT_MS,
            )
            .await?
        {
            UiaReply::SetPrompt(i) => i,
            _ => unreachable!("unexpected UIA reply for SetPrompt"),
        };

        if humanize {
            let base = (prompt.chars().count() as u64 * 4).clamp(250, 1200);
            tokio::time::sleep(Duration::from_millis(jitter(base, 0.4))).await;
        }

        if normalize_text(&info.editor_text) != normalize_text(prompt) {
            let preview: String = normalize_text(&info.editor_text).chars().take(120).collect();
            return Err(DriverError::Other(format!(
                "Composer did not accept the full prompt (got: \"{preview}\")."
            )));
        }
        Ok(())
    }

    async fn send_prompt_attempt(&self, _attempt: usize) -> Result<()> {
        let _ = self.call(UiaOp::SendPrompt, DEFAULT_UIA_TIMEOUT_MS).await?;
        Ok(())
    }

    async fn navigate_new_chat(&self) -> Result<PageSnapshot> {
        let _ = self.call(UiaOp::NewChat, DEFAULT_UIA_TIMEOUT_MS).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(15_000);
        loop {
            match self.snapshot().await {
                Ok(snap) => {
                    if is_sign_in_url(&snap.url) {
                        return Err(DriverError::sign_in_required(
                            format!(
                                "Gemini is asking for a Google sign-in ({}). {}",
                                snap.url,
                                crate::error::SIGN_IN_HINT
                            ),
                            Some(snap.url),
                        ));
                    }
                    if snap.editor_text.is_some()
                        && snap.conversation_id.is_none()
                        && snap.notebook_id.is_none()
                    {
                        return Ok(snap);
                    }
                    if tokio::time::Instant::now() >= deadline {
                        return Ok(snap);
                    }
                }
                Err(err @ DriverError::AuthRequired { .. }) => return Err(err),
                Err(err) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(err);
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn set_mode(&self, mode: &str) -> Result<ModeResult> {
        let wanted = mode.trim().to_ascii_lowercase();
        let _ = self
            .call(
                UiaOp::SetMode {
                    mode: wanted.clone(),
                },
                DEFAULT_UIA_TIMEOUT_MS,
            )
            .await?;
        let snap = self.snapshot().await?;
        if snap.mode.as_deref() != Some(wanted.as_str()) {
            return Err(DriverError::Other(format!(
                "Gemini did not switch to {wanted} mode."
            )));
        }
        Ok(ModeResult {
            mode: snap.mode,
            options: snap.mode_options,
            placeholder: snap.editor_placeholder,
        })
    }

    async fn models(&self) -> Result<ModelsResult> {
        match self.call(UiaOp::Models, DEFAULT_UIA_TIMEOUT_MS).await? {
            UiaReply::Models(m) => Ok(m),
            _ => unreachable!("unexpected UIA reply for Models"),
        }
    }

    async fn set_model(&self, name: &str) -> Result<SetModelResult> {
        match self
            .call(
                UiaOp::SetModel {
                    name: name.to_string(),
                },
                DEFAULT_UIA_TIMEOUT_MS,
            )
            .await?
        {
            UiaReply::SetModel(r) => Ok(r),
            _ => unreachable!("unexpected UIA reply for SetModel"),
        }
    }

    async fn thinking(&self) -> Result<ThinkingInfo> {
        match self.call(UiaOp::Thinking, DEFAULT_UIA_TIMEOUT_MS).await? {
            UiaReply::Thinking(t) => Ok(t),
            _ => unreachable!("unexpected UIA reply for Thinking"),
        }
    }

    async fn set_thinking(&self, level: &str) -> Result<ThinkingInfo> {
        match self
            .call(
                UiaOp::SetThinking {
                    level: level.to_string(),
                },
                DEFAULT_UIA_TIMEOUT_MS,
            )
            .await?
        {
            UiaReply::Thinking(t) => Ok(t),
            _ => unreachable!("unexpected UIA reply for SetThinking"),
        }
    }

    async fn tools(&self) -> Result<ToolsResult> {
        match self.call(UiaOp::Tools, DEFAULT_UIA_TIMEOUT_MS).await? {
            UiaReply::Tools(t) => Ok(t),
            _ => unreachable!("unexpected UIA reply for Tools"),
        }
    }

    async fn set_tool(&self, name: &str, enabled: bool) -> Result<SetToolResult> {
        match self
            .call(
                UiaOp::SetTool {
                    name: name.to_string(),
                    enabled,
                },
                DEFAULT_UIA_TIMEOUT_MS,
            )
            .await?
        {
            UiaReply::SetTool(t) => Ok(t),
            _ => unreachable!("unexpected UIA reply for SetTool"),
        }
    }

    async fn attach_files(&self, files: &[PathBuf]) -> Result<AttachResult> {
        match self
            .call(
                UiaOp::Attach {
                    paths: files.to_vec(),
                },
                60_000,
            )
            .await?
        {
            UiaReply::Attach(r) => Ok(r),
            _ => unreachable!("unexpected UIA reply for Attach"),
        }
    }

    async fn conversations(&self, limit: usize) -> Result<ConversationsResult> {
        let timeout_ms = if limit > 25 { 190_000 } else { DEFAULT_UIA_TIMEOUT_MS };
        match self
            .call(UiaOp::Conversations { limit }, timeout_ms)
            .await?
        {
            UiaReply::Conversations(c) => Ok(c),
            _ => unreachable!("unexpected UIA reply for Conversations"),
        }
    }

    async fn open_conversation(&self, query: &str) -> Result<ConversationItem> {
        match self
            .call(
                UiaOp::OpenConversation {
                    query: query.to_string(),
                },
                190_000,
            )
            .await?
        {
            UiaReply::ConversationItem(c) => Ok(c),
            _ => unreachable!("unexpected UIA reply for OpenConversation"),
        }
    }

    async fn notebooks(&self, limit: usize) -> Result<NotebooksResult> {
        match self
            .call(UiaOp::Notebooks { limit }, DEFAULT_UIA_TIMEOUT_MS)
            .await?
        {
            UiaReply::Notebooks(n) => Ok(n),
            _ => unreachable!("unexpected UIA reply for Notebooks"),
        }
    }

    async fn open_notebook(&self, query: &str) -> Result<OpenNotebookResult> {
        let found = match self
            .call(
                UiaOp::OpenNotebook {
                    query: query.to_string(),
                },
                DEFAULT_UIA_TIMEOUT_MS,
            )
            .await?
        {
            UiaReply::NotebookItem(n) => n,
            _ => unreachable!("unexpected UIA reply for OpenNotebook"),
        };

        let deadline = tokio::time::Instant::now() + Duration::from_millis(15_000);
        let mut snap = self.snapshot().await?;
        while tokio::time::Instant::now() < deadline
            && (snap.editor_text.is_none() || snap.notebook_id.as_deref() != Some(found.id.as_str()))
        {
            tokio::time::sleep(Duration::from_millis(350)).await;
            snap = self.snapshot().await?;
        }
        tokio::time::sleep(Duration::from_millis(600)).await;
        let past_chats = {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(10_000);
            let mut chats = Vec::new();
            loop {
                match self
                    .call(UiaOp::NotebookChats { limit: 500 }, DEFAULT_UIA_TIMEOUT_MS)
                    .await
                {
                    Ok(UiaReply::NotebookChats(res)) => {
                        chats = res.chats;
                        if !chats.is_empty() {
                            break;
                        }
                    }
                    _ => break,
                }
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
            chats
        };

        Ok(OpenNotebookResult {
            notebook: found,
            url: snap.url,
            notebook_id: snap.notebook_id,
            past_chats,
        })
    }

    async fn notebook_chats(&self, _notebook_id: &str) -> Result<NotebookChatsResult> {
        match self
            .call(UiaOp::NotebookChats { limit: 500 }, DEFAULT_UIA_TIMEOUT_MS)
            .await?
        {
            UiaReply::NotebookChats(c) => Ok(c),
            _ => unreachable!("unexpected UIA reply for NotebookChats"),
        }
    }

    async fn open_notebook_chat(&self, title: &str) -> Result<OpenNotebookChatResult> {
        let _ = self
            .call(
                UiaOp::OpenNotebookChat {
                    title: title.to_string(),
                },
                DEFAULT_UIA_TIMEOUT_MS,
            )
            .await?;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(25_000);
        tokio::time::sleep(Duration::from_millis(800)).await;
        let mut snap = self.snapshot().await?;
        while tokio::time::Instant::now() < deadline && snap.editor_text.is_none() {
            tokio::time::sleep(Duration::from_millis(400)).await;
            snap = self.snapshot().await?;
        }
        Ok(OpenNotebookChatResult {
            url: snap.url,
            conversation_id: snap.conversation_id,
        })
    }

    async fn new_notebook(&self, name: &str) -> Result<NewNotebookResult> {
        match self
            .call(
                UiaOp::NewNotebook {
                    name: name.to_string(),
                },
                60_000,
            )
            .await?
        {
            UiaReply::NewNotebook(r) => Ok(r),
            _ => unreachable!("unexpected UIA reply for NewNotebook"),
        }
    }

    async fn rename_notebook(&self, name: &str) -> Result<RenameNotebookResult> {
        match self
            .call(
                UiaOp::RenameNotebook {
                    name: name.to_string(),
                },
                DEFAULT_UIA_TIMEOUT_MS,
            )
            .await?
        {
            UiaReply::RenameNotebook(r) => Ok(r),
            _ => unreachable!("unexpected UIA reply for RenameNotebook"),
        }
    }

    async fn delete_notebook(&self) -> Result<DeleteNotebookResult> {
        match self.call(UiaOp::DeleteNotebook, DEFAULT_UIA_TIMEOUT_MS).await? {
            UiaReply::DeleteNotebook(r) => Ok(r),
            _ => unreachable!("unexpected UIA reply for DeleteNotebook"),
        }
    }

    async fn add_to_notebook(&self, notebook: &str) -> Result<AddToNotebookResult> {
        match self
            .call(
                UiaOp::AddToNotebook {
                    notebook: notebook.to_string(),
                },
                DEFAULT_UIA_TIMEOUT_MS,
            )
            .await?
        {
            UiaReply::AddToNotebook(r) => Ok(r),
            _ => unreachable!("unexpected UIA reply for AddToNotebook"),
        }
    }

    async fn stop(&self) -> Result<StopResult> {
        match self.call(UiaOp::Stop, DEFAULT_UIA_TIMEOUT_MS).await? {
            UiaReply::Stop(s) => Ok(s),
            _ => unreachable!("unexpected UIA reply for Stop"),
        }
    }

    async fn screenshot_bytes(&self) -> Result<Vec<u8>> {
        match self.call(UiaOp::Screenshot, DEFAULT_UIA_TIMEOUT_MS).await? {
            UiaReply::Bytes(b) => Ok(b),
            _ => unreachable!("unexpected UIA reply for Screenshot"),
        }
    }

    async fn extract_response_images(
        &self,
        dir: &Path,
        message_index: isize,
    ) -> Result<Vec<ImageDetail>> {
        match self
            .call(
                UiaOp::ExtractImages {
                    dir: dir.to_path_buf(),
                    message_index,
                },
                DEFAULT_UIA_TIMEOUT_MS,
            )
            .await?
        {
            UiaReply::Images(imgs) => Ok(imgs),
            _ => unreachable!("unexpected UIA reply for ExtractImages"),
        }
    }

    fn dispose(&self) {
        if let Ok(mut guard) = self.worker.lock() {
            // Dropping UiaWorkerHandle closes the channel, causing the MTA thread to exit and call CoUninitialize.
            *guard = None;
        }
    }
}
