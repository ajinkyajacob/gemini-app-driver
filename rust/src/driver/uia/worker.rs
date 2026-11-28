use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use tokio::sync::{mpsc, oneshot};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation3, IUIAutomationElement,
    IUIAutomationScrollItemPattern, IUIAutomationScrollPattern, ScrollAmount_LargeIncrement,
    ScrollAmount_NoAmount, UIA_EditControlTypeId, UIA_GroupControlTypeId,
    UIA_HyperlinkControlTypeId, UIA_ListItemControlTypeId, UIA_MenuControlTypeId,
    UIA_MenuItemControlTypeId, UIA_RadioButtonControlTypeId, UIA_ScrollItemPatternId,
    UIA_ScrollPatternId, UIA_TextControlTypeId, UIA_WindowControlTypeId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_RETURN;
use windows::Win32::UI::WindowsAndMessaging::{
    IsIconic, PostMessageW, SW_RESTORE, SetForegroundWindow, ShowWindow, WM_KEYDOWN, WM_KEYUP,
};

use crate::driver::uia::actions::{
    close_open_menus, ensure_notebooks_expanded, ensure_sidebar_open, expand_element,
    find_file_dialog, find_file_edit_in_dialog, find_open_button_in_dialog, find_tool_candidate,
    invoke_element, open_model_picker_menu, open_tools_menu, read_menu_entries,
    read_model_picker_data, read_notebook_chat_rows, read_thinking_from_open_picker,
    strip_selected_prefix, toggle_element, toggle_state_is_on, wait_for_file_dialog,
    wait_for_sidebar_links,
};
use crate::driver::uia::screenshot::{capture_window_rgba, crop_rgba, encode_png};
use crate::driver::uia::tree::{
    UiaCtx, collect_images, find_all_by_control_type, find_button_by_name, find_button_by_prefix,
    find_button_by_regex, find_descendant_by_class, find_docs, find_edit,
    find_first_by_control_type, find_gemini_window, find_hyperlink_by_name,
    find_hyperlink_by_url_regex, get_value, require_gemini_doc, require_gemini_window, safe_class,
    safe_hwnd, safe_name, scan_document, set_value,
};
use crate::driver::{
    AddToNotebookResult, AttachResult, BackendAuthSnapshot, ConversationItem, ConversationsResult,
    DeleteNotebookResult, ImageDetail, ModelsResult, NewNotebookResult, NotebookChatsResult,
    NotebookItem, NotebooksResult, PageSnapshot, RenameNotebookResult, SetModelResult,
    SetToolResult, StopResult, ThinkingInfo, ToolsResult,
};
use crate::error::{AuthState, DriverError, Result};
use crate::process::find_gemini_pids;

static RE_CONV_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)/app/([0-9a-f]+)").expect("valid conv url regex"));
static RE_CONV_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https://gemini\.google\.com(/app/([0-9a-f]+))").expect("valid conv link regex")
});
static RE_CONV_SIDEBAR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https://gemini\.google\.com/app/[0-9a-f]+").expect("valid conv sidebar regex")
});
static RE_NB_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)/notebook/([0-9a-f-]{36})").expect("valid notebook url regex")
});
static RE_NB_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https://gemini\.google\.com(/notebook/([0-9a-f-]{36}))$")
        .expect("valid notebook link regex")
});
static RE_NB_SIDEBAR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https://gemini\.google\.com/notebook/[0-9a-f-]{36}$")
        .expect("valid nb sidebar regex")
});
static RE_NEW_CHAT_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^https://gemini\.google\.com/app/?$").expect("valid new chat"));
static RE_NEW_NB_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https://gemini\.google\.com/notebooks/create$").expect("valid new nb")
});
static RE_SEND_BTN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^send( message)?$").expect("valid send btn"));
static RE_STOP_BTN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)stop (response|generating)").expect("valid stop btn"));
static RE_NB_SETTINGS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)notebook settings").expect("valid nb settings"));
static RE_DELETE_CONFIRM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^delete( everywhere)?$").expect("valid del confirm"));
static RE_NB_INPUT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)Project or idea|Name of the notebook").expect("valid nb input")
});

#[derive(Debug)]
pub struct ProbeDoc {
    pub name: String,
    pub url: String,
}

#[derive(Debug)]
pub struct ProbeInfo {
    pub found: bool,
    pub docs: Vec<ProbeDoc>,
}

#[derive(Debug)]
pub struct SetPromptInfo {
    pub editor_text: String,
    pub editor_empty: bool,
}

#[derive(Debug)]
pub enum UiaOp {
    Probe,
    BringToFront,
    SnapshotRaw,
    Snapshot,
    SetPrompt { text: String },
    SendPrompt,
    NewChat,
    SetMode { mode: String },
    Models,
    SetModel { name: String },
    Thinking,
    SetThinking { level: String },
    Tools,
    SetTool { name: String, enabled: bool },
    Attach { paths: Vec<PathBuf> },
    Conversations { limit: usize },
    OpenConversation { query: String },
    Notebooks { limit: usize },
    OpenNotebook { query: String },
    NotebookChats,
    OpenNotebookChat { title: String },
    NewNotebook { name: String },
    RenameNotebook { name: String },
    DeleteNotebook,
    AddToNotebook { notebook: String },
    Stop,
    Screenshot,
    ExtractImages { dir: PathBuf, message_index: isize },
}

#[derive(Debug)]
pub enum UiaReply {
    Probe(ProbeInfo),
    Bool(bool),
    AuthSnapshot(BackendAuthSnapshot),
    Snapshot(PageSnapshot),
    SetPrompt(SetPromptInfo),
    Unit,
    Models(ModelsResult),
    SetModel(SetModelResult),
    Thinking(ThinkingInfo),
    Tools(ToolsResult),
    SetTool(SetToolResult),
    Attach(AttachResult),
    Conversations(ConversationsResult),
    ConversationItem(ConversationItem),
    Notebooks(NotebooksResult),
    NotebookItem(NotebookItem),
    NotebookChats(NotebookChatsResult),
    NewNotebook(NewNotebookResult),
    RenameNotebook(RenameNotebookResult),
    DeleteNotebook(DeleteNotebookResult),
    AddToNotebook(AddToNotebookResult),
    Stop(StopResult),
    Bytes(Vec<u8>),
    Images(Vec<ImageDetail>),
}

struct ComGuard;

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

#[derive(Clone)]
pub struct UiaWorkerHandle {
    tx: mpsc::UnboundedSender<(UiaOp, oneshot::Sender<Result<UiaReply>>)>,
}

impl UiaWorkerHandle {
    pub fn spawn() -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<(UiaOp, oneshot::Sender<Result<UiaReply>>)>();
        thread::Builder::new()
            .name("gemini-uia-mta".to_string())
            .spawn(move || {
                unsafe {
                    let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
                    if hr.is_err() {
                        while let Some((_, reply)) = rx.blocking_recv() {
                            let _ = reply.send(Err(DriverError::Windows(hr.into())));
                        }
                        return;
                    }
                }
                let _com_guard = ComGuard;

                let ctx = match init_uia_ctx() {
                    Ok(c) => c,
                    Err(err) => {
                        let msg = err.to_string();
                        while let Some((_, reply)) = rx.blocking_recv() {
                            let _ = reply.send(Err(DriverError::Other(msg.clone())));
                        }
                        return;
                    }
                };

                while let Some((op, reply)) = rx.blocking_recv() {
                    let res = dispatch_op(&ctx, op);
                    let _ = reply.send(res);
                }
            })
            .expect("spawn UIA MTA worker thread");

        Self { tx }
    }

    pub async fn call(&self, op: UiaOp, timeout_ms: u64) -> Result<UiaReply> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send((op, reply_tx))
            .map_err(|_| DriverError::Other("UIA worker thread stopped.".to_string()))?;

        tokio::time::timeout(Duration::from_millis(timeout_ms), reply_rx)
            .await
            .map_err(|_| DriverError::Timeout("UIA operation timed out.".to_string()))?
            .map_err(|_| DriverError::Other("UIA worker dropped response.".to_string()))?
    }
}

fn init_uia_ctx() -> Result<UiaCtx> {
    unsafe {
        if let Ok(auto3) = CoCreateInstance::<_, IUIAutomation3>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) {
            let _ = auto3.SetConnectionTimeout(5000);
            let _ = auto3.SetTransactionTimeout(10_000);
            let automation: IUIAutomation = windows::core::Interface::cast(&auto3)?;
            let walker = automation.ControlViewWalker()?;
            return Ok(UiaCtx { automation, walker });
        }
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let walker = automation.ControlViewWalker()?;
        Ok(UiaCtx { automation, walker })
    }
}

fn dispatch_op(ctx: &UiaCtx, op: UiaOp) -> Result<UiaReply> {
    match op {
        UiaOp::Probe => Ok(UiaReply::Probe(op_probe(ctx))),
        UiaOp::BringToFront => Ok(UiaReply::Bool(op_bring_to_front(ctx)?)),
        UiaOp::SnapshotRaw => Ok(UiaReply::AuthSnapshot(op_snapshot_raw(ctx)?)),
        UiaOp::Snapshot => Ok(UiaReply::Snapshot(op_snapshot(ctx)?)),
        UiaOp::SetPrompt { text } => Ok(UiaReply::SetPrompt(op_set_prompt(ctx, &text)?)),
        UiaOp::SendPrompt => {
            op_send_prompt(ctx)?;
            Ok(UiaReply::Unit)
        }
        UiaOp::NewChat => {
            op_new_chat(ctx)?;
            Ok(UiaReply::Unit)
        }
        UiaOp::SetMode { mode } => {
            op_set_mode(ctx, &mode)?;
            Ok(UiaReply::Unit)
        }
        UiaOp::Models => Ok(UiaReply::Models(op_models(ctx)?)),
        UiaOp::SetModel { name } => Ok(UiaReply::SetModel(op_set_model(ctx, &name)?)),
        UiaOp::Thinking => Ok(UiaReply::Thinking(op_thinking(ctx)?)),
        UiaOp::SetThinking { level } => Ok(UiaReply::Thinking(op_set_thinking(ctx, &level)?)),
        UiaOp::Tools => Ok(UiaReply::Tools(op_tools(ctx)?)),
        UiaOp::SetTool { name, enabled } => Ok(UiaReply::SetTool(op_set_tool(ctx, &name, enabled)?)),
        UiaOp::Attach { paths } => Ok(UiaReply::Attach(op_attach(ctx, &paths)?)),
        UiaOp::Conversations { limit } => Ok(UiaReply::Conversations(op_conversations(ctx, limit)?)),
        UiaOp::OpenConversation { query } => {
            Ok(UiaReply::ConversationItem(op_open_conversation(ctx, &query)?))
        }
        UiaOp::Notebooks { limit } => Ok(UiaReply::Notebooks(op_notebooks(ctx, limit)?)),
        UiaOp::OpenNotebook { query } => Ok(UiaReply::NotebookItem(op_open_notebook(ctx, &query)?)),
        UiaOp::NotebookChats => Ok(UiaReply::NotebookChats(op_notebook_chats(ctx)?)),
        UiaOp::OpenNotebookChat { title } => {
            op_open_notebook_chat(ctx, &title)?;
            Ok(UiaReply::Unit)
        }
        UiaOp::NewNotebook { name } => Ok(UiaReply::NewNotebook(op_new_notebook(ctx, &name)?)),
        UiaOp::RenameNotebook { name } => {
            Ok(UiaReply::RenameNotebook(op_rename_notebook(ctx, &name)?))
        }
        UiaOp::DeleteNotebook => Ok(UiaReply::DeleteNotebook(op_delete_notebook(ctx)?)),
        UiaOp::AddToNotebook { notebook } => {
            Ok(UiaReply::AddToNotebook(op_add_to_notebook(ctx, &notebook)?))
        }
        UiaOp::Stop => Ok(UiaReply::Stop(op_stop(ctx)?)),
        UiaOp::Screenshot => Ok(UiaReply::Bytes(op_screenshot(ctx)?)),
        UiaOp::ExtractImages { dir, message_index } => {
            Ok(UiaReply::Images(op_extract_images(ctx, &dir, message_index)?))
        }
    }
}

fn op_probe(ctx: &UiaCtx) -> ProbeInfo {
    let Some(win) = find_gemini_window(ctx, false) else {
        return ProbeInfo {
            found: false,
            docs: Vec::new(),
        };
    };
    let docs = crate::driver::uia::tree::find_root_docs(ctx, &win)
        .into_iter()
        .map(|d| ProbeDoc {
            name: safe_name(&d),
            url: get_value(&d).unwrap_or_default(),
        })
        .collect();
    ProbeInfo { found: true, docs }
}

fn op_bring_to_front(ctx: &UiaCtx) -> Result<bool> {
    let win = require_gemini_window(ctx, false)?;
    if let Some(hwnd) = safe_hwnd(&win) {
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
        }
    }
    Ok(true)
}

fn build_page_snapshot(ctx: &UiaCtx, gemini_doc: &windows::Win32::UI::Accessibility::IUIAutomationElement) -> PageSnapshot {
    let url = get_value(gemini_doc).unwrap_or_else(|| "https://gemini.google.com/app".to_string());
    let conversation_id = RE_CONV_URL
        .captures(&url)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string());
    let notebook_id = RE_NB_URL
        .captures(&url)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string());

    let scan = scan_document(ctx, gemini_doc);
    PageSnapshot {
        url,
        conversation_id,
        notebook_id,
        editor_text: scan.editor_text,
        editor_empty: scan.editor_empty,
        editor_placeholder: scan.editor_placeholder,
        streaming: scan.streaming,
        messages: scan.messages,
        model: scan.model,
        mode: scan.mode,
        mode_options: scan.mode_options,
        account: scan.account,
    }
}

fn op_snapshot_raw(ctx: &UiaCtx) -> Result<BackendAuthSnapshot> {
    let win = require_gemini_window(ctx, true)?;
    let docs = find_docs(ctx, &win);
    let Some(gemini_doc) = docs.gemini_doc else {
        let state = if docs.auth_doc.is_some() {
            AuthState::SignInRequired
        } else {
            AuthState::Unknown
        };
        let url = docs
            .auth_doc
            .as_ref()
            .and_then(get_value)
            .or_else(|| docs.target_urls.first().cloned());
        return Ok(BackendAuthSnapshot {
            state,
            url,
            targets: docs.target_urls,
            page: None,
            hint: None,
        });
    };

    let page = build_page_snapshot(ctx, &gemini_doc);
    let url = Some(page.url.clone());
    Ok(BackendAuthSnapshot {
        state: AuthState::SignedIn,
        url,
        targets: docs.target_urls,
        page: Some(page),
        hint: None,
    })
}

fn op_snapshot(ctx: &UiaCtx) -> Result<PageSnapshot> {
    let doc = require_gemini_doc(ctx)?;
    Ok(build_page_snapshot(ctx, &doc))
}

fn op_set_prompt(ctx: &UiaCtx, text: &str) -> Result<SetPromptInfo> {
    let doc = require_gemini_doc(ctx)?;
    let edit = find_edit(ctx, &doc)
        .ok_or_else(|| DriverError::Other("Gemini prompt editor was not found.".to_string()))?;

    if text.is_empty() && safe_class(&edit).contains("ql-blank") {
        return Ok(SetPromptInfo {
            editor_text: String::new(),
            editor_empty: true,
        });
    }

    set_value(&edit, text)?;
    thread::sleep(Duration::from_millis(150));

    let mut cls = safe_class(&edit);
    let mut val = if cls.contains("ql-blank") {
        String::new()
    } else {
        get_value(&edit).unwrap_or_default()
    };

    if text.is_empty() && !cls.contains("ql-blank") && !val.trim().is_empty() {
        // Quill may take an extra moment to re-apply ql-blank after clearing.
        for _ in 0..5 {
            thread::sleep(Duration::from_millis(100));
            cls = safe_class(&edit);
            if cls.contains("ql-blank") {
                val.clear();
                break;
            }
            val = get_value(&edit).unwrap_or_default();
            if val.trim().is_empty() {
                break;
            }
        }
    } else if !text.is_empty() && (cls.contains("ql-blank") || val.trim().is_empty()) {
        // Quill may take >150ms to remove ql-blank and reflect ValuePattern after SetValue.
        for _ in 0..8 {
            thread::sleep(Duration::from_millis(100));
            cls = safe_class(&edit);
            if !cls.contains("ql-blank") {
                val = get_value(&edit).unwrap_or_default();
                if !val.trim().is_empty() {
                    break;
                }
            }
        }
    }

    Ok(SetPromptInfo {
        editor_empty: cls.contains("ql-blank") || val.trim().is_empty(),
        editor_text: val,
    })
}

fn op_send_prompt(ctx: &UiaCtx) -> Result<()> {
    let doc = require_gemini_doc(ctx)?;
    if let Some(send_btn) = find_button_by_regex(ctx, &doc, &RE_SEND_BTN) {
        invoke_element(&send_btn)?;
        return Ok(());
    }
    if let Some(edit) = find_edit(ctx, &doc) {
        unsafe {
            let _ = edit.SetFocus();
        }
        let win = require_gemini_window(ctx, true)?;
        if let Some(hwnd) = safe_hwnd(&win) {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_KEYDOWN, WPARAM(VK_RETURN.0 as usize), LPARAM(0));
                let _ = PostMessageW(Some(hwnd), WM_KEYUP, WPARAM(VK_RETURN.0 as usize), LPARAM(0));
            }
        }
        return Ok(());
    }
    Err(DriverError::Other(
        "Could not find Send message button or editor.".to_string(),
    ))
}

fn op_new_chat(ctx: &UiaCtx) -> Result<()> {
    let doc = require_gemini_doc(ctx)?;
    ensure_sidebar_open(ctx, &doc);
    let link = find_hyperlink_by_url_regex(ctx, &doc, &RE_NEW_CHAT_LINK)
        .or_else(|| find_hyperlink_by_name(ctx, &doc, "New chat"))
        .ok_or_else(|| DriverError::Other("Could not find the New chat link.".to_string()))?;
    invoke_element(&link)
}

fn op_set_mode(ctx: &UiaCtx, mode: &str) -> Result<()> {
    let wanted = mode.trim().to_ascii_lowercase();
    if wanted != "chat" && wanted != "task" {
        return Err(DriverError::InvalidInput(
            "mode must be \"chat\" or \"task\"".to_string(),
        ));
    }
    let doc = require_gemini_doc(ctx)?;
    let target = find_all_by_control_type(
        ctx,
        &doc,
        windows::Win32::UI::Accessibility::UIA_ButtonControlTypeId,
    )
    .into_iter()
    .find(|b| {
        safe_class(b).contains("gem-segmented-button-action")
            && safe_name(b).trim().eq_ignore_ascii_case(&wanted)
    })
    .ok_or_else(|| {
        DriverError::InvalidInput(
            "Chat/Task mode can only be chosen in a new chat. Start a new chat first.".to_string(),
        )
    })?;

    let (is_on, _) = toggle_state_is_on(&target).unwrap_or((false, false));
    if !is_on {
        if toggle_element(&target).is_err() {
            invoke_element(&target)?;
        }
    }
    thread::sleep(Duration::from_millis(500));
    Ok(())
}

fn op_models(ctx: &UiaCtx) -> Result<ModelsResult> {
    let doc = require_gemini_doc(ctx)?;
    let picker = open_model_picker_menu(ctx, &doc)?;
    let res = read_model_picker_data(ctx, &doc);
    close_open_menus(ctx, &doc, Some(&picker));
    Ok(res)
}

fn op_set_model(ctx: &UiaCtx, name: &str) -> Result<SetModelResult> {
    let wanted = name.trim();
    if wanted.is_empty() {
        return Err(DriverError::InvalidInput("model name is required".to_string()));
    }
    let doc = require_gemini_doc(ctx)?;
    let picker = open_model_picker_menu(ctx, &doc)?;
    let click_res: Result<()> = (|| {
        let menu = find_first_by_control_type(ctx, &doc, UIA_MenuControlTypeId)
            .ok_or_else(|| DriverError::Other("Gemini model menu did not open.".to_string()))?;
        let radios = find_all_by_control_type(ctx, &menu, UIA_RadioButtonControlTypeId);
        let mut exact = None;
        let mut partial = None;
        let mut available = Vec::new();
        let w_low = wanted.to_ascii_lowercase();

        for r in radios {
            let clean = strip_selected_prefix(&safe_name(&r));
            let c_low = clean.to_ascii_lowercase();
            available.push(clean);
            if c_low == w_low {
                exact = Some(r);
            } else if partial.is_none() && (c_low.contains(&w_low) || w_low.contains(&c_low)) {
                partial = Some(r);
            }
        }
        let target = exact.or(partial).ok_or_else(|| {
            DriverError::InvalidInput(format!(
                "Unknown model \"{wanted}\". Available: {}",
                available.join(", ")
            ))
        })?;
        invoke_element(&target)?;
        thread::sleep(Duration::from_millis(700));
        Ok(())
    })();
    close_open_menus(ctx, &doc, Some(&picker));
    click_res?;

    let picker2 = open_model_picker_menu(ctx, &doc)?;
    let info = read_model_picker_data(ctx, &doc);
    close_open_menus(ctx, &doc, Some(&picker2));
    let current = info.current.unwrap_or_default();
    let cur_l = current.to_ascii_lowercase();
    let req_l = wanted.to_ascii_lowercase();
    if current.is_empty() || (!cur_l.contains(&req_l) && !req_l.contains(&cur_l)) {
        return Err(DriverError::Other(format!(
            "Gemini did not switch to \"{wanted}\" (current: {}).",
            if current.is_empty() { "unknown" } else { &current }
        )));
    }
    Ok(SetModelResult {
        model: current,
        requested: wanted.to_string(),
    })
}

fn op_thinking(ctx: &UiaCtx) -> Result<ThinkingInfo> {
    let doc = require_gemini_doc(ctx)?;
    let picker = open_model_picker_menu(ctx, &doc)?;
    let menu = find_first_by_control_type(ctx, &doc, UIA_MenuControlTypeId);
    let res = read_thinking_from_open_picker(ctx, &doc, menu.as_ref());
    close_open_menus(ctx, &doc, Some(&picker));
    Ok(res)
}

fn op_set_thinking(ctx: &UiaCtx, level: &str) -> Result<ThinkingInfo> {
    let wanted = level.trim().to_ascii_lowercase();
    if !matches!(wanted.as_str(), "low" | "medium" | "high") {
        return Err(DriverError::InvalidInput(
            "thinking level must be \"low\", \"medium\" or \"high\"".to_string(),
        ));
    }
    let doc = require_gemini_doc(ctx)?;
    let picker = open_model_picker_menu(ctx, &doc)?;
    let re_level = Regex::new(&format!(r"(?i)^{}\b", regex::escape(&wanted)))
        .map_err(|e| DriverError::Other(e.to_string()))?;

    let click_res: Result<()> = (|| {
        if let Some(menu) = find_first_by_control_type(ctx, &doc, UIA_MenuControlTypeId) {
            for mi in find_all_by_control_type(ctx, &menu, UIA_MenuItemControlTypeId) {
                if safe_name(&mi).eq_ignore_ascii_case("Thinking level") {
                    let _ = expand_element(&mi);
                    thread::sleep(Duration::from_millis(500));
                    break;
                }
            }
        }

        let target = find_all_by_control_type(ctx, &doc, UIA_RadioButtonControlTypeId)
            .into_iter()
            .find(|r| {
                let clean = strip_selected_prefix(&safe_name(r));
                re_level.is_match(&clean)
            })
            .ok_or_else(|| {
                DriverError::InvalidInput(format!("Unknown thinking level \"{level}\"."))
            })?;
        invoke_element(&target)?;
        thread::sleep(Duration::from_millis(600));
        Ok(())
    })();
    close_open_menus(ctx, &doc, Some(&picker));
    click_res?;
    op_thinking(ctx)
}

fn op_tools(ctx: &UiaCtx) -> Result<ToolsResult> {
    let doc = require_gemini_doc(ctx)?;
    let trigger = open_tools_menu(ctx, &doc)?;
    thread::sleep(Duration::from_millis(400));
    let tools = read_menu_entries(ctx, &doc);
    let mut more_tools = Vec::new();
    for mi in find_all_by_control_type(ctx, &doc, UIA_MenuItemControlTypeId) {
        if safe_name(&mi).eq_ignore_ascii_case("More tools") {
            let _ = expand_element(&mi);
            thread::sleep(Duration::from_millis(500));
            for entry in read_menu_entries(ctx, &doc) {
                if !tools.iter().any(|t| t.name.eq_ignore_ascii_case(&entry.name)) {
                    more_tools.push(entry);
                }
            }
            break;
        }
    }
    close_open_menus(ctx, &doc, Some(&trigger));
    Ok(ToolsResult { tools, more_tools })
}

fn op_set_tool(ctx: &UiaCtx, name: &str, enabled: bool) -> Result<SetToolResult> {
    let wanted = name.trim();
    if wanted.is_empty() {
        return Err(DriverError::InvalidInput("tool name is required".to_string()));
    }
    let doc = require_gemini_doc(ctx)?;
    let mut trigger = open_tools_menu(ctx, &doc)?;
    let res: Result<SetToolResult> = (|| {
        thread::sleep(Duration::from_millis(400));
        let mut target = find_tool_candidate(ctx, &doc, wanted);
        if target.is_none() {
            for mi in find_all_by_control_type(ctx, &doc, UIA_MenuItemControlTypeId) {
                if safe_name(&mi).eq_ignore_ascii_case("More tools") {
                    let _ = expand_element(&mi);
                    thread::sleep(Duration::from_millis(500));
                    break;
                }
            }
            target = find_tool_candidate(ctx, &doc, wanted);
        }

        let Some(target) = target else {
            let names: Vec<_> = read_menu_entries(ctx, &doc)
                .into_iter()
                .map(|e| e.name)
                .collect();
            return Err(DriverError::InvalidInput(format!(
                "Unknown tool \"{wanted}\". Available: {}",
                names.join(", ")
            )));
        };

        let target_name = safe_name(&target).trim().to_string();
        let (currently_on, _) = toggle_state_is_on(&target)?;
        if currently_on != enabled {
            toggle_element(&target)?;
            thread::sleep(Duration::from_millis(600));
        }

        // Toggling a tool may auto-close the menu (Indeterminate ToggleState);
        // re-open and re-read from the live menu item to verify state.
        let mut final_on = enabled;
        let mut needs_reopen = find_first_by_control_type(ctx, &doc, UIA_MenuControlTypeId).is_none();
        if !needs_reopen {
            match toggle_state_is_on(&target) {
                Ok((_, true)) | Err(_) => needs_reopen = true,
                Ok((on, false)) => final_on = on,
            }
        }
        if needs_reopen {
            trigger = open_tools_menu(ctx, &doc)?;
            thread::sleep(Duration::from_millis(400));
            let mut refreshed = find_tool_candidate(ctx, &doc, &target_name);
            if refreshed.is_none() {
                for mi in find_all_by_control_type(ctx, &doc, UIA_MenuItemControlTypeId) {
                    if safe_name(&mi).eq_ignore_ascii_case("More tools") {
                        let _ = expand_element(&mi);
                        thread::sleep(Duration::from_millis(500));
                        break;
                    }
                }
                refreshed = find_tool_candidate(ctx, &doc, &target_name);
            }
            if let Some(ref r) = refreshed
                && let Ok((on, _)) = toggle_state_is_on(r)
            {
                final_on = on;
            }
        }

        Ok(SetToolResult {
            tool: target_name,
            enabled: final_on,
        })
    })();
    close_open_menus(ctx, &doc, Some(&trigger));
    res
}

fn op_attach(ctx: &UiaCtx, paths: &[PathBuf]) -> Result<AttachResult> {
    if paths.is_empty() {
        return Err(DriverError::InvalidInput("No files to attach.".to_string()));
    }
    let mut path_strs = Vec::with_capacity(paths.len());
    for p in paths {
        if !p.exists() {
            return Err(DriverError::InvalidInput(format!(
                "File not found: {}",
                p.display()
            )));
        }
        path_strs.push(p.to_string_lossy().into_owned());
    }

    let win = require_gemini_window(ctx, true)?;
    let doc = require_gemini_doc(ctx)?;
    let gemini_pids: HashSet<u32> = find_gemini_pids().into_iter().collect();

    for file_path in &path_strs {
        let mut trigger = open_tools_menu(ctx, &doc)?;
        let mut upload_item = None;
        let menu_deadline = Instant::now() + Duration::from_millis(2500);
        while Instant::now() < menu_deadline {
            thread::sleep(Duration::from_millis(200));
            upload_item = find_all_by_control_type(ctx, &doc, UIA_MenuItemControlTypeId)
                .into_iter()
                .find(|mi| safe_name(mi).to_ascii_lowercase().starts_with("upload files"));
            if upload_item.is_some() {
                break;
            }
            if find_first_by_control_type(ctx, &doc, UIA_MenuControlTypeId).is_none() {
                trigger = open_tools_menu(ctx, &doc)?;
            }
        }

        let Some(upload_item) = upload_item else {
            close_open_menus(ctx, &doc, Some(&trigger));
            return Err(DriverError::Other(
                "Upload files menu item was not found.".to_string(),
            ));
        };
        invoke_element(&upload_item)?;

        let dlg = wait_for_file_dialog(ctx, &win, &gemini_pids, 6000).ok_or_else(|| {
            DriverError::Other("Windows file picker dialog did not appear.".to_string())
        })?;
        let file_edit = find_file_edit_in_dialog(ctx, &dlg).ok_or_else(|| {
            DriverError::Other("File name edit box was not found in Open dialog.".to_string())
        })?;
        set_value(&file_edit, file_path)?;
        thread::sleep(Duration::from_millis(200));

        let open_btn = find_open_button_in_dialog(ctx, &dlg).ok_or_else(|| {
            DriverError::Other("Open button was not found in file dialog.".to_string())
        })?;
        invoke_element(&open_btn)?;

        let close_deadline = Instant::now() + Duration::from_millis(5000);
        let mut closed = false;
        while Instant::now() < close_deadline {
            if find_file_dialog(ctx, &win, &gemini_pids).is_none() {
                closed = true;
                break;
            }
            thread::sleep(Duration::from_millis(150));
        }
        if !closed {
            return Err(DriverError::Other(format!(
                "Windows file picker dialog did not close for {file_path}"
            )));
        }
        thread::sleep(Duration::from_millis(500));
    }

    Ok(AttachResult {
        uploaded: path_strs.len(),
        media: None,
        documents: None,
        attachments: None,
        groups: None,
        files: Some(path_strs),
    })
}

fn scroll_sidebar_anchor(ctx: &UiaCtx, anchor: &IUIAutomationElement) -> bool {
    let mut scrolled = false;
    if let Ok(item_pat) = unsafe {
        anchor.GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId)
    } && unsafe { item_pat.ScrollIntoView().is_ok() }
    {
        scrolled = true;
    }

    let mut cur = anchor.clone();
    for _ in 0..8 {
        let Ok(parent) = (unsafe { ctx.walker.GetParentElement(&cur) }) else {
            break;
        };
        if let Ok(scroll_pat) = unsafe {
            parent.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
        } {
            let can_v = unsafe { scroll_pat.CurrentVerticallyScrollable() }
                .map(|b| b.as_bool())
                .unwrap_or(false);
            if can_v {
                let moved = unsafe {
                    scroll_pat.SetScrollPercent(-1.0, 100.0).is_ok()
                        || scroll_pat
                            .Scroll(ScrollAmount_NoAmount, ScrollAmount_LargeIncrement)
                            .is_ok()
                };
                if moved {
                    scrolled = true;
                }
                break;
            }
        }
        cur = parent;
    }
    scrolled
}

fn wait_for_more_conv_links(
    ctx: &UiaCtx,
    doc: &IUIAutomationElement,
    prev_seen: &HashSet<String>,
    timeout_ms: u64,
) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(200));
        for link in find_all_by_control_type(ctx, doc, UIA_HyperlinkControlTypeId) {
            let val = get_value(&link).unwrap_or_default();
            if let Some(caps) = RE_CONV_LINK.captures(&val) {
                let key = caps[2].to_ascii_lowercase();
                if !prev_seen.contains(&key) && !safe_name(&link).trim().is_empty() {
                    return;
                }
            }
        }
    }
}

fn op_conversations(ctx: &UiaCtx, limit: usize) -> Result<ConversationsResult> {
    let doc = require_gemini_doc(ctx)?;
    ensure_sidebar_open(ctx, &doc);
    wait_for_sidebar_links(ctx, &doc, &RE_CONV_SIDEBAR, 5000);

    let mut items = Vec::new();
    let mut seen = HashSet::new();
    let mut idle_scrolls = 0usize;
    let deadline = Instant::now() + Duration::from_secs(180);

    for pass in 0..200 {
        let mut added = 0usize;
        let mut last_link: Option<IUIAutomationElement> = None;

        for link in find_all_by_control_type(ctx, &doc, UIA_HyperlinkControlTypeId) {
            let val = get_value(&link).unwrap_or_default();
            let Some(caps) = RE_CONV_LINK.captures(&val) else {
                continue;
            };
            let href = caps[1].to_string();
            let id = caps[2].to_string();
            let key = id.to_ascii_lowercase();
            let title = safe_name(&link).trim().to_string();
            if title.is_empty() {
                continue;
            }
            last_link = Some(link);
            if seen.contains(&key) {
                continue;
            }
            seen.insert(key);
            items.push(ConversationItem { id, title, href });
            added += 1;
            if items.len() >= limit {
                break;
            }
        }

        if items.len() >= limit || Instant::now() >= deadline {
            break;
        }
        if pass > 0 && added == 0 {
            idle_scrolls += 1;
            if idle_scrolls >= 3 {
                break;
            }
        } else {
            idle_scrolls = 0;
        }
        let Some(anchor) = last_link else {
            break;
        };
        if !scroll_sidebar_anchor(ctx, &anchor) {
            break;
        }
        wait_for_more_conv_links(ctx, &doc, &seen, 2200);
    }

    Ok(ConversationsResult {
        conversations: items,
    })
}

fn op_open_conversation(ctx: &UiaCtx, query: &str) -> Result<ConversationItem> {
    let doc = require_gemini_doc(ctx)?;
    ensure_sidebar_open(ctx, &doc);
    wait_for_sidebar_links(ctx, &doc, &RE_CONV_SIDEBAR, 5000);

    let needle = query.trim().to_ascii_lowercase();
    let is_id_query = needle.len() >= 8 && needle.chars().all(|c| c.is_ascii_hexdigit());
    let mut sample = Vec::new();
    let mut seen = HashSet::new();
    let mut by_id = None;
    let mut exact = None;
    let mut partial = None;
    let mut idle_scrolls = 0usize;
    let deadline = Instant::now() + Duration::from_secs(180);

    for pass in 0..200 {
        let mut added = 0usize;
        let mut last_link: Option<IUIAutomationElement> = None;

        for link in find_all_by_control_type(ctx, &doc, UIA_HyperlinkControlTypeId) {
            let val = get_value(&link).unwrap_or_default();
            let Some(caps) = RE_CONV_LINK.captures(&val) else {
                continue;
            };
            let href = caps[1].to_string();
            let id = caps[2].to_string();
            let key = id.to_ascii_lowercase();
            let title = safe_name(&link).trim().to_string();
            if title.is_empty() {
                continue;
            }
            last_link = Some(link.clone());
            if seen.insert(key) {
                added += 1;
                if sample.len() < 10 {
                    sample.push(format!("- {title} ({id})"));
                }
            }
            let meta = ConversationItem {
                id: id.clone(),
                title: title.clone(),
                href,
            };
            if id.eq_ignore_ascii_case(&needle) {
                by_id = Some((link, meta));
                break;
            } else if exact.is_none() && title.eq_ignore_ascii_case(&needle) {
                exact = Some((link, meta));
            } else if partial.is_none() && title.to_ascii_lowercase().contains(&needle) {
                partial = Some((link, meta));
            }
        }

        if by_id.is_some()
            || (!is_id_query && (exact.is_some() || partial.is_some()))
            || Instant::now() >= deadline
        {
            break;
        }
        if pass > 0 && added == 0 {
            idle_scrolls += 1;
            if idle_scrolls >= 3 {
                break;
            }
        } else {
            idle_scrolls = 0;
        }
        let Some(anchor) = last_link else {
            break;
        };
        if !scroll_sidebar_anchor(ctx, &anchor) {
            break;
        }
        wait_for_more_conv_links(ctx, &doc, &seen, 2200);
    }

    let Some((target, item)) = by_id.or(exact).or(partial) else {
        return Err(DriverError::InvalidInput(format!(
            "No conversation matched \"{query}\". Some available conversations:\n{}",
            sample.join("\n")
        )));
    };
    invoke_element(&target)?;
    Ok(item)
}

fn op_notebooks(ctx: &UiaCtx, limit: usize) -> Result<NotebooksResult> {
    let doc = require_gemini_doc(ctx)?;
    ensure_sidebar_open(ctx, &doc);
    ensure_notebooks_expanded(ctx, &doc);
    wait_for_sidebar_links(ctx, &doc, &RE_NB_SIDEBAR, 4000);

    let current_url = get_value(&doc).unwrap_or_default();
    let current_notebook = RE_NB_URL
        .captures(&current_url)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string());

    let mut items = Vec::new();
    let mut seen = HashSet::new();
    for link in find_all_by_control_type(ctx, &doc, UIA_HyperlinkControlTypeId) {
        let val = get_value(&link).unwrap_or_default();
        let Some(caps) = RE_NB_LINK.captures(&val) else {
            continue;
        };
        let href = caps[1].to_string();
        let id = caps[2].to_string();
        let key = id.to_ascii_lowercase();
        if seen.contains(&key) {
            continue;
        }
        let title = safe_name(&link).trim().to_string();
        if title.is_empty() {
            continue;
        }
        seen.insert(key);
        items.push(NotebookItem { id, title, href });
        if items.len() >= limit {
            break;
        }
    }

    Ok(NotebooksResult {
        current_notebook,
        notebooks: items,
    })
}

fn op_open_notebook(ctx: &UiaCtx, query: &str) -> Result<NotebookItem> {
    let doc = require_gemini_doc(ctx)?;
    ensure_sidebar_open(ctx, &doc);
    ensure_notebooks_expanded(ctx, &doc);
    wait_for_sidebar_links(ctx, &doc, &RE_NB_SIDEBAR, 4000);

    let needle = query.trim().to_ascii_lowercase();
    let mut sample = Vec::new();
    let mut by_id = None;
    let mut exact = None;
    let mut partial = None;

    for link in find_all_by_control_type(ctx, &doc, UIA_HyperlinkControlTypeId) {
        let val = get_value(&link).unwrap_or_default();
        let Some(caps) = RE_NB_LINK.captures(&val) else {
            continue;
        };
        let href = caps[1].to_string();
        let id = caps[2].to_string();
        let title = safe_name(&link).trim().to_string();
        if title.is_empty() {
            continue;
        }
        if sample.len() < 10 {
            sample.push(format!("- {title} ({id})"));
        }
        let meta = NotebookItem {
            id: id.clone(),
            title: title.clone(),
            href,
        };
        if id.eq_ignore_ascii_case(&needle) {
            by_id = Some((link, meta));
        } else if exact.is_none() && title.eq_ignore_ascii_case(&needle) {
            exact = Some((link, meta));
        } else if partial.is_none() && title.to_ascii_lowercase().contains(&needle) {
            partial = Some((link, meta));
        }
    }

    if let Some((target, item)) = by_id.or(exact).or(partial) {
        invoke_element(&target)?;
        return Ok(item);
    }

    // When >3 notebooks exist, Gemini collapses older ones behind "All notebooks" (/notebooks/view).
    if let Some(all_nb) = find_hyperlink_by_name(ctx, &doc, "All notebooks") {
        invoke_element(&all_nb)?;
        let load_deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < load_deadline {
            thread::sleep(Duration::from_millis(250));
            let has_card = find_all_by_control_type(ctx, &doc, UIA_GroupControlTypeId)
                .into_iter()
                .any(|g| safe_class(&g).contains("project-card"));
            if has_card {
                break;
            }
        }

        let mut exact_card = None;
        let mut partial_card = None;
        let mut seen_titles = HashSet::new();
        for pass in 0..20 {
            let cards: Vec<_> = find_all_by_control_type(ctx, &doc, UIA_GroupControlTypeId)
                .into_iter()
                .filter(|g| safe_class(g).contains("project-card"))
                .collect();
            let mut added = 0usize;
            for card in &cards {
                let mut card_title = String::new();
                for txt in find_all_by_control_type(ctx, card, UIA_TextControlTypeId) {
                    let tn = safe_name(&txt).trim().to_string();
                    if tn.is_empty() {
                        continue;
                    }
                    let low = tn.to_ascii_lowercase();
                    if (low.ends_with(" source") || low.ends_with(" sources"))
                        && low.split_whitespace().next().is_some_and(|w| w.chars().all(|c| c.is_ascii_digit()))
                    {
                        continue;
                    }
                    card_title = tn;
                }
                if card_title.is_empty() {
                    continue;
                }
                if seen_titles.insert(card_title.to_ascii_lowercase()) {
                    added += 1;
                    if sample.len() < 15 {
                        sample.push(format!("- {card_title}"));
                    }
                }
                if exact_card.is_none() && card_title.eq_ignore_ascii_case(&needle) {
                    exact_card = Some((card.clone(), card_title));
                } else if partial_card.is_none() && card_title.to_ascii_lowercase().contains(&needle) {
                    partial_card = Some((card.clone(), card_title));
                }
            }
            if exact_card.is_some() || partial_card.is_some() {
                break;
            }
            if pass > 0 && added == 0 {
                break;
            }
            let Some(last_card) = cards.last() else {
                break;
            };
            if !scroll_sidebar_anchor(ctx, last_card) {
                break;
            }
            thread::sleep(Duration::from_millis(500));
        }

        if let Some((chosen, chosen_title)) = exact_card.or(partial_card) {
            if let Ok(sp) = unsafe {
                chosen.GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId)
            } {
                let _ = unsafe { sp.ScrollIntoView() };
                thread::sleep(Duration::from_millis(250));
            }
            invoke_element(&chosen)?;
            let nav_deadline = Instant::now() + Duration::from_secs(8);
            while Instant::now() < nav_deadline {
                thread::sleep(Duration::from_millis(250));
                let cur_url = get_value(&doc).unwrap_or_default();
                if let Some(caps) = RE_NB_URL.captures(&cur_url) {
                    let nb_id = caps[1].to_string();
                    return Ok(NotebookItem {
                        href: format!("/notebook/{nb_id}"),
                        id: nb_id,
                        title: chosen_title,
                    });
                }
            }
        }
    }

    Err(DriverError::InvalidInput(format!(
        "No notebook matched \"{query}\". Some notebooks:\n{}",
        sample.join("\n")
    )))
}

fn op_notebook_chats(ctx: &UiaCtx) -> Result<NotebookChatsResult> {
    let doc = require_gemini_doc(ctx)?;
    let url = get_value(&doc).unwrap_or_default();
    let Some(caps) = RE_NB_URL.captures(&url) else {
        return Err(DriverError::InvalidInput(
            "Open a notebook first (run open-notebook).".to_string(),
        ));
    };
    let (chats, _) = read_notebook_chat_rows(ctx, &doc);
    Ok(NotebookChatsResult {
        notebook_id: caps[1].to_string(),
        chats,
    })
}

fn op_open_notebook_chat(ctx: &UiaCtx, title: &str) -> Result<()> {
    let wanted = title.trim().to_ascii_lowercase();
    if wanted.is_empty() {
        return Err(DriverError::InvalidInput("chat title is required".to_string()));
    }
    let doc = require_gemini_doc(ctx)?;
    let url = get_value(&doc).unwrap_or_default();
    if !RE_NB_URL.is_match(&url) {
        return Err(DriverError::InvalidInput(
            "Open a notebook first (run open-notebook).".to_string(),
        ));
    }
    let (chats, rows) = read_notebook_chat_rows(ctx, &doc);
    let idx = chats
        .iter()
        .position(|c| c.title.eq_ignore_ascii_case(&wanted))
        .or_else(|| {
            chats
                .iter()
                .position(|c| c.title.to_ascii_lowercase().contains(&wanted))
        })
        .ok_or_else(|| {
            DriverError::InvalidInput(format!(
                "No past chat matched \"{title}\" in this notebook."
            ))
        })?;
    invoke_element(&rows[idx])
}

fn op_new_notebook(ctx: &UiaCtx, name: &str) -> Result<NewNotebookResult> {
    let title = name.trim();
    if title.is_empty() {
        return Err(DriverError::InvalidInput("notebook name is required".to_string()));
    }
    let doc = require_gemini_doc(ctx)?;
    ensure_sidebar_open(ctx, &doc);
    wait_for_sidebar_links(ctx, &doc, &RE_CONV_SIDEBAR, 5000);
    ensure_notebooks_expanded(ctx, &doc);
    wait_for_sidebar_links(ctx, &doc, &RE_NEW_NB_LINK, 4000);

    let link = find_hyperlink_by_url_regex(ctx, &doc, &RE_NEW_NB_LINK)
        .or_else(|| find_hyperlink_by_name(ctx, &doc, "New notebook"))
        .ok_or_else(|| DriverError::Other("Could not find the New notebook link.".to_string()))?;
    invoke_element(&link)?;

    let mut input = None;
    let deadline = Instant::now() + Duration::from_millis(20_000);
    while Instant::now() < deadline {
        for ed in find_all_by_control_type(ctx, &doc, UIA_EditControlTypeId) {
            if RE_NB_INPUT.is_match(&safe_name(&ed)) {
                input = Some(ed);
                break;
            }
        }
        if input.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(350));
    }
    let input = input.ok_or_else(|| {
        DriverError::Other("Notebook creation form did not appear.".to_string())
    })?;
    set_value(&input, title)?;
    thread::sleep(Duration::from_millis(400));

    let create_btn = find_button_by_name(ctx, &doc, "Create notebook").ok_or_else(|| {
        DriverError::Other("Could not find the \"Create notebook\" button.".to_string())
    })?;
    invoke_element(&create_btn)?;

    let created_deadline = Instant::now() + Duration::from_millis(30_000);
    while Instant::now() < created_deadline {
        thread::sleep(Duration::from_millis(600));
        let u = get_value(&doc).unwrap_or_default();
        if let Some(caps) = RE_NB_URL.captures(&u) {
            return Ok(NewNotebookResult {
                id: caps[1].to_string(),
                name: title.to_string(),
                url: u,
            });
        }
    }
    Err(DriverError::Timeout(
        "Notebook was not created in time.".to_string(),
    ))
}

fn op_rename_notebook(ctx: &UiaCtx, name: &str) -> Result<RenameNotebookResult> {
    let title = name.trim();
    if title.is_empty() {
        return Err(DriverError::InvalidInput(
            "new notebook name is required".to_string(),
        ));
    }
    let doc = require_gemini_doc(ctx)?;
    let url = get_value(&doc).unwrap_or_default();
    let Some(caps) = RE_NB_URL.captures(&url) else {
        return Err(DriverError::InvalidInput(
            "Open a notebook first (run open-notebook).".to_string(),
        ));
    };

    let settings_btn = find_button_by_regex(ctx, &doc, &RE_NB_SETTINGS)
        .ok_or_else(|| DriverError::Other("Notebook settings menu was not found.".to_string()))?;
    invoke_element(&settings_btn)?;
    thread::sleep(Duration::from_millis(600));

    let rename_item = find_all_by_control_type(ctx, &doc, UIA_MenuItemControlTypeId)
        .into_iter()
        .find(|mi| safe_name(mi).eq_ignore_ascii_case("Rename"))
        .ok_or_else(|| DriverError::Other("Could not open the rename dialog.".to_string()))?;
    invoke_element(&rename_item)?;
    thread::sleep(Duration::from_millis(700));

    let input = find_all_by_control_type(ctx, &doc, UIA_EditControlTypeId)
        .into_iter()
        .find(|ed| safe_name(ed).eq_ignore_ascii_case("Rename notebook"))
        .ok_or_else(|| DriverError::Other("Rename dialog did not appear.".to_string()))?;
    set_value(&input, title)?;
    thread::sleep(Duration::from_millis(300));

    let save_btn = find_button_by_name(ctx, &doc, "Save")
        .ok_or_else(|| DriverError::Other("Could not save the renamed notebook.".to_string()))?;
    invoke_element(&save_btn)?;
    thread::sleep(Duration::from_millis(1500));

    Ok(RenameNotebookResult {
        id: caps[1].to_string(),
        name: title.to_string(),
        url,
    })
}

fn op_delete_notebook(ctx: &UiaCtx) -> Result<DeleteNotebookResult> {
    let doc = require_gemini_doc(ctx)?;
    let url = get_value(&doc).unwrap_or_default();
    let Some(caps) = RE_NB_URL.captures(&url) else {
        return Err(DriverError::InvalidInput(
            "Open a notebook first (run open-notebook).".to_string(),
        ));
    };
    let notebook_id = caps[1].to_string();

    let settings_btn = find_button_by_regex(ctx, &doc, &RE_NB_SETTINGS)
        .ok_or_else(|| DriverError::Other("Notebook settings menu was not found.".to_string()))?;
    invoke_element(&settings_btn)?;
    thread::sleep(Duration::from_millis(600));

    let delete_item = find_all_by_control_type(ctx, &doc, UIA_MenuItemControlTypeId)
        .into_iter()
        .find(|mi| safe_name(mi).eq_ignore_ascii_case("Delete"))
        .ok_or_else(|| DriverError::Other("Could not open the delete dialog.".to_string()))?;
    invoke_element(&delete_item)?;
    thread::sleep(Duration::from_millis(700));

    let confirm_btn = find_button_by_regex(ctx, &doc, &RE_DELETE_CONFIRM).ok_or_else(|| {
        DriverError::Other("Delete confirmation dialog did not appear.".to_string())
    })?;
    invoke_element(&confirm_btn)?;

    let deadline = Instant::now() + Duration::from_millis(35_000);
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(600));
        let after_url = get_value(&doc).unwrap_or_default();
        if !RE_NB_URL.is_match(&after_url) {
            return Ok(DeleteNotebookResult {
                deleted: true,
                id: notebook_id,
                url: after_url,
            });
        }
    }
    Err(DriverError::Other("Notebook still open after delete.".to_string()))
}

fn op_add_to_notebook(ctx: &UiaCtx, notebook: &str) -> Result<AddToNotebookResult> {
    let wanted = notebook.trim();
    if wanted.is_empty() {
        return Err(DriverError::InvalidInput(
            "notebook name or id is required".to_string(),
        ));
    }
    let doc = require_gemini_doc(ctx)?;
    let url = get_value(&doc).unwrap_or_default();
    let Some(conv_caps) = RE_CONV_URL.captures(&url) else {
        return Err(DriverError::InvalidInput(
            "Open a conversation first (run open or pass --conversation).".to_string(),
        ));
    };
    let conversation_id = conv_caps[1].to_string();

    // Resolve UUID or partial title against sidebar notebooks if present.
    let mut target_title = wanted.to_string();
    let mut resolved_id: Option<String> = None;
    let needle = wanted.to_ascii_lowercase();
    let resolve_from_links = |ctx: &UiaCtx, doc: &windows::Win32::UI::Accessibility::IUIAutomationElement| -> (Option<String>, Option<String>) {
        let mut t = None;
        let mut id_out = None;
        for link in find_all_by_control_type(ctx, doc, UIA_HyperlinkControlTypeId) {
            let val = get_value(&link).unwrap_or_default();
            let Some(caps) = RE_NB_LINK.captures(&val) else {
                continue;
            };
            let nb_id = caps[2].to_string();
            let title = safe_name(&link).trim().to_string();
            if title.is_empty() {
                continue;
            }
            if nb_id.eq_ignore_ascii_case(&needle) || title.eq_ignore_ascii_case(&needle) {
                return (Some(title), Some(nb_id));
            }
            if id_out.is_none() && title.to_ascii_lowercase().contains(&needle) {
                t = Some(title);
                id_out = Some(nb_id);
            }
        }
        (t, id_out)
    };
    if let (Some(t), Some(id_found)) = resolve_from_links(ctx, &doc) {
        target_title = t;
        resolved_id = Some(id_found);
    } else if wanted.len() == 36 && wanted.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        ensure_sidebar_open(ctx, &doc);
        ensure_notebooks_expanded(ctx, &doc);
        wait_for_sidebar_links(ctx, &doc, &RE_NB_SIDEBAR, 4000);
        if let (Some(t), Some(id_found)) = resolve_from_links(ctx, &doc) {
            target_title = t;
            resolved_id = Some(id_found);
        }
    }

    let menu_btn_deadline = Instant::now() + Duration::from_millis(2500);
    let mut actions_btn = find_button_by_prefix(ctx, &doc, "Open menu for conversation actions");
    while actions_btn.is_none() && Instant::now() < menu_btn_deadline {
        thread::sleep(Duration::from_millis(200));
        actions_btn = find_button_by_prefix(ctx, &doc, "Open menu for conversation actions");
    }
    let actions_btn = actions_btn.ok_or_else(|| {
        DriverError::Other("Conversation actions menu button was not found.".to_string())
    })?;
    invoke_element(&actions_btn)?;

    let mut add_item = None;
    let menu_deadline = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < menu_deadline {
        thread::sleep(Duration::from_millis(200));
        add_item = find_all_by_control_type(ctx, &doc, UIA_MenuItemControlTypeId)
            .into_iter()
            .find(|mi| safe_name(mi).trim().eq_ignore_ascii_case("Add to notebook"));
        if add_item.is_some() {
            break;
        }
    }
    let Some(add_item) = add_item else {
        close_open_menus(ctx, &doc, Some(&actions_btn));
        return Err(DriverError::Other(
            "Could not find \"Add to notebook\" in conversation menu.".to_string(),
        ));
    };
    invoke_element(&add_item)?;

    let mut move_dlg = None;
    let dlg_deadline = Instant::now() + Duration::from_millis(4000);
    while Instant::now() < dlg_deadline {
        thread::sleep(Duration::from_millis(200));
        move_dlg = find_all_by_control_type(ctx, &doc, UIA_WindowControlTypeId)
            .into_iter()
            .find(|w| safe_name(w).trim().eq_ignore_ascii_case("Move chat"));
        if move_dlg.is_some() {
            break;
        }
    }
    let move_dlg = move_dlg.ok_or_else(|| {
        DriverError::Other("\"Move chat\" dialog did not appear.".to_string())
    })?;

    let target_low = target_title.to_ascii_lowercase();
    let mut exact = None;
    let mut partial = None;
    let mut available = Vec::new();
    for item in find_all_by_control_type(ctx, &move_dlg, UIA_ListItemControlTypeId) {
        let name = safe_name(&item).trim().to_string();
        if name.is_empty() {
            continue;
        }
        available.push(name.clone());
        let n_low = name.to_ascii_lowercase();
        if n_low == target_low {
            exact = Some((item, name));
            break;
        }
        if partial.is_none() && (n_low.contains(&target_low) || target_low.contains(&n_low)) {
            partial = Some((item, name));
        }
    }

    let Some((target_el, matched_name)) = exact.or(partial) else {
        if let Some(close_btn) = find_button_by_prefix(ctx, &move_dlg, "Close") {
            let _ = invoke_element(&close_btn);
        }
        return Err(DriverError::InvalidInput(format!(
            "No notebook matched \"{wanted}\" in Move chat dialog. Available: {}",
            available.join(", ")
        )));
    };
    invoke_element(&target_el)?;

    let close_deadline = Instant::now() + Duration::from_millis(5000);
    let mut closed = false;
    while Instant::now() < close_deadline {
        thread::sleep(Duration::from_millis(200));
        let still_open = find_all_by_control_type(ctx, &doc, UIA_WindowControlTypeId)
            .into_iter()
            .any(|w| safe_name(&w).trim().eq_ignore_ascii_case("Move chat"));
        if !still_open {
            closed = true;
            break;
        }
    }
    if !closed {
        return Err(DriverError::Other(
            "\"Move chat\" dialog did not close after selecting notebook.".to_string(),
        ));
    }
    thread::sleep(Duration::from_millis(400));

    Ok(AddToNotebookResult {
        moved: true,
        notebook: matched_name,
        notebook_id: resolved_id,
        conversation_id,
        url,
    })
}

fn op_stop(ctx: &UiaCtx) -> Result<StopResult> {
    let doc = require_gemini_doc(ctx)?;
    let Some(stop_btn) = find_button_by_regex(ctx, &doc, &RE_STOP_BTN) else {
        return Ok(StopResult {
            stopped: false,
            streaming: None,
        });
    };
    invoke_element(&stop_btn)?;
    let deadline = Instant::now() + Duration::from_millis(8000);
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(250));
        if find_button_by_regex(ctx, &doc, &RE_STOP_BTN).is_none() {
            return Ok(StopResult {
                stopped: true,
                streaming: Some(false),
            });
        }
    }
    Ok(StopResult {
        stopped: false,
        streaming: Some(true),
    })
}

fn op_screenshot(ctx: &UiaCtx) -> Result<Vec<u8>> {
    let win = require_gemini_window(ctx, true)?;
    let hwnd = safe_hwnd(&win)
        .ok_or_else(|| DriverError::Other("Gemini window handle unavailable.".to_string()))?;
    let cap = capture_window_rgba(hwnd)?;
    encode_png(cap.width, cap.height, &cap.rgba)
}

fn op_extract_images(ctx: &UiaCtx, dir: &Path, message_index: isize) -> Result<Vec<ImageDetail>> {
    let win = require_gemini_window(ctx, true)?;
    let hwnd = safe_hwnd(&win)
        .ok_or_else(|| DriverError::Other("Gemini window handle unavailable.".to_string()))?;
    let doc = require_gemini_doc(ctx)?;

    let responses: Vec<_> = find_all_by_control_type(ctx, &doc, UIA_GroupControlTypeId)
        .into_iter()
        .filter(|grp| safe_class(grp).contains("presented-response-container"))
        .collect();
    if responses.is_empty() {
        return Ok(Vec::new());
    }

    let idx = if message_index >= 0 {
        message_index as usize
    } else {
        responses.len() - 1
    };
    let Some(target_resp) = responses.get(idx) else {
        return Ok(Vec::new());
    };

    let md = find_descendant_by_class(ctx, target_resp, "markdown-main-panel");
    let content_root = md.as_ref().unwrap_or(target_resp);
    let imgs = collect_images(ctx, content_root);
    if imgs.is_empty() {
        return Ok(Vec::new());
    }

    if !dir.as_os_str().is_empty() {
        std::fs::create_dir_all(dir)?;
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);

    let mut out_images = Vec::new();
    for (i, img) in imgs.into_iter().enumerate() {
        if let Ok(scroll_pat) = unsafe {
            img.GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId)
        } && unsafe { scroll_pat.ScrollIntoView().is_ok() }
        {
            thread::sleep(Duration::from_millis(250));
        }

        let Some(r) = crate::driver::uia::tree::safe_rect(&img) else {
            continue;
        };
        if (r.right - r.left) < 2 || (r.bottom - r.top) < 2 {
            continue;
        }

        let cap = capture_window_rgba(hwnd)?;
        let x1 = (r.left - cap.rect_left).max(0) as u32;
        let y1 = (r.top - cap.rect_top).max(0) as u32;
        if x1 >= cap.width || y1 >= cap.height {
            continue;
        }
        let x2 = (r.right - cap.rect_left).min(cap.width as i32);
        let y2 = (r.bottom - cap.rect_top).min(cap.height as i32);
        let w = (x2 - x1 as i32).max(0) as u32;
        let h = (y2 - y1 as i32).max(0) as u32;
        if w < 2 || h < 2 {
            continue;
        }

        let cropped = crop_rgba(&cap.rgba, cap.width, cap.height, x1, y1, w, h);
        let bytes = encode_png(w, h, &cropped)?;
        let saved_path = if !dir.as_os_str().is_empty() {
            let file_path = dir.join(format!("gemini-image-{stamp}-{}.png", i + 1));
            std::fs::write(&file_path, &bytes)?;
            Some(file_path)
        } else {
            None
        };

        out_images.push(ImageDetail {
            alt: safe_name(&img),
            width: w as i32,
            height: h as i32,
            bytes: Some(bytes.len()),
            path: saved_path,
        });
    }

    Ok(out_images)
}
