//! Broker IPC: one per-user named pipe, one JSON request per connection, streamed JSON events back.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};

use crate::paths;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Launch { package: String },
    Install { path: String, #[serde(default)] launch: bool },
    Uninstall { package: String },
    List,
    Status,
    Sync,
    Hibernate,
    Quit,
    Shell { command: String },
    Ping,
    /// Open (or focus) the Android apps manager window.
    Manage,
    /// The Android phone: "open" (default) shows its window; "on" / "off" power it; "restore"
    /// turns it on at Windows sign-in without opening the window.
    Phone { #[serde(default)] action: String },
    /// Phone settings: with no values, reports the current settings and the choices this PC
    /// allows; otherwise applies them (the phone restarts; a new storage size resets it).
    Config {
        #[serde(default)]
        memory_mb: Option<u32>,
        #[serde(default)]
        cores: Option<u32>,
        #[serde(default)]
        data_gb: Option<u32>,
        /// Android may use the PC's webcam and microphone.
        #[serde(default)]
        camera_mic: Option<bool>,
        /// Share the clipboard with Windows (applies at once, no restart).
        #[serde(default)]
        clipboard: Option<bool>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Progress { message: String, #[serde(default)] fraction: Option<f32> },
    Done { ok: bool, #[serde(default)] error: Option<String>, #[serde(default)] result: serde_json::Value },
}

/// Event sink handed to request handlers. Cloneable and synchronous: a writer task drains it
/// into the pipe, so progress can be reported from blocking callbacks too.
#[derive(Clone)]
pub struct Reply {
    tx: tokio::sync::mpsc::UnboundedSender<Event>,
}

impl Reply {
    /// A reply that goes nowhere (internal requests).
    pub fn sink() -> Self {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        Reply { tx }
    }

    /// A reply whose events are delivered to the returned receiver (in-process callers).
    pub fn channel() -> (Self, tokio::sync::mpsc::UnboundedReceiver<Event>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (Reply { tx }, rx)
    }

    pub fn progress(&self, message: impl Into<String>, fraction: Option<f32>) {
        let _ = self.tx.send(Event::Progress { message: message.into(), fraction });
    }

    pub fn done(self, r: Result<serde_json::Value>) {
        let ev = match r {
            Ok(result) => Event::Done { ok: true, error: None, result },
            Err(e) => Event::Done { ok: false, error: Some(format!("{e:#}")), result: serde_json::Value::Null },
        };
        let _ = self.tx.send(ev);
    }
}

/// Creates the first pipe instance; fails if another broker already owns the name.
pub fn create_server(first: bool) -> std::io::Result<NamedPipeServer> {
    ServerOptions::new()
        .first_pipe_instance(first)
        .reject_remote_clients(true)
        .create(paths::pipe_name())
}

pub async fn read_request(pipe: NamedPipeServer) -> Result<(Request, Reply)> {
    let (rd, mut wr) = tokio::io::split(pipe);
    let mut rd = BufReader::new(rd);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(10), rd.read_line(&mut line)).await.context("request timeout")??;
    let req: Request = serde_json::from_str(line.trim()).context("malformed request")?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            let done = matches!(ev, Event::Done { .. });
            if let Ok(mut l) = serde_json::to_vec(&ev) {
                l.push(b'\n');
                if wr.write_all(&l).await.is_err() {
                    break;
                }
            }
            if done {
                let _ = wr.flush().await;
                break;
            }
        }
    });
    Ok((req, Reply { tx }))
}

async fn open_client() -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    const ERROR_PIPE_BUSY: i32 = 231;
    loop {
        match ClientOptions::new().open(paths::pipe_name()) {
            Ok(c) => return Ok(c),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => tokio::time::sleep(Duration::from_millis(20)).await,
            Err(e) => return Err(e),
        }
    }
}

pub async fn broker_running() -> bool {
    matches!(call(&Request::Ping, |_| {}).await, Ok(_))
}

/// Sends `req` and streams events to `on_event` until Done; returns the result payload.
pub async fn call(req: &Request, mut on_event: impl FnMut(&Event)) -> Result<serde_json::Value> {
    let pipe = open_client().await.context("Droidport broker is not running")?;
    let (rd, mut wr) = tokio::io::split(pipe);
    let mut line = serde_json::to_vec(req)?;
    line.push(b'\n');
    wr.write_all(&line).await?;
    let mut lines = BufReader::new(rd).lines();
    while let Some(l) = lines.next_line().await? {
        let ev: Event = serde_json::from_str(&l)?;
        on_event(&ev);
        if let Event::Done { ok, error, result } = ev {
            if ok {
                return Ok(result);
            }
            bail!("{}", error.unwrap_or_else(|| "request failed".into()));
        }
    }
    bail!("broker closed the connection")
}

/// Starts the windowed Droidport as the broker if needed and waits until it answers.
pub async fn ensure_broker() -> Result<()> {
    if broker_running().await {
        return Ok(());
    }
    let exe = paths::gui_exe();
    if !exe.exists() {
        bail!("{} not found; run Droidport.exe once to install it", exe.display());
    }
    // Fully detached: no console, and none of our (possibly piped) std handles, so a calling
    // shell isn't kept waiting for the long-lived broker. Null stdio alone is not enough:
    // CreateProcess still inherits every inheritable handle, including our std handles.
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    crate::win::std_handles_noninheritable();
    std::process::Command::new(&exe)
        .arg("broker")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .with_context(|| format!("starting {}", exe.display()))?;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if broker_running().await {
            return Ok(());
        }
    }
    bail!("broker did not start; see {}", paths::logs_dir().join("host.log").display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format_is_stable() {
        let r: Request = serde_json::from_str(r#"{"cmd":"install","path":"C:\\a.apk"}"#).unwrap();
        assert!(matches!(r, Request::Install { ref path, launch: false } if path == r"C:\a.apk"));
        let e = serde_json::to_string(&Event::Progress { message: "x".into(), fraction: Some(0.5) }).unwrap();
        assert_eq!(e, r#"{"event":"progress","message":"x","fraction":0.5}"#);
    }
}
