use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use crate::driver::{AskOptions, ImageDetail};
use crate::error::{DriverError, Result};
use crate::lifecycle::{AnyDriver, collect_status, ensure_driver, restore, setup};
use crate::process::Transport;

pub const PROTOCOL_VERSION: &str = "2024-11-05";

pub fn tools_list() -> Value {
    json!([
        {
            "name": "gemini_status",
            "description": "Report the Gemini desktop app state: installed version, whether the driver patch is applied, whether the app is running, and the live page state (conversation, model, streaming).",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "gemini_setup",
            "description": "Enable driver access: patch the installed Gemini app so it accepts a DevTools port, then restart it with remote debugging on. Safe to re-run after app updates.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "port": { "type": "number", "description": "DevTools port to use (default 9333)." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "gemini_restore",
            "description": "Undo the driver patch, restore the original app.asar, and restart Gemini normally.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "gemini_login",
            "description": "Bring the Gemini app window forward and wait for the user to finish signing in (the driver cannot enter credentials). Returns signedIn plus the account email once the composer is ready.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "timeout_ms": { "type": "number", "description": "Maximum time to wait for sign-in (default 300000)." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "gemini_ask",
            "description": "Send a prompt to Gemini in the desktop app, wait for the response to finish streaming, and return the answer text (and image count). Use new_chat to start a fresh conversation, mode for Chat/Task, tools to enable composer tools, and attachments to upload local files first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "The prompt to send." },
                    "new_chat": { "type": "boolean", "description": "Start a new conversation before sending." },
                    "mode": { "type": "string", "enum": ["chat", "task"], "description": "Chat/Task mode (only selectable in a new chat)." },
                    "thinking": {
                        "type": "string",
                        "enum": ["low", "medium", "high"],
                        "description": "Thinking level for models that expose it (from the model picker submenu)."
                    },
                    "tools": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Composer tools to enable first, e.g. [\"Create image\"] or [\"Deep Research\"]."
                    },
                    "attachments": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Absolute paths of local files to attach before sending."
                    },
                    "timeout_ms": { "type": "number", "description": "Maximum time to wait for the answer (default 180000)." }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }
        },
        {
            "name": "gemini_model",
            "description": "Read or switch the Gemini model. The picker lists options such as \"3.5 Flash-Lite\", \"3.8 Flash\", \"3.1 Pro\", and \"4 Argon\" (plus a thinking-level submenu). Call without a model to list them.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "model": { "type": "string", "description": "Model name or partial name (e.g. \"3.8 Flash\", \"Argon\"). Omit to list models." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "gemini_thinking",
            "description": "Read or switch the Thinking level (low / medium / high) exposed in the model picker submenu. Call without a level to read it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "level": { "type": "string", "enum": ["low", "medium", "high"], "description": "Thinking level to select." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "gemini_tools",
            "description": "List the composer tools menu: Upload files, Add from Drive, More uploads, Create image, Create video, More tools (Create music, Canvas, Deep Research, Guided Learning, Personal Intelligence).",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "gemini_tool",
            "description": "Enable or disable a composer tool by name, e.g. \"Create image\", \"Create video\", \"Canvas\", \"Deep Research\", \"Guided Learning\".",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tool": { "type": "string", "description": "Tool name exactly as listed by gemini_tools." },
                    "enabled": { "type": "boolean", "description": "Desired state (default true)." }
                },
                "required": ["tool"],
                "additionalProperties": false
            }
        },
        {
            "name": "gemini_attach",
            "description": "Attach local files to the composer: images/videos go to the media input, documents/code/data go to the document input. The files stay attached for the next gemini_ask.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "paths": { "type": "array", "items": { "type": "string" }, "description": "Absolute file paths to attach." }
                },
                "required": ["paths"],
                "additionalProperties": false
            }
        },
        {
            "name": "gemini_mode",
            "description": "Read or switch the new-chat mode: \"chat\" (Ask Gemini) or \"task\" (Describe a task). Task mode only exists in a new chat; without a mode argument this returns the current mode and the available options.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["chat", "task"], "description": "Mode to select. Omit to read the current mode." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "gemini_read",
            "description": "Read the current Gemini conversation as an ordered list of user and model messages.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "gemini_new_chat",
            "description": "Start a new empty conversation in the Gemini desktop app, optionally in Chat or Task mode.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["chat", "task"], "description": "Chat/Task mode for the new conversation." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "gemini_notebooks",
            "description": "List Gemini notebooks (sidebar Notebooks section), with ids, titles, and which one is open.",
            "inputSchema": {
                "type": "object",
                "properties": { "limit": { "type": "number", "description": "Maximum notebooks to return (default 50)." } },
                "additionalProperties": false
            }
        },
        {
            "name": "gemini_open_notebook",
            "description": "Open a notebook by id or partial title. After opening, gemini_ask works inside that notebook.",
            "inputSchema": {
                "type": "object",
                "properties": { "notebook": { "type": "string", "description": "Notebook id or title text." } },
                "required": ["notebook"],
                "additionalProperties": false
            }
        },
        {
            "name": "gemini_notebook_chats",
            "description": "List past chats recorded in the currently open notebook.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "gemini_open_notebook_chat",
            "description": "Open a past chat in the currently open notebook by (partial) title.",
            "inputSchema": {
                "type": "object",
                "properties": { "title": { "type": "string", "description": "Chat title text." } },
                "required": ["title"],
                "additionalProperties": false
            }
        },
        {
            "name": "gemini_new_notebook",
            "description": "Create a new notebook with the given name via the /notebooks/create flow and open it.",
            "inputSchema": {
                "type": "object",
                "properties": { "name": { "type": "string", "description": "Notebook name." } },
                "required": ["name"],
                "additionalProperties": false
            }
        },
        {
            "name": "gemini_rename_notebook",
            "description": "Rename the currently open notebook.",
            "inputSchema": {
                "type": "object",
                "properties": { "name": { "type": "string", "description": "New notebook name." } },
                "required": ["name"],
                "additionalProperties": false
            }
        },
        {
            "name": "gemini_delete_notebook",
            "description": "Delete the currently open notebook (destructive, no extra confirmation beyond the app dialog). Open the intended notebook first.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "gemini_add_to_notebook",
            "description": "Add/move the currently open conversation (or a specified conversation) into a notebook.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "notebook": { "type": "string", "description": "Target notebook id or title (partial match supported)." },
                    "conversation": { "type": "string", "description": "Optional conversation id or title to open and move first; defaults to the currently open conversation." }
                },
                "required": ["notebook"],
                "additionalProperties": false
            }
        },
        {
            "name": "gemini_conversations",
            "description": "List conversations from the Gemini sidebar with their ids and titles.",
            "inputSchema": {
                "type": "object",
                "properties": { "limit": { "type": "number", "description": "Maximum conversations to return (default 50)." } },
                "additionalProperties": false
            }
        },
        {
            "name": "gemini_open",
            "description": "Open an existing conversation by id or by (partial) title, then return its messages.",
            "inputSchema": {
                "type": "object",
                "properties": { "conversation": { "type": "string", "description": "Conversation id or title text." } },
                "required": ["conversation"],
                "additionalProperties": false
            }
        },
        {
            "name": "gemini_stop",
            "description": "Stop an in-progress Gemini response.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "gemini_screenshot",
            "description": "Capture a screenshot of the Gemini page. Returns the image plus an optional saved file path.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Optional absolute path to save the PNG to." }
                },
                "additionalProperties": false
            }
        }
    ])
}

fn json_text(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
}

fn image_blocks_from_details(details: Option<&[ImageDetail]>) -> Vec<Value> {
    let mut blocks = Vec::new();
    for img in details.unwrap_or(&[]) {
        if let Some(p) = &img.path
            && p.exists()
            && let Ok(bytes) = std::fs::read(p)
        {
            let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
            blocks.push(json!({
                "type": "image",
                "data": b64,
                "mimeType": "image/png"
            }));
        }
    }
    blocks
}

#[derive(Clone)]
pub struct McpServer {
    port: Arc<Mutex<u16>>,
    drivers: Arc<Mutex<HashMap<Transport, Arc<AnyDriver>>>>,
    tool_queue: Arc<Mutex<()>>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
}

impl McpServer {
    pub fn new(port: u16) -> Self {
        Self {
            port: Arc::new(Mutex::new(port)),
            drivers: Arc::new(Mutex::new(HashMap::new())),
            tool_queue: Arc::new(Mutex::new(())),
            log: Arc::new(|line: &str| eprintln!("{line}")),
        }
    }

    async fn current_port(&self) -> u16 {
        *self.port.lock().await
    }

    async fn get_driver(&self, transport: Transport) -> Arc<AnyDriver> {
        let port = self.current_port().await;
        let mut map = self.drivers.lock().await;
        if let Some(existing) = map.get(&transport) {
            return Arc::clone(existing);
        }
        let created = Arc::new(AnyDriver::create(transport, port, Arc::clone(&self.log)));
        map.insert(transport, Arc::clone(&created));
        created
    }

    async fn ensure(&self) -> Result<Arc<AnyDriver>> {
        let port = self.current_port().await;
        let log_ref = Arc::clone(&self.log);
        let session = ensure_driver(port, true, move |line| log_ref(line)).await?;
        Ok(self.get_driver(session.transport).await)
    }

    pub async fn dispose_drivers(&self) {
        let mut map = self.drivers.lock().await;
        for (_, d) in map.drain() {
            d.dispose();
        }
    }

    pub async fn call_tool(&self, name: &str, args: &Value) -> Result<Value> {
        match name {
            "gemini_status" => {
                let port = self.current_port().await;
                let report = collect_status(port, true, true, Arc::clone(&self.log)).await?;
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&serde_json::to_value(report)?) }] }))
            }
            "gemini_setup" => {
                let prev_port = self.current_port().await;
                let requested_port = args
                    .get("port")
                    .and_then(|v| v.as_u64())
                    .map(|p| p as u16);
                let port = requested_port.unwrap_or(prev_port);
                let log_ref = Arc::clone(&self.log);
                let res = setup(port, move |line| log_ref(line)).await?;
                if port != prev_port {
                    *self.port.lock().await = port;
                    self.dispose_drivers().await;
                }
                let app = self.get_driver(res.transport).await;
                let snap = app.snapshot().await.ok();

                let mut payload = serde_json::Map::new();
                payload.insert("ok".into(), Value::Bool(true));
                payload.insert("transport".into(), json!(res.transport));
                if res.transport == Transport::Cdp {
                    payload.insert("port".into(), json!(port));
                }
                payload.insert(
                    "patched".into(),
                    json!(res.guard.state == crate::guard::GuardState::Patched),
                );
                payload.insert(
                    "integrityProtected".into(),
                    json!(res.guard.integrity_protected),
                );
                payload.insert("version".into(), json!(res.install.version));
                payload.insert("auth".into(), json!(res.auth));
                payload.insert(
                    "page".into(),
                    match snap {
                        Some(s) => json!({
                            "url": s.url,
                            "conversationId": s.conversation_id,
                            "model": s.model,
                        }),
                        None => Value::Null,
                    },
                );

                Ok(json!({ "content": [{ "type": "text", "text": json_text(&Value::Object(payload)) }] }))
            }
            "gemini_restore" => {
                let port = self.current_port().await;
                let log_ref = Arc::clone(&self.log);
                let res = restore(port, true, move |line| log_ref(line)).await?;
                let payload = json!({
                    "ok": true,
                    "restored": res.changed,
                    "state": res.state,
                    "note": "Gemini restarted normally."
                });
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&payload) }] }))
            }
            "gemini_login" => {
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(300_000);
                let app = self.ensure().await?;
                let res = app.login(timeout_ms).await?;
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&serde_json::to_value(res)?) }] }))
            }
            "gemini_ask" => {
                let prompt = args
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| DriverError::InvalidInput("prompt is required".to_string()))?;
                let app = self.ensure().await?;
                let tools: Vec<String> = args
                    .get("tools")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let attachments: Vec<PathBuf> = args
                    .get("attachments")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(PathBuf::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let opts = AskOptions {
                    new_chat: args
                        .get("new_chat")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    mode: args.get("mode").and_then(|v| v.as_str()).map(ToOwned::to_owned),
                    thinking: args
                        .get("thinking")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned),
                    tools,
                    attachments,
                    timeout_ms: args
                        .get("timeout_ms")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(180_000),
                };
                let result = app.ask(prompt, opts).await?;
                let mut obj = serde_json::Map::new();
                obj.insert("answer".into(), json!(result.text));
                obj.insert("images".into(), json!(result.images));
                if let Some(ref details) = result.image_details
                    && !details.is_empty()
                {
                    obj.insert("imageDetails".into(), serde_json::to_value(details)?);
                }
                if let Some(ref cits) = result.citations
                    && !cits.is_empty()
                {
                    obj.insert("citations".into(), serde_json::to_value(cits)?);
                }
                obj.insert("conversationId".into(), json!(result.conversation_id));
                obj.insert("url".into(), json!(result.url));
                obj.insert("timedOut".into(), json!(result.timed_out));
                if let Some(true) = result.stopped {
                    obj.insert("stopped".into(), Value::Bool(true));
                }
                let mut content = vec![json!({
                    "type": "text",
                    "text": json_text(&Value::Object(obj)),
                })];
                content.extend(image_blocks_from_details(result.image_details.as_deref()));
                Ok(json!({ "content": content }))
            }
            "gemini_model" => {
                let app = self.ensure().await?;
                if let Some(model) = args.get("model").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    let res = app.set_model(model).await?;
                    let mut val = serde_json::to_value(res)?;
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("ok".into(), Value::Bool(true));
                    }
                    Ok(json!({ "content": [{ "type": "text", "text": json_text(&val) }] }))
                } else {
                    let res = app.models().await?;
                    Ok(json!({ "content": [{ "type": "text", "text": json_text(&serde_json::to_value(res)?) }] }))
                }
            }
            "gemini_thinking" => {
                let app = self.ensure().await?;
                if let Some(level) = args.get("level").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    let res = app.set_thinking(level).await?;
                    let mut val = serde_json::to_value(res)?;
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("ok".into(), Value::Bool(true));
                    }
                    Ok(json!({ "content": [{ "type": "text", "text": json_text(&val) }] }))
                } else {
                    let res = app.thinking().await?;
                    Ok(json!({ "content": [{ "type": "text", "text": json_text(&serde_json::to_value(res)?) }] }))
                }
            }
            "gemini_tools" => {
                let app = self.ensure().await?;
                let res = app.tools().await?;
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&serde_json::to_value(res)?) }] }))
            }
            "gemini_tool" => {
                let tool = args
                    .get("tool")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| DriverError::InvalidInput("tool is required".to_string()))?;
                let enabled = args
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let app = self.ensure().await?;
                let res = app.set_tool(tool, enabled).await?;
                let mut val = serde_json::to_value(res)?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("ok".into(), Value::Bool(true));
                }
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&val) }] }))
            }
            "gemini_attach" => {
                let paths: Vec<PathBuf> = args
                    .get("paths")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(PathBuf::from))
                            .collect()
                    })
                    .unwrap_or_default();
                if paths.is_empty() {
                    return Err(DriverError::InvalidInput("paths is required".to_string()));
                }
                let app = self.ensure().await?;
                let res = app.attach(&paths).await?;
                let mut val = serde_json::to_value(res)?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("ok".into(), Value::Bool(true));
                }
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&val) }] }))
            }
            "gemini_mode" => {
                let app = self.ensure().await?;
                if let Some(mode) = args.get("mode").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    let res = app.set_mode(mode).await?;
                    let mut val = serde_json::to_value(res)?;
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("ok".into(), Value::Bool(true));
                    }
                    Ok(json!({ "content": [{ "type": "text", "text": json_text(&val) }] }))
                } else {
                    let snap = app.snapshot().await?;
                    let payload = json!({
                        "mode": snap.mode,
                        "options": snap.mode_options,
                        "placeholder": snap.editor_placeholder,
                        "conversationId": snap.conversation_id,
                        "selectable": !snap.mode_options.is_empty(),
                    });
                    Ok(json!({ "content": [{ "type": "text", "text": json_text(&payload) }] }))
                }
            }
            "gemini_read" => {
                let app = self.ensure().await?;
                let transcript = app.transcript().await?;
                let last_details = transcript
                    .messages
                    .last()
                    .and_then(|m| m.image_details.as_deref());
                let mut content = vec![json!({
                    "type": "text",
                    "text": json_text(&serde_json::to_value(&transcript)?),
                })];
                content.extend(image_blocks_from_details(last_details));
                Ok(json!({ "content": content }))
            }
            "gemini_new_chat" => {
                let mode = args.get("mode").and_then(|v| v.as_str());
                let app = self.ensure().await?;
                let res = app.new_chat(mode).await?;
                let mut val = serde_json::to_value(res)?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("ok".into(), Value::Bool(true));
                }
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&val) }] }))
            }
            "gemini_notebooks" => {
                let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50) as usize;
                let app = self.ensure().await?;
                let res = app.notebooks(limit).await?;
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&serde_json::to_value(res)?) }] }))
            }
            "gemini_open_notebook" => {
                let notebook = args
                    .get("notebook")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| DriverError::InvalidInput("notebook is required".to_string()))?;
                let app = self.ensure().await?;
                let res = app.open_notebook(notebook).await?;
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&serde_json::to_value(res)?) }] }))
            }
            "gemini_notebook_chats" => {
                let app = self.ensure().await?;
                let res = app.notebook_chats().await?;
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&serde_json::to_value(res)?) }] }))
            }
            "gemini_open_notebook_chat" => {
                let title = args
                    .get("title")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| DriverError::InvalidInput("title is required".to_string()))?;
                let app = self.ensure().await?;
                let res = app.open_notebook_chat(title).await?;
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&serde_json::to_value(res)?) }] }))
            }
            "gemini_new_notebook" => {
                let name = args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| DriverError::InvalidInput("name is required".to_string()))?;
                let app = self.ensure().await?;
                let res = app.new_notebook(name).await?;
                let mut val = serde_json::to_value(res)?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("ok".into(), Value::Bool(true));
                }
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&val) }] }))
            }
            "gemini_rename_notebook" => {
                let name = args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| DriverError::InvalidInput("name is required".to_string()))?;
                let app = self.ensure().await?;
                let res = app.rename_notebook(name).await?;
                let mut val = serde_json::to_value(res)?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("ok".into(), Value::Bool(true));
                }
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&val) }] }))
            }
            "gemini_delete_notebook" => {
                let app = self.ensure().await?;
                let res = app.delete_notebook().await?;
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&serde_json::to_value(res)?) }] }))
            }
            "gemini_add_to_notebook" => {
                let notebook = args
                    .get("notebook")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| DriverError::InvalidInput("notebook is required".to_string()))?;
                let conversation = args.get("conversation").and_then(|v| v.as_str());
                let app = self.ensure().await?;
                let res = app.add_to_notebook(notebook, conversation).await?;
                let mut val = serde_json::to_value(res)?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("ok".into(), Value::Bool(true));
                }
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&val) }] }))
            }
            "gemini_conversations" => {
                let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50) as usize;
                let app = self.ensure().await?;
                let res = app.conversations(limit).await?;
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&serde_json::to_value(res)?) }] }))
            }
            "gemini_open" => {
                let conv = args
                    .get("conversation")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        DriverError::InvalidInput("conversation is required".to_string())
                    })?;
                let app = self.ensure().await?;
                let res = app.open_conversation(conv).await?;
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&serde_json::to_value(res)?) }] }))
            }
            "gemini_stop" => {
                let app = self.ensure().await?;
                let res = app.stop().await?;
                Ok(json!({ "content": [{ "type": "text", "text": json_text(&serde_json::to_value(res)?) }] }))
            }
            "gemini_screenshot" => {
                let app = self.ensure().await?;
                let buffer = app.screenshot_buffer().await?;
                let b64 = base64::engine::general_purpose::STANDARD.encode(&buffer);
                if let Some(path_str) = args.get("path").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    let target = std::path::absolute(path_str)?;
                    if let Some(parent) = target.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(&target, &buffer)?;
                    let meta = json!({ "saved": target, "bytes": buffer.len() });
                    Ok(json!({
                        "content": [
                            { "type": "image", "data": b64, "mimeType": "image/png" },
                            { "type": "text", "text": json_text(&meta) }
                        ]
                    }))
                } else {
                    let meta = json!({ "bytes": buffer.len() });
                    Ok(json!({
                        "content": [
                            { "type": "image", "data": b64, "mimeType": "image/png" },
                            { "type": "text", "text": json_text(&meta) }
                        ]
                    }))
                }
            }
            _ => Err(DriverError::InvalidInput(format!("Unknown tool: {name}"))),
        }
    }

    pub async fn handle_request(&self, message: &Value) -> std::result::Result<Option<Value>, (i64, String)> {
        let method = message
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let params = message.get("params");

        if method == "initialize" {
            return Ok(Some(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "gemini-app-driver", "version": "0.1.0" }
            })));
        }
        if method == "ping" {
            return Ok(Some(json!({})));
        }
        if method == "tools/list" {
            return Ok(Some(json!({ "tools": tools_list() })));
        }
        if method == "tools/call" {
            let name = params
                .and_then(|p| p.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let empty = json!({});
            let args = params.and_then(|p| p.get("arguments")).unwrap_or(&empty);
            let _guard = self.tool_queue.lock().await;
            let res = match self.call_tool(name, args).await {
                Ok(v) => v,
                Err(err) => json!({
                    "content": [{ "type": "text", "text": err.to_string() }],
                    "isError": true
                }),
            };
            return Ok(Some(res));
        }
        if method.starts_with("notifications/") {
            return Ok(None);
        }
        Err((-32601, format!("Method not found: {method}")))
    }

    pub async fn process_line(&self, line: &str) -> Option<Value> {
        let message: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": "Parse error" }
                }));
            }
        };

        let id = message.get("id").cloned();
        if id.is_none() {
            let _ = self.handle_request(&message).await;
            return None;
        }
        let id = id.unwrap();

        match self.handle_request(&message).await {
            Ok(Some(result)) => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            })),
            Ok(None) => None,
            Err((code, msg)) => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": msg }
            })),
        }
    }

    pub async fn run(&self) -> Result<()> {
        let stdin = tokio::io::stdin();
        let stdout = Arc::new(Mutex::new(tokio::io::stdout()));
        let mut reader = BufReader::new(stdin);
        let mut line = String::new();
        let mut in_flight: JoinSet<()> = JoinSet::new();

        loop {
            line.clear();
            let n = reader.read_line(&mut line).await?;
            if n == 0 {
                break;
            }
            let trimmed = line.trim().to_string();
            if trimmed.is_empty() {
                continue;
            }
            let server = self.clone();
            let out = Arc::clone(&stdout);
            in_flight.spawn(async move {
                if let Some(resp) = server.process_line(&trimmed).await
                    && let Ok(serialized) = serde_json::to_string(&resp)
                {
                    let mut w = out.lock().await;
                    let _ = w.write_all(serialized.as_bytes()).await;
                    let _ = w.write_all(b"\n").await;
                    let _ = w.flush().await;
                }
            });
        }

        // Graceful EOF drain: wait for all in-flight JSON-RPC tasks before disposing drivers.
        while in_flight.join_next().await.is_some() {}
        self.dispose_drivers().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_list_has_all_25_tools() {
        let tools = tools_list();
        let arr = tools.as_array().unwrap();
        assert_eq!(arr.len(), 25);
        assert_eq!(arr[0]["name"], "gemini_status");
        assert_eq!(arr[24]["name"], "gemini_screenshot");
    }

    #[tokio::test]
    async fn json_rpc_framing_and_error_codes() {
        let srv = McpServer::new(9333);

        // Parse error -> -32700 with id: null
        let parse_err = srv.process_line("{bad json").await.unwrap();
        assert_eq!(parse_err["id"], Value::Null);
        assert_eq!(parse_err["error"]["code"], -32700);

        // Notification (missing id) -> None
        assert!(
            srv.process_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .await
                .is_none()
        );

        // Initialize preserves string/numeric id & returns protocol 2024-11-05
        let init = srv
            .process_line(r#"{"jsonrpc":"2.0","id":"req-1","method":"initialize"}"#)
            .await
            .unwrap();
        assert_eq!(init["id"], "req-1");
        assert_eq!(init["result"]["protocolVersion"], PROTOCOL_VERSION);

        // Unknown method -> -32601
        let unknown_m = srv
            .process_line(r#"{"jsonrpc":"2.0","id":7,"method":"foo/bar"}"#)
            .await
            .unwrap();
        assert_eq!(unknown_m["id"], 7);
        assert_eq!(unknown_m["error"]["code"], -32601);

        // Unknown tool -> normal JSON-RPC result with isError: true
        let unknown_t = srv
            .process_line(r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"nope","arguments":{}}}"#)
            .await
            .unwrap();
        assert_eq!(unknown_t["id"], 8);
        assert_eq!(unknown_t["result"]["isError"], true);
        assert!(
            unknown_t["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Unknown tool: nope")
        );
    }
}
