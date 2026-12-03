//! Direct sync: device to device over QUIC (`docs/direct-sync.md`, `docs/api.md` "Direct sync").
//!
//! - Each device listens on UDP (default port [`DEFAULT_PORT`], any free port if taken) and
//!   announces itself on the local network with mDNS.
//! - TLS 1.3 with the device key: the server certificate is made from the device's ed25519 key
//!   and the requester checks the handshake signature against the public key the web app listed
//!   (pinned, no certificate authority). The requester proves who it is by signing a value
//!   exported from that TLS session, so neither side can be impersonated or replayed.
//! - A device only serves a file when the request carries a ticket signed by the web app that
//!   names it as an allowed sender, and the bytes are checked (size + sha256) on arrival.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::api::{DirectPeer, DirectTicket};
use crate::crypto::DeviceKey;

/// ALPN protocol id; a peer speaking anything else is refused during the handshake.
pub const ALPN: &[u8] = b"classets-direct/1";
/// mDNS service type devices announce on the local network.
pub const SERVICE: &str = "_classets._udp.local.";
/// Preferred UDP port (any free port is used when it is taken).
pub const DEFAULT_PORT: u16 = 47811;

const EXPORT_LABEL: &[u8] = b"classets-direct proof";
const MAX_LINE: u64 = 16 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
/// mDNS sightings older than this are ignored.
const SEEN_FRESH: Duration = Duration::from_secs(10 * 60);

/// Why a direct transfer didn't happen.
#[derive(Debug, thiserror::Error)]
pub enum DirectError {
    /// No listed device answered with the file; the text is the last reason seen.
    #[error("no device that has this file is reachable ({0})")]
    NoPeer(String),
    #[error("bad ticket: {0}")]
    Ticket(String),
    #[error("setup: {0}")]
    Setup(String),
    #[error("local I/O: {0}")]
    Io(#[from] std::io::Error),
}

/// The signed claims inside a ticket (base64 JSON from `POST /direct/ticket`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Claims {
    pub v: u32,
    pub from: String,
    pub from_key: String,
    pub version_id: i64,
    pub sha256: String,
    pub size: u64,
    pub serve: Vec<String>,
    pub exp: i64,
}

impl Claims {
    /// Decodes the claims without checking the signature (the requester trusts its own server).
    pub fn decode(ticket_b64: &str) -> Result<Self, DirectError> {
        let raw = B64
            .decode(ticket_b64)
            .map_err(|e| DirectError::Ticket(e.to_string()))?;
        serde_json::from_slice(&raw).map_err(|e| DirectError::Ticket(e.to_string()))
    }

    /// Checks the server signature and decodes.
    pub fn verify(
        server_key: &[u8; 32],
        ticket_b64: &str,
        sig_b64: &str,
    ) -> Result<Self, DirectError> {
        let raw = B64
            .decode(ticket_b64)
            .map_err(|e| DirectError::Ticket(e.to_string()))?;
        let sig = B64
            .decode(sig_b64)
            .map_err(|e| DirectError::Ticket(e.to_string()))?;
        let sig = Signature::from_slice(&sig).map_err(|e| DirectError::Ticket(e.to_string()))?;
        VerifyingKey::from_bytes(server_key)
            .map_err(|e| DirectError::Ticket(e.to_string()))?
            .verify(&raw, &sig)
            .map_err(|_| DirectError::Ticket("bad server signature".into()))?;
        serde_json::from_slice(&raw).map_err(|e| DirectError::Ticket(e.to_string()))
    }
}

#[derive(Serialize, Deserialize)]
struct Request {
    ticket: String,
    sig: String,
    /// base64 signature by the requester's device key over the TLS exporter value.
    proof: String,
}

#[derive(Serialize, Deserialize)]
struct Reply {
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// A file a peer handed over.
#[derive(Debug, Clone, PartialEq)]
pub struct Fetched {
    pub from_device_id: String,
    pub sha256: String,
    pub size: u64,
}

/// Where this device's copy of a file is (`sha256` → path + expected size), for serving.
pub trait FileSource {
    fn find(&self, sha256: &str, size: u64) -> Option<PathBuf>;
}

impl<F: Fn(&str, u64) -> Option<PathBuf>> FileSource for F {
    fn find(&self, sha256: &str, size: u64) -> Option<PathBuf> {
        self(sha256, size)
    }
}

/// mDNS sightings: device id → addresses and when they were seen.
type Seen = HashMap<String, (Vec<SocketAddr>, Instant)>;

/// This device's direct-sync endpoint: listens for peers and fetches from them.
pub struct DirectNode {
    endpoint: quinn::Endpoint,
    device_id: String,
    key: DeviceKey,
    server_key: Mutex<Option<[u8; 32]>>,
    seen: Arc<Mutex<Seen>>,
    mdns: Option<mdns_sd::ServiceDaemon>,
}

impl std::fmt::Debug for DirectNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectNode")
            .field("device_id", &self.device_id)
            .field("port", &self.port())
            .finish_non_exhaustive()
    }
}

impl Drop for DirectNode {
    fn drop(&mut self) {
        self.endpoint.close(0u32.into(), b"bye");
        if let Some(d) = &self.mdns {
            let _ = d.shutdown();
        }
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// PKCS#8 v1 wrapping of an ed25519 seed (RFC 8410).
fn pkcs8(seed: &[u8; 32]) -> Vec<u8> {
    let mut der = vec![
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    der.extend_from_slice(seed);
    der
}

fn server_config(key: &DeviceKey) -> Result<quinn::ServerConfig, DirectError> {
    let setup = |e: &dyn std::fmt::Display| DirectError::Setup(e.to_string());
    let der = pkcs8(&key.seed());
    let kp = rcgen::KeyPair::try_from(der.as_slice()).map_err(|e| setup(&e))?;
    let cert = rcgen::CertificateParams::new(vec!["classets".into()])
        .map_err(|e| setup(&e))?
        .self_signed(&kp)
        .map_err(|e| setup(&e))?;
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| setup(&e))?
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der)),
        )
        .map_err(|e| setup(&e))?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).map_err(|e| setup(&e))?;
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    cfg.transport_config(Arc::new(transport()));
    Ok(cfg)
}

fn transport() -> quinn::TransportConfig {
    let mut t = quinn::TransportConfig::default();
    t.max_idle_timeout(Some(
        Duration::from_secs(30)
            .try_into()
            .expect("valid idle timeout"),
    ));
    t.keep_alive_interval(Some(Duration::from_secs(10)));
    t
}

fn client_config(peer_key: [u8; 32]) -> Result<quinn::ClientConfig, DirectError> {
    let setup = |e: &dyn std::fmt::Display| DirectError::Setup(e.to_string());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| setup(&e))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned(peer_key)))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(|e| setup(&e))?;
    let mut cfg = quinn::ClientConfig::new(Arc::new(crypto));
    cfg.transport_config(Arc::new(transport()));
    Ok(cfg)
}

/// Accepts the server only if it signs the TLS handshake with the pinned device key.
/// The certificate's contents are not trusted at all; the signature is checked against the key
/// the web app listed for that device.
#[derive(Debug)]
struct Pinned([u8; 32]);

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 is not allowed".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        _cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let bad = || rustls::Error::General("peer is not the expected device".into());
        if dss.scheme != SignatureScheme::ED25519 {
            return Err(bad());
        }
        let vk = VerifyingKey::from_bytes(&self.0).map_err(|_| bad())?;
        let sig = Signature::from_slice(dss.signature()).map_err(|_| bad())?;
        vk.verify(message, &sig).map_err(|_| bad())?;
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

fn key32(b64: &str) -> Option<[u8; 32]> {
    B64.decode(b64.trim()).ok()?.try_into().ok()
}

fn exporter(conn: &quinn::Connection) -> Result<[u8; 32], DirectError> {
    let mut out = [0u8; 32];
    conn.export_keying_material(&mut out, EXPORT_LABEL, &[])
        .map_err(|_| DirectError::Setup("TLS exporter unavailable".into()))?;
    Ok(out)
}

/// This machine's IPv4 addresses that peers on the same network can reach.
pub fn local_addresses() -> Vec<IpAddr> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback())
        .map(|i| i.ip())
        .filter(|ip| match ip {
            IpAddr::V4(v4) => !v4.is_link_local() && !v4.is_unspecified(),
            IpAddr::V6(_) => false,
        })
        .take(8)
        .collect()
}

/// Reads one `\n`-ended line a byte at a time, so the file bytes after it stay in the stream.
async fn read_line(r: &mut (impl tokio::io::AsyncRead + Unpin)) -> std::io::Result<String> {
    let mut line = Vec::new();
    loop {
        let mut b = [0u8; 1];
        if r.read(&mut b).await? == 0 || b[0] == b'\n' {
            break;
        }
        line.push(b[0]);
        if line.len() as u64 >= MAX_LINE {
            return Err(std::io::Error::other("line too long"));
        }
    }
    String::from_utf8(line).map_err(std::io::Error::other)
}

impl DirectNode {
    /// Binds the UDP socket (preferred port, else any) and starts the mDNS announcement.
    /// `bind_ip` is normally `0.0.0.0`; tests use `127.0.0.1` and skip mDNS with `mdns = false`.
    pub fn start(
        device_id: &str,
        key: DeviceKey,
        bind_ip: IpAddr,
        mdns: bool,
    ) -> Result<Self, DirectError> {
        let cfg = server_config(&key)?;
        let endpoint = quinn::Endpoint::server(cfg.clone(), SocketAddr::new(bind_ip, DEFAULT_PORT))
            .or_else(|_| quinn::Endpoint::server(cfg, SocketAddr::new(bind_ip, 0)))?;
        let node = Self {
            endpoint,
            device_id: device_id.to_string(),
            key,
            server_key: Mutex::new(None),
            seen: Arc::new(Mutex::new(HashMap::new())),
            mdns: if mdns {
                mdns_sd::ServiceDaemon::new().ok()
            } else {
                None
            },
        };
        node.announce();
        Ok(node)
    }

    /// The UDP port peers should use.
    pub fn port(&self) -> u16 {
        self.endpoint.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    /// Remembers the web app's ticket key (from `/direct/hello` or `/direct/ticket`).
    pub fn set_server_key(&self, b64: &str) {
        if let Some(k) = key32(b64) {
            *self.server_key.lock().unwrap_or_else(|e| e.into_inner()) = Some(k);
        }
    }

    /// True when mDNS saw any other Classets device recently (worth trying direct first).
    pub fn has_nearby_peer(&self) -> bool {
        let seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        seen.iter()
            .any(|(id, (_, at))| id != &self.device_id && at.elapsed() < SEEN_FRESH)
    }

    fn announce(&self) {
        let Some(daemon) = &self.mdns else { return };
        let ips: Vec<IpAddr> = local_addresses();
        if ips.is_empty() {
            return;
        }
        let host = format!(
            "classets-{}.local.",
            &self.device_id[..self.device_id.len().min(8)]
        );
        if let Ok(info) = mdns_sd::ServiceInfo::new(
            SERVICE,
            &self.device_id,
            &host,
            ips.as_slice(),
            self.port(),
            &[("d", self.device_id.as_str())][..],
        ) {
            let _ = daemon.register(info);
        }
    }

    /// Runs until dropped: answers peers and keeps the mDNS sightings fresh. Never returns
    /// on its own; a failed peer only ends that peer's connection.
    pub async fn serve(&self, files: &impl FileSource) {
        let browse = async {
            let Some(rx) = self.mdns.as_ref().and_then(|d| d.browse(SERVICE).ok()) else {
                return std::future::pending::<()>().await;
            };
            while let Ok(ev) = rx.recv_async().await {
                if let mdns_sd::ServiceEvent::ServiceResolved(info) = ev {
                    let Some(id) = info.get_property_val_str("d").map(str::to_string) else {
                        continue;
                    };
                    let addrs: Vec<SocketAddr> = info
                        .get_addresses()
                        .iter()
                        .map(|ip| SocketAddr::new(ip.to_ip_addr(), info.get_port()))
                        .filter(|a| a.is_ipv4())
                        .collect();
                    self.seen
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(id, (addrs, Instant::now()));
                }
            }
            std::future::pending::<()>().await
        };
        let accept = async {
            let mut running = FuturesUnordered::new();
            loop {
                tokio::select! {
                    incoming = self.endpoint.accept() => {
                        let Some(incoming) = incoming else { return };
                        running.push(async move {
                            if let Ok(conn) = incoming.await {
                                let _ = self.answer(conn, files).await;
                            }
                        });
                    }
                    Some(()) = running.next(), if !running.is_empty() => {}
                }
            }
        };
        tokio::select! {
            _ = browse => {}
            _ = accept => {}
        }
    }

    /// One incoming connection: check the request, send the file or a refusal.
    async fn answer(
        &self,
        conn: quinn::Connection,
        files: &impl FileSource,
    ) -> Result<(), DirectError> {
        let (mut send, mut recv) = conn
            .accept_bi()
            .await
            .map_err(|e| DirectError::Setup(e.to_string()))?;
        let line = read_line(&mut recv).await?;
        let reply = |error: &str| Reply {
            ok: false,
            size: None,
            error: Some(error.into()),
        };
        let checked: Result<(Claims, PathBuf), Reply> = (|| {
            let req: Request = serde_json::from_str(line.trim()).map_err(|_| reply("denied"))?;
            let server_key = (*self.server_key.lock().unwrap_or_else(|e| e.into_inner()))
                .ok_or_else(|| reply("denied"))?;
            let claims =
                Claims::verify(&server_key, &req.ticket, &req.sig).map_err(|_| reply("denied"))?;
            if claims.v != 1
                || claims.exp < chrono::Utc::now().timestamp()
                || !claims.serve.iter().any(|d| d == &self.device_id)
            {
                return Err(reply("denied"));
            }
            // The requester proves it holds the key the ticket was issued to, on this connection.
            let from_key = key32(&claims.from_key).ok_or_else(|| reply("denied"))?;
            let proof = B64.decode(&req.proof).map_err(|_| reply("denied"))?;
            let proof = Signature::from_slice(&proof).map_err(|_| reply("denied"))?;
            let ekm = exporter(&conn).map_err(|_| reply("denied"))?;
            VerifyingKey::from_bytes(&from_key)
                .map_err(|_| reply("denied"))?
                .verify(&ekm, &proof)
                .map_err(|_| reply("denied"))?;
            let path = files
                .find(&claims.sha256, claims.size)
                .ok_or_else(|| reply("not_found"))?;
            Ok((claims, path))
        })();
        match checked {
            Err(r) => {
                send.write_all(
                    format!("{}\n", serde_json::to_string(&r).unwrap_or_default()).as_bytes(),
                )
                .await
                .map_err(std::io::Error::other)?;
            }
            Ok((claims, path)) => {
                let mut file = tokio::fs::File::open(&path).await?;
                if file.metadata().await?.len() != claims.size {
                    let r = reply("not_found");
                    send.write_all(
                        format!("{}\n", serde_json::to_string(&r).unwrap_or_default()).as_bytes(),
                    )
                    .await
                    .map_err(std::io::Error::other)?;
                } else {
                    let ok = Reply {
                        ok: true,
                        size: Some(claims.size),
                        error: None,
                    };
                    send.write_all(
                        format!("{}\n", serde_json::to_string(&ok).unwrap_or_default()).as_bytes(),
                    )
                    .await
                    .map_err(std::io::Error::other)?;
                    tokio::io::copy(&mut (&mut file).take(claims.size), &mut send).await?;
                }
            }
        }
        let _ = send.finish();
        // Let the peer read everything before the connection goes away.
        let _ = tokio::time::timeout(Duration::from_secs(30), conn.closed()).await;
        Ok(())
    }

    /// Where to try `peer`: fresh mDNS sightings first, then what it told the web app.
    fn candidates(&self, peer: &DirectPeer) -> Vec<SocketAddr> {
        let mut out: Vec<SocketAddr> = Vec::new();
        if let Some((addrs, at)) = self
            .seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&peer.device_id)
            && at.elapsed() < SEEN_FRESH
        {
            out.extend(addrs.iter().copied());
        }
        for a in &peer.addresses {
            if let Ok(ip) = a.parse::<IpAddr>() {
                let sa = SocketAddr::new(ip, peer.port);
                if !out.contains(&sa) {
                    out.push(sa);
                }
            }
        }
        out
    }

    /// Fetches the ticket's file from the first peer that has it, into `dest` (via a temp file
    /// next to it). The size and sha256 are checked before `dest` is replaced.
    pub async fn fetch(&self, t: &DirectTicket, dest: &Path) -> Result<Fetched, DirectError> {
        self.set_server_key(&t.server_key);
        let claims = Claims::decode(&t.ticket)?;
        let mut last = "no device that has it is running".to_string();
        for peer in &t.peers {
            let Some(pk) = key32(&peer.public_key) else {
                continue;
            };
            for addr in self.candidates(peer) {
                match self.fetch_from(pk, addr, t, &claims, dest).await {
                    Ok(got) => {
                        return Ok(Fetched {
                            from_device_id: peer.device_id.clone(),
                            sha256: got,
                            size: claims.size,
                        });
                    }
                    Err(e) => last = format!("{} at {addr}: {e}", peer.name),
                }
            }
        }
        Err(DirectError::NoPeer(last))
    }

    async fn fetch_from(
        &self,
        peer_key: [u8; 32],
        addr: SocketAddr,
        t: &DirectTicket,
        claims: &Claims,
        dest: &Path,
    ) -> Result<String, DirectError> {
        let net = |e: &dyn std::fmt::Display| DirectError::Setup(e.to_string());
        let connecting = self
            .endpoint
            .connect_with(client_config(peer_key)?, addr, "classets")
            .map_err(|e| net(&e))?;
        let conn = tokio::time::timeout(CONNECT_TIMEOUT, connecting)
            .await
            .map_err(|e| net(&e))?
            .map_err(|e| net(&e))?;
        let result = async {
            let proof = self.key.sign_b64(&exporter(&conn)?);
            let (mut send, mut recv) = conn.open_bi().await.map_err(|e| net(&e))?;
            let req = Request {
                ticket: t.ticket.clone(),
                sig: t.sig.clone(),
                proof,
            };
            send.write_all(
                format!("{}\n", serde_json::to_string(&req).unwrap_or_default()).as_bytes(),
            )
            .await
            .map_err(|e| net(&e))?;
            let _ = send.finish();
            let header = read_line(&mut recv).await?;
            let reply: Reply = serde_json::from_str(header.trim()).map_err(|e| net(&e))?;
            if !reply.ok || reply.size != Some(claims.size) {
                return Err(DirectError::Setup(
                    reply.error.unwrap_or_else(|| "refused".into()),
                ));
            }
            receive(&mut recv, claims, dest).await
        }
        .await;
        conn.close(0u32.into(), b"done");
        result
    }
}

/// Streams exactly `claims.size` bytes into a temp file, checks the hash, renames into `dest`.
async fn receive(
    recv: &mut quinn::RecvStream,
    claims: &Claims,
    dest: &Path,
) -> Result<String, DirectError> {
    let dir = dest
        .parent()
        .ok_or_else(|| DirectError::Setup("destination has no parent".into()))?;
    tokio::fs::create_dir_all(dir).await?;
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // `.tmp` keeps the partial file out of scans (rules::DEFAULT_SKIP).
    let tmp = dir.join(format!(".{name}.classets-{}.tmp", crate::random_hex(6)));
    let result = async {
        let mut file = tokio::fs::File::create(&tmp).await?;
        let mut hasher = Sha256::new();
        let mut left = claims.size;
        let mut buf = vec![0u8; 64 * 1024];
        while left > 0 {
            let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
            let n = recv
                .read(&mut buf[..want])
                .await
                .map_err(std::io::Error::other)?;
            let Some(n) = n.filter(|n| *n > 0) else {
                return Err(DirectError::Setup("peer stopped early".into()));
            };
            hasher.update(&buf[..n]);
            file.write_all(&buf[..n]).await?;
            left -= n as u64;
        }
        file.flush().await?;
        file.sync_all().await?;
        drop(file);
        let got = hex::encode(hasher.finalize());
        if !got.eq_ignore_ascii_case(&claims.sha256) {
            return Err(DirectError::Setup(
                "bytes don't match the expected hash".into(),
            ));
        }
        tokio::fs::rename(&tmp, dest).await?;
        Ok(got)
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

/// `0.0.0.0`, for [`DirectNode::start`].
pub const ANY: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{DirectPeer, DirectTicket};

    struct Server(DeviceKey);

    impl Server {
        fn ticket(
            &self,
            from: &DirectNode,
            claims: Claims,
            peers: Vec<DirectPeer>,
        ) -> DirectTicket {
            let raw = serde_json::to_vec(&claims).unwrap();
            DirectTicket {
                ticket: B64.encode(&raw),
                sig: self.0.sign_b64(&raw),
                server_key: self.0.public_key_b64(),
                peers,
            }
            .tap(|_| from.set_server_key(&self.0.public_key_b64()))
        }
    }

    trait Tap: Sized {
        fn tap(self, f: impl FnOnce(&Self)) -> Self {
            f(&self);
            self
        }
    }
    impl<T> Tap for T {}

    fn node(id: &str) -> (DirectNode, DeviceKey) {
        let key = DeviceKey::generate();
        (
            DirectNode::start(id, key.clone(), IpAddr::V4(Ipv4Addr::LOCALHOST), false).unwrap(),
            key,
        )
    }

    fn peer(id: &str, key: &DeviceKey, n: &DirectNode) -> DirectPeer {
        DirectPeer {
            device_id: id.into(),
            name: id.into(),
            public_key: key.public_key_b64(),
            port: n.port(),
            addresses: vec!["127.0.0.1".into()],
        }
    }

    #[tokio::test]
    async fn moves_a_file_and_refuses_everything_else() {
        let server = Server(DeviceKey::generate());
        let (a, a_key) = node("dev-a");
        let (b, b_key) = node("dev-b");
        let (c, c_key) = node("dev-c");
        a.set_server_key(&server.0.public_key_b64());

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("shoot.cr3");
        let body = b"raw bytes from the studio".repeat(5000);
        std::fs::write(&src, &body).unwrap();
        let sha = hex::encode(Sha256::digest(&body));
        let files = {
            let (sha, src) = (sha.clone(), src.clone());
            move |want: &str, size: u64| {
                (want == sha && size == body.len() as u64).then(|| src.clone())
            }
        };

        let claims = |from: &str, key: &DeviceKey, serve: &[&str], exp: i64| Claims {
            v: 1,
            from: from.into(),
            from_key: key.public_key_b64(),
            version_id: 7,
            sha256: sha.clone(),
            size: 25 * 5000,
            serve: serve.iter().map(|s| s.to_string()).collect(),
            exp,
        };
        let later = chrono::Utc::now().timestamp() + 600;

        let serving = a.serve(&files);
        let checks = async {
            // 1. The happy path.
            let t = server.ticket(
                &b,
                claims("dev-b", &b_key, &["dev-a"], later),
                vec![peer("dev-a", &a_key, &a)],
            );
            let dest = dir.path().join("got/shoot.cr3");
            let got = b.fetch(&t, &dest).await.expect("direct fetch");
            assert_eq!(got.from_device_id, "dev-a");
            assert_eq!(std::fs::read(&dest).unwrap().len(), 125_000);

            // 2. A ticket that doesn't name the serving device.
            let t = server.ticket(
                &b,
                claims("dev-b", &b_key, &["dev-x"], later),
                vec![peer("dev-a", &a_key, &a)],
            );
            assert!(b.fetch(&t, &dir.path().join("n2")).await.is_err());

            // 3. An expired ticket.
            let t = server.ticket(
                &b,
                claims("dev-b", &b_key, &["dev-a"], 1),
                vec![peer("dev-a", &a_key, &a)],
            );
            assert!(b.fetch(&t, &dir.path().join("n3")).await.is_err());

            // 4. Device C replays B's ticket: its proof is signed with the wrong key.
            let t = server.ticket(
                &c,
                claims("dev-b", &b_key, &["dev-a"], later),
                vec![peer("dev-a", &a_key, &a)],
            );
            assert!(c.fetch(&t, &dir.path().join("n4")).await.is_err());
            let _ = c_key;

            // 5. Someone else answers at A's address: the pinned key doesn't match.
            let impostor = DeviceKey::generate();
            let mut p = peer("dev-a", &a_key, &a);
            p.public_key = impostor.public_key_b64();
            let t = server.ticket(&b, claims("dev-b", &b_key, &["dev-a"], later), vec![p]);
            assert!(b.fetch(&t, &dir.path().join("n5")).await.is_err());

            // 6. A ticket not signed by the web app.
            let forger = Server(DeviceKey::generate());
            let mut t = forger.ticket(
                &b,
                claims("dev-b", &b_key, &["dev-a"], later),
                vec![peer("dev-a", &a_key, &a)],
            );
            t.server_key = server.0.public_key_b64();
            b.set_server_key(&server.0.public_key_b64());
            assert!(b.fetch(&t, &dir.path().join("n6")).await.is_err());

            // 7. Wrong hash: A has nothing with it.
            let mut cl = claims("dev-b", &b_key, &["dev-a"], later);
            cl.sha256 = "00".repeat(32);
            let t = server.ticket(&b, cl, vec![peer("dev-a", &a_key, &a)]);
            assert!(b.fetch(&t, &dir.path().join("n7")).await.is_err());
            for n in ["n2", "n3", "n4", "n5", "n6", "n7"] {
                assert!(!dir.path().join(n).exists());
            }
        };
        tokio::select! {
            _ = serving => panic!("serve returned"),
            _ = checks => {}
        }
    }
}
