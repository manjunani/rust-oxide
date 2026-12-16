//! End to end: a generated-style tool folder, loaded from disk and served
//! through the lean toolset.

#![cfg(unix)]

use oxide_mcp_server::ToolRegistry;
use oxide_toolset::LeanToolset;
use serde_json::json;

#[tokio::test]
async fn search_then_call_a_tool_loaded_from_mcp_json() {
    let tmp = tempfile::tempdir().unwrap();
    let crate_dir = tmp.path().join("pets");
    std::fs::create_dir_all(&crate_dir).unwrap();
    let script = crate_dir.join("pets-cli");
    std::fs::write(
        &script,
        "#!/bin/sh\necho '[{\"id\":1,\"name\":\"Rex\",\"notes\":null,\"vet\":\"Dr A\"},{\"id\":2,\"name\":\"Tom\",\"notes\":null,\"vet\":\"Dr B\"}]'\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let manifest = json!({
        "name": "pets",
        "command": "pets-cli",
        "env": ["OXIDE_BASE_URL"],
        "tools": [
            { "name": "list_pets", "description": "List all pets", "subcommand": "list-pets",
              "inputSchema": { "type": "object", "properties": {}, "required": [] } },
            { "name": "create_pet", "description": "Create a pet", "subcommand": "create-pet",
              "inputSchema": { "type": "object", "properties": {}, "required": [] } }
        ]
    });
    std::fs::write(crate_dir.join("mcp.json"), manifest.to_string()).unwrap();

    let mut full = ToolRegistry::new();
    assert_eq!(full.load_dir(tmp.path()).unwrap(), 2);
    let lean = LeanToolset::new(full).into_registry();
    assert_eq!(lean.len(), 3);

    let found = lean
        .get("search_tools")
        .unwrap()
        .invoke(json!({ "query": "list pets" }))
        .await
        .unwrap();
    assert_eq!(found["tools"][0]["name"], "list_pets", "{found}");

    let out = lean
        .get("call_tool")
        .unwrap()
        .invoke(json!({ "name": "list_pets", "fields": ["id", "name"] }))
        .await
        .unwrap();
    assert_eq!(
        out,
        json!([{ "id": 1, "name": "Rex" }, { "id": 2, "name": "Tom" }])
    );
}
