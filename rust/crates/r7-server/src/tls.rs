//! TLS to `https` targets: the certificate chain checked against the Mozilla root set, or the
//! authorities `SSL_CERT_FILE` and `SSL_CERT_DIR` name in its place, and the certificate must
//! name the target's host. HTTP/1.1 only.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

/// The variables OpenSSL, curl and most else read the trusted authorities' certificates by: a
/// file of them in PEM, and directories of such files.
pub const FILE_VARIABLE: &str = "SSL_CERT_FILE";
pub const DIR_VARIABLE: &str = "SSL_CERT_DIR";

static CONNECTOR: OnceLock<TlsConnector> = OnceLock::new();

/// Has every upstream trust the authorities the environment names, if it names any. Before the
/// first use of [`connector`]. `Err` when they cannot all be read: a gateway that trusts fewer
/// than it was told to fails later, and further from the cause.
pub fn trust_named(env: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    let set = |name: &str| env(name).filter(|value| !value.is_empty());
    let (file, dirs) = (set(FILE_VARIABLE), set(DIR_VARIABLE));
    if file.is_none() && dirs.is_none() {
        return Ok(());
    }
    let named: Vec<String> = [(FILE_VARIABLE, &file), (DIR_VARIABLE, &dirs)]
        .iter()
        .filter_map(|(name, value)| value.as_ref().map(|value| format!("{name}={value}")))
        .collect();
    let named = named.join(" ");
    let (roots, passed_over) = roots(file.as_deref(), dirs.as_deref()).map_err(|e| format!("{named}: {e}"))?;
    tracing::info!(
        "https upstreams are trusted by the {} certificates of {named} alone",
        roots.len()
    );
    if passed_over > 0 {
        tracing::warn!("{named}: {passed_over} certificates cannot be an authority's and are not trusted");
    }
    let _ = CONNECTOR.set(with_roots(roots));
    Ok(())
}

/// The authorities in `file` and in `dirs`, a list as `PATH` is one, and how many of the
/// certificates there cannot be used as one. Each place has at least one that can.
fn roots(file: Option<&str>, dirs: Option<&str>) -> Result<(rustls::RootCertStore, usize), String> {
    let mut roots = rustls::RootCertStore::empty();
    let mut passed_over = 0;
    let files = file.map(|file| (Some(Path::new(file)), None));
    let dirs: Vec<_> = dirs
        .map(|dirs| {
            std::env::split_paths(dirs)
                .filter(|dir| !dir.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default();
    for (file, dir) in files
        .into_iter()
        .chain(dirs.iter().map(|dir| (None, Some(dir.as_path()))))
    {
        let read = rustls_native_certs::load_certs_from_paths(file, dir);
        if let Some(e) = read.errors.first() {
            return Err(e.to_string());
        }
        let (added, unusable) = roots.add_parsable_certificates(read.certs);
        if added == 0 {
            let place = file.or(dir).unwrap_or(Path::new("")).display();
            return Err(format!("no certificate of an authority in {place}"));
        }
        passed_over += unusable;
    }
    if roots.is_empty() {
        return Err("no file or directory is named".to_owned());
    }
    Ok((roots, passed_over))
}

/// The connector every upstream uses, built on first use.
pub fn connector() -> &'static TlsConnector {
    CONNECTOR.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        with_roots(roots)
    })
}

/// A connector trusting `roots` only.
pub fn with_roots(roots: rustls::RootCertStore) -> TlsConnector {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map(|b| b.with_root_certificates(roots).with_no_client_auth())
        .unwrap_or_else(|e| panic!("the TLS defaults are valid: {e}"));
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    TlsConnector::from(Arc::new(config))
}

/// The handshake with `host` (a name, or an IP address with IPv6 brackets stripped), which the
/// certificate must name; also its server name indication when it is a name.
pub async fn handshake(
    connector: &TlsConnector,
    host: &str,
    stream: TcpStream,
) -> std::io::Result<TlsStream<TcpStream>> {
    let name =
        ServerName::try_from(host.to_owned()).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    connector.connect(name, stream).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn authority() -> String {
        let key = rcgen::KeyPair::generate().expect("a key");
        let mut params = rcgen::CertificateParams::new(Vec::new()).expect("parameters");
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.self_signed(&key).expect("a certificate").pem()
    }

    #[test]
    fn authorities_are_read_from_a_file_and_directories() {
        let dir = std::env::temp_dir().join(format!("r7-authorities-{}", std::process::id()));
        let (one, two) = (dir.join("one"), dir.join("two"));
        for dir in [&one, &two] {
            std::fs::create_dir_all(dir).expect("made");
        }
        let path = |path: &Path| path.to_str().expect("UTF-8").to_owned();
        let file = dir.join("file.pem");
        std::fs::write(&file, authority() + &authority()).expect("written");
        std::fs::write(one.join("a.pem"), authority()).expect("written");
        std::fs::write(two.join("b.crt"), authority()).expect("written");
        let dirs = format!("{}:{}", path(&one), path(&two));

        let count = |file: Option<&str>, dirs: Option<&str>| roots(file, dirs).map(|(roots, _)| roots.len());
        let file = path(&file);
        assert_eq!(count(Some(&file), None), Ok(2));
        assert_eq!(count(None, Some(&dirs)), Ok(2));
        assert_eq!(count(Some(&file), Some(&dirs)), Ok(4));

        let empty = path(&dir.join("empty.pem"));
        std::fs::write(&empty, "").expect("written");
        assert!(count(Some(&empty), None).is_err());
        assert!(count(Some(&empty), Some(&dirs)).is_err(), "beside others too");
        let bare = dir.join("bare");
        std::fs::create_dir(&bare).expect("made");
        let refused = count(None, Some(&format!("{dirs}:{}", path(&bare)))).expect_err("refused");
        assert!(refused.ends_with("/bare"), "{refused}");
        assert_eq!(count(None, Some(&format!(":{dirs}:"))), Ok(2));
        assert!(count(None, Some(":")).is_err());
        let missing = path(&dir.join("missing.pem"));
        assert!(count(Some(&missing), Some(&dirs)).is_err());
        let env = |name: &str| (name == FILE_VARIABLE).then(|| missing.clone());
        let refused = trust_named(&env).expect_err("refused");
        assert!(refused.starts_with(&format!("SSL_CERT_FILE={missing}: ")), "{refused}");
        assert_eq!(trust_named(&|_| Some(String::new())), Ok(()));
        std::fs::remove_dir_all(&dir).expect("removed");
    }
}
