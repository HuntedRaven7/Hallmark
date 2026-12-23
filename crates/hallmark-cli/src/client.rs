//! Loopback socket JSON-RPC 2.0 client used by the `hallmark` CLI.

use hallmark_agent::error::{AgentError, Result};
use hallmark_agent::schema::{MAX_LINE_BYTES, MCP_PROTOCOL_VERSION};
use hallmark_agent::token::{
    ENDPOINT_ENV, LoopbackConfig, LoopbackEndpoint, TOKEN_ENV, TokenStore,
};
use hallmark_forge::credentials::SecretToken;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// Connection settings for one CLI invocation.
#[derive(Clone, Debug)]
pub struct ClientConfig {
    pub endpoint: LoopbackEndpoint,
    pub token: SecretToken,
}

impl ClientConfig {
    /// Resolve endpoint and token from flags, environment or the OS keyring.
    pub fn resolve(
        endpoint_arg: Option<&str>,
        token_arg: Option<&str>,
        token_file: Option<&str>,
    ) -> Result<Self> {
        let endpoint = match endpoint_arg
            .map(str::to_owned)
            .or_else(|| std::env::var(ENDPOINT_ENV).ok())
        {
            Some(text) => LoopbackEndpoint::parse(&text)?,
            None => LoopbackConfig::default_local().endpoint(),
        };
        let token = if let Some(hex) = token_arg {
            validate_token_hex(hex)?;
            SecretToken::new(hex.to_owned())
        } else if let Some(path) = token_file {
            let text = std::fs::read_to_string(path)
                .map_err(|e| AgentError::Authentication(format!("cannot read token file: {e}")))?;
            let hex = text.trim();
            validate_token_hex(hex)?;
            SecretToken::new(hex.to_owned())
        } else if let Ok(hex) = std::env::var(TOKEN_ENV) {
            validate_token_hex(hex.trim())?;
            SecretToken::new(hex.trim().to_owned())
        } else {
            TokenStore::system().current()?.ok_or_else(|| {
                AgentError::Authentication(
                    "no loopback token found; pass --token, --token-file, or start a listener"
                        .to_owned(),
                )
            })?
        };
        Ok(Self { endpoint, token })
    }
}

fn validate_token_hex(hex: &str) -> Result<()> {
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AgentError::Authentication(
            "token must be 64 hex characters".to_owned(),
        ));
    }
    Ok(())
}

/// Upper bound on a single CLI request/response exchange.
const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Call one JSON-RPC method on the loopback listener using an authenticated session.
pub async fn call(config: &ClientConfig, method: &str, params: Value) -> Result<Value> {
    match tokio::time::timeout(CALL_TIMEOUT, call_inner(config, method, params)).await {
        Ok(result) => result,
        Err(_) => Err(AgentError::Transport(
            "loopback request timed out".to_owned(),
        )),
    }
}

async fn call_inner(config: &ClientConfig, method: &str, params: Value) -> Result<Value> {
    let stream = connect(&config.endpoint).await?;
    let (read, write) = tokio::io::split(stream);
    let mut reader = BufReader::new(read);
    let mut writer = write;

    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "clientInfo": { "name": "hallmark-cli", "version": env!("CARGO_PKG_VERSION") },
            "auth": { "token": config.token.expose() }
        }
    });
    write_message(&mut writer, &init).await?;
    let response = read_message(&mut reader).await?;
    check_response(response)?;

    if method == "initialize" {
        return Ok(params);
    }
    let request = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": method, "arguments": params }
    });
    write_message(&mut writer, &request).await?;
    let response = read_message(&mut reader).await?;
    let _ = write_message(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/exit"
        }),
    )
    .await;
    check_response(response)
}

/// Supertrait unifying the platform-specific stream types.
trait SocketStream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}

impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> SocketStream for T {}

async fn connect(endpoint: &LoopbackEndpoint) -> Result<Box<dyn SocketStream>> {
    match endpoint {
        LoopbackEndpoint::UnixSocket(path) => {
            #[cfg(unix)]
            {
                let stream = tokio::net::UnixStream::connect(path).await.map_err(|e| {
                    AgentError::Transport(format!("cannot connect to {}: {e}", path.display()))
                })?;
                Ok(Box::new(stream))
            }
            #[cfg(not(unix))]
            {
                let _ = path;
                Err(AgentError::Transport(
                    "Unix domain sockets are only available on Unix".to_owned(),
                ))
            }
        }
        LoopbackEndpoint::LoopbackTcp(addr) => {
            let stream = tokio::net::TcpStream::connect(addr)
                .await
                .map_err(|e| AgentError::Transport(format!("cannot connect to {addr}: {e}")))?;
            Ok(Box::new(stream))
        }
        LoopbackEndpoint::NamedPipe(name) => {
            #[cfg(windows)]
            {
                // `ClientOptions::open` is a blocking Win32 call; run it off the
                // async runtime so it cannot starve local server tasks.
                let name = name.clone();
                let client = tokio::task::spawn_blocking(move || {
                    tokio::net::windows::named_pipe::ClientOptions::new().open(name)
                })
                .await
                .map_err(|e| AgentError::Transport(format!("pipe connect task failed: {e}")))?
                .map_err(|e| AgentError::Transport(format!("cannot connect to pipe: {e}")))?;
                Ok(Box::new(client))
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

fn check_response(response: Value) -> Result<Value> {
    if let Some(error) = response.get("error") {
        let code = error["code"].as_i64().unwrap_or(-32603);
        let message = error["message"].as_str().unwrap_or("protocol error");
        return Err(AgentError::Transport(format!(
            "JSON-RPC error {code}: {message}"
        )));
    }
    response
        .get("result")
        .cloned()
        .ok_or_else(|| AgentError::Transport("missing result in JSON-RPC response".to_owned()))
}

async fn write_message<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    value: &Value,
) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_message<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> Result<Value> {
    let mut line = Vec::new();
    let n = reader.read_until(b'\n', &mut line).await?;
    if n == 0 {
        return Err(AgentError::Transport(
            "connection closed before response".to_owned(),
        ));
    }
    if line.len() > MAX_LINE_BYTES {
        return Err(AgentError::Transport(
            "response exceeds size limit".to_owned(),
        ));
    }
    Ok(serde_json::from_slice(&line)?)
}
