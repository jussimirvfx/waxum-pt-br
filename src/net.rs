use std::time::Duration;

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use anyhow::{anyhow, bail, Context};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use percent_encoding::percent_decode_str;
use rand::{rngs::OsRng, RngCore};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use url::Url;
use whatsapp_rust_tokio_transport::{BoxedStream, StreamDialer, TokioWebSocketTransportFactory};
use whatsapp_rust_ureq_http_client::UreqHttpClient;

pub fn build_http_client() -> UreqHttpClient {
    for key in ["WA_PROXY", "HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        if let Ok(value) = std::env::var(key) {
            let proxy = value.trim();
            if proxy.is_empty() {
                continue;
            }
            return match build_proxied_agent(proxy) {
                Ok(agent) => UreqHttpClient::with_agent(agent),
                Err(_) => {
                    tracing::warn!("Invalid global HTTP proxy; using default HTTP client");
                    UreqHttpClient::new()
                }
            };
        }
    }
    UreqHttpClient::new()
}

fn build_proxied_agent(url: &str) -> anyhow::Result<ureq::Agent> {
    let proxy = ureq::Proxy::new(url).map_err(|_| anyhow!("Invalid HTTP proxy"))?;
    let config = ureq::config::Config::builder()
        .proxy(Some(proxy))
        .input_buffer_size(16 * 1024)
        .output_buffer_size(16 * 1024)
        .max_idle_connections(3)
        .max_idle_connections_per_host(2)
        .build();
    Ok(config.into())
}

pub(crate) fn parse_session_proxy(raw: &str) -> anyhow::Result<Url> {
    let invalid = || anyhow!("Informe a URL de um proxy HTTP CONNECT, com host e porta.");
    if raw.len() > 2048 || !raw.starts_with("http://") || raw.chars().any(char::is_whitespace) {
        return Err(invalid());
    }
    let url = Url::parse(raw).map_err(|_| invalid())?;
    if url.host().is_none() || url.port_or_known_default() == Some(0) || url.path() != "/"
        || url.query().is_some() || url.fragment().is_some()
        || (url.username().is_empty() && url.password().is_some())
    {
        return Err(invalid());
    }
    for part in [Some(url.username()), url.password()].into_iter().flatten() {
        if percent_decode_str(part).any(|b| b.is_ascii_control()) {
            return Err(invalid());
        }
    }
    Ok(url)
}

fn proxy_cipher() -> anyhow::Result<Aes256Gcm> {
    let secret = std::env::var("JWT_SECRET").ok().filter(|s| !s.trim().is_empty())
        .context("Proxy por sessão requer JWT_SECRET estável no servidor")?;
    let mut digest = Sha256::new();
    digest.update(b"waxum/session-proxy/v1\0");
    digest.update(secret.as_bytes());
    Aes256Gcm::new_from_slice(&digest.finalize())
        .map_err(|_| anyhow!("Não foi possível preparar a chave do proxy"))
}

pub(crate) fn encrypt_session_proxy(session_id: &str, url: &Url) -> anyhow::Result<String> {
    let mut nonce = [0; 12];
    OsRng.fill_bytes(&mut nonce);
    let encrypted = proxy_cipher()?
        .encrypt(Nonce::from_slice(&nonce), Payload { msg: url.as_str().as_bytes(), aad: session_id.as_bytes() })
        .map_err(|_| anyhow!("Não foi possível proteger a configuração do proxy"))?;
    Ok(STANDARD.encode([nonce.as_slice(), encrypted.as_slice()].concat()))
}

fn decrypt_session_proxy(session_id: &str, value: &str) -> anyhow::Result<Url> {
    let failed = || anyhow!("Não foi possível ler a configuração do proxy desta sessão");
    let bytes = STANDARD.decode(value).map_err(|_| failed())?;
    if bytes.len() < 28 {
        return Err(failed());
    }
    let (nonce, encrypted) = bytes.split_at(12);
    let plaintext = proxy_cipher()?
        .decrypt(Nonce::from_slice(nonce), Payload { msg: encrypted, aad: session_id.as_bytes() })
        .map_err(|_| failed())?;
    parse_session_proxy(std::str::from_utf8(&plaintext).map_err(|_| failed())?)
}

#[derive(serde::Serialize)]
pub(crate) struct SessionProxyEndpoint {
    address: String,
    authenticated: bool,
}

impl From<&Url> for SessionProxyEndpoint {
    fn from(url: &Url) -> Self {
        Self {
            address: url.origin().ascii_serialization(),
            authenticated: !url.username().is_empty(),
        }
    }
}

pub(crate) fn session_proxy_endpoint(
    session_id: &str,
    value: &str,
) -> anyhow::Result<SessionProxyEndpoint> {
    let url = decrypt_session_proxy(session_id, value)?;
    Ok(SessionProxyEndpoint::from(&url))
}

async fn proxy_addresses(proxy: &Url) -> anyhow::Result<Vec<std::net::SocketAddr>> {
    let host = proxy.host_str().context("Proxy sem host")?.trim_matches(['[', ']']);
    let port = proxy.port_or_known_default().context("Proxy sem porta")?;
    let addresses: Vec<_> = tokio::time::timeout(Duration::from_secs(5), tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| anyhow!("Tempo limite ao resolver o proxy"))?
        .map_err(|_| anyhow!("Não foi possível resolver o proxy"))?
        .collect();
    if addresses.is_empty() || addresses.iter().any(|addr| !crate::net_guard::is_globally_routable(addr.ip())) {
        bail!("O proxy precisa apontar para um endereço público");
    }
    Ok(addresses)
}

pub(crate) async fn check_session_proxy(proxy: &Url) -> anyhow::Result<()> {
    build_proxied_agent(proxy.as_str())?;
    proxy_addresses(proxy).await?;
    Ok(())
}

pub(crate) async fn session_clients(
    manager: &crate::db::session::SessionManager,
    session_id: &str,
) -> anyhow::Result<(TokioWebSocketTransportFactory, UreqHttpClient)> {
    let transport = TokioWebSocketTransportFactory::new();
    let Some(value) = manager.session_proxy(session_id).await? else {
        return Ok((transport, build_http_client()));
    };
    let proxy = decrypt_session_proxy(session_id, &value)?;
    let mut http_proxy = proxy.clone();
    // Pin the HTTP proxy address to the public IP we checked, just as the dialer
    // checks the resolved socket address before each WebSocket connection.
    let addr = proxy_addresses(&proxy).await?[0];
    http_proxy.set_ip_host(addr.ip()).map_err(|_| anyhow!("Proxy sem endereço válido"))?;
    let http_client = UreqHttpClient::with_agent(build_proxied_agent(http_proxy.as_str())?);
    Ok((transport.with_dialer(HttpConnect(proxy)), http_client))
}

struct HttpConnect(Url);

#[async_trait]
impl StreamDialer for HttpConnect {
    async fn dial(&self, host: &str, port: u16) -> anyhow::Result<BoxedStream> {
        let addresses = proxy_addresses(&self.0).await?;
        let mut socket = TcpStream::connect(addresses.as_slice())
            .await
            .map_err(|_| anyhow!("Não foi possível conectar ao proxy"))?;
        connect_tunnel(&mut socket, &self.0, host, port).await?;
        Ok(Box::new(socket))
    }
}

async fn connect_tunnel(socket: &mut TcpStream, proxy: &Url, host: &str, port: u16) -> anyhow::Result<()> {
    let authority = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if !proxy.username().is_empty() {
        let username = percent_decode_str(proxy.username()).decode_utf8()?;
        let password = percent_decode_str(proxy.password().unwrap_or_default()).decode_utf8()?;
        let auth = STANDARD.encode(format!("{username}:{password}"));
        request.push_str(&format!("Proxy-Authorization: Basic {auth}\r\n"));
    }
    request.push_str("\r\n");
    socket.write_all(request.as_bytes()).await.context("Falha ao abrir túnel no proxy")?;

    // Keep reading bounded and do not consume bytes beyond the CONNECT response.
    let mut response = Vec::with_capacity(512);
    for _ in 0..8192 {
        response.push(socket.read_u8().await.context("Resposta incompleta do proxy")?);
        if response.ends_with(b"\r\n\r\n") {
            let status = response.split(|b| *b == b'\n').next().unwrap_or_default();
            let mut fields = status.split(|b| *b == b' ');
            match (fields.next(), fields.next()) {
                (Some(b"HTTP/1.0" | b"HTTP/1.1"), Some(b"200")) => return Ok(()),
                (_, Some(b"407")) => bail!("O proxy recusou a autenticação"),
                _ => bail!("O proxy recusou o túnel HTTP CONNECT"),
            }
        }
    }
    bail!("Resposta HTTP CONNECT do proxy excedeu o limite")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn proxy_url_rejects_other_protocols_and_embedded_controls() {
        for raw in [
            "socks5://proxy.example:1080",
            "http://proxy.example:0",
            "http://user:%0a@proxy.example:3128",
            "http://proxy.example:3128/?password=bad",
        ] {
            assert!(parse_session_proxy(raw).is_err());
        }
        assert!(parse_session_proxy("http://user:se%40cret@proxy.example:3128").is_ok());
    }

    #[tokio::test]
    async fn connect_tunnels_websocket_traffic_and_checks_proxy_auth() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            while !received.ends_with(b"\r\n\r\n") {
                received.push(stream.read_u8().await.unwrap());
                assert!(received.len() <= 1024);
            }
            let expected = format!(
                "CONNECT web.whatsapp.com:443 HTTP/1.1\r\nHost: web.whatsapp.com:443\r\nProxy-Authorization: Basic {}\r\n\r\n",
                STANDARD.encode("user:se@cret")
            );
            assert_eq!(received, expected.as_bytes());
            stream.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\ntunnel").await.unwrap();
        });
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let proxy = parse_session_proxy("http://user:se%40cret@proxy.example:3128").unwrap();
        connect_tunnel(&mut stream, &proxy, "web.whatsapp.com", 443).await.unwrap();
        let mut data = [0; 6];
        stream.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"tunnel");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn connect_stops_when_proxy_rejects_authentication() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            while !received.ends_with(b"\r\n\r\n") {
                received.push(stream.read_u8().await.unwrap());
                assert!(received.len() <= 1024);
            }
            stream.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n").await.unwrap();
        });
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let proxy = parse_session_proxy("http://proxy.example:3128").unwrap();
        let error = connect_tunnel(&mut stream, &proxy, "web.whatsapp.com", 443).await.unwrap_err();
        assert_eq!(error.to_string(), "O proxy recusou a autenticação");
        server.await.unwrap();
    }
}
