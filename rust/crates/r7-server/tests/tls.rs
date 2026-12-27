//! TLS to https targets: verified chain and host name.

use std::sync::Arc;
use std::time::{Duration, Instant};

use http_body_util::BodyExt;
use r7_server::body;
use r7_server::tls;
use r7_server::upstream::{ConnectError, Options, Upstream};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

/// A TLS target on localhost with a certificate for `name`; returns its port and the certificate.
async fn tls_target(name: &str) -> (u16, CertificateDer<'static>) {
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec![name.to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let der = cert.der().clone();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![der.clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut stream) = acceptor.accept(socket).await else {
                    return;
                };
                let mut buffer = [0u8; 4096];
                let mut head = Vec::new();
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buffer[..n]),
                    }
                }
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecure")
                    .await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (port, der)
}

fn options() -> Options {
    Options {
        read_timeout: Duration::from_secs(2),
        connect_timeout: Duration::from_secs(2),
        idle_ttl: Duration::from_secs(2),
        max_connections_per_target: 2,
        max_queue_per_target: 2,
        max_request_time: Duration::from_secs(2),
        preserve_host: false,
    }
}

fn trusting(cert: CertificateDer<'static>) -> tokio_rustls::TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).unwrap();
    tls::with_roots(roots)
}

async fn get(upstream: &Upstream, connector: &tokio_rustls::TlsConnector) -> Result<String, ConnectError> {
    let target = &upstream.targets()[0];
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut conn = target.connect_with(&upstream.options, deadline, connector).await?;
    let request = hyper::Request::get("/")
        .header("Host", target.address.host_header.as_str())
        .body(body::empty())
        .unwrap();
    let response = conn.sender.send_request(request).await.unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn a_trusted_certificate_naming_the_host_is_accepted() {
    let (port, cert) = tls_target("localhost").await;
    let upstream = Upstream::new(options(), &[format!("https://localhost:{port}")], true).unwrap();
    assert_eq!(get(&upstream, &trusting(cert)).await.unwrap(), "secure");
}

#[tokio::test]
async fn a_certificate_outside_the_trust_store_is_refused() {
    let (port, _) = tls_target("localhost").await;
    let upstream = Upstream::new(options(), &[format!("https://localhost:{port}")], true).unwrap();
    assert!(matches!(
        get(&upstream, tls::connector()).await,
        Err(ConnectError::Other(_))
    ));
}

#[tokio::test]
async fn a_certificate_for_another_host_is_refused() {
    let (port, cert) = tls_target("other.example.com").await;
    let upstream = Upstream::new(options(), &[format!("https://localhost:{port}")], true).unwrap();
    assert!(matches!(
        get(&upstream, &trusting(cert)).await,
        Err(ConnectError::Other(_))
    ));
}
