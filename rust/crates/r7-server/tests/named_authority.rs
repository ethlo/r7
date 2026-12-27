//! What `SSL_CERT_FILE` names reaches the connector every upstream uses. The connector is set
//! once for a process, so this file holds one test.

use std::sync::Arc;

use r7_server::tls;
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

/// An authority: its certificate in PEM, and what it signs with.
fn authority() -> (String, Issuer<'static, KeyPair>) {
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(Vec::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let pem = params.self_signed(&key).unwrap().pem();
    (pem, Issuer::new(params, key))
}

/// Whether the gateway's connector accepts a certificate for localhost signed by `issuer`.
async fn accepted(issuer: &Issuer<'static, KeyPair>) -> bool {
    let key = KeyPair::generate().unwrap();
    let params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    let cert = params.signed_by(&key, issuer).unwrap().der().clone();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        TlsAcceptor::from(Arc::new(config)).accept(socket).await.is_ok()
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let client = tls::handshake(tls::connector(), "localhost", stream).await;
    assert_eq!(server.await.unwrap(), client.is_ok(), "both ends agree");
    client.is_ok()
}

#[tokio::test]
async fn upstreams_are_trusted_by_the_named_authority_alone() {
    let (pem, named) = authority();
    let (_, other) = authority();
    let file = std::env::temp_dir().join(format!("r7-named-authority-{}.pem", std::process::id()));
    std::fs::write(&file, pem).unwrap();
    let env = |name: &str| (name == tls::FILE_VARIABLE).then(|| file.to_str().unwrap().to_owned());
    tls::trust_named(&env).unwrap();
    std::fs::remove_file(&file).unwrap();
    assert!(accepted(&named).await);
    assert!(!accepted(&other).await);
}
