//! Exercise the installed CLI against the same HTTP response with and without TLS.

use std::{fs, path::Path, process::Command, sync::Arc};

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::TcpListener,
};
use tokio_rustls::{TlsAcceptor, rustls::ServerConfig};

const TEST_TOKEN: &str = "synthetic-cli-test-token";
const BODY: &str = r#"{"z":1, "a":"repository"}"#;

fn test_ca(path: &Path) -> CertifiedIssuer<'static, KeyPair> {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap();
    fs::write(path, ca.pem()).unwrap();
    ca
}

fn tls_acceptor(ca: &CertifiedIssuer<'_, KeyPair>) -> TlsAcceptor {
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec!["localhost".into()])
        .unwrap()
        .signed_by(&key, ca)
        .unwrap();
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert.into()], key.into())
        .unwrap();
    TlsAcceptor::from(Arc::new(config))
}

fn ok_response() -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{BODY}",
        BODY.len()
    )
}

fn redirect(location: &str) -> String {
    format!(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
}

async fn respond(stream: impl AsyncRead + AsyncWrite + Unpin, response: &str) {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
    }
    let mut input = [0; 2];
    stream.read_exact(&mut input).await.unwrap();
    assert_eq!(&input, b"{}");
    stream.write_all(response.as_bytes()).await.unwrap();
    stream.shutdown().await.unwrap();
}

async fn server(tls: Option<TlsAcceptor>, response: String) -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            if let Some(acceptor) = &tls {
                if let Ok(stream) = acceptor.accept(socket).await {
                    respond(stream, &response).await;
                }
            } else {
                respond(socket, &response).await;
            }
        }
    });
    port
}

fn call(url: &str, ca: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_ellinden-cli"))
        .args(["--json", "call", "get_repository"])
        .env("ELLINDEN_URL", url)
        .env("ELLINDEN_TOKEN", TEST_TOKEN)
        .env("SSL_CERT_FILE", ca)
        .env_remove("SSL_CERT_DIR")
        .env("NO_PROXY", "*")
        .env("no_proxy", "*")
        .output()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn https_verifies_the_chain_and_hostname_and_preserves_http_output() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = dir.path().join("trusted.pem");
    let unrelated = dir.path().join("unrelated.pem");
    let invalid = dir.path().join("invalid.pem");
    let ca = test_ca(&trusted);
    test_ca(&unrelated);
    fs::write(
        &invalid,
        "-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----\n",
    )
    .unwrap();

    let port = server(Some(tls_acceptor(&ca)), ok_response()).await;
    let https = format!("https://localhost:{port}");
    let wrong_name = format!("https://127.0.0.1:{port}");
    let http = format!("http://127.0.0.1:{}", server(None, ok_response()).await);

    let plain = call(&http, &trusted);
    assert_eq!(plain.status.code(), Some(0), "{plain:?}");
    assert_eq!(plain.stdout, format!("{BODY}\n").as_bytes());
    assert!(plain.stderr.is_empty());
    assert_eq!(call(&http, &invalid), plain);

    for (url, roots) in [
        (&https, &unrelated),
        (&wrong_name, &trusted),
        (&https, &invalid),
    ] {
        let output = call(url, roots);
        assert_eq!(output.status.code(), Some(3), "{url} {roots:?}: {output:?}");
        assert!(output.stdout.is_empty());
        let diagnostic = String::from_utf8(output.stderr).unwrap();
        assert!(!diagnostic.is_empty());
        assert!(!diagnostic.contains(TEST_TOKEN));
        if roots == &unrelated {
            assert!(
                diagnostic.to_ascii_lowercase().contains("certificate"),
                "{diagnostic}"
            );
        }
    }
    assert_eq!(call(&https, &trusted), plain);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_redirects_follow_http_but_cannot_upgrade_to_https() {
    let dir = tempfile::tempdir().unwrap();
    let roots = dir.path().join("ca.pem");
    let ca = test_ca(&roots);
    let destination = server(None, ok_response()).await;
    let port = server(
        None,
        redirect(&format!("http://localhost:{destination}/next")),
    )
    .await;
    let output = call(&format!("http://localhost:{port}"), &roots);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stdout, format!("{BODY}\n").as_bytes());

    let destination = server(Some(tls_acceptor(&ca)), ok_response()).await;
    let port = server(
        None,
        redirect(&format!("https://localhost:{destination}/next")),
    )
    .await;
    let output = call(&format!("http://localhost:{port}"), &roots);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(output.stdout.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn https_redirects_follow_verified_https() {
    let dir = tempfile::tempdir().unwrap();
    let roots = dir.path().join("ca.pem");
    let tls = tls_acceptor(&test_ca(&roots));
    let destination = server(Some(tls.clone()), ok_response()).await;
    let port = server(
        Some(tls),
        redirect(&format!("https://localhost:{destination}/next")),
    )
    .await;
    let output = call(&format!("https://localhost:{port}"), &roots);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stdout, format!("{BODY}\n").as_bytes());
}

async fn assert_downgrade_blocked(same_port: bool) {
    let dir = tempfile::tempdir().unwrap();
    let roots = dir.path().join("ca.pem");
    let tls = tls_acceptor(&test_ca(&roots));
    let origin = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let other = if same_port {
        None
    } else {
        Some(TcpListener::bind(("127.0.0.1", 0)).await.unwrap())
    };
    let plaintext = other.as_ref().unwrap_or(&origin);
    let url = format!("https://localhost:{}", origin.local_addr().unwrap().port());
    let location = format!(
        "http://localhost:{}/next?redirect-marker",
        plaintext.local_addr().unwrap().port()
    );
    let client = tokio::task::spawn_blocking(move || call(&url, &roots));
    let (socket, _) = origin.accept().await.unwrap();
    let stream = tls.accept(socket).await.unwrap();
    respond(stream, &redirect(&location)).await;

    // A plaintext request, with or without Authorization, requires a second
    // connection. Check the real listener first even if the CLI has just exited.
    let output = tokio::select! {
        biased;
        incoming = plaintext.accept() => {
            drop(incoming.unwrap());
            panic!("plaintext listener accepted a connection after the HTTPS 307");
        }
        output = client => output.unwrap(),
    };
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(output.stdout.is_empty());
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(!diagnostic.contains(TEST_TOKEN));
    assert!(!diagnostic.contains("redirect-marker"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn https_downgrade_same_port_never_reaches_plaintext() {
    assert_downgrade_blocked(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn https_downgrade_different_port_never_reaches_plaintext() {
    assert_downgrade_blocked(false).await;
}
