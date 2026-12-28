//! What HTTPS trusts: the built-in list, the computer's certificates and `SSL_CERT_FILE`/`_DIR`.

use std::path::Path;
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use rustls::pki_types::CertificateDer;
use rustls::{ClientConfig, RootCertStore};
use x509_parser::prelude::{FromDer, X509Certificate, X509Version};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos::trusted_certs as system_certs;

const CERT_FILE: &str = "SSL_CERT_FILE";
const CERT_DIR: &str = "SSL_CERT_DIR";
// Well inside the startup check's 5s; past it, the slow source is left out.
const LOAD_LIMIT: Duration = Duration::from_secs(2);

struct Trust {
    config: Arc<ClientConfig>,
    /// Why `SSL_CERT_FILE` added nothing, when it is set.
    unusable_file: Option<String>,
}

type Loaded = Result<Vec<CertificateDer<'static>>, String>;
type Source = Box<dyn FnOnce() -> Loaded + Send>;

/// Loads the certificates at the first handshake, so no other command pays for them.
pub(crate) struct Connector;

impl ureq::TlsConnector for Connector {
    fn connect(
        &self,
        dns_name: &str,
        io: Box<dyn ureq::ReadWrite>,
    ) -> Result<Box<dyn ureq::ReadWrite>, ureq::Error> {
        ureq::TlsConnector::connect(&trust().config, dns_name, io)
    }
}

/// Why the server's certificate was refused, when that is what failed.
pub(crate) fn rejection(error: &ureq::Error) -> Option<&rustls::CertificateError> {
    let io = std::error::Error::source(error)?.downcast_ref::<std::io::Error>()?;
    match io.get_ref()?.downcast_ref::<rustls::Error>()? {
        rustls::Error::InvalidCertificate(why) => Some(why),
        _ => None,
    }
}

/// What to tell someone whose server certificate no trusted authority signed.
pub(crate) fn untrusted_help(error: &ureq::Error) -> Option<String> {
    if *rejection(error)? != rustls::CertificateError::UnknownIssuer {
        return None;
    }
    let mut help = format!(
        "The server's certificate isn't trusted.\n\
         A company proxy that inspects HTTPS traffic can cause this.\n\n\
         To fix it, install your company's certificate on this computer,\n\
         or set {CERT_FILE} to a PEM file that has it."
    );
    if let Some(why) = &trust().unusable_file {
        help += &format!("\n\n{why}");
    }
    Some(help)
}

fn trust() -> &'static Trust {
    static TRUST: OnceLock<Trust> = OnceLock::new();
    TRUST.get_or_init(load)
}

fn load() -> Trust {
    let (send, loaded) = mpsc::channel();
    // A thread each, so one that hangs can't cost the others their certificates.
    for (is_file, source) in sources() {
        let send = send.clone();
        std::thread::spawn(move || send.send((is_file, source())));
    }
    drop(send);

    let mut roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut unusable_file = cert_file().map(|path| unusable(&path, "reading it took too long"));
    let deadline = Instant::now() + LOAD_LIMIT;
    while let Ok((is_file, result)) =
        loaded.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        // Only the file's own result says whether it can be used.
        if is_file {
            unusable_file = result.as_ref().err().cloned();
        }
        let certs = result.unwrap_or_default().into_iter();
        roots.add_parsable_certificates(certs.filter(is_authority));
    }

    let config =
        ClientConfig::builder_with_provider(rustls::crypto::ring::default_provider().into())
            .with_protocol_versions(&[&rustls::version::TLS12, &rustls::version::TLS13])
            .expect("ring supports TLS 1.2 and 1.3")
            .with_root_certificates(roots)
            .with_no_client_auth();
    Trust {
        config: Arc::new(config),
        unusable_file,
    }
}

/// Whether a certificate may vouch for TLS servers; rustls takes any root it is given as able to.
fn is_authority(cert: &CertificateDer<'_>) -> bool {
    let Ok((_, cert)) = X509Certificate::from_der(cert) else {
        return false;
    };
    // Version 1 can't say it is an authority, and self-made server certificates often use it.
    cert.version() == X509Version::V3
        && cert.is_ca()
        && cert.validity().is_valid()
        && cert
            .key_usage()
            .is_ok_and(|usage| usage.is_none_or(|usage| usage.value.key_cert_sign()))
        && cert
            .extended_key_usage()
            .is_ok_and(|usage| usage.is_none_or(|usage| usage.value.any || usage.value.server_auth))
}

fn cert_file() -> Option<std::path::PathBuf> {
    std::env::var_os(CERT_FILE)
        .filter(|value| !value.is_empty())
        .map(Into::into)
}

fn unusable(path: &Path, why: &str) -> String {
    format!(
        "{CERT_FILE} is set to {}, but it can't be used: {why}",
        path.display()
    )
}

/// Each place to load from, and whether it is `SSL_CERT_FILE`.
fn sources() -> Vec<(bool, Source)> {
    // `system_certs`, as `load_native_certs` skips the OS store when `SSL_CERT_FILE` or `_DIR` is set.
    let mut sources: Vec<(bool, Source)> = vec![(false, Box::new(|| Ok(system_certs())))];
    if let Some(path) = cert_file() {
        let read = move || read_cert_file(&path).map_err(|why| unusable(&path, &why));
        sources.push((true, Box::new(read)));
    }
    let dirs = std::env::var_os(CERT_DIR).unwrap_or_default();
    for dir in std::env::split_paths(&dirs).filter(|dir| !dir.as_os_str().is_empty()) {
        let read = move || Ok(rustls_native_certs::load_certs_from_paths(None, Some(&dir)).certs);
        sources.push((false, Box::new(read)));
    }
    sources
}

fn read_cert_file(path: &Path) -> Loaded {
    // Reading a directory, pipe or device can loop or block forever.
    if !std::fs::metadata(path)
        .map_err(|e| e.to_string())?
        .is_file()
    {
        return Err("it is not a file".into());
    }
    std::fs::File::open(path).map_err(|e| e.to_string())?;
    let certs = rustls_native_certs::load_certs_from_paths(Some(path), None).certs;
    let (usable, _) = RootCertStore::empty().add_parsable_certificates(certs.iter().cloned());
    if usable == 0 {
        return Err("it holds no certificate in PEM format".into());
    }
    if !certs.iter().any(is_authority) {
        return Err("none of its certificates is a valid certificate authority".into());
    }
    Ok(certs)
}

/// The current user's Root store, which includes the machine's, less what either distrusts.
#[cfg(windows)]
fn system_certs() -> Vec<CertificateDer<'static>> {
    use schannel::cert_context::ValidUses;
    use schannel::cert_store::{CertStore, CertStoreBuilder};
    use std::collections::HashSet;
    const SERVER_AUTH: &str = "1.3.6.1.5.5.7.3.1";

    // Read-only, or Windows refuses the machine's store to anyone but an administrator.
    let mut read_only = CertStoreBuilder::new();
    read_only.read_only();
    let (Ok(store), Ok(user), Ok(machine)) = (
        CertStore::open_current_user("ROOT"),
        read_only.open_current_user("Disallowed"),
        read_only.open_local_machine("Disallowed"),
    ) else {
        return Vec::new();
    };
    let distrusted: HashSet<Vec<u8>> = user
        .certs()
        .chain(machine.certs())
        .map(|cert| cert.to_der().to_vec())
        .collect();
    store
        .certs()
        .filter(|cert| !distrusted.contains(cert.to_der()))
        .filter(|cert| cert.is_time_valid().unwrap_or(false))
        .filter(|cert| match cert.valid_uses() {
            Ok(ValidUses::All) => true,
            Ok(ValidUses::Oids(oids)) => oids.iter().any(|oid| oid == SERVER_AUTH),
            Err(_) => false,
        })
        .map(|cert| CertificateDer::from(cert.to_der().to_vec()))
        .collect()
}

/// The distribution's bundle and certificate directories.
#[cfg(not(any(target_os = "macos", windows)))]
fn system_certs() -> Vec<CertificateDer<'static>> {
    if std::env::var_os(CERT_FILE).is_none() && std::env::var_os(CERT_DIR).is_none() {
        return rustls_native_certs::load_native_certs().certs;
    }
    openssl_probe::candidate_cert_dirs()
        .flat_map(|dir| rustls_native_certs::load_certs_from_paths(None, Some(dir)).certs)
        .collect()
}
