//! Native ADB wire-protocol client.
//!
//! Talks straight to the guest's adbd over TCP (the emulator's adb port), multiplexing many
//! logical streams over one connection. No adb.exe, no adb server, no version-mismatch fights
//! with Android Studio, and no process spawn per command (~1 ms per call instead of ~50 ms).

pub mod auth;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::{Mutex, mpsc};

const A_CNXN: u32 = 0x4e58_4e43;
const A_AUTH: u32 = 0x4854_5541;
const A_OPEN: u32 = 0x4e45_504f;
const A_OKAY: u32 = 0x5941_4b4f;
const A_CLSE: u32 = 0x4553_4c43;
const A_WRTE: u32 = 0x4554_5257;
const A_VERSION: u32 = 0x0100_0001;
const MAX_PAYLOAD: u32 = 1024 * 1024;
const HOST_FEATURES: &str = "shell_v2,cmd,stat_v2,ls_v2,fixed_push_mkdir,abb,abb_exec";

pub(crate) fn encode(cmd: u32, arg0: u32, arg1: u32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(24 + data.len());
    let checksum: u32 = data.iter().fold(0u32, |a, b| a.wrapping_add(*b as u32));
    for v in [cmd, arg0, arg1, data.len() as u32, checksum, cmd ^ 0xffff_ffff] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(data);
    out
}

#[derive(Debug)]
enum Ev {
    Okay(u32),
    Data(Vec<u8>),
    Close,
}

struct Inner {
    writer: Mutex<OwnedWriteHalf>,
    streams: StdMutex<HashMap<u32, mpsc::UnboundedSender<Ev>>>,
    next_id: AtomicU32,
    max_payload: usize,
    alive: AtomicBool,
    banner: String,
}

#[derive(Clone)]
pub struct Adb {
    inner: Arc<Inner>,
}

impl Adb {
    /// Connects to adbd at 127.0.0.1:`port`. The VM is launched with `-skip-adb-auth`, so the
    /// handshake completes without RSA auth.
    pub async fn connect(port: u16) -> Result<Self> {
        let stream = tokio::time::timeout(
            Duration::from_secs(3),
            TcpStream::connect(("127.0.0.1", port)),
        )
        .await
        .context("adb connect timeout")??;
        stream.set_nodelay(true)?;
        let (mut rd, mut wr) = stream.into_split();
        let banner = format!("host::features={HOST_FEATURES}\0");
        wr.write_all(&encode(A_CNXN, A_VERSION, MAX_PAYLOAD, banner.as_bytes())).await?;

        // Play Store images are `user` builds and always require RSA auth. The emulator
        // pre-authorizes the key in ANDROID_USER_HOME, so signing the token is enough there.
        let key = auth::load_private_key();
        let (mut sent_sig, mut sent_pub) = (false, false);
        let (arg1, data) = loop {
            let wait = if sent_pub { 60 } else { 10 };
            let (cmd, arg0, arg1, data) =
                tokio::time::timeout(Duration::from_secs(wait), read_msg(&mut rd))
                    .await
                    .context("adb handshake timeout (accept the USB debugging prompt on the device?)")??;
            match cmd {
                A_CNXN => break (arg1, data),
                A_AUTH if arg0 == auth::TOKEN => {
                    if let (false, Some(k)) = (sent_sig, key.as_ref()) {
                        let sig = auth::sign_token(k, &data)?;
                        wr.write_all(&encode(A_AUTH, auth::SIGNATURE, 0, &sig)).await?;
                        sent_sig = true;
                    } else if let (false, Some(pubkey)) = (sent_pub, auth::load_public_key()) {
                        wr.write_all(&encode(A_AUTH, auth::RSAPUBLICKEY, 0, &pubkey)).await?;
                        sent_pub = true;
                    } else {
                        bail!("adbd rejected our key");
                    }
                }
                other => bail!("unexpected adb handshake message {other:#x}"),
            }
        };
        let max_payload = (arg1.min(MAX_PAYLOAD) as usize).max(4096);
        let inner = Arc::new(Inner {
            writer: Mutex::new(wr),
            streams: StdMutex::new(HashMap::new()),
            next_id: AtomicU32::new(1),
            max_payload,
            alive: AtomicBool::new(true),
            banner: String::from_utf8_lossy(&data).trim_end_matches('\0').to_string(),
        });
        let reader_inner = inner.clone();
        tokio::spawn(async move {
            let _ = reader_loop(rd, reader_inner.clone()).await;
            reader_inner.alive.store(false, Ordering::SeqCst);
            for (_, tx) in reader_inner.streams.lock().unwrap().drain() {
                let _ = tx.send(Ev::Close);
            }
        });
        Ok(Self { inner })
    }

    pub fn is_alive(&self) -> bool {
        self.inner.alive.load(Ordering::SeqCst)
    }

    pub fn banner(&self) -> &str {
        &self.inner.banner
    }

    async fn send(&self, cmd: u32, a0: u32, a1: u32, data: &[u8]) -> Result<()> {
        let mut w = self.inner.writer.lock().await;
        w.write_all(&encode(cmd, a0, a1, data)).await?;
        Ok(())
    }

    /// Opens a service stream such as `shell,v2,raw:ls`, `exec:cmd ...` or `abb_exec:...`.
    pub async fn open(&self, service: &str) -> Result<Stream> {
        if !self.is_alive() {
            bail!("adb connection closed");
        }
        let local = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, mut rx) = mpsc::unbounded_channel();
        self.inner.streams.lock().unwrap().insert(local, tx);
        let mut payload = service.as_bytes().to_vec();
        payload.push(0);
        self.send(A_OPEN, local, 0, &payload).await?;
        match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await {
            Ok(Some(Ev::Okay(remote))) => Ok(Stream {
                adb: self.clone(),
                local,
                remote,
                rx,
                pending: VecDeque::new(),
                closed: false,
            }),
            Ok(_) => {
                self.inner.streams.lock().unwrap().remove(&local);
                Err(anyhow!("adbd refused service '{service}'"))
            }
            Err(_) => {
                self.inner.streams.lock().unwrap().remove(&local);
                Err(anyhow!("timeout opening '{service}'"))
            }
        }
    }

    /// Runs a command with the shell v2 protocol; returns (stdout, stderr, exit code).
    pub async fn shell(&self, cmd: &str) -> Result<ShellOutput> {
        let mut s = self.open(&format!("shell,v2,raw:{cmd}")).await?;
        let mut buf: Vec<u8> = Vec::new();
        let mut out = ShellOutput::default();
        while let Some(chunk) = s.read().await {
            buf.extend_from_slice(&chunk);
            while buf.len() >= 5 {
                let id = buf[0];
                let len = u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
                if buf.len() < 5 + len {
                    break;
                }
                let payload = &buf[5..5 + len];
                match id {
                    1 => out.stdout.extend_from_slice(payload),
                    2 => out.stderr.extend_from_slice(payload),
                    3 => out.exit_code = payload.first().copied().map(i32::from),
                    _ => {}
                }
                buf.drain(..5 + len);
            }
        }
        Ok(out)
    }

    /// Convenience: run and return trimmed stdout, failing on non-zero exit.
    pub async fn sh(&self, cmd: &str) -> Result<String> {
        let o = self.shell(cmd).await?;
        if o.exit_code.unwrap_or(0) != 0 {
            bail!(
                "`{cmd}` exited {:?}: {}{}",
                o.exit_code,
                String::from_utf8_lossy(&o.stderr).trim(),
                String::from_utf8_lossy(&o.stdout).trim()
            );
        }
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
    }

    /// `exec:` service: binary-safe stdout, stdin streamed from `input`.
    pub async fn exec_with_input(&self, cmd: &str, input: &[u8]) -> Result<Vec<u8>> {
        let mut s = self.open(&format!("exec:{cmd}")).await?;
        if !input.is_empty() {
            s.write_all(input).await?;
        }
        Ok(s.read_to_end().await)
    }

    /// Streams `len` bytes produced by `reader` into `exec:<cmd>` (used for package installs).
    pub async fn exec_stream<R: std::io::Read>(
        &self,
        cmd: &str,
        mut reader: R,
        mut progress: impl FnMut(u64),
    ) -> Result<Vec<u8>> {
        let mut s = self.open(&format!("exec:{cmd}")).await?;
        let mut buf = vec![0u8; self.inner.max_payload];
        let mut sent = 0u64;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            s.write_all(&buf[..n]).await?;
            sent += n as u64;
            progress(sent);
        }
        Ok(s.read_to_end().await)
    }
}

#[derive(Debug, Default)]
pub struct ShellOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: Option<i32>,
}

impl ShellOutput {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).to_string()
    }
}

pub struct Stream {
    adb: Adb,
    local: u32,
    remote: u32,
    rx: mpsc::UnboundedReceiver<Ev>,
    pending: VecDeque<Vec<u8>>,
    closed: bool,
}

impl Stream {
    pub async fn write_all(&mut self, data: &[u8]) -> Result<()> {
        for chunk in data.chunks(self.adb.inner.max_payload) {
            if self.closed {
                bail!("stream closed by device");
            }
            self.adb.send(A_WRTE, self.local, self.remote, chunk).await?;
            // Classic adb flow control: one outstanding WRTE per stream until OKAY.
            loop {
                match self.rx.recv().await {
                    Some(Ev::Okay(_)) => break,
                    Some(Ev::Data(d)) => self.pending.push_back(d),
                    Some(Ev::Close) | None => {
                        self.closed = true;
                        bail!("stream closed by device during write");
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn read(&mut self) -> Option<Vec<u8>> {
        if let Some(d) = self.pending.pop_front() {
            return Some(d);
        }
        if self.closed {
            return None;
        }
        loop {
            match self.rx.recv().await {
                Some(Ev::Data(d)) => return Some(d),
                Some(Ev::Okay(_)) => continue,
                Some(Ev::Close) | None => {
                    self.closed = true;
                    return None;
                }
            }
        }
    }

    pub async fn read_to_end(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(d) = self.read().await {
            out.extend_from_slice(&d);
        }
        out
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.adb.inner.streams.lock().unwrap().remove(&self.local);
        if !self.closed {
            let adb = self.adb.clone();
            let (l, r) = (self.local, self.remote);
            if let Ok(h) = tokio::runtime::Handle::try_current() {
                h.spawn(async move {
                    let _ = adb.send(A_CLSE, l, r, &[]).await;
                });
            }
        }
    }
}

async fn read_msg(rd: &mut (impl AsyncReadExt + Unpin)) -> Result<(u32, u32, u32, Vec<u8>)> {
    let mut h = [0u8; 24];
    rd.read_exact(&mut h).await?;
    let w = |i: usize| u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]);
    let (cmd, a0, a1, len, magic) = (w(0), w(4), w(8), w(12) as usize, w(20));
    if magic != cmd ^ 0xffff_ffff {
        bail!("corrupt adb header");
    }
    if len > 16 << 20 {
        bail!("adb payload too large ({len})");
    }
    let mut data = vec![0u8; len];
    rd.read_exact(&mut data).await?;
    Ok((cmd, a0, a1, data))
}

async fn reader_loop(mut rd: tokio::net::tcp::OwnedReadHalf, inner: Arc<Inner>) -> Result<()> {
    loop {
        let (cmd, a0, a1, data) = read_msg(&mut rd).await?;
        // Device sends (remote=a0, local=a1).
        let tx = inner.streams.lock().unwrap().get(&a1).cloned();
        match cmd {
            A_OKAY => {
                if let Some(tx) = tx {
                    let _ = tx.send(Ev::Okay(a0));
                }
            }
            A_WRTE => {
                {
                    let mut w = inner.writer.lock().await;
                    w.write_all(&encode(A_OKAY, a1, a0, &[])).await?;
                }
                if let Some(tx) = tx {
                    let _ = tx.send(Ev::Data(data));
                }
            }
            A_CLSE => {
                if let Some(tx) = inner.streams.lock().unwrap().remove(&a1) {
                    let _ = tx.send(Ev::Close);
                }
            }
            _ => {}
        }
    }
}

/// Quotes an argument for the device's /system/bin/sh.
pub fn sh_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_layout() {
        let m = encode(A_OPEN, 7, 0, b"shell:\0");
        assert_eq!(m.len(), 24 + 7);
        assert_eq!(&m[0..4], b"OPEN");
        assert_eq!(u32::from_le_bytes(m[12..16].try_into().unwrap()), 7);
        let magic = u32::from_le_bytes(m[20..24].try_into().unwrap());
        assert_eq!(magic, A_OPEN ^ 0xffff_ffff);
    }

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("com.example.app"), "com.example.app");
        assert_eq!(sh_quote("it's here"), r"'it'\''s here'");
        assert_eq!(sh_quote(""), "''");
    }
}
