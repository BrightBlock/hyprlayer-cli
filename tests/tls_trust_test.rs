//! GitHub behind a proxy that re-signs HTTPS with a private CA (issue #39).
//! Each run leaves a transcript in `target/e2e/tls-trust/`.

mod common;
use common::*;

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, date_time_ymd,
};
use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wait_timeout::ChildExt;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const REPO: &str = "BrightBlock/hyprlayer-cli";
const ASSET_HOST: &str = "release-assets.githubusercontent.com";

#[derive(Clone, Copy)]
enum Fault {
    None,
    WrongHost,
    Expired,
}

struct Ca {
    pem: String,
    der: Vec<u8>,
    issuer: Issuer<'static, KeyPair>,
}

/// Made at run time, so no private key is ever committed.
fn ca() -> Ca {
    let ca = IsCa::Ca(BasicConstraints::Unconstrained);
    signer(ca, &[KeyUsagePurpose::KeyCertSign], None)
}

/// A certificate whose key signs others, whether or not it says it may.
fn signer(is_ca: IsCa, key_usages: &[KeyUsagePurpose], parent: Option<&Ca>) -> Ca {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = is_ca;
    params.key_usages = key_usages.to_vec();
    params
        .distinguished_name
        .push(DnType::CommonName, "hyprlayer test company CA");
    let key = KeyPair::generate().unwrap();
    let cert = match parent {
        Some(parent) => params.signed_by(&key, &parent.issuer).unwrap(),
        None => params.self_signed(&key).unwrap(),
    };
    Ca {
        pem: cert.pem(),
        der: cert.der().to_vec(),
        issuer: Issuer::new(params, key),
    }
}

/// A CONNECT proxy that answers as GitHub itself, so nothing leaves this machine.
struct Proxy {
    port: u16,
    ca: Arc<Ca>,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Proxy {
    fn start(fault: Fault) -> Self {
        Self::signed_by(ca(), fault)
    }

    fn signed_by(ca: Ca, fault: Fault) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let ca = Arc::new(ca);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (signer, log) = (Arc::clone(&ca), Arc::clone(&seen));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (signer, log) = (Arc::clone(&signer), Arc::clone(&log));
                std::thread::spawn(move || tunnel(stream, &signer, fault, &log));
            }
        });
        Self { port, ca, seen }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

fn headers(stream: &mut impl Read) -> std::io::Result<String> {
    let mut lines = BufReader::new(stream).lines();
    let first = lines.next().unwrap_or(Ok(String::new()))?;
    for line in lines {
        if line?.is_empty() {
            break;
        }
    }
    Ok(first)
}

fn tunnel(mut stream: TcpStream, ca: &Ca, fault: Fault, seen: &Mutex<Vec<String>>) -> Option<()> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let connect = headers(&mut stream).ok()?;
    let host = connect
        .strip_prefix("CONNECT ")?
        .split(':')
        .next()?
        .to_string();
    seen.lock().unwrap().push(format!("CONNECT {host}"));
    stream
        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
        .ok()?;

    let name = match fault {
        Fault::WrongHost => "example.com".to_string(),
        _ => host.clone(),
    };
    let mut params = CertificateParams::new(vec![name]).ok()?;
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    if let Fault::Expired = fault {
        params.not_before = date_time_ymd(2000, 1, 1);
        params.not_after = date_time_ymd(2001, 1, 1);
    }
    let key = KeyPair::generate().ok()?;
    let leaf = params.signed_by(&key, &ca.issuer).ok()?;
    let config =
        ServerConfig::builder_with_provider(rustls::crypto::ring::default_provider().into())
            .with_safe_default_protocol_versions()
            .ok()?
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            )
            .ok()?;
    let mut tls = StreamOwned::new(ServerConnection::new(Arc::new(config)).ok()?, stream);

    let request = headers(&mut tls).ok()?;
    let mut words = request.split(' ');
    let (method, target) = (words.next()?, words.next()?);
    // ureq sends the whole URL through a tunnel, as to a plain HTTP proxy.
    let path = target
        .strip_prefix(&format!("https://{host}"))
        .unwrap_or(target);
    seen.lock().unwrap().push(format!("{method} {host}{path}"));
    let (status, location, body) = answer(&host, path);
    let mut head = format!(
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(location) = location {
        head += &format!("Location: {location}\r\n");
    }
    tls.write_all(format!("{head}\r\n").as_bytes()).ok()?;
    if method != "HEAD" {
        tls.write_all(&body).ok()?;
    }
    tls.conn.send_close_notify();
    tls.flush().ok()
}

fn answer(host: &str, path: &str) -> (u16, Option<String>, Vec<u8>) {
    let download = format!("/{REPO}/releases/download/v{VERSION}/");
    if path == format!("/{REPO}/releases/latest") {
        let tag = format!("https://github.com/{REPO}/releases/tag/v99.0.0");
        return (302, Some(tag), Vec::new());
    }
    if path == format!("{download}SHA256SUMS") {
        let listed = sums(bundles().iter().map(|(n, b)| (n.as_str(), b.as_slice())));
        return (200, None, listed.into_bytes());
    }
    for (name, bytes) in bundles() {
        // GitHub sends assets on to another host, which needs trusting too.
        if path == format!("{download}{name}") {
            return (
                302,
                Some(format!("https://{ASSET_HOST}/{name}")),
                Vec::new(),
            );
        }
        if host == ASSET_HOST && path == format!("/{name}") {
            return (200, None, bytes.clone());
        }
    }
    (404, None, b"Not Found".to_vec())
}

struct Run {
    ok: bool,
    stdout: String,
    stderr: String,
    home: tempfile::TempDir,
}

/// Runs `args` in a throwaway home, with only `proxy` to reach GitHub by.
fn run(proxy: &Proxy, case: &str, args: &[&str], envs: &[(&str, &Path)]) -> Run {
    let (home, path) = isolated_dirs();
    let config = path.join("config.json");
    let settings = serde_json::json!({
        "version": 4,
        "disableUpdateCheck": true,
        "telemetry": {
            "mode": "off",
            "installationId": "deadbeef-dead-beef-dead-beefdeadbeef",
            "deviceSalt": "00000000000000000000000000000000",
            "apiKeySource": "default",
            "lastFlush": 0,
            "lastConfigRefresh": 0,
            "lastEnrollmentCheck": 9_999_999_999u64,
        }
    });
    std::fs::write(&config, settings.to_string()).unwrap();

    let mut cmd = Command::new(hyprlayer_bin());
    isolate(&mut cmd, &path).args(args);
    if args[0] == "ai" {
        cmd.arg("--config-file").arg(&config);
    }
    for var in ["HTTP_PROXY", "ALL_PROXY", "NO_PROXY", "HTTPS_PROXY"] {
        cmd.env_remove(var).env_remove(var.to_lowercase());
    }
    cmd.env("HTTPS_PROXY", proxy.url())
        .env("HYPRLAYER_INSTALL_METHOD", "windows-installer")
        .env("HYPRLAYER_DISABLE_BACKGROUND_FLUSH", "1")
        .env_remove("HYPRLAYER_TEST_GITHUB_PORT")
        .env_remove("SSL_CERT_FILE")
        .env_remove("SSL_CERT_DIR")
        .envs(envs.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    if child
        .wait_timeout(Duration::from_secs(60))
        .unwrap()
        .is_none()
    {
        child.kill().unwrap();
        panic!("{case}: hyprlayer hung");
    }
    let output = child.wait_with_output().unwrap();
    let run = Run {
        ok: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        home,
    };

    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/e2e/tls-trust");
    std::fs::create_dir_all(&dir).unwrap();
    let set: String = envs
        .iter()
        .map(|(name, value)| format!("{name}={} ", value.display()))
        .collect();
    let transcript = format!(
        "$ HTTPS_PROXY={} {set}hyprlayer {}\n{}\n\n-- proxy saw\n{}\n\n-- stdout\n{}\n-- stderr\n{}",
        proxy.url(),
        args.join(" "),
        output.status,
        proxy.seen().join("\n"),
        run.stdout,
        run.stderr
    );
    std::fs::write(
        dir.join(format!("{}.txt", case.replace(' ', "-"))),
        transcript,
    )
    .unwrap();
    run
}

const REINSTALL: &[&str] = &["ai", "reinstall"];
const CHECK: &[&str] = &["self-update", "--check"];
const UNTRUSTED: [&str; 3] = [
    "server's certificate isn't trusted",
    "A company proxy that inspects HTTPS traffic can cause this",
    "set SSL_CERT_FILE to a PEM file that has it",
];
const UNUSABLE: &str = "SSL_CERT_FILE is set to";

fn file(dir: &Path, name: &str, body: impl AsRef<[u8]>) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    path
}

#[track_caller]
fn assert_both_work(proxy: &Proxy, case: &str, envs: &[(&str, &Path)]) {
    let install = run(proxy, &format!("{case} reinstall"), REINSTALL, envs);
    assert!(install.ok, "{}\n{}", install.stdout, install.stderr);
    let skill = install
        .home
        .path()
        .join(".claude/skills/code_review/SKILL.md");
    assert!(skill.is_file(), "{}", install.stdout);

    let check = run(proxy, &format!("{case} check"), CHECK, envs);
    assert!(check.ok, "{}", check.stderr);
    assert!(check.stdout.contains("→ 99.0.0"), "{}", check.stdout);
}

#[track_caller]
fn assert_both_refuse(proxy: &Proxy, case: &str, envs: &[(&str, &Path)]) -> [String; 2] {
    [("reinstall", REINSTALL), ("check", CHECK)].map(|(what, args)| {
        let run = run(proxy, &format!("{case} {what}"), args, envs);
        assert!(!run.ok, "{case}: {}", run.stdout);
        assert!(!run.stderr.contains("panicked"), "{}", run.stderr);
        assert!(!run.home.path().join(".claude").exists(), "{case}");
        run.stderr
    })
}

#[test]
fn a_company_ca_in_ssl_cert_file_is_trusted() {
    let proxy = Proxy::start(Fault::None);
    let dir = tempfile::tempdir().unwrap();
    let pem = file(dir.path(), "company.pem", &proxy.ca.pem);

    assert_both_work(&proxy, "ca file", &[("SSL_CERT_FILE", &pem)]);

    let seen = proxy.seen();
    for host in ["github.com", ASSET_HOST] {
        assert!(seen.contains(&format!("CONNECT {host}")), "{seen:?}");
    }
}

#[test]
fn a_company_ca_in_ssl_cert_dir_is_trusted() {
    let proxy = Proxy::start(Fault::None);
    let dir = tempfile::tempdir().unwrap();
    file(dir.path(), "company.pem", &proxy.ca.pem);
    file(dir.path(), "notes.txt", "not a certificate");

    assert_both_work(&proxy, "ca dir", &[("SSL_CERT_DIR", dir.path())]);
}

#[test]
fn bad_entries_beside_the_company_ca_are_skipped() {
    let proxy = Proxy::start(Fault::None);
    let dir = tempfile::tempdir().unwrap();
    let block = |body| format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----\n");
    let mixed = format!(
        "junk\n{}{}{}-----BEGIN CERTIFICATE-----\nAAAA\n",
        block("!!! not base64 !!!"),
        block("bm90IGEgY2VydGlmaWNhdGU="),
        proxy.ca.pem
    );
    let pem = file(dir.path(), "mixed.pem", mixed);
    let missing = dir.path().join("no-such-dir");

    assert_both_work(
        &proxy,
        "ca mixed",
        &[("SSL_CERT_FILE", &pem), ("SSL_CERT_DIR", &missing)],
    );
}

#[test]
fn without_the_ca_the_error_names_the_fix() {
    let proxy = Proxy::start(Fault::None);
    for stderr in assert_both_refuse(&proxy, "no ca", &[]) {
        for part in UNTRUSTED {
            assert!(stderr.contains(part), "wanted {part:?}: {stderr}");
        }
        assert!(!stderr.contains(UNUSABLE), "{stderr}");
    }
}

#[test]
fn an_unusable_ssl_cert_file_is_reported() {
    let proxy = Proxy::start(Fault::None);
    let dir = tempfile::tempdir().unwrap();
    #[allow(unused_mut)]
    let mut cases = vec![
        ("missing", dir.path().join("no-such.pem")),
        ("empty", file(dir.path(), "empty.pem", "")),
        (
            "garbage",
            file(dir.path(), "garbage.pem", "<html>Sign in</html>"),
        ),
        ("der", file(dir.path(), "company.der", &proxy.ca.der)),
        ("directory", dir.path().to_path_buf()),
    ];
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let unreadable = file(dir.path(), "unreadable.pem", &proxy.ca.pem);
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o0)).unwrap();
        // Root reads it anyway.
        if std::fs::File::open(&unreadable).is_err() {
            cases.push(("unreadable", unreadable));
        }
        let fifo = dir.path().join("fifo.pem");
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        cases.push(("fifo", fifo));
        cases.push(("endless", PathBuf::from("/dev/zero")));
    }

    for (case, path) in cases {
        let case = format!("bad file {case}");
        for stderr in assert_both_refuse(&proxy, &case, &[("SSL_CERT_FILE", &path)]) {
            assert!(stderr.contains(UNTRUSTED[0]), "{case}: {stderr}");
            assert!(stderr.contains(UNUSABLE), "{case}: {stderr}");
        }
    }
}

#[test]
fn only_an_authority_can_vouch_for_a_server() {
    let ca = || IsCa::Ca(BasicConstraints::Unconstrained);
    let signs = KeyUsagePurpose::KeyCertSign;
    for (case, not_ca) in [
        ("says no", signer(IsCa::ExplicitNoCa, &[], None)),
        ("says nothing", signer(IsCa::NoCa, &[], None)),
        (
            "may not sign",
            signer(ca(), &[KeyUsagePurpose::DigitalSignature], None),
        ),
    ] {
        let proxy = Proxy::signed_by(not_ca, Fault::None);
        let dir = tempfile::tempdir().unwrap();
        let pem = file(dir.path(), "server.pem", &proxy.ca.pem);

        let case = format!("not a ca {case}");
        for stderr in
            assert_both_refuse(&proxy, &format!("{case} file"), &[("SSL_CERT_FILE", &pem)])
        {
            assert!(stderr.contains(UNTRUSTED[0]), "{case}: {stderr}");
            assert!(stderr.contains(UNUSABLE), "{case}: {stderr}");
            assert!(stderr.contains("certificate authority"), "{case}: {stderr}");
        }
        assert_both_refuse(
            &proxy,
            &format!("{case} dir"),
            &[("SSL_CERT_DIR", dir.path())],
        );
    }

    let root = signer(ca(), std::slice::from_ref(&signs), None);
    let intermediate = signer(ca(), &[signs], Some(&root));
    let proxy = Proxy::signed_by(intermediate, Fault::None);
    let dir = tempfile::tempdir().unwrap();
    let server = signer(IsCa::ExplicitNoCa, &[], None);
    let mixed = format!("{}{}", server.pem, proxy.ca.pem);
    let pem = file(dir.path(), "mixed.pem", mixed);
    assert_both_work(&proxy, "ca intermediate", &[("SSL_CERT_FILE", &pem)]);
}

#[test]
fn another_companys_ca_is_not_enough() {
    let proxy = Proxy::start(Fault::None);
    let dir = tempfile::tempdir().unwrap();
    let pem = file(dir.path(), "other.pem", ca().pem);

    for stderr in assert_both_refuse(&proxy, "wrong ca", &[("SSL_CERT_FILE", &pem)]) {
        assert!(!stderr.contains(UNUSABLE), "{stderr}");
    }
}

#[test]
fn hostname_and_expiry_stay_strict_and_no_proxy_is_blamed() {
    for (case, fault, why) in [
        ("wrong host", Fault::WrongHost, "not valid for"),
        ("expired", Fault::Expired, "expired"),
    ] {
        let proxy = Proxy::start(fault);
        let dir = tempfile::tempdir().unwrap();
        let pem = file(dir.path(), "company.pem", &proxy.ca.pem);

        for stderr in assert_both_refuse(&proxy, case, &[("SSL_CERT_FILE", &pem)]) {
            assert!(stderr.to_lowercase().contains(why), "{case}: {stderr}");
            assert!(!stderr.to_lowercase().contains("proxy"), "{case}: {stderr}");
            assert!(!stderr.contains("SSL_CERT_FILE"), "{case}: {stderr}");
        }
    }
}

/// For checking an installed `hyprlayer` by hand:
/// `cargo test --test tls_trust_test -- --ignored --nocapture`
#[test]
#[ignore = "serves until stopped"]
fn serve_for_a_manual_check() {
    let proxy = Proxy::start(Fault::None);
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/e2e/tls-trust");
    std::fs::create_dir_all(&dir).unwrap();
    let pem = file(&dir, "manual-ca.pem", &proxy.ca.pem);
    println!("HTTPS_PROXY={}\nCA={}", proxy.url(), pem.display());
    std::thread::sleep(Duration::from_secs(30 * 60));
}
