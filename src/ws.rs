//! Websocket connections to MeshCentral: the control channel and every relay
//! tunnel go through [`connect`], so one setting decides how all of them check
//! the server's certificate.
//!
//! Normally the certificate must chain to a trusted root and match the host name.
//! With `MESH_TLS_INSECURE` (per server) any certificate is accepted, for lab
//! servers with a self-signed one. The TLS handshake signature is still checked,
//! so the connection is encrypted to whoever holds the presented certificate's
//! key, but nothing proves that is the real server.

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use std::sync::{Arc, OnceLock};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Response;
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
};

pub type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Open a websocket. `insecure` skips certificate verification (see the module docs).
pub async fn connect<R>(
    req: R,
    insecure: bool,
) -> Result<(Ws, Response), tokio_tungstenite::tungstenite::Error>
where
    R: IntoClientRequest + Unpin,
{
    let connector = insecure.then(|| Connector::Rustls(insecure_config()));
    connect_async_tls_with_config(req, None, false, connector).await
}

/// A rustls client config that accepts any server certificate. Built once.
fn insecure_config() -> Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            #[allow(deprecated)] // see main.rs: ring rather than aws-lc-rs
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = ClientConfig::builder_with_provider(provider.clone())
                .with_safe_default_protocol_versions()
                .expect("ring supports the default TLS versions")
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AcceptAnyCert(provider)))
                .with_no_client_auth();
            Arc::new(config)
        })
        .clone()
}

/// Accepts every certificate, but still checks handshake signatures with the
/// provider's algorithms.
#[derive(Debug)]
struct AcceptAnyCert(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::Error;

    /// Needs a TLS server with a self-signed certificate, e.g.
    /// `meshcentral-mcp --https 127.0.0.1:18443` (`MESH_TEST_TLS_URL` overrides the URL).
    #[tokio::test]
    #[ignore]
    async fn insecure_accepts_a_self_signed_certificate() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let url = std::env::var("MESH_TEST_TLS_URL")
            .unwrap_or_else(|_| "wss://127.0.0.1:18443/control.ashx".into());
        match connect(url.as_str(), false).await {
            Err(Error::Io(e)) if e.to_string().contains("certificate") => {
                println!("verified: {e}")
            }
            other => panic!("expected a certificate error, got {:?}", other.map(|_| ())),
        }
        match connect(url.as_str(), true).await {
            Err(Error::Http(r)) => println!("insecure: past TLS, HTTP {}", r.status()),
            Ok(_) => println!("insecure: connected"),
            Err(e) => panic!("expected to get past TLS, got {e}"),
        }
    }
}
