use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};

use crate::driver::AskOptions;
use crate::error::{DriverError, Result};
use crate::lifecycle::{AnyDriver, collect_status, ensure_driver, restore, setup};
use crate::mcp::McpServer;
use crate::process::{DEFAULT_PORT, default_port};

pub const HELP: &str = r#"gemini-app-driver — drive the Gemini desktop app from an agent

Usage:
  gemini-app-driver setup [--port 9333]        patch the app and restart it with DevTools enabled
  gemini-app-driver restore                    restore the original app.asar and restart normally
  gemini-app-driver status                     show install, patch, app, auth and page state
  gemini-app-driver login [--timeout <ms>]     surface the app window and wait for sign-in to finish
  gemini-app-driver ask [options] <prompt>     send a prompt and print the answer
      --new-chat                               start a new conversation first
      --mode chat|task                         select Chat or Task mode (new chats only)
      --thinking low|medium|high               set the thinking level
      --tool "Create image"                    enable a composer tool before sending (comma-separated)
      --attach <path[,path]>                   attach local files before sending
      --timeout <ms>                           max wait for the answer (default 180000)
      --json                                   print the full JSON result
  gemini-app-driver mode [chat|task]           read or switch the new-chat mode
  gemini-app-driver model [name]               list models or switch the current model
  gemini-app-driver thinking [low|medium|high] read or switch the thinking level
  gemini-app-driver tools                      list the composer tools menu
  gemini-app-driver tool <name> [on|off]       enable/disable a composer tool
  gemini-app-driver attach <path...>           attach local files to the composer
  gemini-app-driver read [--json]              print the current conversation transcript
  gemini-app-driver new-chat [--mode chat|task] start a new conversation
  gemini-app-driver conversations [--limit n]  list sidebar conversations
  gemini-app-driver notebooks [--limit n]      list Gemini notebooks
  gemini-app-driver open-notebook <id|title>   open a notebook
  gemini-app-driver notebook-chats             list past chats in the open notebook
  gemini-app-driver open-notebook-chat <title> open a past chat in the open notebook
  gemini-app-driver new-notebook <name>        create a notebook
  gemini-app-driver rename-notebook <name>     rename the open notebook
  gemini-app-driver delete-notebook            delete the open notebook (asks nothing)
  gemini-app-driver add-to-notebook <notebook> move current chat (or --conversation) into a notebook
  gemini-app-driver open <id|title>            open a conversation
  gemini-app-driver stop                       stop an in-flight response
  gemini-app-driver screenshot [path]          save a PNG of the Gemini page
  gemini-app-driver mcp                        run the MCP server on stdio

Environment:
  GEMINI_DRIVER_PORT   DevTools port (default 9333)
"#;

#[derive(Debug, Clone, Args, Default)]
pub struct GlobalFlags {
    #[arg(long, global = true)]
    pub port: Option<u16>,
    #[arg(long = "new-chat", global = true)]
    pub new_chat: bool,
    #[arg(long, global = true)]
    pub mode: Option<String>,
    #[arg(long, global = true)]
    pub thinking: Option<String>,
    #[arg(long, global = true)]
    pub tool: Option<String>,
    #[arg(long, global = true)]
    pub attach: Option<String>,
    #[arg(long, global = true)]
    pub timeout: Option<u64>,
    #[arg(long, global = true)]
    pub json: bool,
    #[arg(long, global = true)]
    pub limit: Option<usize>,
    #[arg(long, global = true)]
    pub conversation: Option<String>,
    #[arg(short = 'h', long = "help", global = true)]
    pub help: bool,
}

#[derive(Debug, Parser)]
#[command(
    name = "gemini-app-driver",
    disable_help_flag = true,
    disable_help_subcommand = true
)]
pub struct Cli {
    #[command(flatten)]
    pub flags: GlobalFlags,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    Help,
    Setup,
    Restore,
    Status,
    Login,
    Mode {
        mode: Option<String>,
    },
    Model {
        name: Vec<String>,
    },
    Thinking {
        level: Option<String>,
    },
    Tools,
    Tool {
        name: Option<String>,
        state: Option<String>,
    },
    Attach {
        paths: Vec<String>,
    },
    Ask {
        prompt: Vec<String>,
    },
    Read,
    #[command(name = "new-chat")]
    NewChat,
    Conversations,
    Notebooks,
    #[command(name = "open-notebook")]
    OpenNotebook {
        query: Vec<String>,
    },
    #[command(name = "notebook-chats")]
    NotebookChats,
    #[command(name = "open-notebook-chat")]
    OpenNotebookChat {
        title: Vec<String>,
    },
    #[command(name = "new-notebook")]
    NewNotebook {
        name: Vec<String>,
    },
    #[command(name = "rename-notebook")]
    RenameNotebook {
        name: Vec<String>,
    },
    #[command(name = "delete-notebook")]
    DeleteNotebook,
    #[command(name = "add-to-notebook")]
    AddToNotebook {
        notebook: Vec<String>,
    },
    Open {
        query: Vec<String>,
    },
    Stop,
    Screenshot {
        path: Option<String>,
    },
    Mcp,
}

fn stamp() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    // ISO-like UTC timestamp safe for Windows filenames.
    let secs = (millis / 1000) as i64;
    let ms = millis % 1000;
    let (y, m, d, hh, mm, ss) = civil_from_unix(secs);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}-{mm:02}-{ss:02}-{ms:03}Z")
}

fn civil_from_unix(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400) as u32;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;

    // Howard Hinnant's civil-from-days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m, d, hh, mm, ss)
}

fn parse_csv_flag(raw: Option<&str>) -> Vec<String> {
    raw.map(|s| {
        s.split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    })
    .unwrap_or_default()
}

pub fn parse_cli_from<I, T>(iter: I) -> Result<Cli>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    Cli::try_parse_from(iter).map_err(|e| DriverError::InvalidInput(e.to_string()))
}

pub async fn run_cli() -> Result<i32> {
    let cli = parse_cli_from(std::env::args_os())?;
    run_parsed_cli(cli).await
}

pub async fn run_parsed_cli(cli: Cli) -> Result<i32> {
    // Gemini activates its own window when the page navigates; remember what the user
    // had in front so we can hand it back when this command finishes.
    let mut focus = crate::focus::FocusGuard::capture(!matches!(
        cli.command,
        Some(Command::Help) | Some(Command::Mcp) | None
    ));
    let result = run_command(cli).await;
    focus.restore();
    result
}

async fn run_command(cli: Cli) -> Result<i32> {
    let port = cli.flags.port.unwrap_or_else(default_port);
    let log: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(|line: &str| {
        eprintln!("[gemini-driver] {line}");
    });

    if cli.flags.help {
        print!("{HELP}");
        return Ok(0);
    }

    let cmd = match cli.command {
        Some(c) => c,
        None => {
            print!("{HELP}");
            return Ok(0);
        }
    };

    if matches!(cmd, Command::Help) {
        print!("{HELP}");
        return Ok(0);
    }

    if matches!(cmd, Command::Mcp) {
        McpServer::new(port).run().await?;
        return Ok(0);
    }

    match cmd {
        Command::Setup => {
            let log_ref = Arc::clone(&log);
            let res = setup(port, move |line| log_ref(line)).await?;
            let mut obj = serde_json::Map::new();
            obj.insert("ok".into(), Value::Bool(true));
            obj.insert("transport".into(), json!(res.transport));
            if res.transport == crate::process::Transport::Cdp {
                obj.insert("port".into(), json!(port));
            }
            obj.insert("version".into(), json!(res.install.version));
            obj.insert("patched".into(), json!(res.guard.state));
            obj.insert("integrityProtected".into(), json!(res.guard.integrity_protected));
            obj.insert("auth".into(), json!(res.auth));
            obj.insert("asar".into(), json!(res.install.asar_path));
            println!("{}", serde_json::to_string_pretty(&Value::Object(obj))?);
            Ok(0)
        }
        Command::Restore => {
            let log_ref = Arc::clone(&log);
            let res = restore(port, true, move |line| log_ref(line)).await?;
            let out = json!({
                "ok": true,
                "restored": res.changed,
                "state": res.state,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(0)
        }
        Command::Status => {
            let report = collect_status(port, false, false, Arc::clone(&log)).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(0)
        }
        _ => {
            let log_ref = Arc::clone(&log);
            let session = ensure_driver(port, true, move |line| log_ref(line)).await?;
            let driver = AnyDriver::create(session.transport, port, Arc::clone(&log));
            let exit_res = run_connected_command(&driver, cmd, &cli.flags, &log).await;
            driver.dispose();
            exit_res
        }
    }
}

async fn run_connected_command(
    driver: &AnyDriver,
    cmd: Command,
    flags: &GlobalFlags,
    log: &Arc<dyn Fn(&str) + Send + Sync>,
) -> Result<i32> {
    match cmd {
        Command::Login => {
            let res = driver.login(flags.timeout.unwrap_or(300_000)).await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(if res.signed_in { 0 } else { 2 })
        }
        Command::Mode { mode } => {
            if let Some(m) = mode {
                let res = driver.set_mode(&m).await?;
                let mut val = serde_json::to_value(res)?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("ok".into(), Value::Bool(true));
                }
                println!("{}", serde_json::to_string_pretty(&val)?);
            } else {
                let snap = driver.snapshot().await?;
                let selectable = !snap.mode_options.is_empty();
                let out = json!({
                    "mode": snap.mode,
                    "options": snap.mode_options,
                    "placeholder": snap.editor_placeholder,
                    "conversationId": snap.conversation_id,
                    "selectable": selectable,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            }
            Ok(0)
        }
        Command::Model { name } => {
            let joined = name.join(" ").trim().to_string();
            if joined.is_empty() {
                let res = driver.models().await?;
                if flags.json {
                    println!("{}", serde_json::to_string_pretty(&res)?);
                } else {
                    println!("current: {}", res.current.as_deref().unwrap_or(""));
                    for m in &res.models {
                        let mark = if m.selected { '*' } else { ' ' };
                        if m.description.is_empty() {
                            println!("{mark} {}", m.name);
                        } else {
                            println!("{mark} {}  ({})", m.name, m.description);
                        }
                    }
                    if let Some(level) = res.thinking.level.as_deref() {
                        println!("thinking: {level} ({})", res.thinking.options.join(", "));
                    }
                }
            } else {
                let res = driver.set_model(&joined).await?;
                let mut val = serde_json::to_value(res)?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("ok".into(), Value::Bool(true));
                }
                println!("{}", serde_json::to_string_pretty(&val)?);
            }
            Ok(0)
        }
        Command::Thinking { level } => {
            if let Some(lvl) = level {
                let res = driver.set_thinking(&lvl).await?;
                let mut val = serde_json::to_value(res)?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("ok".into(), Value::Bool(true));
                }
                println!("{}", serde_json::to_string_pretty(&val)?);
            } else {
                let res = driver.thinking().await?;
                println!("{}", serde_json::to_string_pretty(&res)?);
            }
            Ok(0)
        }
        Command::Tools => {
            let res = driver.tools().await?;
            if flags.json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                for item in &res.tools {
                    let state = match item.checked.as_deref() {
                        Some("true") => " [on]",
                        Some(_) => " [off]",
                        None => "",
                    };
                    println!("{}{state}", item.name);
                }
                for item in &res.more_tools {
                    let state = match item.checked.as_deref() {
                        Some("true") => " [on]",
                        Some(_) => " [off]",
                        None => "",
                    };
                    println!("  {}{state}", item.name);
                }
            }
            Ok(0)
        }
        Command::Tool { name, state } => {
            let Some(name) = name else {
                return Err(DriverError::InvalidInput(
                    "Missing tool name. Usage: gemini-app-driver tool \"Create image\" [on|off]"
                        .to_string(),
                ));
            };
            let desired = state.as_deref().unwrap_or("on").to_ascii_lowercase();
            let enabled = !matches!(
                desired.as_str(),
                "off" | "false" | "0" | "disable" | "disabled"
            );
            let res = driver.set_tool(&name, enabled).await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(0)
        }
        Command::Attach { paths } => {
            if paths.is_empty() {
                return Err(DriverError::InvalidInput(
                    "Missing file paths. Usage: gemini-app-driver attach <path...>".to_string(),
                ));
            }
            let pbufs: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
            let res = driver.attach(&pbufs).await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(0)
        }
        Command::Ask { prompt } => {
            let text = prompt.join(" ").trim().to_string();
            if text.is_empty() {
                return Err(DriverError::InvalidInput(
                    "Missing prompt. Usage: gemini-app-driver ask \"...\"".to_string(),
                ));
            }
            let tools = parse_csv_flag(flags.tool.as_deref());
            let attachments: Vec<PathBuf> = parse_csv_flag(flags.attach.as_deref())
                .into_iter()
                .map(PathBuf::from)
                .collect();
            let res = driver
                .ask(
                    &text,
                    AskOptions {
                        timeout_ms: flags.timeout.unwrap_or(180_000),
                        new_chat: flags.new_chat,
                        mode: flags.mode.clone(),
                        thinking: flags.thinking.clone(),
                        tools,
                        attachments,
                    },
                )
                .await?;
            if flags.json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!("{}", res.text);
                for img in res.image_details.as_deref().unwrap_or(&[]) {
                    let alt = if img.alt.is_empty() { "image" } else { &img.alt };
                    if let Some(p) = &img.path {
                        println!("[image] {alt} -> {}", p.display());
                    } else {
                        println!("[image] {alt}");
                    }
                }
                if let Some(cits) = res.citations.as_deref()
                    && !cits.is_empty()
                {
                    println!("[sources] {}", cits.join(", "));
                }
                if res.timed_out {
                    log("response still streaming at timeout; text above is partial");
                }
            }
            Ok(0)
        }
        Command::Read => {
            let transcript = driver.transcript().await?;
            if flags.json {
                println!("{}", serde_json::to_string_pretty(&transcript)?);
            } else {
                for message in &transcript.messages {
                    let role = match message.role {
                        crate::driver::MessageRole::User => "user",
                        crate::driver::MessageRole::Model => "model",
                    };
                    println!("\n[{role}]\n{}", message.text);
                    for img in message.image_details.as_deref().unwrap_or(&[]) {
                        let alt = if img.alt.is_empty() { "image" } else { &img.alt };
                        if let Some(p) = &img.path {
                            println!("[image] {alt} -> {}", p.display());
                        } else {
                            println!("[image] {alt}");
                        }
                    }
                    if let Some(cits) = message.citations.as_deref()
                        && !cits.is_empty()
                    {
                        println!("[sources] {}", cits.join(", "));
                    }
                }
            }
            Ok(0)
        }
        Command::NewChat => {
            let res = driver.new_chat(flags.mode.as_deref()).await?;
            let mut val = serde_json::to_value(res)?;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("ok".into(), Value::Bool(true));
            }
            println!("{}", serde_json::to_string_pretty(&val)?);
            Ok(0)
        }
        Command::Conversations => {
            let res = driver.conversations(flags.limit.unwrap_or(50)).await?;
            if flags.json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                for c in &res.conversations {
                    println!("{}  {}", c.id, c.title);
                }
            }
            Ok(0)
        }
        Command::Notebooks => {
            let res = driver.notebooks(flags.limit.unwrap_or(50)).await?;
            if flags.json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                for nb in &res.notebooks {
                    let marker = if res.current_notebook.as_deref() == Some(nb.id.as_str()) {
                        '*'
                    } else {
                        ' '
                    };
                    println!("{marker} {}  {}", nb.id, nb.title);
                }
            }
            Ok(0)
        }
        Command::OpenNotebook { query } => {
            let q = query.join(" ").trim().to_string();
            if q.is_empty() {
                return Err(DriverError::InvalidInput(
                    "Missing notebook id or title.".to_string(),
                ));
            }
            let res = driver.open_notebook(&q).await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(0)
        }
        Command::NotebookChats => {
            let res = driver.notebook_chats().await?;
            if flags.json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                for chat in &res.chats {
                    if chat.when.is_empty() {
                        println!("{}", chat.title);
                    } else {
                        println!("{}  {}", chat.when, chat.title);
                    }
                }
            }
            Ok(0)
        }
        Command::OpenNotebookChat { title } => {
            let t = title.join(" ").trim().to_string();
            if t.is_empty() {
                return Err(DriverError::InvalidInput(
                    "Missing notebook chat title.".to_string(),
                ));
            }
            let res = driver.open_notebook_chat(&t).await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(0)
        }
        Command::NewNotebook { name } => {
            let n = name.join(" ").trim().to_string();
            if n.is_empty() {
                return Err(DriverError::InvalidInput(
                    "Missing notebook name.".to_string(),
                ));
            }
            let res = driver.new_notebook(&n).await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(0)
        }
        Command::RenameNotebook { name } => {
            let n = name.join(" ").trim().to_string();
            if n.is_empty() {
                return Err(DriverError::InvalidInput(
                    "Missing new notebook name.".to_string(),
                ));
            }
            let res = driver.rename_notebook(&n).await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(0)
        }
        Command::DeleteNotebook => {
            let res = driver.delete_notebook().await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(0)
        }
        Command::AddToNotebook { notebook } => {
            let nb = notebook.join(" ").trim().to_string();
            if nb.is_empty() {
                return Err(DriverError::InvalidInput(
                    "Missing notebook id or title.".to_string(),
                ));
            }
            let res = driver
                .add_to_notebook(&nb, flags.conversation.as_deref())
                .await?;
            let mut val = serde_json::to_value(res)?;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("ok".into(), Value::Bool(true));
            }
            println!("{}", serde_json::to_string_pretty(&val)?);
            Ok(0)
        }
        Command::Open { query } => {
            let q = query.join(" ").trim().to_string();
            if q.is_empty() {
                return Err(DriverError::InvalidInput(
                    "Missing conversation id or title.".to_string(),
                ));
            }
            let res = driver.open_conversation(&q).await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(0)
        }
        Command::Stop => {
            let res = driver.stop().await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(0)
        }
        Command::Screenshot { path } => {
            let target = match path {
                Some(p) => PathBuf::from(p),
                None => std::env::current_dir()?
                    .join("screenshots")
                    .join(format!("gemini-{}.png", stamp())),
            };
            let saved = driver.screenshot_to(&target).await?;
            println!("{}", saved.path.display());
            Ok(0)
        }
        Command::Help | Command::Setup | Command::Restore | Command::Status | Command::Mcp => {
            unreachable!()
        }
    }
}

pub fn default_port_value() -> u16 {
    DEFAULT_PORT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ask_with_flags_and_trailing_prompt() {
        let cli = parse_cli_from([
            "gemini-app-driver",
            "ask",
            "--new-chat",
            "--mode",
            "task",
            "--thinking",
            "high",
            "--tool",
            "Create image,Canvas",
            "--attach",
            "a.png,b.pdf",
            "--timeout",
            "60000",
            "--json",
            "hello",
            "world",
        ])
        .unwrap();
        assert!(cli.flags.new_chat);
        assert_eq!(cli.flags.mode.as_deref(), Some("task"));
        assert_eq!(cli.flags.thinking.as_deref(), Some("high"));
        assert!(cli.flags.json);
        assert_eq!(cli.flags.timeout, Some(60000));
        assert_eq!(
            parse_csv_flag(cli.flags.tool.as_deref()),
            vec!["Create image", "Canvas"]
        );
        match cli.command.unwrap() {
            Command::Ask { prompt } => assert_eq!(prompt.join(" "), "hello world"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parses_global_port_before_subcommand() {
        let cli = parse_cli_from(["gemini-app-driver", "--port", "9444", "setup"]).unwrap();
        assert_eq!(cli.flags.port, Some(9444));
        assert!(matches!(cli.command, Some(Command::Setup)));
    }

    #[test]
    fn parses_trailing_global_flags_after_positional_args() {
        let cli = parse_cli_from(["gemini-app-driver", "open", "391d5728180ba879", "--json"]).unwrap();
        assert!(cli.flags.json);
        match cli.command.unwrap() {
            Command::Open { query } => assert_eq!(query, vec!["391d5728180ba879"]),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli2 = parse_cli_from([
            "gemini-app-driver",
            "ask",
            "hello",
            "world",
            "--timeout",
            "240000",
            "--json",
        ])
        .unwrap();
        assert!(cli2.flags.json);
        assert_eq!(cli2.flags.timeout, Some(240_000));
        match cli2.command.unwrap() {
            Command::Ask { prompt } => assert_eq!(prompt, vec!["hello", "world"]),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli3 = parse_cli_from([
            "gemini-app-driver",
            "add-to-notebook",
            "gemini-app-driver",
            "--conversation",
            "d9522a20352e2d17",
        ])
        .unwrap();
        assert_eq!(cli3.flags.conversation.as_deref(), Some("d9522a20352e2d17"));
        match cli3.command.unwrap() {
            Command::AddToNotebook { notebook } => assert_eq!(notebook, vec!["gemini-app-driver"]),
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
