//! Generated crates that must compile and work end to end (backlog items
//! P-09, P-10 and S-29). Each test generates a crate from a small fixture, adds a
//! test file to it that talks to a local mock HTTP server, and runs
//! `cargo test` inside it.
//!
//! Like `integration.rs`, every generated crate builds into its own
//! `target/` unless `OXIDE_GEN_NESTED_TARGET_DIR` points them at one shared
//! directory.

use std::path::Path;

use oxide_gen::generate_from_path;

fn fixture(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn cargo_test_in(dir: &Path) -> std::process::ExitStatus {
    let mut cmd = std::process::Command::new("cargo");
    cmd.arg("test").current_dir(dir);
    if let Some(target) = std::env::var_os("OXIDE_GEN_NESTED_TARGET_DIR") {
        cmd.env("CARGO_TARGET_DIR", target);
    }
    cmd.status().expect("failed to execute cargo test")
}

/// A one-request HTTP server for the generated tests: returns the raw
/// request head and body, and answers with `response` as JSON.
const MOCK_SERVER: &str = r#"
async fn serve_once(response: &'static str) -> (String, tokio::task::JoinHandle<(String, Vec<u8>)>) {
    serve_status("200 OK", response).await
}

/// Like `serve_once`, with the given status line (`"204 No Content"`).
async fn serve_status(status: &'static str, response: &'static str) -> (String, tokio::task::JoinHandle<(String, Vec<u8>)>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            let n = sock.read(&mut chunk).await.unwrap();
            assert!(n > 0, "connection closed before the request head ended");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let len: usize = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().unwrap())
            })
            .unwrap_or(0);
        while buf.len() < head_end + len {
            let n = sock.read(&mut chunk).await.unwrap();
            assert!(n > 0, "connection closed before the body ended");
            buf.extend_from_slice(&chunk[..n]);
        }
        let reply = format!(
            "HTTP/1.1 {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            status,
            response.len(),
            response
        );
        sock.write_all(reply.as_bytes()).await.unwrap();
        (head, buf[head_end..head_end + len].to_vec())
    });
    (url, handle)
}

#[allow(dead_code)]
fn header<'a>(head: &'a str, name: &str) -> &'a str {
    head.lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case(name).then(|| v.trim())
        })
        .unwrap_or_else(|| panic!("no {name} header in\n{head}"))
}
"#;

const FORMS_TEST: &str = r##"
use forms_demo::{Client, FileUpload};

#[tokio::test]
async fn form_body_is_url_encoded_with_bracket_keys() {
    let (url, server) = serve_once(r#"{"id":"ch_1"}"#).await;
    let body = serde_json::json!({
        "amount": 2000,
        "currency": "usd",
        "capture": false,
        "description": null,
        "metadata": { "order_id": "6735" },
        "expand": ["customer", "invoice"]
    });
    let out = Client::new(url).create_charge(body).await.unwrap();
    assert_eq!(out["id"], "ch_1");
    let (head, body) = server.await.unwrap();
    assert!(head.starts_with("POST /v1/charges "), "{head}");
    assert_eq!(header(&head, "content-type"), "application/x-www-form-urlencoded");
    assert_eq!(
        String::from_utf8(body).unwrap(),
        "amount=2000&capture=false&currency=usd&expand%5B0%5D=customer&expand%5B1%5D=invoice&metadata%5Border_id%5D=6735"
    );
}

#[tokio::test]
async fn multipart_body_sends_file_and_text_parts() {
    let (url, server) = serve_once(r#"{"id":"file_1"}"#).await;
    let upload = FileUpload {
        file: b"%PDF-1.4 evidence".to_vec(),
        purpose: "dispute_evidence".into(),
        file_link_data: Some(serde_json::json!({ "create": true })),
    };
    let out = Client::new(url).upload_file(upload).await.unwrap();
    assert_eq!(out["id"], "file_1");
    let (head, body) = server.await.unwrap();
    assert!(head.starts_with("POST /v1/files "), "{head}");
    let content_type = header(&head, "content-type");
    assert!(content_type.starts_with("multipart/form-data; boundary="), "{content_type}");
    let body = String::from_utf8_lossy(&body);
    for part in [
        "Content-Disposition: form-data; name=\"file\"; filename=\"file\"\r\nContent-Type: application/octet-stream\r\n\r\n%PDF-1.4 evidence\r\n",
        "Content-Disposition: form-data; name=\"purpose\"\r\n\r\ndispute_evidence\r\n",
        "Content-Disposition: form-data; name=\"file_link_data[create]\"\r\n\r\ntrue\r\n",
    ] {
        assert!(body.contains(part), "missing {part:?} in\n{body}");
    }
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("forms-demo-cli-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(&dir).unwrap()
}

/// Run `upload-file` with `"@path"` in the file field. `env` is applied
/// after `OXIDE_ALLOW_FILE_ARGS` and `OXIDE_FILE_ARGS_DIR` are cleared.
async fn upload(url: &str, path: &std::path::Path, env: &[(&str, &str)]) -> std::process::Output {
    let body = serde_json::json!({ "file": format!("@{}", path.display()), "purpose": "p" });
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_forms-demo-cli"));
    cmd.args(["--base-url", url, "upload-file", "--body", &body.to_string()])
        .env_remove("OXIDE_ALLOW_FILE_ARGS")
        .env_remove("OXIDE_FILE_ARGS_DIR");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().await.unwrap()
}

#[tokio::test]
async fn cli_reads_at_path_into_a_file_part_when_allowed() {
    let dir = temp_dir("allowed");
    let path = dir.join("evidence.txt");
    std::fs::write(&path, "bytes from disk").unwrap();
    let (url, server) = serve_once(r#"{"id":"file_2"}"#).await;
    let output = upload(&url, &path, &[("OXIDE_ALLOW_FILE_ARGS", "1")]).await;
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let (_, sent) = server.await.unwrap();
    assert!(String::from_utf8_lossy(&sent).contains("\r\n\r\nbytes from disk\r\n"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cli_refuses_at_path_without_opt_in() {
    let dir = temp_dir("refused");
    let path = dir.join("id_rsa");
    std::fs::write(&path, "secret").unwrap();
    // No server: the CLI must fail before sending anything.
    for env in [&[][..], &[("OXIDE_ALLOW_FILE_ARGS", "0")][..], &[("OXIDE_ALLOW_FILE_ARGS", "yes")][..]] {
        let output = upload("http://127.0.0.1:9", &path, env).await;
        assert!(!output.status.success(), "{env:?}");
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(err.contains("OXIDE_ALLOW_FILE_ARGS=1"), "{env:?}: {err}");
        assert!(err.contains("refusing"), "{env:?}: {err}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cli_refuses_at_path_outside_the_allowed_folder() {
    let dir = temp_dir("folder");
    let inside = dir.join("inside");
    std::fs::create_dir_all(&inside).unwrap();
    let outside = dir.join("secret.txt");
    std::fs::write(&outside, "secret").unwrap();
    let allowed_dir = inside.to_str().unwrap();
    let env = [("OXIDE_ALLOW_FILE_ARGS", "1"), ("OXIDE_FILE_ARGS_DIR", allowed_dir)];

    // A plain path outside, a `..` path that leaves the folder, and a
    // symlink inside that points outside are all refused.
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, inside.join("link.txt")).unwrap();
    let mut refused = vec![outside.clone(), inside.join("../secret.txt")];
    if cfg!(unix) {
        refused.push(inside.join("link.txt"));
    }
    for path in &refused {
        let output = upload("http://127.0.0.1:9", path, &env).await;
        assert!(!output.status.success(), "{}", path.display());
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(err.contains("outside OXIDE_FILE_ARGS_DIR"), "{}: {err}", path.display());
    }

    // A file inside the folder is sent.
    let ok = inside.join("evidence.txt");
    std::fs::write(&ok, "allowed bytes").unwrap();
    let (url, server) = serve_once(r#"{"id":"file_3"}"#).await;
    let output = upload(&url, &ok, &env).await;
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let (_, sent) = server.await.unwrap();
    assert!(String::from_utf8_lossy(&sent).contains("\r\n\r\nallowed bytes\r\n"));
    let _ = std::fs::remove_dir_all(&dir);
}
"##;

const FLAGS_TEST: &str = r##"
/// The flags `oxide-mcp-server`'s `CliTool` builds from MCP arguments:
/// `true` is a bare `--key`, `false` and `null` send nothing, anything else
/// is `--key=value` (strings as is, other values as JSON).
fn cli_tool_flags(args: serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    for (k, v) in args.as_object().unwrap() {
        let flag = k.replace('_', "-");
        match v {
            serde_json::Value::Null | serde_json::Value::Bool(false) => {}
            serde_json::Value::Bool(true) => out.push(format!("--{flag}")),
            serde_json::Value::String(s) => out.push(format!("--{flag}={s}")),
            other => out.push(format!("--{flag}={other}")),
        }
    }
    out
}

/// Run `list-items` with `args` and return the request line's target.
async fn list_items(args: &[String]) -> String {
    let (url, server) = serve_once(r#"{"ok":true}"#).await;
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_flags-demo-cli"))
        .args(["--base-url", &url, "list-items"])
        .args(args)
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    let (head, _) = server.await.unwrap();
    head.lines().next().unwrap().split(' ').nth(1).unwrap().to_string()
}

fn strs(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

#[tokio::test]
async fn bool_flags_accept_bare_and_valued_forms() {
    // Optional bool (`--verbose`) and required bool (`--strict`).
    let cases: &[(&[&str], &str)] = &[
        (&["--strict", "--verbose"], "/items?strict=true&verbose=true"),
        (&["--strict=true", "--verbose=true"], "/items?strict=true&verbose=true"),
        (&["--strict", "true", "--verbose", "true"], "/items?strict=true&verbose=true"),
        (&["--strict=false", "--verbose=false"], "/items?strict=false&verbose=false"),
        (&["--strict", "false", "--verbose", "false"], "/items?strict=false&verbose=false"),
        // Arrays arrive as one JSON-encoded value, exactly as `CliTool` sends them.
        (&["--strict", r#"--tags=["a","b"]"#, "--ids=[7]"], "/items?strict=true&ids=7&tags=a&tags=b"),
        // Left out: the required bool is `false`, the optional one is not sent.
        (&[], "/items?strict=false"),
    ];
    for (args, want) in cases {
        assert_eq!(list_items(&strs(args)).await, *want, "{args:?}");
    }
}

#[tokio::test]
async fn mcp_arguments_round_trip_through_the_cli() {
    let cases = [
        (serde_json::json!({ "strict": true, "verbose": true }), "/items?strict=true&verbose=true"),
        (serde_json::json!({ "strict": false, "verbose": false }), "/items?strict=false"),
        (serde_json::json!({ "strict": true, "ids": [1, 2, 3], "limit": 5 }), "/items?strict=true&ids=1&ids=2&ids=3&limit=5"),
        (serde_json::json!({ "strict": true, "ids": [] }), "/items?strict=true"),
        (
            serde_json::json!({ "strict": true, "tags": ["a", "b c"] }),
            "/items?strict=true&tags=a&tags=b+c",
        ),
    ];
    for (args, want) in cases {
        assert_eq!(list_items(&cli_tool_flags(args.clone())).await, want, "{args}");
    }
}

#[test]
fn mcp_json_types_match_the_cli() {
    let mcp: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/mcp.json")).unwrap(),
    )
    .unwrap();
    let tool = &mcp["tools"][0];
    let props = &tool["inputSchema"]["properties"];
    assert_eq!(props["strict"]["type"], "boolean");
    assert_eq!(props["verbose"]["type"], "boolean");
    assert_eq!(props["ids"]["type"], "array");
    assert_eq!(props["ids"]["items"]["type"], "integer");
    assert_eq!(props["limit"]["type"], "integer");
    assert_eq!(props["tags"]["type"], "array");
    assert_eq!(props["tags"]["items"]["type"], "string");
    assert_eq!(tool["inputSchema"]["required"], serde_json::json!(["strict"]));
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_flags-demo-cli"))
        .args([tool["subcommand"].as_str().unwrap(), "--help"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    for key in props.as_object().unwrap().keys() {
        assert!(help.contains(&format!("--{key}")), "no --{key} in\n{help}");
    }
}
"##;

const CLASHES_TEST: &str = r##"
use clash_demo::{Client, Pet, Pet2, Status};

#[test]
fn clashing_fields_and_variants_keep_their_wire_names() {
    let pet = Pet { pet_id: Some(1), pet_id_2: Some("two".into()), pet_id_3: Some(true) };
    assert_eq!(
        serde_json::to_value(&pet).unwrap(),
        serde_json::json!({ "petId": 1, "pet_id": "two", "pet-id": true })
    );
    let back: Pet = serde_json::from_value(serde_json::json!({ "petId": 5, "pet-id": false })).unwrap();
    assert_eq!((back.pet_id, back.pet_id_2, back.pet_id_3), (Some(5), None, Some(false)));
    let wire: Vec<_> = [Status::AB, Status::AB2, Status::Ab, Status::Help]
        .iter()
        .map(|s| serde_json::to_value(s).unwrap())
        .collect();
    assert_eq!(wire, ["a-b", "a_b", "AB", "help"]);
}

#[tokio::test]
async fn clashing_parameters_keep_their_wire_names() {
    let (url, server) = serve_once(r#"{"name":"rex"}"#).await;
    // `$ref: pet` (lower case) is `Pet2`, not `Pet`.
    let pet: Pet2 = Client::new(url)
        .get_pet(7, Some("a".into()), Some("b".into()), Some("c".into()), Some("d".into()))
        .await
        .unwrap();
    assert_eq!(pet.name.as_deref(), Some("rex"));
    let (head, _) = server.await.unwrap();
    assert!(
        head.starts_with("GET /pets/7?pet_id=a&type=b&type_=c&help=d "),
        "{head}"
    );
}

/// Every subcommand and flag listed in `mcp.json` exists in the CLI, and
/// `clap` accepts the command tree (its debug checks reject duplicate flags
/// or subcommands when `--help` is built).
#[test]
fn cli_names_match_mcp_json() {
    let mcp: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/mcp.json")).unwrap(),
    )
    .unwrap();
    let tools = mcp["tools"].as_array().unwrap();
    let subcommands: Vec<&str> = tools.iter().map(|t| t["subcommand"].as_str().unwrap()).collect();
    assert_eq!(subcommands, ["get-pet", "get-pet2", "get-pet3", "help2"]);
    for tool in tools {
        let sub = tool["subcommand"].as_str().unwrap();
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_clash-demo-cli"))
            .args([sub, "--help"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{sub}: {}", String::from_utf8_lossy(&out.stderr));
        let help = String::from_utf8_lossy(&out.stdout);
        for key in tool["inputSchema"]["properties"].as_object().unwrap().keys() {
            let flag = format!("--{}", key.trim_start_matches("r#").replace('_', "-"));
            assert!(help.contains(&format!("{flag} ")), "{sub}: no {flag} in\n{help}");
        }
    }
}
"##;

const GRAPHQL_TEST: &str = r##"
use gql_query::{Client, Role};

#[tokio::test]
async fn query_sends_a_selection_set_and_typed_variables() {
    let (url, server) = serve_once(
        r#"{"data":{"user":{"id":"1","name":"Ann","email":null,"role":"ADMIN"}}}"#,
    )
    .await;
    let user = Client::new(url).user("1".into()).await.unwrap().expect("a user");
    assert_eq!(user.name, "Ann");
    assert!(matches!(user.role, Role::Admin));
    let (head, body) = server.await.unwrap();
    assert!(head.starts_with("POST / "), "{head}");
    let sent: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        sent["query"],
        "query user($id: ID!) { user(id: $id) { id name email role } }"
    );
    assert_eq!(sent["variables"], serde_json::json!({ "id": "1" }));
}

#[tokio::test]
async fn null_answer_for_a_nullable_field_is_none() {
    let (url, server) = serve_once(r#"{"data":{"user":null}}"#).await;
    assert!(Client::new(url).user("404".into()).await.unwrap().is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn graphql_errors_with_a_null_field_are_an_error() {
    let (url, server) = serve_once(r#"{"data":{"user":null},"errors":[{"message":"not authorised"}]}"#).await;
    let err = Client::new(url).user("1".into()).await.unwrap_err();
    assert!(err.to_string().contains("not authorised"), "{err}");
    server.await.unwrap();
}

#[tokio::test]
async fn mutation_uses_the_mutation_keyword_and_nested_selection() {
    let (url, server) = serve_once(
        r#"{"data":{"createPost":{"id":"9","title":"T","body":"B","author":{"id":"1","name":"Ann","role":"MEMBER"}}}}"#,
    )
    .await;
    let input = gql_query::PostInput { title: "T".into(), body: "B".into(), author_id: "1".into() };
    let post = Client::new(url).create_post(input).await.unwrap();
    assert_eq!(post.author.unwrap().name, "Ann");
    let (_, body) = server.await.unwrap();
    let sent: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(sent["query"].as_str().unwrap().starts_with("mutation createPost($input: PostInput!) {"));
    assert_eq!(sent["variables"]["input"]["authorId"], "1");
}
"##;

fn generate_and_test(spec: &str, name: &str, test_file: &str, test_source: &str) {
    let tmp = tempfile::tempdir().unwrap();
    generate_from_path(&fixture(spec), None, tmp.path(), Some(name)).expect("generation");
    let tests = tmp.path().join("tests");
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(
        tests.join(test_file),
        format!("{test_source}\n{MOCK_SERVER}"),
    )
    .unwrap();
    let status = cargo_test_in(tmp.path());
    assert!(
        status.success(),
        "cargo test in the generated {name} crate failed"
    );
}

#[test]
fn form_and_multipart_bodies_reach_the_server() {
    generate_and_test("forms.json", "forms_demo", "bodies.rs", FORMS_TEST);
}

#[test]
fn bool_and_array_flags_round_trip_through_the_cli() {
    generate_and_test("flags.json", "flags_demo", "flags.rs", FLAGS_TEST);
}

#[test]
fn graphql_queries_reach_the_server_with_selection_sets() {
    generate_and_test("schema.graphql", "gql_query", "queries.rs", GRAPHQL_TEST);
}

#[test]
fn clashing_names_compile_and_keep_wire_names() {
    generate_and_test("clashes.json", "clash_demo", "clashes.rs", CLASHES_TEST);
}

const AUTH_TEST: &str = r##"
use vault_demo::{Client, View};

#[tokio::test]
async fn credentials_go_in_their_declared_places() {
    let (url, server) = serve_once(r#"{"id":"a1","note":null,"kind":"item","score":1.5}"#).await;
    let client = Client::new(url)
        .with_credential("apiKey", "key-123")
        .with_credential("bearer", "tok-456");
    let item = client.get_item("a1".into(), Some(View::Full)).await.unwrap();
    assert_eq!(item.id, "a1");
    let (head, _) = server.await.unwrap();
    assert!(head.starts_with("GET /items/a1?view=full "), "{head}");
    assert_eq!(header(&head, "x-api-key"), "key-123");
    assert_eq!(header(&head, "authorization"), "Bearer tok-456");
}

#[tokio::test]
async fn env_credentials_are_read_by_name() {
    // SAFETY: this test is the only one in the binary that touches the env.
    unsafe { std::env::set_var("VAULT_ITEMS_API_KEY", "from-env") };
    let (url, server) = serve_once(r#"{"id":"a1"}"#).await;
    Client::new(url).with_env_credentials().get_item("a1".into(), None).await.unwrap();
    let (head, _) = server.await.unwrap();
    assert_eq!(header(&head, "x-api-key"), "from-env");
}

#[tokio::test]
async fn path_values_cannot_leave_their_segment() {
    let (url, server) = serve_once(r#"{"id":"x"}"#).await;
    Client::new(url).get_item("../../admin?x=1#y".into(), None).await.unwrap();
    let (head, _) = server.await.unwrap();
    assert!(head.starts_with("GET /items/..%2F..%2Fadmin%3Fx%3D1%23y "), "{head}");
    let err = Client::new("http://127.0.0.1:9").get_item("..".into(), None).await.unwrap_err();
    assert!(err.to_string().contains("invalid path parameter"), "{err}");
}

#[tokio::test]
async fn no_content_delete_succeeds() {
    let (url, server) = serve_status("204 No Content", "").await;
    Client::new(url).delete_item("a1".into()).await.unwrap();
    let (head, _) = server.await.unwrap();
    assert!(head.starts_with("DELETE /items/a1 "), "{head}");
}

#[tokio::test]
async fn error_responses_keep_their_body() {
    let (url, server) = serve_status("404 Not Found", r#"{"error":"no item a9"}"#).await;
    let err = Client::new(url).get_item("a9".into(), None).await.unwrap_err();
    let text = err.to_string();
    assert!(text.contains("404") && text.contains("no item a9"), "{text}");
    server.await.unwrap();
}
"##;

#[test]
fn openapi_31_auth_paths_and_empty_replies_work_end_to_end() {
    generate_and_test("auth31.yaml", "vault_demo", "auth.rs", AUTH_TEST);
}

#[test]
fn openapi_31_auth_is_wired_into_the_cli_and_mcp_json() {
    let tmp = tempfile::tempdir().unwrap();
    generate_from_path(
        &fixture("auth31.yaml"),
        None,
        tmp.path(),
        Some("vault_demo"),
    )
    .unwrap();
    let mcp: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(tmp.path().join("mcp.json")).unwrap())
            .unwrap();
    assert_eq!(
        mcp["env"],
        serde_json::json!([
            "OXIDE_BASE_URL",
            "VAULT_ITEMS_API_KEY",
            "VAULT_ITEMS_BEARER"
        ])
    );
    let main = std::fs::read_to_string(tmp.path().join("src/main.rs")).unwrap();
    assert!(
        main.contains("let client = client.with_env_credentials();"),
        "{main}"
    );
    assert!(main.contains("fn oxide_json_arg"), "{main}");
    let lib = std::fs::read_to_string(tmp.path().join("src/lib.rs")).unwrap();
    // 3.1 `type: [string, "null"]` became an optional field.
    assert!(lib.contains("pub note: Option<String>"), "{lib}");
}
