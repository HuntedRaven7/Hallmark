//! E2E and security tests for authenticated loopback sockets on all OSes.

#![forbid(unsafe_code)]

#[path = "common/mod.rs"]
mod common;

use std::sync::Arc;

use hallmark_agent::approval::ApprovalStore;
use hallmark_agent::schema::MCP_PROTOCOL_VERSION;
use hallmark_agent::token::{LoopbackConfig, LoopbackEndpoint, TokenStore};
use hallmark_agent::{
    AgentServer, InMemoryPermissionStore, InMemoryReviewContext, LoopbackServer, mcp,
};
use hallmark_forge::credentials::{CredentialStore, MemoryCredentialStore};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

async fn rpc<S>(stream: S, messages: &[Value]) -> Vec<Value>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read, mut write) = tokio::io::split(stream);
    let mut reader = BufReader::new(read);
    for message in messages {
        let mut bytes = serde_json::to_vec(message).unwrap();
        bytes.push(b'\n');
        write.write_all(&bytes).await.unwrap();
    }
    write.shutdown().await.unwrap();
    let mut responses = Vec::new();
    let mut line = String::new();
    while reader.read_line(&mut line).await.unwrap() > 0 {
        responses.push(serde_json::from_str(line.trim()).unwrap());
        line.clear();
    }
    responses
}

fn init(token: &str) -> Value {
    json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "auth": { "token": token }
        }
    })
}

fn server(store: Arc<TokenStore>) -> AgentServer {
    AgentServer::new(InMemoryReviewContext::new(common::fixture()))
        .with_permissions(Arc::new(InMemoryPermissionStore::new()))
        .with_approvals(Arc::new(ApprovalStore::new()))
        .with_auth(store)
}

#[tokio::test]
async fn loopback_tcp_requires_auth_and_tokens_rotate() {
    let inner = Arc::new(MemoryCredentialStore::new());
    let store = Arc::new(TokenStore::from_store(inner.clone()));
    let listener = LoopbackServer::start(
        LoopbackConfig::LoopbackTcp {
            addr: "127.0.0.1:0".parse().unwrap(),
        },
        server(Arc::clone(&store)),
        (*store).clone(),
    )
    .await
    .unwrap();
    let LoopbackEndpoint::LoopbackTcp(addr) = listener.endpoint() else {
        panic!("expected loopback TCP endpoint");
    };
    assert!(addr.ip().is_loopback());
    let initial_token = listener.token().expose().to_owned();
    assert!(!listener.endpoint().as_string().contains(&initial_token));
    assert_eq!(inner.accounts(), vec!["loopback-token"]);

    // Method call before initialize is rejected.
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let responses = rpc(
        stream,
        &[json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/list" })],
    )
    .await;
    assert_eq!(responses[0]["error"]["code"], mcp::UNAUTHORIZED);

    // Wrong token is rejected (without leaking the expected token).
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let responses = rpc(stream, &[init(&"0".repeat(64))]).await;
    assert_eq!(responses[0]["error"]["code"], mcp::UNAUTHORIZED);

    // Correct token authenticates and serves tools.
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let responses = rpc(
        stream,
        &[
            init(&initial_token),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                    "params": { "name": "hallmark.list_repos", "arguments": {} } }),
        ],
    )
    .await;
    assert_eq!(responses.len(), 3);
    assert_eq!(
        responses[0]["result"]["serverInfo"]["name"],
        "hallmark-agent"
    );
    assert!(
        !responses[1]["result"]["tools"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(responses[2]["result"]["isError"], false);

    // Rotating the keyring token immediately invalidates the old one.
    let rotated = store.rotate().unwrap();
    assert_ne!(rotated.expose(), initial_token);
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let responses = rpc(stream, &[init(&initial_token)]).await;
    assert_eq!(responses[0]["error"]["code"], mcp::UNAUTHORIZED);
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let responses = rpc(stream, &[init(rotated.expose())]).await;
    assert_eq!(
        responses[0]["result"]["protocolVersion"],
        MCP_PROTOCOL_VERSION
    );

    listener.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_uses_0600_permissions_and_authenticates() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime").join("agent.sock");
    let store = Arc::new(TokenStore::from_store(Arc::new(
        MemoryCredentialStore::new(),
    )));
    let listener = LoopbackServer::start(
        LoopbackConfig::UnixSocket { path: path.clone() },
        server(Arc::clone(&store)),
        (*store).clone(),
    )
    .await
    .unwrap();
    assert_eq!(
        listener.endpoint(),
        &LoopbackEndpoint::UnixSocket(path.clone())
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    let token = listener.token().expose().to_owned();
    let stream = tokio::net::UnixStream::connect(&path).await.unwrap();
    let responses = rpc(
        stream,
        &[
            init(&token),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": { "name": "hallmark.diff", "arguments": { "repo": "repo-1" } } }),
        ],
    )
    .await;
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[1]["result"]["isError"], false);
    listener.shutdown().await.unwrap();
    assert!(!path.exists(), "socket file removed on shutdown");
}

#[cfg(windows)]
#[tokio::test]
async fn windows_named_pipe_authenticates() {
    let name = format!(
        r"\\.\pipe\hallmark-agent-test-{}",
        hallmark_agent::approval::random_hex()[..12].to_owned()
    );
    let store = Arc::new(TokenStore::from_store(Arc::new(
        MemoryCredentialStore::new(),
    )));
    let listener = LoopbackServer::start(
        LoopbackConfig::NamedPipe { name: name.clone() },
        server(Arc::clone(&store)),
        (*store).clone(),
    )
    .await
    .unwrap();
    let token = listener.token().expose().to_owned();
    let client = tokio::net::windows::named_pipe::ClientOptions::new()
        .open(&name)
        .unwrap();
    let responses = rpc(
        client,
        &[
            init(&token),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": { "name": "hallmark.diff", "arguments": { "repo": "repo-1" } } }),
        ],
    )
    .await;
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[1]["result"]["isError"], false);
    listener.shutdown().await.unwrap();
}

#[tokio::test]
async fn never_binds_non_loopback_or_unauthenticated() {
    let store = Arc::new(TokenStore::from_store(Arc::new(
        MemoryCredentialStore::new(),
    )));
    let non_loopback = LoopbackConfig::LoopbackTcp {
        addr: "0.0.0.0:0".parse().unwrap(),
    };
    assert!(
        LoopbackServer::start(non_loopback, server(Arc::clone(&store)), (*store).clone())
            .await
            .is_err()
    );

    let unauthenticated = AgentServer::new(InMemoryReviewContext::default());
    assert!(
        LoopbackServer::start(
            LoopbackConfig::LoopbackTcp {
                addr: "127.0.0.1:0".parse().unwrap()
            },
            unauthenticated,
            (*store).clone()
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn system_keyring_token_rotates() {
    let store = TokenStore::system();
    let first = store.rotate().unwrap();
    assert_eq!(first.expose().len(), 64);
    assert!(store.verify(first.expose()).unwrap());
    let second = store.rotate().unwrap();
    assert_ne!(second.expose(), first.expose());
    assert!(!store.verify(first.expose()).unwrap());
    assert!(store.verify(second.expose()).unwrap());
}
