//! TLS over any byte stream: the client side to upstreams, the server side of the MITM listener.
//!
//! Roots are Mozilla's (as in Node) plus the file `NODE_EXTRA_CA_CERTS` names.

use std::cell::RefCell;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{CertificateError, ClientConfig, RootCertStore, ServerConfig};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use super::io::BoxIo;
use super::net::unbracket;
use crate::error::{Error, Result, errno_code};
use crate::{console_warn, env};

/// Options of an outgoing connection (the sample's `tlsOptions`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TlsOptions {
    /// PEM of the CAs to trust instead of the default ones. Tests only.
    pub ca: Option<String>,
}

/// ring rather than aws-lc-rs: it builds for musl with nothing but a C compiler. What rustls holds against it is
/// the missing post-quantum key exchange; no upstream here requires one.
#[expect(deprecated, reason = "deprecated only for want of post-quantum algorithms, see above")]
fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

thread_local! {
    /// One client configuration for the process: it also holds the session tickets.
    static DEFAULT_CLIENT: RefCell<Option<Arc<ClientConfig>>> = const { RefCell::new(None) };
}

fn default_client() -> Result<Arc<ClientConfig>> {
    if let Some(config) = DEFAULT_CLIENT.with_borrow(Clone::clone) {
        return Ok(config);
    }
    let mut roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    if let Some(path) = env::var("NODE_EXTRA_CA_CERTS").filter(|p| !p.is_empty()) {
        match std::fs::read(&path) {
            Ok(pem) => {
                roots.add_parsable_certificates(CertificateDer::pem_slice_iter(&pem).flatten());
            }
            Err(err) => console_warn!(
                "Warning: Ignoring extra certs from `{path}`, load failed: {}",
                Error::fs("open", &path, &err).message
            ),
        }
    }
    let config = client_config(roots)?;
    DEFAULT_CLIENT.set(Some(config.clone()));
    Ok(config)
}

fn client_config(roots: RootCertStore) -> Result<Arc<ClientConfig>> {
    let mut config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::new(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    // Only HTTP/1.1 is spoken upstream (see upstream_fetch.rs for why not h2).
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

#[cfg(test)]
pub(crate) fn client_config_for_tests(roots: RootCertStore) -> ClientConfig {
    Arc::unwrap_or_clone(client_config(roots).expect("a client configuration"))
}

/// `tls.connect({ socket, servername })`: complete a handshake over an open stream.
pub async fn connect(io: BoxIo, server_name: &str, options: &TlsOptions) -> Result<BoxIo> {
    let config = match &options.ca {
        None => default_client()?,
        Some(pem) => {
            let mut roots = RootCertStore::empty();
            roots.add_parsable_certificates(CertificateDer::pem_slice_iter(pem.as_bytes()).flatten());
            client_config(roots)?
        }
    };
    let name = ServerName::try_from(unbracket(server_name).to_string())
        .map_err(|_| Error::coded("ERR_INVALID_ARG_VALUE", format!("Invalid server name: {server_name}")))?;
    match TlsConnector::from(config).connect(name, io).await {
        Ok(stream) => Ok(Box::new(TlsIo { stream })),
        Err(err) => Err(handshake_error(&err, server_name)),
    }
}

/// A failed handshake with the code and text Node (OpenSSL) has for it, where the sample or an operator reads it.
fn handshake_error(err: &io::Error, host: &str) -> Error {
    if let Some(tls) = err.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>()) {
        return match tls {
            rustls::Error::InvalidCertificate(reason) => match reason {
                CertificateError::UnknownIssuer => {
                    Error::coded("UNABLE_TO_VERIFY_LEAF_SIGNATURE", "unable to verify the first certificate")
                }
                CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
                    Error::coded("CERT_HAS_EXPIRED", "certificate has expired")
                }
                CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
                    Error::coded("CERT_NOT_YET_VALID", "certificate is not yet valid")
                }
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => Error::coded(
                    "ERR_TLS_CERT_ALTNAME_INVALID",
                    format!("Hostname/IP does not match certificate's altnames: {host} is not in the cert's altnames"),
                ),
                other => Error::coded("CERT_INVALID", format!("invalid certificate: {other}")),
            },
            other => Error::coded("ERR_SSL_PROTOCOL_ERROR", format!("TLS handshake failed: {other}")),
        };
    }
    if err.kind() == io::ErrorKind::UnexpectedEof {
        return Error::coded(
            "ECONNRESET",
            "Client network socket disconnected before secure TLS connection was established",
        );
    }
    if err.raw_os_error().is_some() {
        return Error::syscall("read", err);
    }
    Error::coded(errno_code(err), err.to_string())
}

/// The server side: a PEM chain and key, and the protocols to offer, most wanted first.
pub fn server_config(cert_pem: &str, key_pem: &str, alpn: &[&str]) -> Result<Arc<ServerConfig>> {
    let certs = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| Error::new(format!("bad certificate PEM: {e}")))?;
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).map_err(|e| Error::new(format!("bad key PEM: {e}")))?;
    let mut config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::new(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| Error::new(e.to_string()))?;
    config.alpn_protocols = alpn.iter().map(|p| p.as_bytes().to_vec()).collect();
    Ok(Arc::new(config))
}

/// A finished server handshake.
pub struct Accepted {
    pub io: BoxIo,
    /// The protocol the client and the server agreed on, `h2` or `http/1.1`.
    pub alpn: Option<String>,
    /// The name the client asked for (SNI).
    pub server_name: Option<String>,
}

/// Complete a TLS handshake as the server.
pub async fn accept(io: BoxIo, config: Arc<ServerConfig>) -> Result<Accepted> {
    let stream = TlsAcceptor::from(config).accept(io).await?;
    let session = stream.get_ref().1;
    let alpn = session.alpn_protocol().map(|p| String::from_utf8_lossy(p).into_owned());
    let server_name = session.server_name().map(str::to_string);
    Ok(Accepted { io: Box::new(TlsIo { stream }), alpn, server_name })
}

/// A TLS stream on which a peer that closes without `close_notify` reads as a plain end, as it does in Node.
/// Truncation is still caught above, by HTTP's own framing.
struct TlsIo<S> {
    stream: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for TlsIo<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.stream).poll_read(cx, buf) {
            Poll::Ready(Err(err)) if err.kind() == io::ErrorKind::UnexpectedEof => Poll::Ready(Ok(())),
            other => other,
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for TlsIo<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}
