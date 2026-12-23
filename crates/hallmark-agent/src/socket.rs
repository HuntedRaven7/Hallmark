//! Authenticated loopback local socket (Unix domain socket / Windows named pipe,
//! plus optional loopback TCP). No listener ever binds to `0.0.0.0`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hallmark_forge::credentials::SecretToken;
use tokio::io::BufReader;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::error::{AgentError, Result};
use crate::mcp::AgentServer;
#[cfg(unix)]
use crate::token::validate_socket_path;
use crate::token::{LoopbackConfig, LoopbackEndpoint, TokenStore};

/// Bounded wait for one accept/connect cycle so shutdown always makes progress.
const ACCEPT_POLL: Duration = Duration::from_secs(2);
/// Longer bound for Windows `ConnectNamedPipe` to avoid frequent cancellation of
/// overlapped connects while still guaranteeing eventual termination.
#[cfg(windows)]
const PIPE_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Bounded wait for the accept task to exit during `LoopbackServer::shutdown`.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// A running loopback listener with a rotated, keyring-stored auth token.
#[derive(Debug)]
pub struct LoopbackServer {
    endpoint: LoopbackEndpoint,
    token: SecretToken,
    shutdown: Arc<AtomicBool>,
    notify: Arc<Notify>,
    task: Option<JoinHandle<()>>,
    socket_path: Option<std::path::PathBuf>,
}

impl LoopbackServer {
    /// Validate `config`, rotate the token in the keyring and start accepting connections.
    pub async fn start(
        config: LoopbackConfig,
        server: AgentServer,
        token_store: TokenStore,
    ) -> Result<Self> {
        config.validate()?;
        if !server.requires_auth() {
            return Err(AgentError::Authentication(
                "loopback listener requires token authentication".to_owned(),
            ));
        }
        let token = token_store.rotate()?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(Notify::new());

        match config {
            LoopbackConfig::UnixSocket { path } => {
                #[cfg(unix)]
                {
                    validate_socket_path(&path)?;
                    prepare_unix_socket(&path)?;
                    let listener = tokio::net::UnixListener::bind(&path).map_err(|e| {
                        AgentError::Transport(format!("could not bind Unix socket: {e}"))
                    })?;
                    set_socket_permissions(&path, 0o600)?;
                    let task = tokio::spawn(accept_unix(
                        listener,
                        server,
                        Arc::clone(&shutdown),
                        Arc::clone(&notify),
                    ));
                    Ok(Self {
                        endpoint: LoopbackEndpoint::UnixSocket(path.clone()),
                        token,
                        shutdown,
                        notify,
                        task: Some(task),
                        socket_path: Some(path),
                    })
                }
                #[cfg(not(unix))]
                {
                    let _ = (path, server, shutdown, notify);
                    Err(AgentError::Transport(
                        "Unix domain sockets are only available on Unix".to_owned(),
                    ))
                }
            }
            LoopbackConfig::LoopbackTcp { addr } => {
                let listener = tokio::net::TcpListener::bind(addr).await.map_err(|e| {
                    AgentError::Transport(format!("could not bind TCP listener: {e}"))
                })?;
                let local = listener
                    .local_addr()
                    .map_err(|e| AgentError::Transport(e.to_string()))?;
                if !local.ip().is_loopback() {
                    return Err(AgentError::Authentication(format!(
                        "refusing non-loopback listener address {local}"
                    )));
                }
                let task = tokio::spawn(accept_tcp(
                    listener,
                    server,
                    Arc::clone(&shutdown),
                    Arc::clone(&notify),
                ));
                Ok(Self {
                    endpoint: LoopbackEndpoint::LoopbackTcp(local),
                    token,
                    shutdown,
                    notify,
                    task: Some(task),
                    socket_path: None,
                })
            }
            LoopbackConfig::NamedPipe { name } => {
                #[cfg(windows)]
                {
                    let task = accept_named_pipe(
                        name.clone(),
                        server,
                        Arc::clone(&shutdown),
                        Arc::clone(&notify),
                    )?;
                    Ok(Self {
                        endpoint: LoopbackEndpoint::NamedPipe(name),
                        token,
                        shutdown,
                        notify,
                        task: Some(task),
                        socket_path: None,
                    })
                }
                #[cfg(not(windows))]
                {
                    let _ = name;
                    Err(AgentError::Transport(
                        "Windows named pipes are only available on Windows".to_owned(),
                    ))
                }
            }
        }
    }

    /// Endpoint clients connect to (never contains the token).
    #[must_use]
    pub fn endpoint(&self) -> &LoopbackEndpoint {
        &self.endpoint
    }

    /// Current rotated token. Never format or log this value.
    #[must_use]
    pub fn token(&self) -> &SecretToken {
        &self.token
    }

    /// Stop accepting connections and clean up the Unix socket file.
    pub async fn shutdown(mut self) -> Result<()> {
        self.shutdown.store(true, Ordering::SeqCst);
        // `notify_one` stores a permit even if the accept loop has not polled
        // `notified()` yet; `notify_waiters` would lose that wakeup.
        self.notify.notify_one();
        if let Some(task) = self.task.take()
            && tokio::time::timeout(SHUTDOWN_TIMEOUT, task).await.is_err()
        {
            return Err(AgentError::Transport(
                "loopback listener did not stop within the shutdown timeout".to_owned(),
            ));
        }
        cleanup_unix_socket(&self.socket_path);
        Ok(())
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.notify.notify_one();
        cleanup_unix_socket(&self.socket_path);
    }
}

#[cfg(unix)]
fn prepare_unix_socket(path: &std::path::Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            AgentError::Transport(format!("could not create socket directory: {e}"))
        })?;
        #[cfg(unix)]
        set_socket_permissions(parent, 0o700)?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !is_socket(&meta) {
            return Err(AgentError::Transport(format!(
                "socket path '{}' exists and is not a socket",
                path.display()
            )));
        }
        std::fs::remove_file(path)
            .map_err(|e| AgentError::Transport(format!("could not remove stale socket: {e}")))?;
    }
    Ok(())
}

#[cfg(unix)]
fn is_socket(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::FileTypeExt;
    meta.file_type().is_socket()
}

#[cfg(not(unix))]
fn is_socket(_meta: &std::fs::Metadata) -> bool {
    false
}

fn cleanup_unix_socket(path: &Option<std::path::PathBuf>) {
    if let Some(path) = path
        && std::fs::symlink_metadata(path).is_ok_and(|meta| is_socket(&meta))
    {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(unix)]
fn set_socket_permissions(path: &std::path::Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| AgentError::Transport(format!("could not set socket permissions: {e}")))
}

#[cfg(unix)]
async fn accept_unix(
    listener: tokio::net::UnixListener,
    server: AgentServer,
    shutdown: Arc<AtomicBool>,
    notify: Arc<Notify>,
) {
    loop {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        tokio::select! {
            accepted = tokio::time::timeout(ACCEPT_POLL, listener.accept()) => {
                match accepted {
                    Ok(Ok((stream, _))) => serve_client(stream, server.clone()),
                    Ok(Err(_)) if shutdown.load(Ordering::SeqCst) => break,
                    Ok(Err(_)) | Err(_) => continue,
                }
            }
            _ = notify.notified() => break,
        }
    }
}

async fn accept_tcp(
    listener: tokio::net::TcpListener,
    server: AgentServer,
    shutdown: Arc<AtomicBool>,
    notify: Arc<Notify>,
) {
    loop {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        tokio::select! {
            accepted = tokio::time::timeout(ACCEPT_POLL, listener.accept()) => {
                match accepted {
                    Ok(Ok((stream, addr))) => {
                        if !addr.ip().is_loopback() {
                            continue;
                        }
                        serve_client(stream, server.clone());
                    }
                    Ok(Err(_)) if shutdown.load(Ordering::SeqCst) => break,
                    Ok(Err(_)) | Err(_) => continue,
                }
            }
            _ = notify.notified() => break,
        }
    }
}

fn serve_client<S>(stream: S, server: AgentServer)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let (read, write) = tokio::io::split(stream);
        let _ = server
            .serve_socket_connection(BufReader::new(read), write)
            .await;
    });
}

#[cfg(windows)]
fn accept_named_pipe(
    name: String,
    server: AgentServer,
    shutdown: Arc<AtomicBool>,
    notify: Arc<Notify>,
) -> Result<JoinHandle<()>> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let mut options = ServerOptions::new();
    options.first_pipe_instance(true);
    let mut current = options
        .create(&name)
        .map_err(|e| AgentError::Transport(format!("could not create named pipe: {e}")))?;
    Ok(tokio::spawn(async move {
        loop {
            if shutdown.load(Ordering::SeqCst) {
                break;
            }
            tokio::select! {
                connected = tokio::time::timeout(PIPE_CONNECT_TIMEOUT, current.connect()) => {
                    match connected {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) if shutdown.load(Ordering::SeqCst) => break,
                        Ok(Err(_)) | Err(_) => continue,
                    }
                    // Create the next pipe instance *before* handing this one to a
                    // client task so a connecting client never sees ERROR_PIPE_BUSY
                    // while the current-thread async runtime is blocked opening it.
                    let mut next = ServerOptions::new();
                    next.first_pipe_instance(false);
                    match next.create(&name) {
                        Ok(pipe) => {
                            serve_client(current, server.clone());
                            current = pipe;
                        }
                        Err(_) => break,
                    }
                }
                _ = notify.notified() => break,
            }
        }
    }))
}
