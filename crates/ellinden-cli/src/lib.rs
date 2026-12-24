//! A thin command-line client for the Ellinden API (ADR-0019).
//!
//! `call` sends one operation request; `operations` lists what the server
//! offers. With `--json`, standard output is exactly the API's response body.

use std::{
    error::Error,
    ffi::OsString,
    io::{Read, Write},
    path::PathBuf,
};

use clap::{Parser, Subcommand};
use serde_json::{Value, json};

mod messages;

use messages::Catalog;

pub const DEFAULT_URL: &str = "http://127.0.0.1:8080";

/// Exit statuses, part of the CLI's machine contract.
pub mod exit {
    pub const SUCCESS: i32 = 0;
    pub const API_ERROR: i32 = 1;
    pub const USAGE: i32 = 2;
    pub const TRANSPORT: i32 = 3;
}

#[derive(Parser)]
#[command(
    name = "ellinden-cli",
    version,
    about = "Thin client for the Ellinden API"
)]
struct Cli {
    /// Base URL of the Ellinden API. Defaults to ELLINDEN_URL, then http://127.0.0.1:8080.
    #[arg(long, global = true)]
    url: Option<String>,
    /// Read the bearer token from this file instead of ELLINDEN_TOKEN.
    #[arg(long, global = true)]
    token_file: Option<PathBuf>,
    /// Print exactly the API's JSON response body on one line.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Send one operation request: POST /v1/operations/<operation>.
    Call {
        /// Operation name, such as create_repository.
        operation: String,
        /// JSON object, @path to read a file, or - to read standard input. Defaults to {}.
        #[arg(long)]
        input: Option<String>,
        /// Sent as the Idempotency-Key header. Reuse it to retry a mutation safely.
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    /// List the operations that the token may call, with their input schemas.
    Operations,
}

/// Values the CLI reads from its environment, passed in so tests control them.
#[derive(Clone, Debug, Default)]
pub struct Environment {
    pub token: Option<String>,
    pub url: Option<String>,
}

impl Environment {
    pub fn from_process() -> Self {
        Self {
            token: std::env::var("ELLINDEN_TOKEN").ok(),
            url: std::env::var("ELLINDEN_URL").ok(),
        }
    }
}

pub struct Io<'a> {
    pub stdin: &'a mut dyn Read,
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
}

/// Runs one CLI invocation and returns its exit status.
pub async fn run<I, T>(args: I, environment: Environment, io: Io<'_>) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|value| !value.is_empty());
    run_with_locale(
        args,
        environment,
        io,
        locale.as_deref().and_then(|v| v.to_str()).unwrap_or("en"),
    )
    .await
}

/// Run with an explicit locale, for callers that supply their own environment.
pub async fn run_with_locale<I, T>(
    args: I,
    environment: Environment,
    io: Io<'_>,
    locale: &str,
) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) => {
            let rendered = error.render().to_string();
            if error.use_stderr() {
                let _ = io.stderr.write_all(rendered.as_bytes());
                return exit::USAGE;
            }
            let _ = io.stdout.write_all(rendered.as_bytes());
            return exit::SUCCESS;
        }
    };
    let catalog = Catalog::new(if cli.json { "en" } else { locale });
    let url = cli
        .url
        .clone()
        .or(environment.url.clone())
        .unwrap_or_else(|| DEFAULT_URL.to_owned());
    let url = url.trim_end_matches('/').to_owned();
    let token = match token(&cli, &environment, &catalog) {
        Ok(token) => token,
        Err(message) => {
            let _ = writeln!(io.stderr, "{message}");
            return exit::USAGE;
        }
    };
    let client = Client {
        url,
        token,
        json: cli.json,
        catalog,
    };
    match cli.command {
        Command::Call {
            operation,
            input,
            idempotency_key,
        } => {
            client
                .call(&operation, input.as_deref(), idempotency_key.as_deref(), io)
                .await
        }
        Command::Operations => client.operations(io).await,
    }
}

fn token(cli: &Cli, environment: &Environment, catalog: &Catalog) -> Result<String, String> {
    let token = match &cli.token_file {
        Some(path) => {
            let path_text = path.display().to_string();
            let bytes = std::fs::read(path)
                .map_err(|_| catalog.format("unreadable-token", &[("path", &path_text)]))?;
            utf8_text(bytes).ok_or_else(|| catalog.format("not-utf8", &[("source", &path_text)]))?
        }
        None => environment
            .token
            .clone()
            .ok_or_else(|| catalog.format("missing-token", &[]))?,
    };
    let token = token.trim().to_owned();
    if token.is_empty() {
        return Err(catalog.format("missing-token", &[]));
    }
    Ok(token)
}

struct Client {
    url: String,
    token: String,
    json: bool,
    catalog: Catalog,
}

/// An HTTP answer whose body is JSON.
struct Answer {
    status: u16,
    replayed: bool,
    body: Value,
    raw: String,
}

impl Client {
    async fn call(
        &self,
        operation: &str,
        input: Option<&str>,
        idempotency_key: Option<&str>,
        io: Io<'_>,
    ) -> i32 {
        // The name becomes a URL path segment; the server's names are snake_case.
        if operation.is_empty()
            || !operation
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            let _ = writeln!(
                io.stderr,
                "{}",
                self.catalog.format("invalid-operation-name", &[])
            );
            return exit::USAGE;
        }
        let input = match read_input(input, io.stdin, &self.catalog) {
            Ok(input) => input,
            Err(message) => {
                let _ = writeln!(io.stderr, "{message}");
                return exit::USAGE;
            }
        };
        let endpoint = format!("{}/v1/operations/{operation}", self.url);
        match self.send(&endpoint, input, idempotency_key).await {
            Ok(answer) => self.report(answer, &endpoint, io, |body| body),
            Err(message) => {
                let _ = writeln!(io.stderr, "{message}");
                exit::TRANSPORT
            }
        }
    }

    async fn operations(&self, io: Io<'_>) -> i32 {
        let endpoint = format!("{}/mcp", self.url);
        let input = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let answer = match self.send(&endpoint, input, None).await {
            Ok(answer) => answer,
            Err(message) => {
                let _ = writeln!(io.stderr, "{message}");
                return exit::TRANSPORT;
            }
        };
        if answer.status < 400 && !answer.body["result"]["tools"].is_array() {
            return self.unexpected(&endpoint, answer.status, io);
        }
        if answer.status >= 400 {
            return self.report(answer, &endpoint, io, |body| body);
        }
        let tools = answer.body["result"].clone();
        if self.json {
            let _ = writeln!(io.stdout, "{tools}");
            return exit::SUCCESS;
        }
        let _ = writeln!(
            io.stdout,
            "{}",
            self.catalog
                .format("operations-header", &[("url", &self.url)])
        );
        for tool in tools["tools"].as_array().into_iter().flatten() {
            let _ = writeln!(
                io.stdout,
                "  {:<26} {}",
                tool["name"].as_str().unwrap_or_default(),
                tool["description"].as_str().unwrap_or_default()
            );
        }
        exit::SUCCESS
    }

    async fn send(
        &self,
        endpoint: &str,
        input: Value,
        idempotency_key: Option<&str>,
    ) -> Result<Answer, String> {
        let unreachable = |error: reqwest::Error| {
            let error = error.without_url();
            let mut reason = error.to_string();
            let mut source = error.source();
            while let Some(cause) = source {
                // Nested reqwest errors may include the Location header's URL.
                if !cause.is::<reqwest::Error>() {
                    reason.push_str(": ");
                    reason.push_str(&cause.to_string());
                }
                source = cause.source();
            }
            self.catalog
                .format("unreachable", &[("url", endpoint), ("reason", &reason)])
        };
        let builder = reqwest::Client::builder();
        let builder = if reqwest::Url::parse(endpoint).is_ok_and(|url| url.scheme() == "https") {
            builder.https_only(true)
        } else {
            // Plain HTTP keeps its original redirect behavior and needs no CA store.
            builder.tls_built_in_root_certs(false)
        };
        let http = builder.build().map_err(unreachable)?;
        let mut request = http
            .post(endpoint)
            .bearer_auth(&self.token)
            .header("content-type", "application/json")
            .body(input.to_string());
        if let Some(key) = idempotency_key {
            request = request.header("idempotency-key", key);
        }
        let response = request.send().await.map_err(unreachable)?;
        let status = response.status().as_u16();
        let replayed = response
            .headers()
            .get("idempotent-replayed")
            .is_some_and(|value| value == "true");
        let raw = response.text().await.map_err(unreachable)?;
        let body = serde_json::from_str(&raw).unwrap_or(Value::Null);
        Ok(Answer {
            status,
            replayed,
            body,
            raw,
        })
    }

    fn report(
        &self,
        answer: Answer,
        endpoint: &str,
        io: Io<'_>,
        select: impl Fn(&Value) -> &Value,
    ) -> i32 {
        let error = &answer.body["error"];
        let is_api_error = answer.status >= 400
            && error["code"].is_string()
            && error["message"].is_string()
            && error["request_id"].is_string();
        if !answer.body.is_object() || (answer.status >= 400 && !is_api_error) {
            return self.unexpected(endpoint, answer.status, io);
        }
        if self.json {
            let _ = writeln!(io.stdout, "{}", answer.raw.trim_end());
        } else if is_api_error {
            let field = |name: &str| error[name].as_str().unwrap_or_default().to_owned();
            let _ = writeln!(
                io.stderr,
                "{}",
                self.catalog.format(
                    "api-error",
                    &[
                        ("code", &field("code")),
                        ("status", &answer.status.to_string()),
                        ("message", &field("message")),
                    ],
                )
            );
            if !error["details"].as_object().is_none_or(|d| d.is_empty()) {
                let _ = writeln!(
                    io.stderr,
                    "{}",
                    serde_json::to_string_pretty(&error["details"]).unwrap_or_default()
                );
            }
            let _ = writeln!(
                io.stderr,
                "{}",
                self.catalog
                    .format("api-error-request", &[("request_id", &field("request_id"))])
            );
            if error["retryable"] == true {
                let _ = writeln!(
                    io.stderr,
                    "{}",
                    self.catalog.format("api-error-retryable", &[])
                );
            }
        } else {
            let _ = writeln!(
                io.stdout,
                "{}",
                serde_json::to_string_pretty(select(&answer.body)).unwrap_or_default()
            );
        }
        if answer.replayed && !self.json {
            let _ = writeln!(io.stderr, "{}", self.catalog.format("replayed", &[]));
        }
        if is_api_error {
            exit::API_ERROR
        } else {
            exit::SUCCESS
        }
    }

    fn unexpected(&self, endpoint: &str, status: u16, io: Io<'_>) -> i32 {
        let _ = writeln!(
            io.stderr,
            "{}",
            self.catalog.format(
                "unexpected-response",
                &[("url", endpoint), ("status", &status.to_string())],
            )
        );
        exit::TRANSPORT
    }
}

/// Decode UTF-8 text without the byte order mark that Windows tools may write.
///
/// `None` for anything else, such as the UTF-16 that Windows PowerShell's `>`
/// writes. UTF-16 without a mark can be valid UTF-8, but it contains NUL bytes,
/// which neither a token nor JSON may.
fn utf8_text(mut bytes: Vec<u8>) -> Option<String> {
    if bytes.starts_with(b"\xEF\xBB\xBF") {
        bytes.drain(..3);
    }
    String::from_utf8(bytes)
        .ok()
        .filter(|text| !text.contains('\0'))
}

fn read_input(
    input: Option<&str>,
    stdin: &mut dyn Read,
    catalog: &Catalog,
) -> Result<Value, String> {
    let text = match input {
        None => "{}".to_owned(),
        Some("-") => {
            let mut bytes = Vec::new();
            stdin
                .read_to_end(&mut bytes)
                .map_err(|_| catalog.format("unreadable-stdin", &[]))?;
            utf8_text(bytes).ok_or_else(|| catalog.format("stdin-not-utf8", &[]))?
        }
        Some(value) => match value.strip_prefix('@') {
            Some(path) => {
                let bytes = std::fs::read(path)
                    .map_err(|_| catalog.format("unreadable-input", &[("source", path)]))?;
                utf8_text(bytes).ok_or_else(|| catalog.format("not-utf8", &[("source", path)]))?
            }
            None => value.to_owned(),
        },
    };
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| catalog.format("invalid-input", &[("reason", &error.to_string())]))?;
    if !value.is_object() {
        return Err(catalog.format("expected-object", &[]));
    }
    Ok(value)
}
