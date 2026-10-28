use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::Duration;

use tokio::io::AsyncBufReadExt as _;
use tokio::io::AsyncReadExt as _;
use tokio::io::AsyncWriteExt as _;
use tokio::io::BufReader;
use tokio::net::UnixListener;
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::task::JoinSet;

use super::Event;
use super::Prompt;
use super::prompt_text;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
struct Process {
    pid: Option<u32>,
    closed: bool,
}

struct Shared {
    socket: PathBuf,
    executable: PathBuf,
    registrations: Mutex<HashMap<String, watch::Sender<Process>>>,
}

#[derive(Clone)]
pub struct Client(Arc<Shared>);

impl std::fmt::Debug for Client {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AskpassClient")
    }
}

pub struct Grant {
    shared: Arc<Shared>,
    key: String,
    state: watch::Sender<Process>,
}

pub struct Server {
    client: Client,
    task: JoinHandle<()>,
    _directory: tempfile::TempDir,
}

impl Server {
    pub fn initialize(
        runtime: &tokio::runtime::Runtime,
        executable: PathBuf,
    ) -> io::Result<(Self, mpsc::Receiver<Event>)> {
        let temporary = std::env::var_os("TEMP_DIR")
            .or_else(|| std::env::var_os("TMPDIR"))
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let directory = tempfile::Builder::new()
            .prefix("kkui-askpass-")
            .tempdir_in(temporary)?;
        let socket = directory.path().join("askpass.sock");
        let helper = directory.path().join("askpass");
        std::os::unix::fs::symlink(executable, &helper)?;
        let listener = {
            let _guard = runtime.enter();
            UnixListener::bind(&socket)?
        };
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        // Verify the platform can authenticate peers before enabling askpass.
        let peer = std::os::unix::net::UnixStream::connect(&socket)?;
        let (probe, _) = runtime.block_on(listener.accept())?;
        ensure_descendant(&probe, parent_pid(std::process::id())?)?;
        drop((probe, peer));
        let client = Client(Arc::new(Shared {
            socket,
            executable: helper,
            registrations: Mutex::new(HashMap::new()),
        }));
        let (sender, receiver) = mpsc::channel();
        let shared = client.0.clone();
        let task = runtime.spawn(async move {
            let mut handlers = JoinSet::new();
            let mut next_id = 0_u64;
            loop {
                while handlers.try_join_next().is_some() {}
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                next_id = next_id.wrapping_add(1);
                let shared = shared.clone();
                let sender = sender.clone();
                handlers.spawn(async move {
                    // Errors deliberately exclude keys, prompts and submitted secrets.
                    drop(handle(stream, shared, sender, next_id).await);
                });
            }
        });
        Ok((
            Self {
                client,
                task,
                _directory: directory,
            },
            receiver,
        ))
    }

    pub fn client(&self) -> Client {
        self.client.clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
        for state in self.client.0.registrations.lock().unwrap().values() {
            state.send_modify(|state| state.closed = true);
        }
    }
}

impl Client {
    pub fn register(&self) -> Grant {
        let key = rand::random::<[u8; 32]>()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let (state, _) = watch::channel(Process {
            pid: None,
            closed: false,
        });
        self.0
            .registrations
            .lock()
            .unwrap()
            .insert(key.clone(), state.clone());
        Grant {
            shared: self.0.clone(),
            key,
            state,
        }
    }
}

impl Grant {
    pub fn environment(&self) -> [(OsString, OsString); 6] {
        [
            (
                "GIT_ASKPASS".into(),
                self.shared.executable.as_os_str().to_owned(),
            ),
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            (
                "SSH_ASKPASS".into(),
                self.shared.executable.as_os_str().to_owned(),
            ),
            ("SSH_ASKPASS_REQUIRE".into(), "force".into()),
            (
                "KKUI_ASKPASS_ADDR".into(),
                self.shared.socket.as_os_str().to_owned(),
            ),
            ("KKUI_ASKPASS_KEY".into(), self.key.clone().into()),
        ]
    }

    pub fn started(&self, pid: u32) {
        self.state.send_modify(|state| state.pid = Some(pid));
    }
}

impl Drop for Grant {
    fn drop(&mut self) {
        self.state.send_modify(|state| state.closed = true);
        self.shared.registrations.lock().unwrap().remove(&self.key);
    }
}

struct Dismiss {
    sender: mpsc::Sender<Event>,
    id: u64,
}

impl Drop for Dismiss {
    fn drop(&mut self) {
        drop(self.sender.send(Event::Close(self.id)));
    }
}

async fn line(reader: &mut BufReader<UnixStream>) -> io::Result<String> {
    let mut line = Vec::new();
    loop {
        let buffer = reader.fill_buf().await?;
        if buffer.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let newline = buffer.iter().position(|byte| *byte == b'\n');
        let length = newline.map_or(buffer.len(), |index| index + 1);
        if line.len() + length > 65536 {
            return Err(io::Error::other("askpass frame is too long"));
        }
        line.extend_from_slice(&buffer[..length]);
        reader.consume(length);
        if newline.is_some() {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return String::from_utf8(line).map_err(io::Error::other);
        }
    }
}

async fn handle(
    stream: UnixStream,
    shared: Arc<Shared>,
    sender: mpsc::Sender<Event>,
    id: u64,
) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    let (mut process, prompt) = tokio::time::timeout(Duration::from_secs(3), async {
        let key = line(&mut reader).await?;
        let mut process = shared
            .registrations
            .lock()
            .unwrap()
            .get(&key)
            .map(watch::Sender::subscribe)
            .ok_or_else(|| io::Error::other("unrecognized askpass request"))?;
        let pid = loop {
            let state = *process.borrow();
            if state.closed {
                return Err(io::Error::other("askpass command has ended"));
            }
            if let Some(pid) = state.pid {
                break pid;
            }
            process.changed().await.map_err(io::Error::other)?;
        };
        ensure_descendant(reader.get_ref(), pid)?;
        let prompt = line(&mut reader).await?;
        Ok::<_, io::Error>((process, prompt))
    })
    .await
    .map_err(io::Error::other)??;
    let (text, secret) = prompt_text(&prompt);
    let (response, receive) = oneshot::channel();
    let _dismiss = Dismiss {
        sender: sender.clone(),
        id,
    };
    sender
        .send(Event::Open(Prompt {
            id,
            text,
            secret,
            response,
        }))
        .map_err(io::Error::other)?;
    let mut stream = reader.into_inner();
    let mut disconnected = [0];
    let response = tokio::select! {
        response = receive => response.ok().flatten(),
        _ = process.changed() => None,
        _ = stream.read(&mut disconnected) => None,
    };
    if let Some(password) = response.filter(|_| !process.borrow().closed) {
        tokio::time::timeout(Duration::from_secs(3), async {
            stream.write_all(b" ").await?;
            stream.write_all(password.as_bytes()).await?;
            stream.shutdown().await
        })
        .await
        .map_err(io::Error::other)??;
    }
    Ok(())
}

pub(crate) fn request_password(address: &Path, key: &str, prompt: &str) -> io::Result<Vec<u8>> {
    use std::io::Read as _;
    use std::io::Write as _;
    let mut stream = std::os::unix::net::UnixStream::connect(address)?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    write!(stream, "{key}\n{prompt}\n")?;
    let mut success = [0];
    stream
        .read_exact(&mut success)
        .map_err(|_| io::Error::other("user declined providing the password"))?;
    let mut password = Vec::new();
    stream.read_to_end(&mut password)?;
    Ok(password)
}

fn ensure_descendant(stream: &UnixStream, parent: u32) -> io::Result<()> {
    let mut pid = peer_pid(stream)?;
    let mut visited = std::collections::HashSet::new();
    while pid != parent {
        if pid == 0 || !visited.insert(pid) {
            return Err(io::Error::other("askpass peer is not a command descendant"));
        }
        pid = parent_pid(pid)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn peer_pid(stream: &UnixStream) -> io::Result<u32> {
    stream
        .peer_cred()?
        .pid()
        .filter(|pid| *pid > 0)
        .map(|pid| pid as u32)
        .ok_or_else(|| io::Error::other("askpass peer PID is unavailable"))
}

#[cfg(target_os = "linux")]
fn parent_pid(pid: u32) -> io::Result<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("PPid:"))
        .ok_or_else(|| io::Error::other("parent PID is unavailable"))?
        .trim()
        .parse()
        .map_err(io::Error::other)
}

#[cfg(target_os = "macos")]
fn peer_pid(stream: &UnixStream) -> io::Result<u32> {
    use std::os::fd::AsRawFd as _;
    let mut pid: libc::pid_t = 0;
    let mut size = std::mem::size_of_val(&pid) as libc::socklen_t;
    // LOCAL_PEERPID fills the supplied pid_t for this connected socket.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            0,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &raw mut size,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    if pid <= 0 {
        return Err(io::Error::other("askpass peer PID is unavailable"));
    }
    Ok(pid as u32)
}

#[cfg(target_os = "macos")]
fn parent_pid(pid: u32) -> io::Result<u32> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>();
    // Read the structure only after proc_pidinfo confirms a complete write.
    let read = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size as i32,
        )
    };
    if read != size as i32 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { info.assume_init() }.pbi_ppid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn peer_pid(_: &UnixStream) -> io::Result<u32> {
    Err(io::Error::other("askpass peer PID is unavailable"))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn parent_pid(_: u32) -> io::Result<u32> {
    Err(io::Error::other("parent PID is unavailable"))
}
