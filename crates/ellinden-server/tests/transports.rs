mod common;

use std::{collections::BTreeSet, path::Path, process::Command, sync::Arc};

use common::metadata::{TestMetadata, TestPostgres};
use ellinden_backend::{
    Backend as _,
    git_policy::{GitCommand, GitDenial, GitOperation, GitPolicy, GitRequest},
};
use ellinden_backend_enroute::{EnrouteBackend, hooks::HookAdapter, signature::SigningKey};
use ellinden_protocol::RepositoryId;
use ellinden_server::{
    git_policy::Policy,
    internal_copy::CopyTokens,
    secrets::{new_token, token_hash},
    service::{App, Clock, SystemClock},
    transport::{PublicState, hook_router, public_router},
};
use ellinden_store::Bootstrap;
use reqwest::{Client, Response};
use serde_json::{Value, json};

struct Api {
    client: Client,
    base: String,
}

impl Api {
    async fn operation(&self, token: &str, name: &str, input: Value) -> Response {
        self.client
            .post(format!("{}/v1/operations/{name}", self.base))
            .bearer_auth(token)
            .json(&input)
            .send()
            .await
            .unwrap()
    }

    async fn success(&self, token: &str, name: &str, input: Value) -> Value {
        let response = self.operation(token, name, input).await;
        let status = response.status();
        let value: Value = response.json().await.unwrap();
        assert_eq!(status, 200, "{value}");
        value
    }

    async fn rpc(&self, token: &str, method: &str, params: Value) -> Value {
        let response = self
            .client
            .post(format!("{}/mcp", self.base))
            .bearer_auth(token)
            .header("mcp-protocol-version", "2025-11-25")
            .json(&json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        response.json().await.unwrap()
    }
}

fn git(directory: &Path, token: Option<&str>, arguments: &[&str], succeeds: bool) -> String {
    let mut command = Command::new("git");
    command
        .current_dir(directory)
        .args(arguments)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(token) = token {
        command
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.extraHeader")
            .env(
                "GIT_CONFIG_VALUE_0",
                format!("Authorization: Bearer {token}"),
            );
    }
    let output = command.output().unwrap();
    assert_eq!(
        output.status.success(),
        succeeds,
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires ENROUTE_BIN pointing to the pinned patched backend"]
async fn http_mcp_and_stock_git_share_live_authorization() {
    let hook_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/api/enroute/hooks",
        hook_listener.local_addr().unwrap()
    );
    let signing = SigningKey::from_seed(&[39; 32]);
    let server =
        common::Server::start_with_hooks(Some((&endpoint, &signing.to_pem().unwrap()))).await;
    let directory = tempfile::tempdir().unwrap();
    let metadata = TestMetadata::new().await;
    let store = metadata.open().await;
    let now = SystemClock.now_ms();
    let mut users = Vec::new();
    for slug in ["tenant-a", "tenant-b"] {
        let token = new_token().unwrap();
        let principal = store
            .deployment_bootstrap(
                &Bootstrap {
                    tenant_slug: slug.into(),
                    human_name: "Operator".into(),
                    token_hash: token_hash(&token).unwrap(),
                    expires_at_ms: now + 86_400_000,
                },
                now,
            )
            .await
            .unwrap();
        users.push((token, principal));
    }
    let (token, principal) = &users[0];
    let other = &users[1].0;
    let clock = Arc::new(SystemClock);
    assert!(server.backend.capabilities().durable_seal);
    assert!(server.backend.capabilities().direct_refs_only);
    let backend = EnrouteBackend::connect(
        &server.api,
        &server.git,
        Some(Arc::new(CopyTokens {
            store: store.clone(),
            clock: clock.clone(),
        })),
    )
    .await
    .unwrap();
    let mut app = App::new(
        store.clone(),
        Arc::new(backend),
        clock,
        &[51; 32],
        server.git.clone(),
    );
    app.compaction.drain_ms = 0;
    let app = Arc::new(app);
    let policy = Arc::new(Policy::new(app.clone()));
    let adapter = Arc::new(
        HookAdapter::new(vec![signing.verifying_key()], &endpoint, policy.clone()).unwrap(),
    );
    let hook_task = tokio::spawn(async move {
        axum::serve(hook_listener, hook_router(adapter))
            .await
            .unwrap();
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = Api {
        client: Client::builder().no_proxy().build().unwrap(),
        base: format!("http://{}", listener.local_addr().unwrap()),
    };
    let public_task = tokio::spawn(async move {
        axum::serve(
            listener,
            public_router(PublicState {
                app,
                allowed_origins: vec!["https://allowed.example".into()],
            }),
        )
        .await
        .unwrap();
    });

    for path in ["/mcp", "/v1/operations/create_repository", "/unknown"] {
        let response = api
            .client
            .get(format!("{}{path}", api.base))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 401);
        assert_eq!(response.headers()["www-authenticate"], "Bearer");
        assert!(response.headers().contains_key("request-id"));
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["code"],
            "unauthenticated"
        );
    }
    assert_eq!(
        api.client
            .post(&endpoint)
            .body("not protobuf")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let origin = api
        .client
        .post(format!("{}/mcp", api.base))
        .bearer_auth(token)
        .header("origin", "https://untrusted.example")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(origin.status(), 403);
    assert!(!origin.headers().contains_key("access-control-allow-origin"));
    for path in ["/mcp", "/v1/operations/list_repositories"] {
        let preflight = api
            .client
            .request(reqwest::Method::OPTIONS, format!("{}{path}", api.base))
            .header("origin", "https://allowed.example")
            .header("access-control-request-method", "POST")
            .header(
                "access-control-request-headers",
                "Authorization, Content-Type, MCP-Protocol-Version, Idempotency-Key",
            )
            .send()
            .await
            .unwrap();
        assert_eq!(preflight.status(), 204);
        assert!(preflight.headers().contains_key("request-id"));
        assert_eq!(
            preflight.headers()["access-control-allow-origin"],
            "https://allowed.example"
        );
        assert_eq!(preflight.headers()["access-control-allow-methods"], "POST");
        assert!(
            preflight.headers()["access-control-allow-headers"]
                .to_str()
                .unwrap()
                .contains("authorization")
        );
        let anonymous = api
            .client
            .post(format!("{}{path}", api.base))
            .header("origin", "https://allowed.example")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(anonymous.status(), 401);
        assert_eq!(
            anonymous.headers()["access-control-allow-origin"],
            "https://allowed.example"
        );
        let body = if path == "/mcp" {
            json!({"jsonrpc": "2.0", "id": 10, "method": "ping"})
        } else {
            json!({})
        };
        let allowed = api
            .client
            .post(format!("{}{path}", api.base))
            .bearer_auth(token)
            .header("origin", "https://allowed.example")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(allowed.status(), 200);
        assert_eq!(
            allowed.headers()["access-control-allow-origin"],
            "https://allowed.example"
        );
        assert!(
            allowed.headers()["access-control-expose-headers"]
                .to_str()
                .unwrap()
                .contains("Request-Id")
        );
        for (origin, method, headers) in [
            ("https://untrusted.example", "POST", "authorization"),
            ("https://allowed.example", "DELETE", "authorization"),
            ("https://allowed.example", "POST", "x-unapproved-header"),
        ] {
            let denied = api
                .client
                .request(reqwest::Method::OPTIONS, format!("{}{path}", api.base))
                .header("origin", origin)
                .header("access-control-request-method", method)
                .header("access-control-request-headers", headers)
                .send()
                .await
                .unwrap();
            assert_eq!(denied.status(), 403);
            assert!(!denied.headers().contains_key("access-control-allow-origin"));
        }
    }
    let wrong_method = api
        .client
        .get(format!("{}/v1/operations/create_repository", api.base))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_method.status(), 400);
    let invalid = api
        .operation(
            token,
            "create_repository",
            json!({"name": "project", "typo": true}),
        )
        .await;
    assert_eq!(invalid.status(), 400);
    let created = api
        .success(
            token,
            "create_repository",
            json!({"name": "project", "idempotency_key": "create-over-http"}),
        )
        .await;
    let repo = &created["repository_id"];
    let initialized = api.rpc(token, "initialize", json!({"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}})).await;
    assert_eq!(initialized["result"]["protocolVersion"], "2025-11-25");
    let tools = api.rpc(token, "tools/list", json!({})).await;
    assert_eq!(
        tools["result"]["tools"].as_array().unwrap().len(),
        ellinden_server::transport::tools().len()
    );
    for tool in tools["result"]["tools"].as_array().unwrap() {
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        assert_eq!(
            tool["inputSchema"]["properties"]["idempotency_key"]["type"],
            "string"
        );
    }
    // A token is offered only the tools it may call (ADR-0035).
    let me = &principal.actor.identity_id;
    let mut offered = Vec::new();
    for (scope, repositories) in [
        ("repo:read", None),
        ("repo:write", None),
        ("repo:admin", None),
        ("repo:admin", Some(json!([repo]))),
    ] {
        let mut request = json!({"identity_id": me, "scope": scope, "ttl_seconds": 60});
        if let Some(repositories) = repositories {
            request["repositories"] = repositories;
        }
        let minted = api.success(token, "mint_token", request).await;
        let limited = minted["token"].as_str().unwrap();
        let listed = api.rpc(limited, "tools/list", json!({})).await;
        let names: BTreeSet<_> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect();
        offered.push(names);
    }
    assert!(offered[0].contains("read_file") && !offered[0].contains("write_changeset"));
    assert!(offered[1].contains("write_changeset") && !offered[1].contains("delete_repository"));
    assert!(offered[2].contains("create_repository") && !offered[2].contains("create_identity"));
    assert!(!offered[3].contains("create_repository") && offered[3].contains("delete_repository"));
    // These read-only replies have no per-request ID in their JSON bodies.
    for (path, body) in [
        ("/v1/operations/list_repositories", json!({})),
        (
            "/mcp",
            json!({"jsonrpc":"2.0", "id":17, "method":"tools/list", "params":{}}),
        ),
    ] {
        let mut baseline = None;
        for language in ["en", "zh-TW", "ja-JP, en;q=0.5"] {
            let response = api
                .client
                .post(format!("{}{path}", api.base))
                .bearer_auth(token)
                .header("accept-language", language)
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let bytes = response.bytes().await.unwrap();
            let value: Value = serde_json::from_slice(&bytes).unwrap();
            if path == "/mcp" {
                assert_eq!(value["result"], tools["result"]);
            } else {
                assert_eq!(value["repositories"][0]["repository_id"], *repo);
            }
            if let Some(expected) = &baseline {
                assert_eq!(&bytes, expected, "{path} {language}");
            } else {
                baseline = Some(bytes);
            }
        }
    }
    let replay = api.rpc(token, "tools/call", json!({"name": "create_repository", "arguments": {"name": "project", "idempotency_key": "create-over-http"}})).await;
    assert_eq!(replay["result"]["structuredContent"], created);
    assert_eq!(replay["result"]["isError"], false);
    let notification = api
        .client
        .post(format!("{}/mcp", api.base))
        .bearer_auth(token)
        .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .send()
        .await
        .unwrap();
    assert_eq!(notification.status(), 202);
    assert!(notification.bytes().await.unwrap().is_empty());

    if let Ok(python) = std::env::var("MCP_CLIENT_PYTHON") {
        let output = Command::new(python)
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../scripts/mcp_client_smoke.py"
            ))
            .env("MCP_TEST_URL", format!("{}/mcp", api.base))
            .env("MCP_TEST_TOKEN", token)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        println!("{}", String::from_utf8_lossy(&output.stdout));
    }

    // Every operation that names another tenant's resource is denied as
    // not_found over HTTP and MCP; the exhaustiveness check below fails when a
    // new operation lacks a case.
    let mut denied_everywhere = BTreeSet::new();
    for (name, arguments) in [
        ("get_repository", json!({"repository_id": repo})),
        ("delete_repository", json!({"repository_id": repo})),
        (
            "merge_branch",
            json!({"repository_id":repo,"source":"topic"}),
        ),
        (
            "write_changeset",
            json!({"repository_id": repo, "message": "denied", "changes": []}),
        ),
        (
            "read_file",
            json!({"repository_id": repo, "path": "README"}),
        ),
        ("list_commits", json!({"repository_id": repo})),
        ("list_tree", json!({"repository_id": repo})),
        (
            "get_identity",
            json!({"identity_id": principal.actor.identity_id}),
        ),
        (
            "disable_identity",
            json!({"identity_id": principal.actor.identity_id}),
        ),
        ("revoke_token", json!({"token_id": principal.token_id})),
        (
            "mint_token",
            json!({"identity_id": principal.actor.identity_id, "scope": "repo:read"}),
        ),
        (
            "create_identity",
            json!({"kind": "agent", "name": "Cross-tenant owner", "owner_id": principal.actor.identity_id}),
        ),
        (
            "diff",
            json!({"repository_id": repo, "from": "HEAD", "to": "HEAD"}),
        ),
    ] {
        denied_everywhere.insert(name);
        let response = api.operation(other, name, arguments.clone()).await;
        assert_eq!(response.status(), 404);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["code"],
            "not_found"
        );
        let response = api
            .rpc(
                other,
                "tools/call",
                json!({"name": name, "arguments": arguments}),
            )
            .await;
        assert_eq!(response["result"]["isError"], true);
        assert_eq!(
            response["result"]["structuredContent"]["error"]["code"],
            "not_found"
        );
    }

    let change = json!({"repository_id": repo, "message": "First commit", "changes": [{"action": "put", "path": "README", "contents": "hello\n"}], "idempotency_key": "write-over-mcp"});
    let write = api
        .rpc(
            token,
            "tools/call",
            json!({"name": "write_changeset", "arguments": change}),
        )
        .await;
    assert_eq!(write["result"]["isError"], false, "{write}");
    let write = &write["result"]["structuredContent"];
    assert_eq!(api.success(token, "write_changeset", change).await, *write);
    assert_eq!(write["files"], json!([{"path":"README","size":6}]));
    let first = write["commit_id"].as_str().unwrap();
    let ephemeral = api.success(token, "create_ephemeral_branch", json!({"repository_id": repo, "name": "transport-ephemeral", "start_commit": first, "ttl_seconds": 60})).await;
    let branch_id = &ephemeral["branch_id"];
    for (name, arguments) in [
        (
            "create_ephemeral_branch",
            json!({"repository_id": repo, "name": "other", "start_commit": first}),
        ),
        (
            "get_branch",
            json!({"repository_id": repo, "branch_id": branch_id}),
        ),
        ("list_branches", json!({"repository_id": repo})),
        (
            "restore_branch",
            json!({"repository_id": repo, "branch_id": branch_id}),
        ),
        ("request_compaction", json!({"repository_id": repo})),
        ("get_reclamation", json!({"repository_id": repo})),
        (
            "get_commit_provenance",
            json!({"repository_id": repo, "commit_id": first}),
        ),
        (
            "extend_branch",
            json!({"repository_id": repo, "branch_id": branch_id, "ttl_seconds": 120}),
        ),
        (
            "promote_branch",
            json!({"repository_id": repo, "branch_id": branch_id}),
        ),
    ] {
        denied_everywhere.insert(name);
        assert_eq!(
            api.operation(other, name, arguments.clone()).await.status(),
            404
        );
        let denied = api
            .rpc(
                other,
                "tools/call",
                json!({"name": name, "arguments": arguments}),
            )
            .await;
        assert_eq!(
            denied["result"]["structuredContent"]["error"]["code"],
            "not_found"
        );
    }
    // Operations that take no resource ID stay inside the caller's tenant.
    let listed = api.success(other, "list_repositories", json!({})).await;
    assert_eq!(listed["repositories"], json!([]));
    let listed = api
        .rpc(
            other,
            "tools/call",
            json!({"name": "list_repositories", "arguments": {}}),
        )
        .await;
    assert_eq!(
        listed["result"]["structuredContent"]["repositories"],
        json!([])
    );
    let same_name = api
        .success(other, "create_repository", json!({"name": "project"}))
        .await;
    assert_ne!(same_name["repository_id"], *repo, "names are per tenant");
    assert_eq!(
        api.success(other, "list_repositories", json!({})).await["repositories"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let hidden = api
        .operation(
            token,
            "get_repository",
            json!({"repository_id": same_name["repository_id"]}),
        )
        .await;
    assert_eq!(
        hidden.status(),
        404,
        "the other tenant's repository is hidden in both directions"
    );
    let mut covered = denied_everywhere.clone();
    covered.extend(["list_repositories", "create_repository"]);
    let tool_names: BTreeSet<_> = ellinden_server::transport::tools()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        covered
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>(),
        tool_names,
        "every operation needs a cross-tenant case"
    );
    for (name, arguments) in [
        (
            "get_branch",
            json!({"repository_id": repo, "branch_id": branch_id}),
        ),
        ("list_branches", json!({"repository_id": repo})),
        (
            "extend_branch",
            json!({"repository_id": repo, "branch_id": branch_id, "ttl_seconds": 120, "idempotency_key": "extend-across-transports"}),
        ),
        (
            "promote_branch",
            json!({"repository_id": repo, "branch_id": branch_id}),
        ),
    ] {
        let result = api
            .rpc(
                token,
                "tools/call",
                json!({"name": name, "arguments": arguments.clone()}),
            )
            .await;
        assert_eq!(result["result"]["isError"], false, "{result}");
        if name == "extend_branch" {
            assert_eq!(
                api.success(token, name, arguments).await,
                result["result"]["structuredContent"]
            );
        }
    }
    let read = api
        .success(
            token,
            "read_file",
            json!({"repository_id": repo, "path": "README"}),
        )
        .await;
    assert_eq!(read["contents"], "hello\n");
    let edit = json!({
        "repository_id": repo, "branch": "transport-ephemeral",
        "expected": {"kind":"at","object_id":first}, "message":"Edit the greeting",
        "changes":[{"action":"edit","path":"README","edits":[{"old":"hello","new":"hi"}]}],
        "idempotency_key":"edit-over-mcp"
    });
    let edited = api
        .rpc(
            token,
            "tools/call",
            json!({"name":"write_changeset","arguments":edit}),
        )
        .await;
    let body = &edited["result"]["structuredContent"];
    assert_eq!(
        body["files"],
        json!([{"path":"README","size":3,"previous_size":6}])
    );
    assert_eq!(api.success(token, "write_changeset", edit).await, *body);
    let file = api
        .success(
            token,
            "read_file",
            json!({"repository_id":repo,"revision":body["commit_id"],"path":"README"}),
        )
        .await;
    assert_eq!(file["contents"], "hi\n");
    api.success(token, "list_tree", json!({"repository_id": repo}))
        .await;
    assert_eq!(
        api.success(token, "list_repositories", json!({})).await["repositories"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // The CLI is a thin client over the same API and MCP tool list (ADR-0019).
    {
        async fn cli(base: &str, token: &str, args: &[&str]) -> (i32, String) {
            let mut stdout = Vec::new();
            let status = ellinden_cli::run(
                ["ellinden-cli", "--url", base, "--json"]
                    .into_iter()
                    .chain(args.iter().copied()),
                ellinden_cli::Environment {
                    token: Some(token.to_owned()),
                    url: None,
                },
                ellinden_cli::Io {
                    stdin: &mut std::io::empty(),
                    stdout: &mut stdout,
                    stderr: &mut Vec::new(),
                },
            )
            .await;
            (status, String::from_utf8(stdout).unwrap())
        }
        let input = json!({"repository_id": repo, "path": "README"}).to_string();
        let (status, stdout) =
            cli(&api.base, token, &["call", "read_file", "--input", &input]).await;
        assert_eq!(status, ellinden_cli::exit::SUCCESS);
        assert_eq!(serde_json::from_str::<Value>(&stdout).unwrap(), read);
        let write = json!({"repository_id": repo, "branch": "cli", "expected": {"kind": "absent"}, "message": "From the CLI\n", "changes": [{"action": "put", "path": "cli.txt", "contents": "cli\n"}]}).to_string();
        let (status, first_write) = cli(
            &api.base,
            token,
            &[
                "call",
                "write_changeset",
                "--input",
                &write,
                "--idempotency-key",
                "cli-write",
            ],
        )
        .await;
        assert_eq!(status, ellinden_cli::exit::SUCCESS, "{first_write}");
        let (status, replay) = cli(
            &api.base,
            token,
            &[
                "call",
                "write_changeset",
                "--input",
                &write,
                "--idempotency-key",
                "cli-write",
            ],
        )
        .await;
        assert_eq!(status, ellinden_cli::exit::SUCCESS);
        assert_eq!(
            replay, first_write,
            "an idempotent replay prints the same body"
        );
        let mut stdout = Vec::new();
        let status = ellinden_cli::run(
            [
                "ellinden-cli",
                "--url",
                &api.base,
                "--json",
                "call",
                "read_file",
                "--input",
                &input,
            ],
            ellinden_cli::Environment {
                token: Some(other.to_owned()),
                url: None,
            },
            ellinden_cli::Io {
                stdin: &mut std::io::empty(),
                stdout: &mut stdout,
                stderr: &mut Vec::new(),
            },
        )
        .await;
        assert_eq!(status, ellinden_cli::exit::API_ERROR);
        assert_eq!(
            serde_json::from_slice::<Value>(&stdout).unwrap()["error"]["code"],
            "not_found"
        );
        let (status, stdout) = cli(&api.base, token, &["operations"]).await;
        assert_eq!(status, ellinden_cli::exit::SUCCESS);
        let listed = serde_json::from_str::<Value>(&stdout).unwrap();
        assert_eq!(listed["tools"], tools["result"]["tools"]);
    }

    let reader = api.success(token, "mint_token", json!({"identity_id": principal.actor.identity_id, "scope": "repo:read", "repositories": [repo]})).await;
    let read_token = reader["token"].as_str().unwrap();
    let project_url = format!("{}tenant-a/project.git", server.git);
    for (credential, service, expected) in [
        (None, "git-upload-pack", 401),
        (Some("invalid"), "git-upload-pack", 401),
        (Some(other.as_str()), "git-upload-pack", 404),
        (Some(other.as_str()), "git-receive-pack", 404),
        (Some(read_token), "git-receive-pack", 403),
        (Some(read_token), "git-upload-pack", 200),
    ] {
        let mut request = api
            .client
            .get(format!("{project_url}/info/refs?service={service}"));
        if let Some(credential) = credential {
            request = request.bearer_auth(credential);
        }
        assert_eq!(request.send().await.unwrap().status(), expected);
    }
    let basic = api
        .client
        .get(format!("{project_url}/info/refs?service=git-upload-pack"))
        .basic_auth("ignored", Some(read_token))
        .send()
        .await
        .unwrap();
    assert_eq!(basic.status(), 200);
    git(
        directory.path(),
        Some(token),
        &["clone", &project_url, "checkout"],
        true,
    );
    let checkout = directory.path().join("checkout");
    assert_eq!(
        git(&checkout, None, &["rev-parse", "HEAD"], true).trim(),
        first
    );
    std::fs::write(checkout.join("README"), "from stock git\n").unwrap();
    git(&checkout, None, &["add", "README"], true);
    git(
        &checkout,
        None,
        &[
            "-c",
            "user.name=Git Tester",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "Stock Git",
        ],
        true,
    );
    git(
        &checkout,
        Some(token),
        &["push", "origin", "HEAD:main"],
        true,
    );
    git(&checkout, Some(read_token), &["fetch", "origin"], true);
    let second = git(&checkout, None, &["rev-parse", "HEAD"], true);
    let history = api
        .success(read_token, "list_commits", json!({"repository_id":repo}))
        .await;
    assert_eq!(history["commits"][0]["commit_id"], second.trim());
    assert!(history["commits"][0].get("recorded_by").is_none());
    assert_eq!(history["commits"][1]["commit_id"], first);
    assert_eq!(history["commits"][1]["recorded_by"]["kind"], "human");
    let read = api
        .success(
            token,
            "read_file",
            json!({"repository_id": repo, "path": "README"}),
        )
        .await;
    assert_eq!(read["contents"], "from stock git\n");
    let diff = api
        .success(
            token,
            "diff",
            json!({"repository_id": repo, "from": first, "to": second.trim()}),
        )
        .await;
    assert_eq!(diff["entries"].as_array().unwrap().len(), 1);
    for destination in [
        "refs/ellinden/hidden",
        "refs/ellinden-rescue/forged",
        "refs/heads/bad\u{fffd}",
    ] {
        git(
            &checkout,
            Some(token),
            &["push", "origin", &format!("HEAD:{destination}")],
            false,
        );
    }
    git(
        &checkout,
        Some(other),
        &["push", "origin", "HEAD:cross-tenant"],
        false,
    );
    git(
        &checkout,
        Some(read_token),
        &["push", "origin", "HEAD:read-only"],
        false,
    );
    let absent = format!("{}tenant-a/absent.git", server.git);
    git(
        &checkout,
        Some(token),
        &["push", &absent, "HEAD:main"],
        false,
    );

    assert_eq!(
        api.operation(
            read_token,
            "request_compaction",
            json!({"repository_id": repo})
        )
        .await
        .status(),
        403
    );
    api.success(token, "request_compaction", json!({"repository_id": repo}))
        .await;
    for _ in 0..8 {
        policy.app.run_lifecycle_once().await.unwrap();
    }
    let reclaimed = api
        .rpc(
            read_token,
            "tools/call",
            json!({"name": "get_reclamation", "arguments": {"repository_id": repo}}),
        )
        .await;
    assert_eq!(reclaimed["result"]["isError"], false, "{reclaimed}");
    assert_eq!(
        reclaimed["result"]["structuredContent"]["active_generation"],
        2
    );
    git(
        directory.path(),
        Some(read_token),
        &["clone", &project_url, "after-compaction"],
        true,
    );
    assert_eq!(
        git(
            &directory.path().join("after-compaction"),
            None,
            &["rev-parse", "HEAD"],
            true
        ),
        second
    );
    git(&checkout, Some(read_token), &["fetch", "origin"], true);

    let writer = api.success(token, "mint_token", json!({"identity_id": principal.actor.identity_id, "scope": "repo:write", "repositories": [repo]})).await;
    let writer_token = writer["token"].as_str().unwrap();
    let grant = policy
        .authorize(&GitRequest {
            path: "tenant-a/project.git".into(),
            operation: GitOperation::Write,
            headers: vec![(
                "authorization".into(),
                format!("Bearer {writer_token}").into_bytes(),
            )],
        })
        .await
        .unwrap();
    let commands = [GitCommand {
        name: "refs/heads/main".into(),
        old: Some(first.parse().unwrap()),
        new: Some(second.trim().parse().unwrap()),
        force: false,
    }];
    assert_eq!(
        policy
            .pre_receive(&grant.context, &grant.repository, &commands)
            .await
            .unwrap(),
        vec![None]
    );
    api.success(
        token,
        "revoke_token",
        json!({"token_id": writer["token_id"]}),
    )
    .await;
    assert!(matches!(
        policy
            .pre_receive(&grant.context, &grant.repository, &commands)
            .await,
        Err(GitDenial::Unauthorized)
    ));
    let revoked = api
        .client
        .get(format!("{project_url}/info/refs?service=git-upload-pack"))
        .bearer_auth(writer_token)
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 401);
    let agent = api.success(token, "create_identity", json!({"kind": "agent", "name": "Network agent", "owner_id": principal.actor.identity_id})).await;
    api.success(
        token,
        "get_identity",
        json!({"identity_id": agent["identity_id"]}),
    )
    .await;
    api.success(
        token,
        "disable_identity",
        json!({"identity_id": agent["identity_id"]}),
    )
    .await;
    let id: RepositoryId = repo.as_str().unwrap().parse().unwrap();
    assert_eq!(
        store
            .get_repository(&principal.tenant_id, &id)
            .await
            .unwrap()
            .state,
        "ready"
    );
    api.success(token, "delete_repository", json!({"repository_id": repo}))
        .await;
    assert_eq!(
        api.operation(token, "get_repository", json!({"repository_id": repo}))
            .await
            .status(),
        404
    );
    public_task.abort();
    hook_task.abort();
}

/// Writes a file only its owner can read, as the deployment requires.
fn write_private(path: &Path, bytes: &[u8]) {
    use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

struct Process(std::process::Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn start_binary(path: &Path, api: &Api, stderr: std::process::Stdio) -> Process {
    let mut process = Process(
        Command::new(env!("CARGO_BIN_EXE_ellinden"))
            .arg("--data-dir")
            .arg(path)
            .arg("serve")
            .stdout(std::process::Stdio::null())
            .stderr(stderr)
            .spawn()
            .unwrap(),
    );
    for _ in 0..100 {
        if let Ok(response) = api.client.get(format!("{}/mcp", api.base)).send().await
            && response.status() == 401
        {
            return process;
        }
        assert!(
            process.0.try_wait().unwrap().is_none(),
            "Ellinden exited before readiness"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("Ellinden did not become ready");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires ENROUTE_BIN pointing to the pinned patched backend"]
async fn binary_uses_private_files_and_preserves_encrypted_replay_across_restart() {
    use ellinden_server::deployment::{self, Config, MetadataStore};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("private");
    let postgres = TestPostgres::from_env().await;
    let mut initial = Config::default();
    if postgres.is_some() {
        initial.metadata.store = MetadataStore::Postgres;
    }
    deployment::initialize(
        &path,
        &initial,
        postgres.as_ref().map(|database| database.url.as_str()),
    )
    .await
    .unwrap();
    let metadata = TestMetadata::deployment(&path, postgres);
    let public_socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let hook_socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!(
        "http://{}/api/enroute/hooks",
        hook_socket.local_addr().unwrap()
    );
    let signing = std::fs::read_to_string(path.join("hook-signing.pem")).unwrap();
    let backend = common::Server::start_with_hooks(Some((&endpoint, &signing))).await;
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let config = Config {
        api_listen: public_socket.local_addr().unwrap(),
        hooks_listen: hook_socket.local_addr().unwrap(),
        hook_endpoint: endpoint,
        backend_endpoint: Some(backend.api.clone()),
        backend_git_url: Some(backend.git.clone()),
        public_git_url: Some(backend.git.clone()),
        metadata: initial.metadata.clone(),
        // A second instance that cannot be reached does not stop the server
        // (ADR-0026).
        backends: [(
            "spare".to_owned(),
            ellinden_server::deployment::InstanceConfig {
                endpoint: format!("http://{closed}"),
                git_url: format!("http://{closed}/"),
                public_git_url: format!("http://{closed}/"),
                hook_public_keys: vec!["spare-hook.pem".into()],
            },
        )]
        .into(),
        ..Config::default()
    };
    write_private(
        &path.join("spare-hook.pem"),
        SigningKey::from_seed(&[9; 32])
            .verifying_key()
            .to_pem()
            .unwrap()
            .as_bytes(),
    );
    std::fs::write(
        path.join("ellinden.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    let api = Api {
        client: Client::builder().no_proxy().build().unwrap(),
        base: format!("http://{}", config.api_listen),
    };
    let output = Command::new(env!("CARGO_BIN_EXE_ellinden"))
        .arg("--data-dir")
        .arg(&path)
        .args([
            "admin",
            "bootstrap",
            "--tenant-slug",
            "binary",
            "--human-name",
            "Operator",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let user: Value = serde_json::from_slice(&output.stdout).unwrap();
    let token = user["token"].as_str().unwrap();
    drop(public_socket);
    drop(hook_socket);
    let diagnostics = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
    let process = start_binary(&path, &api, diagnostics.reopen().unwrap().into()).await;
    let second = Command::new(env!("CARGO_BIN_EXE_ellinden"))
        .arg("--data-dir")
        .arg(&path)
        .args(["--json", "serve"])
        .output()
        .unwrap();
    assert!(!second.status.success());
    let denial: Value = serde_json::from_slice(&second.stderr).unwrap();
    assert_eq!(denial["error"]["code"], "invalid_request");
    let created = api
        .success(
            token,
            "create_repository",
            json!({"name": "restart", "idempotency_key": "create"}),
        )
        .await;
    let repository = &created["repository_id"];
    let minted = api.success(token, "mint_token", json!({"identity_id": user["identity_id"], "scope": "repo:read", "ttl_seconds": 1800, "idempotency_key": "credential"})).await;
    let write = api.success(token, "write_changeset", json!({"repository_id": repository, "message": "persistent", "changes": [{"action": "put", "path": "data", "contents": "persisted"}], "idempotency_key": "write"})).await;
    check_provenance_log(&api, token, repository, &metadata, diagnostics.path()).await;
    let logged = std::fs::read_to_string(diagnostics.path()).unwrap();
    assert!(
        logged.contains("backend instance spare cannot be reached"),
        "{logged}"
    );
    let url = format!("{}binary/restart.git", backend.git);
    git(directory.path(), Some(token), &["ls-remote", &url], true);
    drop(process);
    metadata.wait_for_writer_release().await;
    let mut process = start_binary(&path, &api, std::process::Stdio::inherit()).await;
    let replay = api.operation(token, "mint_token", json!({"identity_id": user["identity_id"], "scope": "repo:read", "ttl_seconds": 1800, "idempotency_key": "credential"})).await;
    assert_eq!(replay.headers()["idempotent-replayed"], "true");
    assert_eq!(replay.json::<Value>().await.unwrap(), minted);
    let read = api
        .success(
            token,
            "read_file",
            json!({"repository_id": repository, "revision": write["commit_id"], "path": "data"}),
        )
        .await;
    assert_eq!(read["contents"], "persisted");
    let revoke = || {
        Command::new(env!("CARGO_BIN_EXE_ellinden"))
            .arg("--data-dir")
            .arg(&path)
            .args([
                "--json",
                "admin",
                "revoke-token",
                "--tenant-id",
                user["tenant_id"].as_str().unwrap(),
                "--token-id",
                user["token_id"].as_str().unwrap(),
            ])
            .output()
            .unwrap()
    };
    if metadata.postgres().is_some() {
        // One writer per database (ADR-0020): host commands are refused while it serves.
        let refused = revoke();
        assert!(!refused.status.success());
        let body: Value = serde_json::from_slice(&refused.stderr).unwrap();
        assert_eq!(
            body["error"]["details"]["reason"],
            "Another Ellinden server owns this database"
        );
        drop(process);
        metadata.wait_for_writer_release().await;
        assert!(revoke().status.success());
        metadata.wait_for_writer_release().await;
        process = start_binary(&path, &api, std::process::Stdio::inherit()).await;
    } else {
        // SQLite host commands run beside the server.
        assert!(revoke().status.success());
    }
    assert_eq!(
        api.operation(
            token,
            "get_repository",
            json!({"repository_id": repository})
        )
        .await
        .status(),
        401
    );
    git(directory.path(), Some(token), &["ls-remote", &url], false);
    drop(process);
}

/// Force the write after the commit to fail, then check what a server operator sees.
async fn check_provenance_log(
    api: &Api,
    token: &str,
    repository: &Value,
    metadata: &TestMetadata,
    diagnostics: &Path,
) {
    metadata.fail_provenance("private-store-detail").await;
    let reply = api.operation(token, "write_changeset", json!({
        "repository_id":repository,"idempotency_key":"private-operation-key","message":"private-message",
        "provenance":{"model":"private-model","session_id":"private-session"},
        "changes":[{"action":"put","path":"private-path","contents":"private-contents"}]
    })).await;
    assert_eq!(reply.status(), 200);
    let id = reply.headers()["request-id"].to_str().unwrap().to_owned();
    assert_eq!(
        reply.json::<Value>().await.unwrap()["provenance_recorded"],
        false
    );
    let expected =
        format!("ellinden: provenance record failed request_id={id} error=metadata storage failed");
    let log = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let log = std::fs::read_to_string(diagnostics).unwrap();
            if log.lines().any(|line| line == expected) {
                break log;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("missing safe diagnostic for the failed provenance record");
    for private in [
        token,
        "private-store-detail",
        "private-operation-key",
        "private-message",
        "private-model",
        "private-session",
        "private-path",
        "private-contents",
    ] {
        assert!(!log.contains(private), "a private value reached the log");
    }
    metadata.restore_provenance().await;
}

#[path = "transports/git_edge.rs"]
mod git_edge;

/// ADR-0026 with two real Enroute instances behind one `ellinden serve`: a
/// repository lives on the instance chosen when it was created, its Git URL
/// is that instance's, and a hook signed by the other instance's key cannot
/// reach it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires ENROUTE_BIN pointing to the pinned patched backend"]
async fn binary_serves_repositories_on_two_instances() {
    use ellinden_server::deployment::{self, Config, InstanceConfig};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("private");
    deployment::initialize(&path, &Config::default(), None)
        .await
        .unwrap();
    let public_socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let hook_socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!(
        "http://{}/api/enroute/hooks",
        hook_socket.local_addr().unwrap()
    );
    // Each instance signs its hooks with its own key.
    let default_signing = std::fs::read_to_string(path.join("hook-signing.pem")).unwrap();
    let east_key = SigningKey::from_seed(&[11; 32]);
    write_private(
        &path.join("east-hook.pem"),
        east_key.verifying_key().to_pem().unwrap().as_bytes(),
    );
    let default = common::Server::start_with_hooks(Some((&endpoint, &default_signing))).await;
    let east =
        common::Server::start_with_hooks(Some((&endpoint, &east_key.to_pem().unwrap()))).await;
    let mut config = Config {
        api_listen: public_socket.local_addr().unwrap(),
        hooks_listen: hook_socket.local_addr().unwrap(),
        hook_endpoint: endpoint,
        backend_endpoint: Some(default.api.clone()),
        backend_git_url: Some(default.git.clone()),
        public_git_url: Some(default.git.clone()),
        new_repositories: Some("east".into()),
        backends: [(
            "east".to_owned(),
            InstanceConfig {
                endpoint: east.api.clone(),
                git_url: east.git.clone(),
                public_git_url: east.git.clone(),
                hook_public_keys: vec!["east-hook.pem".into()],
            },
        )]
        .into(),
        ..Config::default()
    };
    std::fs::write(
        path.join("ellinden.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    let api = Api {
        client: Client::builder().no_proxy().build().unwrap(),
        base: format!("http://{}", config.api_listen),
    };
    let output = Command::new(env!("CARGO_BIN_EXE_ellinden"))
        .arg("--data-dir")
        .arg(&path)
        .args([
            "admin",
            "bootstrap",
            "--tenant-slug",
            "two",
            "--human-name",
            "Operator",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let user: Value = serde_json::from_slice(&output.stdout).unwrap();
    let token = user["token"].as_str().unwrap();
    drop(public_socket);
    drop(hook_socket);
    let work = directory.path();

    // New repositories go to east, and are reached at east's Git URL.
    let process = start_binary(&path, &api, std::process::Stdio::inherit()).await;
    let created = api
        .success(
            token,
            "create_repository",
            json!({"name": "eastern", "idempotency_key": "eastern"}),
        )
        .await;
    let eastern = format!("{}two/eastern.git", east.git);
    assert_eq!(created["git_url"], eastern);
    api.success(token, "write_changeset", json!({"repository_id": created["repository_id"], "message": "east", "changes": [{"action": "put", "path": "data", "contents": "on east"}], "idempotency_key": "east-write"})).await;
    assert!(git(work, Some(token), &["ls-remote", &eastern], true).contains("refs/heads/main"));
    // Give default a backend repository with the same ID, so that only the
    // hook stands between a client and it: the hook, signed by default's key,
    // cannot reach a repository recorded on east.
    let shadow = |instance: &common::Server, repository: &Value| {
        let id: ellinden_backend::BackendRepositoryId = format!(
            "{}/{}/g1",
            user["tenant_id"].as_str().unwrap(),
            repository.as_str().unwrap()
        )
        .try_into()
        .unwrap();
        let backend = instance.backend.clone();
        async move {
            backend
                .create_repository(&id, "refs/heads/main")
                .await
                .unwrap()
        }
    };
    shadow(&default, &created["repository_id"]).await;
    git(
        work,
        Some(token),
        &["ls-remote", &format!("{}two/eastern.git", default.git)],
        false,
    );
    drop(process);

    // After a restart, new repositories go to default; east's stay on east.
    std::fs::remove_file(path.join("ellinden.toml")).unwrap();
    config.new_repositories = None;
    write_private(
        &path.join("ellinden.toml"),
        toml::to_string(&config).unwrap().as_bytes(),
    );
    let _process = start_binary(&path, &api, std::process::Stdio::inherit()).await;
    let created = api
        .success(
            token,
            "create_repository",
            json!({"name": "western", "idempotency_key": "western"}),
        )
        .await;
    let western = format!("{}two/western.git", default.git);
    assert_eq!(created["git_url"], western);
    api.success(token, "write_changeset", json!({"repository_id": created["repository_id"], "message": "default", "changes": [{"action": "put", "path": "data", "contents": "on default"}], "idempotency_key": "default-write"})).await;
    assert!(git(work, Some(token), &["ls-remote", &western], true).contains("refs/heads/main"));
    shadow(&east, &created["repository_id"]).await;
    git(
        work,
        Some(token),
        &["ls-remote", &format!("{}two/western.git", east.git)],
        false,
    );
    assert!(git(work, Some(token), &["ls-remote", &eastern], true).contains("refs/heads/main"));
    let listed = api.success(token, "list_repositories", json!({})).await;
    let urls: Vec<_> = listed["repositories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|repository| repository["git_url"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        urls.contains(&eastern) && urls.contains(&western),
        "{urls:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires ENROUTE_BIN pointing to the pinned patched backend"]
async fn git_protects_rewrites_and_only_a_human_admin_can_remove_backups() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/api/enroute/hooks",
        listener.local_addr().unwrap()
    );
    let signing = SigningKey::from_seed(&[13; 32]);
    let server =
        common::Server::start_with_hooks(Some((&endpoint, &signing.to_pem().unwrap()))).await;
    let metadata = TestMetadata::new().await;
    let store = metadata.open().await;
    let now = SystemClock.now_ms();
    let admin = new_token().unwrap();
    let owner = store
        .deployment_bootstrap(
            &Bootstrap {
                tenant_slug: "safety".into(),
                human_name: "Operator".into(),
                token_hash: token_hash(&admin).unwrap(),
                expires_at_ms: now + 86_400_000,
            },
            now,
        )
        .await
        .unwrap();
    let app = Arc::new(App::new(
        store,
        Arc::new(server.backend.clone()),
        Arc::new(SystemClock),
        &[33; 32],
        server.git.clone(),
    ));
    let policy = Arc::new(Policy::new(app.clone()));
    let adapter =
        Arc::new(HookAdapter::new(vec![signing.verifying_key()], &endpoint, policy).unwrap());
    let task =
        tokio::spawn(async move { axum::serve(listener, hook_router(adapter)).await.unwrap() });
    let call = async |token: &str, op: &str, input: Value, status: u16| {
        let reply = app.call(token.into(), op.into(), input, None).await;
        assert_eq!(reply.status, status, "{op}: {}", reply.body);
        reply.body
    };
    let project = call(
        &admin,
        "create_repository",
        json!({"name":"project","default_branch":"trunk"}),
        200,
    )
    .await;
    let repo = &project["repository_id"];
    let url = project["git_url"].as_str().unwrap();
    let agent_id = call(
        &admin,
        "create_identity",
        json!({"kind":"agent","name":"Writer","owner_id":owner.actor.identity_id}),
        200,
    )
    .await;
    let mint = async |id: Value, scope: &str| {
        call(
            &admin,
            "mint_token",
            json!({"identity_id":id,"scope":scope,"repositories":[repo]}),
            200,
        )
        .await["token"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let agent = mint(agent_id["identity_id"].clone(), "repo:admin").await;
    let writer = mint(json!(owner.actor.identity_id), "repo:write").await;
    let backups = async |name: &str| {
        call(
            &agent,
            "list_branches",
            json!({"repository_id":repo,"backup_of":name}),
            200,
        )
        .await["branches"]
            .as_array()
            .unwrap()
            .clone()
    };
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git(root, None, &["init", "-b", "trunk"], true);
    git(root, None, &["remote", "add", "origin", url], true);
    let commit = |message: &str| {
        git(
            root,
            None,
            &[
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                message,
            ],
            true,
        );
        git(root, None, &["rev-parse", "HEAD"], true)
            .trim()
            .to_owned()
    };
    let push = |token: &str, specs: &[&str], ok| {
        git(
            root,
            Some(token),
            &[&["push", "origin"][..], specs].concat(),
            ok,
        );
    };
    let remote = |name: &str| git(root, Some(&agent), &["ls-remote", "origin", name], true);
    let a = commit("base");
    push(
        &agent,
        &[
            "HEAD:refs/heads/trunk",
            "HEAD:refs/tags/v1",
            "HEAD:refs/heads/merged",
        ],
        true,
    );
    let b = commit("first");
    push(
        &agent,
        &[
            "HEAD:trunk",
            "HEAD:refs/heads/also",
            "HEAD:refs/heads/topic",
        ],
        true,
    );
    push(&agent, &[":refs/heads/merged"], true);
    assert!(backups("merged").await.is_empty());
    push(
        &agent,
        &["+HEAD~:refs/heads/trunk", "+HEAD:refs/tags/v1"],
        false,
    );
    push(&agent, &[":refs/tags/v1"], false);
    assert!(remote("refs/tags/v1").starts_with(&a));
    assert!(remote("refs/heads/trunk").starts_with(&b));
    assert!(backups("trunk").await.is_empty());

    // Losing the old default tip in this push also removes the containment of 'also'.
    push(
        &writer,
        &["+HEAD~:refs/heads/trunk", ":refs/heads/also"],
        true,
    );
    assert_eq!(backups("also").await.len(), 1);
    let trunk = backups("trunk").await;
    assert_eq!(trunk.len(), 1);
    git(root, None, &["reset", "--hard", "HEAD~"], true);
    let c = commit("replacement");
    push(&agent, &["+HEAD:refs/heads/topic"], true);
    let topic = backups("refs/heads/topic").await;
    assert_eq!(topic.len(), 1);
    let source = &topic[0];
    let name = source["name"].as_str().unwrap();
    assert_eq!(source["backup_of"], "refs/heads/topic");
    assert_eq!(
        name,
        format!(
            "refs/ellinden-backup/{}",
            source["branch_id"].as_str().unwrap()
        )
    );
    assert!(remote(name).starts_with(&b));
    git(root, Some(&agent), &["clone", url, "reader"], true);
    let clone = root.join("reader");
    git(&clone, None, &["show-ref", "--verify", name], false);
    git(&clone, None, &["cat-file", "-e", &b], false);
    git(&clone, Some(&agent), &["fetch", "origin", name], true);
    assert_eq!(
        git(&clone, None, &["rev-parse", "FETCH_HEAD"], true).trim(),
        b
    );
    let restore = |branch: &Value| json!({"repository_id":repo,"branch_id":branch["branch_id"]});
    assert_eq!(
        call(&agent, "restore_branch", restore(source), 200).await["commit_id"],
        b
    );
    assert!(remote("refs/heads/topic").starts_with(&b));
    let both = backups("topic").await;
    assert_eq!(both.len(), 2);
    let undo = both.iter().find(|item| *item != source).unwrap();
    assert_eq!(
        call(&agent, "restore_branch", restore(undo), 200).await["commit_id"],
        c
    );
    assert!(remote("refs/heads/topic").starts_with(&c));
    push(&agent, &[":refs/heads/topic"], true);
    assert_eq!(backups("topic").await.len(), 2);
    call(&agent, "restore_branch", restore(source), 200).await;
    assert!(remote("refs/heads/topic").starts_with(&b));

    push(&admin, &["HEAD:refs/ellinden-backup/forged"], false);
    push(&admin, &[&format!("+HEAD:{name}")], false);
    for (op, input) in [
        (
            "write_changeset",
            json!({"repository_id":repo,"branch":name,"message":"write","changes":[{"action":"put","path":"f","contents":"x"}]}),
        ),
        (
            "create_ephemeral_branch",
            json!({"repository_id":repo,"name":name,"start_commit":a}),
        ),
        ("promote_branch", restore(source)),
        (
            "extend_branch",
            json!({"repository_id":repo,"branch_id":source["branch_id"],"ttl_seconds":100}),
        ),
    ] {
        assert_eq!(
            call(&admin, op, input, 400).await["error"]["code"],
            "invalid_request"
        );
    }
    let delete = format!(":{name}");
    push(&agent, &[&delete], false);
    push(&writer, &[&delete], false);
    assert!(remote(name).starts_with(&b));
    push(&admin, &[&delete], true);
    assert!(remote(name).is_empty());
    assert_eq!(
        call(&admin, "restore_branch", restore(source), 404).await["error"]["code"],
        "not_found"
    );
    assert_eq!(backups("topic").await, std::slice::from_ref(undo));
    push(&agent, &[":refs/heads/topic"], true);
    let replaced = backups("topic").await;
    assert_eq!(replaced.len(), 2);
    assert!(
        replaced
            .iter()
            .any(|item| remote(item["name"].as_str().unwrap()).starts_with(&b))
    );

    push(&agent, &["HEAD:trunk"], true);
    assert_eq!(
        call(&agent, "restore_branch", restore(&trunk[0]), 403).await["error"]["code"],
        "permission_denied"
    );
    assert_eq!(backups("trunk").await.len(), 1);
    call(&writer, "restore_branch", restore(&trunk[0]), 200).await;
    assert!(remote("refs/heads/trunk").starts_with(&b));

    let create: Vec<_> = (0..21)
        .map(|i| format!("HEAD:refs/heads/batch-{i}"))
        .collect();
    push(
        &agent,
        &create.iter().map(String::as_str).collect::<Vec<_>>(),
        true,
    );
    let rewrite: Vec<_> = (0..21)
        .map(|i| format!("+HEAD~:refs/heads/batch-{i}"))
        .collect();
    let specs: Vec<_> = rewrite.iter().map(String::as_str).collect();
    push(&agent, &specs, false);
    assert_eq!(
        remote("refs/heads/batch-*")
            .lines()
            .filter(|line| line.starts_with(&c))
            .count(),
        21
    );
    let before = remote("refs/ellinden-backup/*").lines().count();
    assert!(backups("batch-0").await.is_empty());
    let start = std::time::Instant::now();
    push(&agent, &specs[..20], true);
    assert!(
        start.elapsed() < std::time::Duration::from_secs(8),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(
        remote("refs/ellinden-backup/*").lines().count(),
        before + 20
    );
    task.abort();
}
