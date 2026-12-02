//! Drives an mpv process over its JSON IPC (named pipe on Windows, unix socket elsewhere).

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, WriteHalf};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>;
type Writer = Box<dyn AsyncWrite + Send + Unpin>;

/// How to start mpv: executable plus user options appended after ours.
pub struct Launch {
    pub bin: String,
    pub extra: Vec<String>,
}

pub struct Mpv {
    _child: Child,
    writer: tokio::sync::Mutex<Writer>,
    pending: Pending,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
}

impl Mpv {
    pub async fn spawn(launch: &Launch, args: &[&str]) -> Result<Self> {
        let (ipc, bin) = (ipc_path(), &launch.bin);
        let child = Command::new(bin)
            .arg(format!("--input-ipc-server={ipc}"))
            .arg("--really-quiet")
            .args(args)
            .args(&launch.extra)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| {
                format!("mpv nicht gefunden ({bin}). mpv.exe neben partywatch.exe legen oder PARTYWATCH_MPV setzen.")
            })?;
        let mut last_err = None;
        for _ in 0..100 {
            match connect(&ipc).await {
                Ok(stream) => return Ok(Self::start(child, stream)),
                Err(e) => last_err = Some(e),
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(anyhow!("cannot connect to mpv IPC {ipc}: {last_err:?}"))
    }

    fn start<S: AsyncRead + AsyncWrite + Send + 'static>(child: Child, stream: S) -> Self {
        let (read, write): (_, WriteHalf<S>) = tokio::io::split(stream);
        let pending: Pending = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));
        let (p, a) = (pending.clone(), alive.clone());
        tokio::spawn(async move {
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if let Some(id) = msg.get("request_id").and_then(Value::as_u64)
                    && let Some(tx) = p.lock().unwrap().remove(&id)
                {
                    let _ = tx.send(msg);
                }
            }
            a.store(false, Ordering::Relaxed);
            p.lock().unwrap().clear();
        });
        Self {
            _child: child,
            writer: tokio::sync::Mutex::new(Box::new(write)),
            pending,
            next_id: AtomicU64::new(1),
            alive,
        }
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    pub async fn command(&self, cmd: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let line = json!({ "command": cmd, "request_id": id }).to_string() + "\n";
        self.writer.lock().await.write_all(line.as_bytes()).await?;
        let resp = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .context("mpv did not answer")?
            .context("mpv closed")?;
        match resp["error"].as_str() {
            Some("success") => Ok(resp["data"].clone()),
            e => bail!("mpv: {cmd} failed: {e:?}"),
        }
    }

    pub async fn get_f64(&self, prop: &str) -> Result<f64> {
        let v = self.command(json!(["get_property", prop])).await?;
        v.as_f64()
            .ok_or_else(|| anyhow!("{prop} is not a number: {v}"))
    }

    pub async fn get_bool(&self, prop: &str) -> Result<bool> {
        let v = self.command(json!(["get_property", prop])).await?;
        v.as_bool()
            .ok_or_else(|| anyhow!("{prop} is not a bool: {v}"))
    }

    pub async fn set(&self, prop: &str, value: Value) -> Result<()> {
        self.command(json!(["set_property", prop, value]))
            .await
            .map(drop)
    }
}

/// mpv shipped with partywatch (in `mpv\` or next to the program), else plain `mpv` from PATH.
pub fn bundled_or_path() -> String {
    let name = if cfg!(windows) { "mpv.exe" } else { "mpv" };
    std::env::current_exe()
        .ok()
        .and_then(|exe| {
            let dir = exe.parent()?;
            [dir.join("mpv").join(name), dir.join(name)]
                .into_iter()
                .find(|p| p.is_file())
        })
        .map_or_else(|| "mpv".into(), |p| p.display().to_string())
}

fn ipc_path() -> String {
    let tag = format!("partywatch-{}-{}", std::process::id(), rand_suffix());
    if cfg!(windows) {
        format!(r"\\.\pipe\{tag}")
    } else {
        std::env::temp_dir()
            .join(format!("{tag}.sock"))
            .display()
            .to_string()
    }
}

fn rand_suffix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

#[cfg(windows)]
async fn connect(path: &str) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    tokio::net::windows::named_pipe::ClientOptions::new().open(path)
}

#[cfg(unix)]
async fn connect(path: &str) -> std::io::Result<tokio::net::UnixStream> {
    tokio::net::UnixStream::connect(path).await
}
