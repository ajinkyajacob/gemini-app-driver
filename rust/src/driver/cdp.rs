use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

use crate::driver::{
    AddToNotebookResult, AttachGroup, AttachResult, BackendAuthSnapshot, ConversationItem,
    ConversationsResult, DeleteNotebookResult, MenuItem, ModeResult, ModelOption, ModelsResult,
    NewNotebookResult, NotebookChatItem, NotebookChatsResult, NotebookItem, NotebooksResult,
    OpenNotebookChatResult, OpenNotebookResult, PageSnapshot, RenameNotebookResult, SetModelResult,
    SetToolResult, StopResult, ThinkingInfo, ToolsResult, TransportBackend, normalize_text,
};
use crate::error::{AuthState, DriverError, Result, SIGN_IN_HINT};
use crate::pacing::jitter;

const GEMINI_URL: &str = "https://gemini.google.com/app";
const CDP_HOST: &str = "127.0.0.1";
const DEFAULT_CDP_TIMEOUT_MS: u64 = 30_000;

const SNAPSHOT_JS: &str = r#"(() => {
  const SKIP = /(cdk-visually-hidden|screen-reader|visually-hidden|sr-only)/;
  const BLOCK = /^(P|DIV|LI|UL|OL|H[1-6]|PRE|BLOCKQUOTE|TR|TABLE|SECTION|ARTICLE|HEADER|FOOTER|CODE|BR|HR)$/;
  const textOf = (root) => {
    if (!root) return '';
    const parts = [];
    const visit = (node) => {
      if (node.nodeType === 3) { parts.push(node.nodeValue || ''); return; }
      if (node.nodeType !== 1) return;
      const tag = node.tagName;
      if (tag === 'SCRIPT' || tag === 'STYLE') return;
      const cls = typeof node.className === 'string' ? node.className : '';
      if (cls && SKIP.test(cls)) return;
      if (node.getAttribute && node.getAttribute('aria-hidden') === 'true') return;
      const isBlock = BLOCK.test(tag);
      if (isBlock) parts.push('\n');
      for (const child of node.childNodes) visit(child);
      if (isBlock) parts.push('\n');
    };
    visit(root);
    return parts.join('')
      .replace(/\u00a0/g, ' ')
      .replace(/[ \t]+\n/g, '\n')
      .replace(/\n{3,}/g, '\n\n')
      .trim();
  };
  const editor = document.querySelector('rich-textarea .ql-editor')
    || document.querySelector('div[contenteditable="true"]');
    const nodes = [...document.querySelectorAll('user-query, model-response')];
    const messages = nodes.map((el) => {
      if (el.tagName === 'USER-QUERY') {
        const lines = [...el.querySelectorAll('.query-text-line')].map((p) => textOf(p));
        if (lines.length > 0) return { role: 'user', text: lines.join('\n') };
        return { role: 'user', text: textOf(el.querySelector('.query-text') || el).replace(/^You said\s+/, '') };
      }
      const content = el.querySelector('.markdown') || el.querySelector('message-content') || el.querySelector('model-response-content') || el;
      const images = content.querySelectorAll('img').length;
      const imageDetails = [...content.querySelectorAll('img')].map((img) => {
        const r = img.getBoundingClientRect();
        return { alt: img.getAttribute('alt') || '', width: Math.round(r.width), height: Math.round(r.height) };
      });
      return { role: 'model', text: textOf(content), images, imageDetails };
    });
  const stop = [...document.querySelectorAll('button')]
    .find((b) => /stop (response|generating)/i.test(b.getAttribute('aria-label') || ''));
  const conversation = (location.pathname.match(/^\/app\/([0-9a-f]+)/) || [])[1] || null;
  const notebookMatch = location.pathname.match(/^\/notebook\/([0-9a-f-]{36})/i);
  const modeRows = [...document.querySelectorAll('gem-segmented-button-row')];
  const modeRow = modeRows.find((row) => /chat/i.test(row.innerText || '') && /task/i.test(row.innerText || ''));
  const selected = modeRow ? modeRow.querySelector('.gem-segmented-button-selected') : null;
  const modeOptions = modeRow
    ? [...modeRow.querySelectorAll('gem-segmented-button')].map((s) => (s.innerText || '').trim().toLowerCase())
    : [];
  const accountEl = document.querySelector('[aria-label^="Google Account:"]');
  const accountLabel = accountEl ? accountEl.getAttribute('aria-label') || '' : '';
  const accountStart = accountLabel.indexOf('(');
  const accountEnd = accountLabel.indexOf(')', accountStart + 1);
  const account = accountStart >= 0 && accountEnd > accountStart
    ? accountLabel.slice(accountStart + 1, accountEnd)
    : null;
  const picker = document.querySelector('button[aria-label^="Open mode picker"]');
  const pickerLabel = picker ? picker.getAttribute('aria-label') || '' : '';
  const pickerIndex = pickerLabel.toLowerCase().indexOf('currently ');
  const modelName = pickerIndex >= 0 ? pickerLabel.slice(pickerIndex + 'currently '.length).trim() : null;
  return {
    url: location.href,
    conversationId: conversation,
    notebookId: notebookMatch ? notebookMatch[1] : null,
    editorText: editor ? editor.innerText : null,
    editorEmpty: editor ? editor.innerText.trim().length === 0 : null,
    editorPlaceholder: editor ? editor.getAttribute('data-placeholder') : null,
    streaming: Boolean(stop),
    messages,
    model: modelName,
    mode: selected ? (selected.innerText || '').trim().toLowerCase() : null,
    modeOptions,
    account,
  };
})()"#;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CdpTarget {
    #[serde(default, rename = "type")]
    pub target_type: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub web_socket_debugger_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CdpVersionInfo {
    #[serde(default, rename = "Browser")]
    pub browser: Option<String>,
    #[serde(default)]
    pub web_socket_debugger_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ClassifiedTargets {
    pub pages: Vec<CdpTarget>,
    pub gemini: Option<CdpTarget>,
    pub sign_in: Option<CdpTarget>,
    pub accounts: Option<CdpTarget>,
    pub app_page: Option<CdpTarget>,
}

pub fn cdp_url(port: u16, pathname: &str) -> String {
    format!("http://{CDP_HOST}:{port}{pathname}")
}

fn decode_chunked(mut input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = input.windows(2).position(|w| w == b"\r\n") else {
            return Err(DriverError::Other("Malformed chunked HTTP response".to_string()));
        };
        let size_line = std::str::from_utf8(&input[..pos])
            .map_err(|_| DriverError::Other("Invalid UTF-8 in chunk size".to_string()))?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex_part, 16)
            .map_err(|_| DriverError::Other(format!("Invalid chunk size: {hex_part}")))?;
        input = &input[pos + 2..];
        if size == 0 {
            break;
        }
        if input.len() < size + 2 {
            return Err(DriverError::Other("Truncated chunked HTTP response".to_string()));
        }
        out.extend_from_slice(&input[..size]);
        input = &input[size + 2..];
    }
    Ok(out)
}

fn parse_http_json_body(raw: &[u8], url: &str) -> Result<Value> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| DriverError::Other(format!("Invalid HTTP response for {url}")))?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| DriverError::Other(format!("Invalid HTTP status for {url}: {status_line}")))?;
    if !(200..300).contains(&status) {
        return Err(DriverError::Other(format!("HTTP {status} for {url}")));
    }

    let is_chunked = lines.any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });

    let body_raw = &raw[split + 4..];
    let body = if is_chunked {
        decode_chunked(body_raw)?
    } else {
        body_raw.to_vec()
    };
    Ok(serde_json::from_slice(&body)?)
}

pub async fn http_get_json<T: serde::de::DeserializeOwned>(port: u16, pathname: &str, timeout_ms: u64) -> Result<T> {
    let url = cdp_url(port, pathname);
    let fut = async {
        let mut stream = TcpStream::connect((CDP_HOST, port)).await?;
        let req = format!(
            "GET {pathname} HTTP/1.1\r\nHost: {CDP_HOST}:{port}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await?;
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await?;
        let val = parse_http_json_body(&buf, &url)?;
        Ok::<T, DriverError>(serde_json::from_value(val)?)
    };
    tokio::time::timeout(Duration::from_millis(timeout_ms), fut)
        .await
        .map_err(|_| DriverError::Timeout(format!("HTTP timeout for {url}")))?
}

pub async fn list_targets(port: u16) -> Result<Vec<CdpTarget>> {
    http_get_json(port, "/json/list", 3000).await
}

pub fn classify_targets(targets: Vec<CdpTarget>) -> ClassifiedTargets {
    let pages: Vec<CdpTarget> = targets
        .into_iter()
        .filter(|t| t.target_type == "page")
        .collect();
    let gemini = pages
        .iter()
        .find(|t| t.url.starts_with("https://gemini.google.com"))
        .cloned();
    let sign_in = pages
        .iter()
        .find(|t| t.url.contains("/sign_in/"))
        .cloned();
    let accounts = pages
        .iter()
        .find(|t| t.url.starts_with("https://accounts.google.com"))
        .cloned();
    let app_page = pages
        .iter()
        .find(|t| t.url.starts_with("app://bundle"))
        .cloned();
    ClassifiedTargets {
        pages,
        gemini,
        sign_in,
        accounts,
        app_page,
    }
}

pub fn auth_from_targets(classified: &ClassifiedTargets) -> AuthState {
    if classified.gemini.is_some() {
        AuthState::SignedIn
    } else if classified.sign_in.is_some() || classified.accounts.is_some() {
        AuthState::SignInRequired
    } else {
        AuthState::Unknown
    }
}

pub async fn is_cdp_alive(port: u16) -> bool {
    let Ok(version) = http_get_json::<CdpVersionInfo>(port, "/json/version", 1500).await else {
        return false;
    };
    if version.web_socket_debugger_url.as_deref().unwrap_or("").is_empty() {
        return false;
    }
    let Ok(targets) = list_targets(port).await else {
        return false;
    };
    let classified = classify_targets(targets);
    classified.gemini.is_some()
        || classified.sign_in.is_some()
        || classified.accounts.is_some()
        || classified.app_page.is_some()
}

pub async fn port_owner(port: u16) -> Option<String> {
    let version = http_get_json::<CdpVersionInfo>(port, "/json/version", 1000)
        .await
        .ok()?;
    Some(
        version
            .browser
            .unwrap_or_else(|| "another debugger".to_string()),
    )
}

pub async fn assert_port_available(port: u16) -> Result<()> {
    if let Some(owner) = port_owner(port).await {
        return Err(DriverError::Process(format!(
            "Port {port} is already in use by {owner}. Set GEMINI_DRIVER_PORT to a free port and retry."
        )));
    }
    Ok(())
}

pub async fn wait_for_cdp(port: u16, timeout_ms: u64) -> Result<(CdpVersionInfo, CdpTarget, AuthState)> {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut last_err: Option<String> = None;

    while tokio::time::Instant::now() < deadline {
        match http_get_json::<CdpVersionInfo>(port, "/json/version", 1500).await {
            Ok(version) if version.web_socket_debugger_url.is_some() => {
                match list_targets(port).await {
                    Ok(targets) => {
                        let classified = classify_targets(targets);
                        let auth = auth_from_targets(&classified);
                        if let Some(target) = classified.gemini.or(classified.sign_in).or(classified.accounts) {
                            return Ok((version, target, auth));
                        }
                        last_err = Some("Gemini window is still loading.".to_string());
                    }
                    Err(e) => last_err = Some(e.to_string()),
                }
            }
            Ok(_) => last_err = Some("Gemini DevTools version missing webSocketDebuggerUrl.".to_string()),
            Err(e) => last_err = Some(e.to_string()),
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }

    let detail = last_err.unwrap_or_default();
    Err(DriverError::Timeout(format!(
        "Timed out waiting for Gemini's DevTools endpoint on port {port}. {detail} If Gemini is asking you to sign in, sign in once in the app window, then run \"login\" (or retry)."
    )))
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>;

pub struct CdpClient {
    next_id: AtomicU64,
    pending: PendingMap,
    tx: mpsc::UnboundedSender<Message>,
    closed: Arc<AtomicBool>,
}

impl CdpClient {
    pub async fn connect(port: u16) -> Result<Self> {
        let classified = classify_targets(list_targets(port).await?);
        let Some(gemini) = classified.gemini else {
            if let Some(auth_target) = classified.sign_in.or(classified.accounts) {
                return Err(DriverError::sign_in_required(
                    format!("Gemini is not signed in ({}). {SIGN_IN_HINT}", auth_target.url),
                    Some(auth_target.url),
                ));
            }
            let urls: Vec<_> = classified.pages.into_iter().map(|t| t.url).collect();
            return Err(DriverError::Other(format!(
                "No Gemini page target on port {port}. Targets: {}",
                if urls.is_empty() {
                    "none".to_string()
                } else {
                    urls.join(", ")
                }
            )));
        };
        let ws_url = gemini
            .web_socket_debugger_url
            .ok_or_else(|| DriverError::Other("Gemini target has no webSocketDebuggerUrl".to_string()))?;
        Self::connect_url(&ws_url).await
    }

    pub async fn connect_url(ws_url: &str) -> Result<Self> {
        let (ws_stream, _) = tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|e| DriverError::Other(format!("Could not connect to Gemini DevTools: {e}")))?;

        let (mut write, mut read) = ws_stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
        let tx_pong = tx.clone();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));

        let closed_w = Arc::clone(&closed);
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if write.send(msg).await.is_err() {
                    break;
                }
            }
            let _ = write.close().await;
            closed_w.store(true, Ordering::SeqCst);
        });

        let pending_r = Arc::clone(&pending);
        let closed_r = Arc::clone(&closed);
        tokio::spawn(async move {
            while let Some(frame) = read.next().await {
                let Ok(msg) = frame else {
                    break;
                };
                if let Message::Text(ref text) = msg
                    && let Ok(val) = serde_json::from_str::<Value>(text)
                {
                    if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
                        let sender = { pending_r.lock().await.remove(&id) };
                        if let Some(tx_reply) = sender {
                            if let Some(err) = val.get("error") {
                                let msg = err
                                    .get("message")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("DevTools error");
                                let data = err.get("data").and_then(|v| v.as_str());
                                let full = match data {
                                    Some(d) => format!("{msg}: {d}"),
                                    None => msg.to_string(),
                                };
                                let _ = tx_reply.send(Err(DriverError::Other(full)));
                            } else {
                                let res = val.get("result").cloned().unwrap_or(Value::Null);
                                let _ = tx_reply.send(Ok(res));
                            }
                        }
                    }
                } else if let Message::Ping(payload) = msg {
                    let _ = tx_pong.send(Message::Pong(payload));
                } else if matches!(msg, Message::Close(_)) {
                    break;
                }
            }
            closed_r.store(true, Ordering::SeqCst);
            let mut map = pending_r.lock().await;
            for (_, sender) in map.drain() {
                let _ = sender.send(Err(DriverError::Other(
                    "Gemini DevTools connection closed.".to_string(),
                )));
            }
        });

        Ok(Self {
            next_id: AtomicU64::new(0),
            pending,
            tx,
            closed,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub async fn send(&self, method: &str, params: Value, timeout_ms: Option<u64>) -> Result<Value> {
        if self.is_closed() {
            return Err(DriverError::Other(
                "Gemini DevTools connection is closed.".to_string(),
            ));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (reply_tx, reply_rx) = oneshot::channel();
        {
            self.pending.lock().await.insert(id, reply_tx);
        }
        let payload = serde_json::to_string(&json!({ "id": id, "method": method, "params": params }))?;
        if self.tx.send(Message::Text(payload.into())).is_err() {
            self.pending.lock().await.remove(&id);
            return Err(DriverError::Other(
                "Gemini DevTools connection is closed.".to_string(),
            ));
        }

        let wait_ms = timeout_ms.unwrap_or(DEFAULT_CDP_TIMEOUT_MS);
        match tokio::time::timeout(Duration::from_millis(wait_ms), reply_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(DriverError::Other(
                "Gemini DevTools connection closed.".to_string(),
            )),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(DriverError::Timeout(format!("DevTools call timed out: {method}")))
            }
        }
    }

    pub async fn evaluate_raw(&self, expression: &str, return_by_value: bool, await_promise: bool, timeout_ms: Option<u64>) -> Result<Value> {
        let res = self
            .send(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": return_by_value,
                    "awaitPromise": await_promise,
                }),
                timeout_ms,
            )
            .await?;
        if let Some(exc) = res.get("exceptionDetails") {
            let desc = exc
                .get("exception")
                .and_then(|e| e.get("description"))
                .and_then(|v| v.as_str())
                .or_else(|| exc.get("text").and_then(|v| v.as_str()))
                .unwrap_or("unknown exception");
            return Err(DriverError::Other(format!("Page evaluate failed: {desc}")));
        }
        Ok(res)
    }

    pub async fn evaluate(&self, expression: &str, await_promise: bool, timeout_ms: Option<u64>) -> Result<Value> {
        let res = self
            .evaluate_raw(expression, true, await_promise, timeout_ms)
            .await?;
        Ok(res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub async fn navigate(&self, url: &str) -> Result<()> {
        self.send("Page.navigate", json!({ "url": url }), Some(30_000))
            .await?;
        Ok(())
    }

    pub async fn screenshot(&self) -> Result<Vec<u8>> {
        let res = self
            .send(
                "Page.captureScreenshot",
                json!({ "format": "png", "captureBeyondViewport": false }),
                Some(15_000),
            )
            .await?;
        let data = res
            .get("data")
            .and_then(|v| v.as_str())
            .ok_or_else(|| DriverError::Other("Screenshot response missing data".to_string()))?;
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| DriverError::Other(format!("Invalid screenshot base64: {e}")))
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = self.tx.send(Message::Close(None));
    }
}

pub struct CdpBackend {
    port: u16,
    client: Mutex<Option<Arc<CdpClient>>>,
}

impl CdpBackend {
    pub fn new(port: u16) -> Self {
        Self {
            port,
            client: Mutex::new(None),
        }
    }

    async fn connect_client(&self, force: bool) -> Result<Arc<CdpClient>> {
        let mut guard = self.client.lock().await;
        if !force
            && let Some(existing) = guard.as_ref()
            && !existing.is_closed()
        {
            return Ok(Arc::clone(existing));
        }
        if let Some(old) = guard.take() {
            old.close();
        }
        let client = Arc::new(CdpClient::connect(self.port).await?);
        client.send("Runtime.enable", json!({}), None).await?;
        let _ = client.send("Page.enable", json!({}), None).await;
        let _ = client.send("DOM.enable", json!({}), None).await;
        // Treat backgrounded/minimized Electron renderer as focused & active so
        // CSS animations and streamed answers continue painting.
        let _ = client
            .send("Emulation.setFocusEmulationEnabled", json!({ "enabled": true }), None)
            .await;
        let _ = client
            .send("Page.setWebLifecycleState", json!({ "state": "active" }), None)
            .await;
        *guard = Some(Arc::clone(&client));
        Ok(client)
    }

    async fn with_client<F, Fut, T>(&self, task: F) -> Result<T>
    where
        F: Fn(Arc<CdpClient>) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let client = self.connect_client(false).await?;
        match task(Arc::clone(&client)).await {
            Ok(v) => Ok(v),
            Err(err) => {
                if client.is_closed() {
                    let fresh = self.connect_client(true).await?;
                    task(fresh).await
                } else {
                    Err(err)
                }
            }
        }
    }

    async fn evaluate(&self, expr: &str) -> Result<Value> {
        self.with_client(|client| async move { client.evaluate(expr, true, None).await })
            .await
    }

    async fn evaluate_with_timeout(&self, expr: &str, timeout_ms: u64) -> Result<Value> {
        self.with_client(|client| async move { client.evaluate(expr, true, Some(timeout_ms)).await })
            .await
    }

    async fn send_key(&self, args: Value) -> Result<()> {
        self.with_client(|client| {
            let args = args.clone();
            async move {
                client.send("Input.dispatchKeyEvent", args, None).await?;
                Ok(())
            }
        })
        .await
    }

    async fn focus_editor(&self) -> Result<()> {
        self.evaluate(
            r#"(() => {
              const editor = document.querySelector('rich-textarea .ql-editor') || document.querySelector('div[contenteditable="true"]');
              if (!editor) return false;
              editor.focus();
              const selection = getSelection();
              selection.selectAllChildren(editor);
              selection.collapseToEnd();
              return true;
            })()"#,
        )
        .await?;
        Ok(())
    }

    async fn press_enter(&self) -> Result<()> {
        self.send_key(json!({ "type": "rawKeyDown", "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13, "nativeVirtualKeyCode": 13 })).await?;
        self.send_key(json!({ "type": "char", "key": "Enter", "text": "\r", "unmodifiedText": "\r", "windowsVirtualKeyCode": 13 })).await?;
        self.send_key(json!({ "type": "keyUp", "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13, "nativeVirtualKeyCode": 13 })).await?;
        Ok(())
    }

    async fn click_send_button(&self) -> Result<bool> {
        let v = self
            .evaluate(
                r#"(() => {
                  const host = document.querySelector('gem-icon-button.send-button, .send-button');
                  if (!host) return false;
                  host.click();
                  return true;
                })()"#,
            )
            .await?;
        Ok(v.as_bool().unwrap_or(false))
    }

    async fn mouse_click_send_button(&self) -> Result<bool> {
        let rect = self
            .evaluate(
                r#"(() => {
                  const host = document.querySelector('gem-icon-button.send-button, .send-button');
                  if (!host) return null;
                  const button = host.querySelector('button') || host;
                  const r = button.getBoundingClientRect();
                  return { x: r.x + r.width / 2, y: r.y + r.height / 2 };
                })()"#,
            )
            .await?;
        if rect.is_null() {
            return Ok(false);
        }
        let x = rect.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let y = rect.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
        self.with_client(|client| async move {
            client.send("Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": x, "y": y, "buttons": 0 }), None).await?;
            client.send("Input.dispatchMouseEvent", json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1 }), None).await?;
            client.send("Input.dispatchMouseEvent", json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "buttons": 0, "clickCount": 1 }), None).await?;
            Ok(true)
        })
        .await
    }

    async fn wait_for_toolbar(&self, timeout_ms: u64) -> Result<bool> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        while tokio::time::Instant::now() < deadline {
            let ready = self
                .evaluate(
                    r#"(() => {
                      const labels = [...document.querySelectorAll('button')].map((b) => b.getAttribute('aria-label') || '');
                      return labels.some((l) => /upload and tools/i.test(l)) && labels.some((l) => /open mode picker/i.test(l));
                    })()"#,
                )
                .await?;
            if ready.as_bool().unwrap_or(false) {
                return Ok(true);
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        Ok(false)
    }

    async fn open_menu_kind(&self) -> Result<Option<String>> {
        let v = self
            .evaluate(
                r#"(() => {
                  const panes = [...document.querySelectorAll('.cdk-overlay-pane')].filter((p) => p.getClientRects().length);
                  for (const pane of panes) {
                    if (pane.querySelector('[role="menuitemradio"][data-mode-id]')) return 'model';
                    const labels = [...pane.querySelectorAll('button, [role="menuitem"]')].map((b) => ((b.innerText || '').trim().split('\n')[0] || '').trim());
                    if (labels.includes('Upload files')) return 'tools';
                    if (labels.includes('Rename') && labels.includes('Delete')) return 'notebook';
                  }
                  return null;
                })()"#,
            )
            .await?;
        Ok(v.as_str().map(ToOwned::to_owned))
    }

    async fn close_overlays(&self) -> Result<()> {
        for _ in 0..3 {
            let Some(kind) = self.open_menu_kind().await? else {
                return Ok(());
            };
            let toggle_regex = match kind.as_str() {
                "model" => "open mode picker",
                "notebook" => "notebook settings",
                _ => "upload and tools",
            };
            let js = format!(
                r#"(() => {{
                  const button = [...document.querySelectorAll('button')]
                    .find((b) => new RegExp({}, 'i').test(b.getAttribute('aria-label') || ''));
                  if (button) button.click();
                  return Boolean(button);
                }})()"#,
                serde_json::to_string(toggle_regex)?
            );
            self.evaluate(&js).await?;
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        Ok(())
    }

    async fn is_model_picker_open(&self) -> Result<bool> {
        let v = self
            .evaluate(
                r#"[...document.querySelectorAll('.cdk-overlay-pane')].some((pane) => (
                  pane.getClientRects().length > 0 && pane.querySelector('[role="menuitemradio"][data-mode-id]')
                ))"#,
            )
            .await?;
        Ok(v.as_bool().unwrap_or(false))
    }

    async fn open_model_picker(&self) -> Result<bool> {
        if self.is_model_picker_open().await? {
            return Ok(true);
        }
        self.evaluate(
            r#"(() => {
              const button = [...document.querySelectorAll('button')]
                .find((b) => /open mode picker/i.test(b.getAttribute('aria-label') || ''));
              if (!button) return false;
              button.click();
              return true;
            })()"#,
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(800)).await;
        self.is_model_picker_open().await
    }

    async fn is_tools_menu_open(&self) -> Result<bool> {
        let v = self
            .evaluate(
                r#"[...document.querySelectorAll('.cdk-overlay-pane')].some((pane) => (
                  pane.getClientRects().length > 0 && [...pane.querySelectorAll('button, [role="menuitem"]')].some((el) => (
                    ((el.innerText || '').trim().split('\n')[0] || '').trim() === 'Upload files'
                  ))
                ))"#,
            )
            .await?;
        Ok(v.as_bool().unwrap_or(false))
    }

    async fn open_toolbar_menu(&self) -> Result<bool> {
        if self.is_tools_menu_open().await? {
            return Ok(true);
        }
        self.evaluate(
            r#"(() => {
              const button = [...document.querySelectorAll('button')]
                .find((b) => /upload and tools/i.test(b.getAttribute('aria-label') || ''));
              if (!button) return false;
              button.click();
              return true;
            })()"#,
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(800)).await;
        self.is_tools_menu_open().await
    }

    async fn open_notebook_menu(&self) -> Result<bool> {
        let opened = self
            .evaluate(
                r#"(() => {
                  const button = [...document.querySelectorAll('button')]
                    .find((b) => /notebook settings/i.test(b.getAttribute('aria-label') || ''));
                  if (!button) return false;
                  button.click();
                  return true;
                })()"#,
            )
            .await?;
        if !opened.as_bool().unwrap_or(false) {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(700)).await;
        Ok(self.open_menu_kind().await?.is_some())
    }

    async fn read_menu_items(&self) -> Result<Vec<MenuItem>> {
        let v = self
            .evaluate(
                r#"(() => {
                  const panes = [...document.querySelectorAll('.cdk-overlay-pane')].filter((p) => p.getClientRects().length);
                  const seen = new Set();
                  const items = [];
                  for (const pane of panes) {
                    const nodes = [...pane.querySelectorAll(
                      'button, [role="menuitem"], [role="menuitemcheckbox"], [role="menuitemradio"], [role="switch"]'
                    )];
                    for (const node of nodes) {
                      if (!node.getClientRects().length) continue;
                      const name = ((node.innerText || '').trim().split('\n')[0] || node.getAttribute('aria-label') || '').trim();
                      if (!name || seen.has(name)) continue;
                      seen.add(name);
                      items.push({
                        name,
                        role: node.getAttribute('role') || 'button',
                        checked: node.getAttribute('aria-checked'),
                        disabled: node.getAttribute('aria-disabled'),
                      });
                    }
                  }
                  return items;
                })()"#,
            )
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    async fn click_menu_item(&self, name: &str) -> Result<bool> {
        let js = format!(
            r#"(() => {{
              const panes = [...document.querySelectorAll('.cdk-overlay-pane')].filter((p) => p.getClientRects().length);
              const wanted = {}.toLowerCase();
              const firstLine = (e) => ((e.innerText || '').trim().split('\n')[0] || '').trim().toLowerCase();
              const candidates = [];
              for (const pane of panes) {{
                for (const node of pane.querySelectorAll(
                  'button, [role="menuitem"], [role="menuitemcheckbox"], [role="menuitemradio"], [role="switch"]'
                )) {{
                  if (node.getClientRects().length) candidates.push(node);
                }}
              }}
              const target = candidates.find((e) => firstLine(e) === wanted)
                || candidates.find((e) => firstLine(e).includes(wanted));
              if (!target) return false;
              (target.querySelector('button') || target).click();
              return true;
            }})()"#,
            serde_json::to_string(name)?
        );
        let v = self.evaluate(&js).await?;
        Ok(v.as_bool().unwrap_or(false))
    }

    async fn read_notebook_chats(&self) -> Result<Vec<NotebookChatItem>> {
        let v = self
            .evaluate(
                r#"(() => [...document.querySelectorAll('button[aria-label="Navigate to a recent chat in a notebook"]')].map((button) => {
                  const lines = (button.innerText || '').trim().split('\n').map((line) => line.trim()).filter(Boolean);
                  return { title: lines[0] || '', when: lines[1] || '' };
                }))()"#,
            )
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    async fn wait_for_notebook_chats(&self, timeout_ms: u64) -> Result<Vec<NotebookChatItem>> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        while tokio::time::Instant::now() < deadline {
            let chats = self.read_notebook_chats().await?;
            if !chats.is_empty() {
                return Ok(chats);
            }
            let empty = self
                .evaluate(
                    r#"/Notebook chats will appear here/i.test(document.querySelector('project-editor-window-v2')?.innerText || '')"#,
                )
                .await?;
            if empty.as_bool().unwrap_or(false) {
                return Ok(Vec::new());
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        self.read_notebook_chats().await
    }

    async fn set_input_files(&self, files: &[String], accept_regex_js: &str) -> Result<()> {
        let expression = format!(
            r#"(() => {{
              const inputs = [...document.querySelectorAll('input[type=file]')];
              return inputs.find((input) => {accept_regex_js}.test(input.accept || '')) || null;
            }})()"#
        );
        let mut last_error: Option<DriverError> = None;
        for _ in 0..3 {
            let eval_res = self
                .with_client(|client| {
                    let expr = expression.clone();
                    async move { client.evaluate_raw(&expr, false, true, None).await }
                })
                .await;
            let evaluated = match eval_res {
                Ok(v) => v,
                Err(e) => {
                    last_error = Some(e);
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    continue;
                }
            };
            let Some(object_id) = evaluated
                .get("result")
                .and_then(|r| r.get("objectId"))
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
            else {
                last_error = Some(DriverError::Other("Gemini file input disappeared.".to_string()));
                tokio::time::sleep(Duration::from_millis(400)).await;
                continue;
            };
            let set_res = self
                .with_client(|client| {
                    let files = files.to_vec();
                    let oid = object_id.clone();
                    async move {
                        client
                            .send(
                                "DOM.setFileInputFiles",
                                json!({ "files": files, "objectId": oid }),
                                None,
                            )
                            .await
                    }
                })
                .await;
            match set_res {
                Ok(_) => return Ok(()),
                Err(e) => {
                    last_error = Some(e);
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
            }
        }
        let msg = last_error
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".to_string());
        Err(DriverError::Other(format!(
            "Could not set files on the Gemini input ({msg})."
        )))
    }
}

fn is_media_path(path: &std::path::Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "heic" | "heif" | "avif"
            | "mp4" | "mov" | "webm" | "avi" | "mkv" | "m4v"
    )
}

fn extract_thinking(items: &[MenuItem]) -> ThinkingInfo {
    let levels: Vec<&MenuItem> = items
        .iter()
        .filter(|i| matches!(i.name.to_ascii_lowercase().as_str(), "low" | "medium" | "high"))
        .collect();
    let level = levels
        .iter()
        .find(|i| i.checked.as_deref() == Some("true"))
        .map(|i| i.name.to_ascii_lowercase());
    let options = levels
        .iter()
        .map(|i| i.name.to_ascii_lowercase())
        .collect();
    ThinkingInfo { level, options }
}

impl TransportBackend for CdpBackend {
    async fn snapshot(&self) -> Result<PageSnapshot> {
        let v = self.evaluate(SNAPSHOT_JS).await?;
        Ok(serde_json::from_value(v)?)
    }

    async fn auth_snapshot(&self) -> Result<BackendAuthSnapshot> {
        let targets = match list_targets(self.port).await {
            Ok(t) => t,
            Err(e) => {
                return Ok(BackendAuthSnapshot {
                    state: AuthState::Unreachable,
                    url: None,
                    targets: Vec::new(),
                    page: None,
                    hint: Some(e.to_string()),
                });
            }
        };
        let classified = classify_targets(targets);
        let state = auth_from_targets(&classified);
        let urls: Vec<String> = classified.pages.iter().map(|t| t.url.clone()).collect();
        let url = classified
            .gemini
            .as_ref()
            .or(classified.sign_in.as_ref())
            .or(classified.accounts.as_ref())
            .map(|t| t.url.clone());
        Ok(BackendAuthSnapshot {
            state,
            url,
            targets: urls,
            page: None,
            hint: None,
        })
    }

    async fn bring_to_front(&self) -> Result<bool> {
        let classified = classify_targets(list_targets(self.port).await?);
        let Some(target) = classified
            .gemini
            .or(classified.sign_in)
            .or(classified.accounts)
            .or(classified.app_page)
        else {
            return Ok(false);
        };
        let Some(ws_url) = target.web_socket_debugger_url else {
            return Ok(false);
        };
        let client = CdpClient::connect_url(&ws_url).await?;
        let _ = client.send("Page.bringToFront", json!({}), None).await;
        client.close();
        Ok(true)
    }

    async fn clear_composer(&self) -> Result<()> {
        for _ in 0..3 {
            self.focus_editor().await?;
            self.send_key(json!({ "type": "rawKeyDown", "key": "a", "code": "KeyA", "windowsVirtualKeyCode": 65, "modifiers": 2 })).await?;
            self.send_key(json!({ "type": "keyUp", "key": "a", "code": "KeyA", "windowsVirtualKeyCode": 65, "modifiers": 2 })).await?;
            self.send_key(json!({ "type": "rawKeyDown", "key": "Backspace", "code": "Backspace", "windowsVirtualKeyCode": 8, "nativeVirtualKeyCode": 8 })).await?;
            self.send_key(json!({ "type": "keyUp", "key": "Backspace", "code": "Backspace", "windowsVirtualKeyCode": 8, "nativeVirtualKeyCode": 8 })).await?;
            tokio::time::sleep(Duration::from_millis(150)).await;
            let snap = self.snapshot().await?;
            if snap.editor_empty.unwrap_or(false) {
                return Ok(());
            }
        }
        Err(DriverError::Other(
            "Could not clear the Gemini composer before typing.".to_string(),
        ))
    }

    async fn type_prompt(&self, prompt: &str, humanize: bool) -> Result<()> {
        self.focus_editor().await?;
        let lines: Vec<&str> = prompt.split('\n').collect();
        let human_type = humanize && prompt.chars().count() <= 800;

        for (idx, line) in lines.iter().enumerate() {
            if human_type {
                for ch in line.chars() {
                    let s = ch.to_string();
                    self.send_key(json!({ "type": "keyDown", "key": s, "text": s, "unmodifiedText": s })).await?;
                    self.send_key(json!({ "type": "keyUp", "key": s })).await?;
                    tokio::time::sleep(Duration::from_millis(jitter(55, 0.7))).await;
                    if rand::random_bool(0.02) {
                        tokio::time::sleep(Duration::from_millis(jitter(350, 0.6))).await;
                    }
                }
            } else if !line.is_empty() {
                let line_str = (*line).to_string();
                self.with_client(|client| {
                    let t = line_str.clone();
                    async move {
                        client.send("Input.insertText", json!({ "text": t }), None).await?;
                        Ok(())
                    }
                })
                .await?;
            }

            if idx + 1 < lines.len() {
                self.send_key(json!({
                    "type": "rawKeyDown", "key": "Enter", "code": "Enter",
                    "windowsVirtualKeyCode": 13, "nativeVirtualKeyCode": 13, "modifiers": 8
                })).await?;
                self.send_key(json!({
                    "type": "keyUp", "key": "Enter", "code": "Enter",
                    "windowsVirtualKeyCode": 13, "nativeVirtualKeyCode": 13, "modifiers": 8
                })).await?;
                tokio::time::sleep(Duration::from_millis(jitter(180, 0.5))).await;
            }
        }

        tokio::time::sleep(Duration::from_millis(jitter(300, 0.5))).await;
        let snap = self.snapshot().await?;
        let got = normalize_text(snap.editor_text.as_deref().unwrap_or(""));
        if got != normalize_text(prompt) {
            let preview: String = got.chars().take(120).collect();
            return Err(DriverError::Other(format!(
                "Composer did not accept the full prompt (got: \"{preview}\")."
            )));
        }
        Ok(())
    }

    async fn send_prompt_attempt(&self, attempt: usize) -> Result<()> {
        match attempt {
            0 => {
                self.click_send_button().await?;
            }
            1 => {
                self.press_enter().await?;
            }
            _ => {
                self.mouse_click_send_button().await?;
            }
        }
        Ok(())
    }

    async fn navigate_new_chat(&self) -> Result<PageSnapshot> {
        self.with_client(|client| async move { client.navigate(GEMINI_URL).await })
            .await?;
        self.snapshot().await
    }

    async fn set_mode(&self, mode: &str) -> Result<ModeResult> {
        let wanted = mode.trim().to_ascii_lowercase();
        if wanted != "chat" && wanted != "task" {
            return Err(DriverError::InvalidInput(
                "mode must be \"chat\" or \"task\"".to_string(),
            ));
        }

        let attempt_js = format!(
            r#"(() => {{
              const rows = [...document.querySelectorAll('gem-segmented-button-row')];
              const row = rows.find((r) => /chat/i.test(r.innerText || '') && /task/i.test(r.innerText || ''));
              if (!row) return {{ ok: false, reason: 'unavailable' }};
              const wanted = {};
              const segment = [...row.querySelectorAll('gem-segmented-button')]
                .find((s) => (s.innerText || '').trim().toLowerCase() === wanted);
              if (!segment) return {{ ok: false, reason: 'unknown-mode' }};
              if (segment.classList.contains('gem-segmented-button-selected')) return {{ ok: true, changed: false }};
              (segment.querySelector('button') || segment).click();
              return {{ ok: true, changed: true }};
            }})()"#,
            serde_json::to_string(&wanted)?
        );

        let mut res = self.evaluate(&attempt_js).await?;
        if !res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false)
            && res.get("reason").and_then(|v| v.as_str()) == Some("unavailable")
        {
            let snap = self.snapshot().await?;
            if snap.conversation_id.is_some() {
                return Err(DriverError::InvalidInput(
                    "Chat/Task mode can only be chosen in a new chat. Start a new chat first."
                        .to_string(),
                ));
            }
            let deadline = tokio::time::Instant::now() + Duration::from_millis(6000);
            while !res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false)
                && res.get("reason").and_then(|v| v.as_str()) == Some("unavailable")
                && tokio::time::Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(300)).await;
                res = self.evaluate(&attempt_js).await?;
            }
        }

        if !res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
            if res.get("reason").and_then(|v| v.as_str()) == Some("unavailable") {
                return Err(DriverError::InvalidInput(
                    "Chat/Task mode can only be chosen in a new chat. Start a new chat first."
                        .to_string(),
                ));
            }
            return Err(DriverError::InvalidInput(format!("Unknown mode \"{mode}\".")));
        }

        tokio::time::sleep(Duration::from_millis(700)).await;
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
        self.wait_for_toolbar(10_000).await?;
        if !self.open_model_picker().await? {
            return Err(DriverError::Other(
                "Gemini model picker was not found on the page.".to_string(),
            ));
        }

        let pill = self
            .evaluate(
                r#"(() => {
                  const button = [...document.querySelectorAll('button')]
                    .find((b) => /open mode picker/i.test(b.getAttribute('aria-label') || ''));
                  const match = (button?.getAttribute('aria-label') || '').match(/currently (.+)$/i);
                  return match ? match[1].trim() : null;
                })()"#,
            )
            .await?
            .as_str()
            .map(ToOwned::to_owned);

        let models_val = self
            .evaluate(
                r#"(() => {
                  const panes = [...document.querySelectorAll('.cdk-overlay-pane')].filter((p) => p.getClientRects().length);
                  const isModelLine = (line) => /^[0-9]/.test(line) || ['flash', 'pro', 'argon', 'ultra', 'neon', 'hydrogen', 'carbon'].some((word) => line.toLowerCase().includes(word));
                  const seen = new Set();
                  const out = [];
                  for (const pane of panes) {
                    for (const node of pane.querySelectorAll('[role="menuitemradio"]')) {
                      if (!node.getClientRects().length) continue;
                      const lines = (node.innerText || '').split('\n').map((line) => line.trim()).filter(Boolean);
                      if (lines.length === 0) continue;
                      const name = lines.find(isModelLine) || lines[0];
                      const description = lines.find((line) => line !== name) || '';
                      if (!name || seen.has(name)) continue;
                      seen.add(name);
                      out.push({
                        name,
                        description,
                        id: node.getAttribute('data-mode-id'),
                        selected: node.getAttribute('aria-checked') === 'true',
                      });
                    }
                  }
                  return out;
                })()"#,
            )
            .await?;
        let models: Vec<ModelOption> = serde_json::from_value(models_val)?;

        let mut items = self.read_menu_items().await?;
        if !items
            .iter()
            .any(|i| matches!(i.name.to_ascii_lowercase().as_str(), "low" | "medium" | "high"))
            && self.click_menu_item("Thinking level").await?
        {
            tokio::time::sleep(Duration::from_millis(700)).await;
            items = self.read_menu_items().await?;
        }
        let thinking = extract_thinking(&items);
        self.close_overlays().await?;

        let current = models
            .iter()
            .find(|m| m.selected)
            .map(|m| m.name.clone())
            .or_else(|| pill.clone());

        Ok(ModelsResult {
            current,
            pill,
            models,
            thinking,
        })
    }

    async fn set_model(&self, name: &str) -> Result<SetModelResult> {
        let wanted = name.trim();
        if wanted.is_empty() {
            return Err(DriverError::InvalidInput("model name is required".to_string()));
        }
        self.wait_for_toolbar(10_000).await?;
        if !self.open_model_picker().await? {
            return Err(DriverError::Other(
                "Gemini model picker was not found on the page.".to_string(),
            ));
        }

        let click_js = format!(
            r#"(() => {{
              const panes = [...document.querySelectorAll('.cdk-overlay-pane')].filter((p) => p.getClientRects().length);
              const wanted = {}.toLowerCase();
              const linesOf = (node) => (node.innerText || '')
                .split('\n').map((line) => line.trim().toLowerCase()).filter(Boolean);
              const candidates = [];
              for (const pane of panes) {{
                for (const node of pane.querySelectorAll('[role="menuitemradio"]')) {{
                  if (node.getClientRects().length) candidates.push(node);
                }}
              }}
              const target = candidates.find((node) => linesOf(node).some((line) => line === wanted))
                || candidates.find((node) => linesOf(node).some((line) => line.includes(wanted) || wanted.includes(line)));
              if (!target) return false;
              (target.querySelector('button') || target).click();
              return true;
            }})()"#,
            serde_json::to_string(wanted)?
        );
        let clicked = self.evaluate(&click_js).await?.as_bool().unwrap_or(false);
        tokio::time::sleep(Duration::from_millis(1000)).await;
        self.close_overlays().await?;

        if !clicked {
            let avail = self.models().await?;
            let names: Vec<_> = avail.models.into_iter().map(|m| m.name).collect();
            return Err(DriverError::InvalidInput(format!(
                "Unknown model \"{wanted}\". Available: {}",
                names.join(", ")
            )));
        }

        let state = self.models().await?;
        let current = state.current.unwrap_or_default();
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

    async fn thinking(&self) -> Result<ThinkingInfo> {
        self.wait_for_toolbar(10_000).await?;
        if !self.open_model_picker().await? {
            return Err(DriverError::Other(
                "Gemini model picker was not found on the page.".to_string(),
            ));
        }
        let mut items = self.read_menu_items().await?;
        if !items
            .iter()
            .any(|i| matches!(i.name.to_ascii_lowercase().as_str(), "low" | "medium" | "high"))
            && self.click_menu_item("Thinking level").await?
        {
            tokio::time::sleep(Duration::from_millis(700)).await;
            items = self.read_menu_items().await?;
        }
        let result = extract_thinking(&items);
        self.close_overlays().await?;
        Ok(result)
    }

    async fn set_thinking(&self, level: &str) -> Result<ThinkingInfo> {
        let wanted = level.trim().to_ascii_lowercase();
        if !matches!(wanted.as_str(), "low" | "medium" | "high") {
            return Err(DriverError::InvalidInput(
                "thinking level must be \"low\", \"medium\" or \"high\"".to_string(),
            ));
        }
        self.wait_for_toolbar(10_000).await?;
        if !self.open_model_picker().await? {
            return Err(DriverError::Other(
                "Gemini model picker was not found on the page.".to_string(),
            ));
        }
        let items = self.read_menu_items().await?;
        if !items.iter().any(|i| i.name.eq_ignore_ascii_case(&wanted))
            && self.click_menu_item("Thinking level").await?
        {
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
        let clicked = self.click_menu_item(&wanted).await?;
        tokio::time::sleep(Duration::from_millis(700)).await;
        self.close_overlays().await?;
        if !clicked {
            return Err(DriverError::InvalidInput(format!(
                "Unknown thinking level \"{level}\"."
            )));
        }
        let state = self.thinking().await?;
        if state.level.as_deref() != Some(wanted.as_str()) {
            return Err(DriverError::Other(format!(
                "Gemini did not switch thinking level to {wanted}."
            )));
        }
        Ok(state)
    }

    async fn tools(&self) -> Result<ToolsResult> {
        self.wait_for_toolbar(10_000).await?;
        if !self.open_toolbar_menu().await? {
            return Err(DriverError::Other(
                "Gemini tools menu (+ button) was not found.".to_string(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
        let tools = self.read_menu_items().await?;
        let mut more_tools = Vec::new();
        if tools.iter().any(|i| i.name.eq_ignore_ascii_case("more tools"))
            && self.click_menu_item("More tools").await?
        {
            tokio::time::sleep(Duration::from_millis(800)).await;
            let all = self.read_menu_items().await?;
            for item in all {
                if !tools.iter().any(|existing| existing.name == item.name) {
                    more_tools.push(item);
                }
            }
        }
        self.close_overlays().await?;
        Ok(ToolsResult { tools, more_tools })
    }

    async fn set_tool(&self, name: &str, enabled: bool) -> Result<SetToolResult> {
        let wanted = name.trim();
        if wanted.is_empty() {
            return Err(DriverError::InvalidInput("tool name is required".to_string()));
        }
        self.wait_for_toolbar(10_000).await?;
        if !self.open_toolbar_menu().await? {
            return Err(DriverError::Other(
                "Gemini tools menu (+ button) was not found.".to_string(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(800)).await;

        let mut items = self.read_menu_items().await?;
        let find_item = |list: &[MenuItem]| -> Option<MenuItem> {
            let w = wanted.to_ascii_lowercase();
            list.iter()
                .find(|i| i.name.to_ascii_lowercase() == w)
                .or_else(|| list.iter().find(|i| i.name.to_ascii_lowercase().contains(&w)))
                .cloned()
        };

        if find_item(&items).is_none()
            && items.iter().any(|i| i.name.eq_ignore_ascii_case("more tools"))
            && self.click_menu_item("More tools").await?
        {
            tokio::time::sleep(Duration::from_millis(800)).await;
            items = self.read_menu_items().await?;
        }

        let Some(item) = find_item(&items) else {
            let names: Vec<_> = items.into_iter().map(|i| i.name).collect();
            self.close_overlays().await?;
            return Err(DriverError::InvalidInput(format!(
                "Unknown tool \"{wanted}\". Available: {}",
                names.join(", ")
            )));
        };

        if item.role != "menuitemcheckbox" && item.role != "switch" {
            self.close_overlays().await?;
            return Err(DriverError::InvalidInput(format!(
                "\"{}\" is not a toggle (role: {}).",
                item.name, item.role
            )));
        }

        let currently_on = item.checked.as_deref() == Some("true");
        if currently_on != enabled {
            self.click_menu_item(&item.name).await?;
            tokio::time::sleep(Duration::from_millis(700)).await;
            items = self.read_menu_items().await?;
        }

        let final_on = items
            .iter()
            .find(|i| i.name.eq_ignore_ascii_case(&item.name))
            .map(|i| i.checked.as_deref() == Some("true"))
            .unwrap_or(enabled);
        self.close_overlays().await?;

        Ok(SetToolResult {
            tool: item.name,
            enabled: final_on,
        })
    }

    async fn attach_files(&self, files: &[PathBuf]) -> Result<AttachResult> {
        if !self.wait_for_toolbar(10_000).await? {
            return Err(DriverError::Other(
                "Gemini composer toolbar did not appear.".to_string(),
            ));
        }
        if !self.open_toolbar_menu().await? {
            return Err(DriverError::Other(
                "Gemini tools menu (+ button) was not found.".to_string(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(700)).await;

        let descriptors = self
            .evaluate(
                r#"[...document.querySelectorAll('input[type=file]')]
                  .map((input) => ({ accept: input.accept || '', multiple: input.multiple }))"#,
            )
            .await?;
        if descriptors.as_array().map(|a| a.is_empty()).unwrap_or(true) {
            self.close_overlays().await?;
            return Err(DriverError::Other(
                "Gemini did not expose a file input.".to_string(),
            ));
        }

        let media: Vec<String> = files
            .iter()
            .filter(|p| is_media_path(p))
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let documents: Vec<String> = files
            .iter()
            .filter(|p| !is_media_path(p))
            .map(|p| p.to_string_lossy().into_owned())
            .collect();

        let mut groups = Vec::new();
        if !documents.is_empty() {
            if !self.open_toolbar_menu().await? {
                return Err(DriverError::Other(
                    "Gemini tools menu (+ button) was not found.".to_string(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
            self.set_input_files(&documents, r"/\.pdf|document/i").await?;
            groups.push(AttachGroup {
                kind: "documents".to_string(),
                files: documents.clone(),
            });
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
        if !media.is_empty() {
            if !self.open_toolbar_menu().await? {
                return Err(DriverError::Other(
                    "Gemini tools menu (+ button) was not found.".to_string(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
            self.set_input_files(&media, r"/image/i").await?;
            groups.push(AttachGroup {
                kind: "media".to_string(),
                files: media.clone(),
            });
            tokio::time::sleep(Duration::from_millis(600)).await;
        }

        let mut attachments = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(20_000);
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let count = self
                .evaluate(
                    r#"(() => {
                      const area = document.querySelector('input-area-v2') || document.querySelector('input-container');
                      if (!area) return 0;
                      return [...area.querySelectorAll('.file-preview-chip, uploader-file-preview, uploader-file-preview-container')]
                        .filter((e) => e.getClientRects().length).length;
                    })()"#,
                )
                .await?;
            attachments = count.as_u64().unwrap_or(0) as usize;
            if attachments >= files.len() {
                break;
            }
        }

        self.close_overlays().await?;
        Ok(AttachResult {
            uploaded: files.len(),
            media: Some(media.len()),
            documents: Some(documents.len()),
            attachments: Some(attachments),
            groups: Some(groups),
            files: None,
        })
    }

    async fn conversations(&self, limit: usize) -> Result<ConversationsResult> {
        let expr = format!(
            r#"(async () => {{
              const limit = {limit};
              const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
              const collect = () => {{
                const anchors = [...document.querySelectorAll(
                  'conversations-list a[href*="/app/"], side-navigation-v2 a[href*="/app/"], a[href^="/app/"]'
                )];
                const seen = new Set();
                const out = [];
                let lastAnchor = null;
                for (const a of anchors) {{
                  const href = a.getAttribute('href') || '';
                  const match = href.match(/^\/app\/([0-9a-f]+)/);
                  if (!match) continue;
                  const title = (a.innerText || '').trim();
                  if (!title) continue;
                  lastAnchor = a;
                  if (seen.has(match[1])) continue;
                  seen.add(match[1]);
                  out.push({{ id: match[1], title, href }});
                  if (out.length >= limit) break;
                }}
                return {{ out, lastAnchor }};
              }};
              let res = collect();
              let idle = 0;
              for (let pass = 0; pass < 100 && res.out.length < limit && res.lastAnchor; pass++) {{
                const prevCount = res.out.length;
                res.lastAnchor.scrollIntoView({{ block: 'end' }});
                const scroller = res.lastAnchor.closest('infinite-scroller, conversations-list, [role="navigation"]') || res.lastAnchor.parentElement;
                if (scroller && scroller.scrollHeight > scroller.clientHeight) {{
                  scroller.scrollTop = scroller.scrollHeight;
                }}
                await sleep(750);
                res = collect();
                if (res.out.length <= prevCount) {{
                  idle++;
                  if (idle >= 3) break;
                }} else {{
                  idle = 0;
                }}
              }}
              return res.out.slice(0, limit);
            }})()"#
        );
        let v = self.evaluate_with_timeout(&expr, 120_000).await?;
        let mut items: Vec<ConversationItem> = serde_json::from_value(v)?;
        items.truncate(limit);
        Ok(ConversationsResult { conversations: items })
    }

    fn snapshot_poll_interval(&self) -> Duration {
        Duration::from_millis(200)
    }

    async fn open_conversation(&self, query: &str) -> Result<ConversationItem> {
        let all = self.conversations(1000).await?.conversations;
        let needle = query.trim().to_ascii_lowercase();
        let found = all
            .iter()
            .find(|c| c.id.eq_ignore_ascii_case(&needle))
            .or_else(|| all.iter().find(|c| c.title.to_ascii_lowercase() == needle))
            .or_else(|| all.iter().find(|c| c.title.to_ascii_lowercase().contains(&needle)))
            .cloned();

        let Some(found) = found else {
            let sample: Vec<_> = all
                .iter()
                .take(10)
                .map(|c| format!("- {} ({})", c.title, c.id))
                .collect();
            return Err(DriverError::InvalidInput(format!(
                "No conversation matched \"{query}\". Some available conversations:\n{}",
                sample.join("\n")
            )));
        };

        let target_url = format!("https://gemini.google.com{}", found.href);
        self.with_client(|client| {
            let u = target_url.clone();
            async move { client.navigate(&u).await }
        })
        .await?;

        Ok(found)
    }

    async fn notebooks(&self, limit: usize) -> Result<NotebooksResult> {
        let v = self
            .evaluate(
                r#"(() => {
                  const seen = new Set();
                  const out = [];
                  for (const anchor of document.querySelectorAll('a[href]')) {
                    const href = anchor.getAttribute('href') || '';
                    const match = href.match(/^\/notebook\/([0-9a-f-]{36})$/i);
                    if (!match || seen.has(match[1])) continue;
                    const title = (anchor.getAttribute('aria-label') || anchor.innerText || '').trim();
                    if (!title) continue;
                    seen.add(match[1]);
                    out.push({ id: match[1], title, href });
                  }
                  return out;
                })()"#,
            )
            .await?;
        let mut notebooks: Vec<NotebookItem> = serde_json::from_value(v)?;
        notebooks.truncate(limit);
        let current_notebook = self
            .evaluate(
                r#"(() => {
                  const match = location.pathname.match(/^\/notebook\/([0-9a-f-]{36})/i);
                  return match ? match[1] : null;
                })()"#,
            )
            .await?
            .as_str()
            .map(ToOwned::to_owned);
        Ok(NotebooksResult {
            current_notebook,
            notebooks,
        })
    }

    async fn open_notebook(&self, query: &str) -> Result<OpenNotebookResult> {
        let all = self.notebooks(50).await?.notebooks;
        let needle = query.trim().to_ascii_lowercase();
        let mut found = all
            .iter()
            .find(|n| n.id.eq_ignore_ascii_case(&needle))
            .or_else(|| all.iter().find(|n| n.title.to_ascii_lowercase() == needle))
            .or_else(|| all.iter().find(|n| n.title.to_ascii_lowercase().contains(&needle)))
            .cloned();

        if let Some(ref nb) = found {
            let target_url = format!("https://gemini.google.com{}", nb.href);
            self.with_client(|client| {
                let u = target_url.clone();
                async move { client.navigate(&u).await }
            })
            .await?;
        } else {
            let needle_json = serde_json::to_string(&needle)?;
            let clicked_all = self
                .evaluate(
                    r#"(() => {
                      const link = [...document.querySelectorAll('a[href]')].find((a) => /\/notebooks\/view/i.test(a.getAttribute('href') || ''));
                      if (!link) return false;
                      link.click();
                      return true;
                    })()"#,
                )
                .await?
                .as_bool()
                .unwrap_or(false);
            if clicked_all {
                let expr = format!(
                    r#"(async () => {{
                      const needle = {needle_json};
                      const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
                      for (let w = 0; w < 20; w++) {{
                        if (document.querySelector('.project-card')) break;
                        await sleep(250);
                      }}
                      const getTitle = (card) => {{
                        const lines = (card.innerText || '').split('\n').map((s) => s.trim()).filter(Boolean);
                        return lines.find((s) => !/^\d+\s+sources?$/i.test(s) && s.length > 1) || lines[1] || lines[0] || '';
                      }};
                      for (let pass = 0; pass < 20; pass++) {{
                        const cards = [...document.querySelectorAll('.project-card')];
                        const exact = cards.find((c) => getTitle(c).toLowerCase() === needle);
                        const partial = cards.find((c) => getTitle(c).toLowerCase().includes(needle));
                        const pick = exact || partial;
                        if (pick) {{
                          const title = getTitle(pick);
                          pick.scrollIntoView({{ block: 'center' }});
                          pick.click();
                          return title;
                        }}
                        const last = cards[cards.length - 1];
                        if (!last) break;
                        last.scrollIntoView({{ block: 'end' }});
                        await sleep(500);
                        if (document.querySelectorAll('.project-card').length <= cards.length && pass > 0) break;
                      }}
                      return null;
                    }})()"#
                );
                if let Some(title) = self.evaluate(&expr).await?.as_str().map(ToOwned::to_owned) {
                    let nav_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
                    while tokio::time::Instant::now() < nav_deadline {
                        let snap_check = self.snapshot().await?;
                        if let Some(nb_id) = snap_check.notebook_id {
                            found = Some(NotebookItem {
                                href: format!("/notebook/{nb_id}"),
                                id: nb_id,
                                title,
                            });
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
            }
        }

        let Some(found) = found else {
            let sample: Vec<_> = all
                .iter()
                .take(10)
                .map(|n| format!("- {} ({})", n.title, n.id))
                .collect();
            return Err(DriverError::InvalidInput(format!(
                "No notebook matched \"{query}\". Some notebooks:\n{}",
                sample.join("\n")
            )));
        };

        let deadline = tokio::time::Instant::now() + Duration::from_millis(25_000);
        let mut snap = self.snapshot().await?;
        while tokio::time::Instant::now() < deadline && snap.editor_text.is_none() {
            tokio::time::sleep(Duration::from_millis(400)).await;
            snap = self.snapshot().await?;
        }
        let past_chats = self.wait_for_notebook_chats(6000).await?;
        Ok(OpenNotebookResult {
            notebook: found,
            url: snap.url,
            notebook_id: snap.notebook_id,
            past_chats,
        })
    }

    async fn notebook_chats(&self, notebook_id: &str) -> Result<NotebookChatsResult> {
        let chats = self.wait_for_notebook_chats(6000).await?;
        Ok(NotebookChatsResult {
            notebook_id: notebook_id.to_string(),
            chats,
        })
    }

    async fn open_notebook_chat(&self, title: &str) -> Result<OpenNotebookChatResult> {
        let wanted = title.trim();
        if wanted.is_empty() {
            return Err(DriverError::InvalidInput("chat title is required".to_string()));
        }
        let js = format!(
            r#"(() => {{
              const buttons = [...document.querySelectorAll('button[aria-label="Navigate to a recent chat in a notebook"]')];
              const wanted = {}.toLowerCase();
              const titleOf = (button) => ((button.innerText || '').trim().split('\n')[0] || '').trim().toLowerCase();
              const target = buttons.find((button) => titleOf(button) === wanted)
                || buttons.find((button) => titleOf(button).includes(wanted));
              if (!target) return false;
              target.click();
              return true;
            }})()"#,
            serde_json::to_string(wanted)?
        );
        let clicked = self.evaluate(&js).await?.as_bool().unwrap_or(false);
        if !clicked {
            return Err(DriverError::InvalidInput(format!(
                "No past chat matched \"{title}\" in this notebook."
            )));
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(25_000);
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
        let title = name.trim();
        if title.is_empty() {
            return Err(DriverError::InvalidInput("notebook name is required".to_string()));
        }
        self.with_client(|client| async move {
            client.navigate("https://gemini.google.com/notebooks/create").await
        })
        .await?;

        let deadline = tokio::time::Instant::now() + Duration::from_millis(20_000);
        let mut has_input = false;
        while tokio::time::Instant::now() < deadline {
            has_input = self
                .evaluate(
                    r#"(() => {
                      const input = document.querySelector('input[placeholder="Project or idea"], input[aria-label="Name of the notebook"]');
                      if (!input) return false;
                      input.focus();
                      return true;
                    })()"#,
                )
                .await?
                .as_bool()
                .unwrap_or(false);
            if has_input {
                break;
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        if !has_input {
            return Err(DriverError::Other(
                "Notebook creation form did not appear.".to_string(),
            ));
        }

        let title_owned = title.to_string();
        self.with_client(|client| {
            let t = title_owned.clone();
            async move {
                client.send("Input.insertText", json!({ "text": t }), None).await?;
                Ok(())
            }
        })
        .await?;
        tokio::time::sleep(Duration::from_millis(500)).await;

        let clicked = self
            .evaluate(
                r#"(() => {
                  const button = [...document.querySelectorAll('button')]
                    .find((b) => b.getAttribute('aria-label') === 'Create notebook' && b.closest('form'));
                  if (!button) return false;
                  button.click();
                  return true;
                })()"#,
            )
            .await?
            .as_bool()
            .unwrap_or(false);
        if !clicked {
            return Err(DriverError::Other(
                "Could not find the \"Create notebook\" button.".to_string(),
            ));
        }

        let created = tokio::time::Instant::now() + Duration::from_millis(30_000);
        let mut snap: Option<PageSnapshot> = None;
        while tokio::time::Instant::now() < created {
            tokio::time::sleep(Duration::from_millis(700)).await;
            if let Ok(s) = self.snapshot().await
                && s.notebook_id.is_some()
            {
                snap = Some(s);
                break;
            }
        }
        let Some(snap) = snap else {
            return Err(DriverError::Timeout(
                "Notebook was not created in time.".to_string(),
            ));
        };
        Ok(NewNotebookResult {
            id: snap.notebook_id.unwrap_or_default(),
            name: title.to_string(),
            url: snap.url,
        })
    }

    async fn rename_notebook(&self, name: &str) -> Result<RenameNotebookResult> {
        let title = name.trim();
        if title.is_empty() {
            return Err(DriverError::InvalidInput(
                "new notebook name is required".to_string(),
            ));
        }
        let before = self.snapshot().await?;
        let Some(notebook_id) = before.notebook_id else {
            return Err(DriverError::InvalidInput(
                "Open a notebook first (run open-notebook).".to_string(),
            ));
        };
        if !self.open_notebook_menu().await? {
            return Err(DriverError::Other(
                "Notebook settings menu was not found.".to_string(),
            ));
        }
        if !self.click_menu_item("Rename").await? {
            return Err(DriverError::Other(
                "Could not open the rename dialog.".to_string(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(900)).await;

        let focused = self
            .evaluate(
                r#"(() => {
                  const input = document.querySelector('mat-dialog-container input[aria-label="Rename notebook"]');
                  if (!input) return false;
                  input.focus();
                  return true;
                })()"#,
            )
            .await?
            .as_bool()
            .unwrap_or(false);
        if !focused {
            return Err(DriverError::Other("Rename dialog did not appear.".to_string()));
        }

        self.send_key(json!({ "type": "rawKeyDown", "key": "a", "code": "KeyA", "windowsVirtualKeyCode": 65, "modifiers": 2 })).await?;
        self.send_key(json!({ "type": "keyUp", "key": "a", "code": "KeyA", "windowsVirtualKeyCode": 65, "modifiers": 2 })).await?;
        self.send_key(json!({ "type": "rawKeyDown", "key": "Backspace", "code": "Backspace", "windowsVirtualKeyCode": 8, "nativeVirtualKeyCode": 8 })).await?;
        self.send_key(json!({ "type": "keyUp", "key": "Backspace", "code": "Backspace", "windowsVirtualKeyCode": 8, "nativeVirtualKeyCode": 8 })).await?;
        let title_owned = title.to_string();
        self.with_client(|client| {
            let t = title_owned.clone();
            async move {
                client.send("Input.insertText", json!({ "text": t }), None).await?;
                Ok(())
            }
        })
        .await?;
        tokio::time::sleep(Duration::from_millis(300)).await;

        let saved = self
            .evaluate(
                r#"(() => {
                  const button = [...document.querySelectorAll('mat-dialog-container button')]
                    .find((b) => (b.innerText || '').trim() === 'Save');
                  if (!button) return false;
                  button.click();
                  return true;
                })()"#,
            )
            .await?
            .as_bool()
            .unwrap_or(false);
        if !saved {
            return Err(DriverError::Other(
                "Could not save the renamed notebook.".to_string(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(1800)).await;
        let updated = self
            .evaluate(
                r#"(() => (document.querySelector('project-editor-window-v2')?.innerText || '').trim().slice(0, 200))()"#,
            )
            .await?
            .as_str()
            .unwrap_or("")
            .to_string();
        if !updated.contains(title) {
            let preview: String = updated.chars().take(80).collect();
            return Err(DriverError::Other(format!(
                "Rename did not apply (editor shows: {preview})."
            )));
        }
        Ok(RenameNotebookResult {
            id: notebook_id,
            name: title.to_string(),
            url: before.url,
        })
    }

    async fn delete_notebook(&self) -> Result<DeleteNotebookResult> {
        let before = self.snapshot().await?;
        let Some(notebook_id) = before.notebook_id else {
            return Err(DriverError::InvalidInput(
                "Open a notebook first (run open-notebook).".to_string(),
            ));
        };
        if !self.open_notebook_menu().await? {
            return Err(DriverError::Other(
                "Notebook settings menu was not found.".to_string(),
            ));
        }
        if !self.click_menu_item("Delete").await? {
            return Err(DriverError::Other(
                "Could not open the delete dialog.".to_string(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(900)).await;

        let confirmed = self
            .evaluate(
                r#"(() => {
                  const buttons = [...document.querySelectorAll('mat-dialog-container button, [role="dialog"] button')];
                  const button = buttons.find((b) => /^delete( everywhere)?$/i.test((b.innerText || '').trim()));
                  if (!button) return false;
                  button.click();
                  return true;
                })()"#,
            )
            .await?
            .as_bool()
            .unwrap_or(false);
        if !confirmed {
            return Err(DriverError::Other(
                "Delete confirmation dialog did not appear.".to_string(),
            ));
        }

        let deadline = tokio::time::Instant::now() + Duration::from_millis(35_000);
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(700)).await;
            let url = self
                .evaluate("location.href")
                .await?
                .as_str()
                .unwrap_or("")
                .to_string();
            if !url.to_ascii_lowercase().contains("/notebook/") {
                return Ok(DeleteNotebookResult {
                    deleted: true,
                    id: notebook_id,
                    url,
                });
            }
        }

        self.with_client(|client| async move { client.navigate(GEMINI_URL).await })
            .await?;
        let ready_deadline = tokio::time::Instant::now() + Duration::from_millis(25_000);
        let mut snap = self.snapshot().await?;
        while tokio::time::Instant::now() < ready_deadline && snap.editor_text.is_none() {
            tokio::time::sleep(Duration::from_millis(400)).await;
            snap = self.snapshot().await?;
        }
        let list = self.notebooks(50).await?;
        let mut seen_ids = HashSet::new();
        for item in list.notebooks {
            seen_ids.insert(item.id);
        }
        if !seen_ids.contains(&notebook_id) {
            return Ok(DeleteNotebookResult {
                deleted: true,
                id: notebook_id,
                url: snap.url,
            });
        }
        Err(DriverError::Other("Notebook still open after delete.".to_string()))
    }

    async fn add_to_notebook(&self, notebook: &str) -> Result<AddToNotebookResult> {
        let wanted = notebook.trim();
        if wanted.is_empty() {
            return Err(DriverError::InvalidInput(
                "notebook name or id is required".to_string(),
            ));
        }
        let before = self.snapshot().await?;
        let Some(conversation_id) = before.conversation_id.clone() else {
            return Err(DriverError::InvalidInput(
                "Open a conversation first (run open or pass --conversation).".to_string(),
            ));
        };

        let mut target_title = wanted.to_string();
        let mut resolved_id: Option<String> = None;
        let is_uuid =
            wanted.len() == 36 && wanted.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
        let find_match = |nb_list: NotebooksResult| -> Option<(String, String)> {
            let needle = wanted.to_ascii_lowercase();
            nb_list
                .notebooks
                .iter()
                .find(|n| n.id.eq_ignore_ascii_case(&needle))
                .or_else(|| nb_list.notebooks.iter().find(|n| n.title.eq_ignore_ascii_case(&needle)))
                .or_else(|| {
                    nb_list
                        .notebooks
                        .iter()
                        .find(|n| n.title.to_ascii_lowercase().contains(&needle))
                })
                .map(|m| (m.title.clone(), m.id.clone()))
        };
        if let Ok(nb_list) = self.notebooks(50).await
            && let Some((t, id)) = find_match(nb_list)
        {
            target_title = t;
            resolved_id = Some(id);
        } else if is_uuid {
            let _ = self
                .evaluate(
                    r#"(() => {
                      const openSb = document.querySelector('button[aria-label="Open sidebar"]');
                      if (openSb && !document.querySelector('button[aria-label="Close sidebar"]')) openSb.click();
                      const toggleNb = document.querySelector('button[aria-label="Toggle Notebooks"]');
                      if (toggleNb && toggleNb.getAttribute('aria-expanded') === 'false') toggleNb.click();
                    })()"#,
                )
                .await;
            tokio::time::sleep(Duration::from_millis(600)).await;
            if let Ok(nb_list) = self.notebooks(50).await
                && let Some((t, id)) = find_match(nb_list)
            {
                target_title = t;
                resolved_id = Some(id);
            }
        }

        let opened = self
            .evaluate(
                r#"(() => {
                  const button = [...document.querySelectorAll('button')]
                    .find((b) => /^open menu for conversation actions/i.test(b.getAttribute('aria-label') || ''));
                  if (!button) return false;
                  button.click();
                  return true;
                })()"#,
            )
            .await?
            .as_bool()
            .unwrap_or(false);
        if !opened {
            return Err(DriverError::Other(
                "Conversation actions menu button was not found.".to_string(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(600)).await;
        if !self.click_menu_item("Add to notebook").await? {
            return Err(DriverError::Other(
                "Could not find \"Add to notebook\" in conversation menu.".to_string(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(800)).await;

        let pick_res = self
            .evaluate(&format!(
                r#"((target) => {{
                  const dlg = [...document.querySelectorAll('mat-mdc-dialog-container, mat-dialog-container, [role="dialog"]')]
                    .find((d) => /move chat/i.test(d.innerText || ''));
                  if (!dlg) return {{ ok: false, error: 'no-dialog', available: [] }};
                  const items = [...dlg.querySelectorAll('mat-list-option, [role="option"], mat-list-item, .mdc-list-item')];
                  const needle = target.toLowerCase();
                  const names = [];
                  let exact = null;
                  let partial = null;
                  for (const el of items) {{
                    const text = (el.innerText || '').trim();
                    if (!text) continue;
                    names.push(text);
                    const low = text.toLowerCase();
                    if (!exact && low === needle) exact = {{ el, text }};
                    else if (!partial && (low.includes(needle) || needle.includes(low))) partial = {{ el, text }};
                  }}
                  const chosen = exact || partial;
                  if (!chosen) {{
                    const closeBtn = dlg.querySelector('button[aria-label*="Close" i]');
                    if (closeBtn) closeBtn.click();
                    return {{ ok: false, error: 'not-found', available: names }};
                  }}
                  chosen.el.click();
                  return {{ ok: true, matched: chosen.text }};
                }})({})"#,
                serde_json::to_string(&target_title)?
            ))
            .await?;

        if !pick_res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
            let err_kind = pick_res.get("error").and_then(|v| v.as_str()).unwrap_or("");
            if err_kind == "no-dialog" {
                return Err(DriverError::Other(
                    "\"Move chat\" dialog did not appear.".to_string(),
                ));
            }
            let avail: Vec<String> = pick_res
                .get("available")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            return Err(DriverError::InvalidInput(format!(
                "No notebook matched \"{wanted}\" in Move chat dialog. Available: {}",
                avail.join(", ")
            )));
        }

        let matched = pick_res
            .get("matched")
            .and_then(|v| v.as_str())
            .unwrap_or(&target_title)
            .to_string();

        let close_deadline = tokio::time::Instant::now() + Duration::from_millis(5000);
        let mut closed = false;
        while tokio::time::Instant::now() < close_deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let still_open = self
                .evaluate(
                    r#"Boolean([...document.querySelectorAll('mat-mdc-dialog-container, mat-dialog-container, [role="dialog"]')].find((d) => /move chat/i.test(d.innerText || '')))"#,
                )
                .await?
                .as_bool()
                .unwrap_or(false);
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
        tokio::time::sleep(Duration::from_millis(400)).await;

        Ok(AddToNotebookResult {
            moved: true,
            notebook: matched,
            notebook_id: resolved_id,
            conversation_id,
            url: before.url,
        })
    }

    async fn stop(&self) -> Result<StopResult> {
        let clicked = self
            .evaluate(
                r#"(() => {
                  const button = [...document.querySelectorAll('button')]
                    .find((b) => /stop (response|generating)/i.test(b.getAttribute('aria-label') || ''));
                  if (!button) return false;
                  const host = button.closest('gem-icon-button') || button;
                  host.click();
                  return true;
                })()"#,
            )
            .await?
            .as_bool()
            .unwrap_or(false);
        if !clicked {
            return Ok(StopResult {
                stopped: false,
                streaming: None,
            });
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(8000);
        let mut snap = self.snapshot().await?;
        while tokio::time::Instant::now() < deadline && snap.streaming {
            tokio::time::sleep(Duration::from_millis(300)).await;
            snap = self.snapshot().await?;
        }
        Ok(StopResult {
            stopped: !snap.streaming,
            streaming: Some(snap.streaming),
        })
    }

    async fn screenshot_bytes(&self) -> Result<Vec<u8>> {
        self.with_client(|client| async move { client.screenshot().await })
            .await
    }

    fn dispose(&self) {
        if let Ok(mut guard) = self.client.try_lock()
            && let Some(c) = guard.take()
        {
            c.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn target_classification_and_auth_states() {
        let targets = vec![
            CdpTarget {
                target_type: "service_worker".into(),
                url: "https://gemini.google.com/sw.js".into(),
                web_socket_debugger_url: None,
            },
            CdpTarget {
                target_type: "page".into(),
                url: "https://accounts.google.com/v3/signin".into(),
                web_socket_debugger_url: Some("ws://127.0.0.1:9333/devtools/page/1".into()),
            },
        ];
        let classified = classify_targets(targets);
        assert_eq!(classified.pages.len(), 1);
        assert!(classified.gemini.is_none());
        assert!(classified.accounts.is_some());
        assert_eq!(auth_from_targets(&classified), AuthState::SignInRequired);
    }

    #[test]
    fn parses_chunked_http_response_body() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nf\r\n{\"Browser\":\"x\"}\r\n0\r\n\r\n";
        let val = parse_http_json_body(raw, "http://127.0.0.1:9333/json/version").unwrap();
        assert_eq!(val["Browser"], "x");
    }

    #[tokio::test]
    async fn cdp_client_roundtrip_over_mock_websocket() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = req["id"].as_u64().unwrap();
                let resp = json!({
                    "id": id,
                    "result": { "result": { "value": "pong" } }
                });
                ws.send(Message::Text(resp.to_string().into())).await.unwrap();
            }
        });

        let client = CdpClient::connect_url(&format!("ws://{addr}")).await.unwrap();
        let val = client.evaluate("'ping'", true, Some(5000)).await.unwrap();
        assert_eq!(val, "pong");
        client.close();
    }
}
