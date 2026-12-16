//! Spec shapes found in large real-world specs (backlog item P-01) that used
//! to produce crates which did not compile. Each test builds the smallest
//! spec with the shape and checks the generated source; `scripts/real-specs.sh`
//! compiles the real specs.

use oxide_gen::emit::rust_lib;
use oxide_gen::parsers::{graphql, openapi};

fn openapi_lib(paths_and_components: &str) -> String {
    let raw = format!(
        r#"{{ "openapi": "3.0.0", "info": {{ "title": "T", "version": "1.0.0" }}, {paths_and_components} }}"#
    );
    let spec = openapi::parse(&raw).expect("parse");
    let lib = rust_lib::render(&spec);
    syn::parse_file(&lib).unwrap_or_else(|e| panic!("lib.rs does not parse: {e}\n{lib}"));
    lib
}

fn graphql_lib(sdl: &str) -> String {
    let spec = graphql::parse(sdl).expect("parse");
    let lib = rust_lib::render(&spec);
    syn::parse_file(&lib).unwrap_or_else(|e| panic!("lib.rs does not parse: {e}\n{lib}"));
    lib
}

#[test]
fn list_and_enum_query_parameters_are_serialised() {
    let lib = openapi_lib(
        r##""paths": { "/pets/{kinds}": { "get": { "operationId": "find",
            "parameters": [
              { "name": "tags", "in": "query", "schema": { "type": "array", "items": { "type": "string" } } },
              { "name": "state", "in": "query", "required": true, "schema": { "$ref": "#/components/schemas/State" } },
              { "name": "limit", "in": "query", "schema": { "type": "integer" } },
              { "name": "X-Kinds", "in": "header", "schema": { "type": "array", "items": { "type": "string" } } },
              { "name": "kinds", "in": "path", "required": true, "schema": { "type": "array", "items": { "type": "string" } } }
            ],
            "responses": { "200": { "description": "ok" } } } } },
          "components": { "schemas": { "State": { "type": "string", "enum": ["open", "closed"] } } }"##,
    );
    for line in [
        "if let Some(p) = tags.as_ref() { for v in Self::oxide_param_values(p) { req = req.query(&[(\"tags\", v)]); } }",
        "for v in Self::oxide_param_values(&state) { req = req.query(&[(\"state\", v)]); }",
        // Plain values keep the direct form.
        "if let Some(v) = limit.as_ref() { req = req.query(&[(\"limit\", v.to_string())]); }",
        "if let Some(p) = x_kinds.as_ref() { req = req.header(\"X-Kinds\", Self::oxide_param_values(p).join(\",\")); }",
        "kinds = Self::oxide_path_segment(&Self::oxide_param_values(&kinds).join(\",\"))?",
        "fn oxide_param_values<T: Serialize>(value: &T) -> Vec<String> {",
    ] {
        assert!(lib.contains(line), "missing `{line}`\n{lib}");
    }
}

#[test]
fn helper_is_only_emitted_when_needed() {
    let lib = openapi_lib(
        r#""paths": { "/a": { "get": { "operationId": "a",
            "parameters": [ { "name": "q", "in": "query", "schema": { "type": "string" } } ],
            "responses": { "200": { "description": "ok" } } } } }"#,
    );
    assert!(!lib.contains("oxide_param_values"), "{lib}");
}

#[test]
fn referenced_and_path_level_parameters_are_resolved() {
    let lib = openapi_lib(
        r##""paths": { "/repos/{owner}/{repo}": {
            "parameters": [ { "$ref": "#/components/parameters/owner" } ],
            "get": { "operationId": "getRepo",
              "parameters": [ { "$ref": "#/components/parameters/repo" }, { "$ref": "#/components/parameters/missing" } ],
              "responses": { "200": { "$ref": "#/components/responses/repo" } } },
            "patch": { "operationId": "editRepo",
              "requestBody": { "$ref": "#/components/requestBodies/edit" },
              "responses": { "200": { "description": "ok",
                "content": { "application/vnd.example+json": { "schema": { "$ref": "#/components/schemas/Repo" } } } } } } } },
          "components": {
            "parameters": {
              "owner": { "name": "owner", "in": "path", "required": true, "schema": { "type": "string" } },
              "repo": { "name": "repo", "in": "path", "required": true, "schema": { "type": "string" } } },
            "requestBodies": { "edit": { "required": true,
              "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Repo" } } } } },
            "responses": { "repo": { "description": "ok",
              "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Repo" } } } } },
            "schemas": { "Repo": { "type": "object", "properties": { "name": { "type": "string" } } } } }"##,
    );
    for line in [
        "pub async fn get_repo(&self, repo: String, owner: String) -> anyhow::Result<Repo> {",
        "let url = format!(\"{base}/repos/{owner}/{repo}\", base = self.base_url, owner = Self::oxide_path_segment(&owner.to_string())?, repo = Self::oxide_path_segment(&repo.to_string())?);",
        "pub async fn edit_repo(&self, owner: String, body: Repo) -> anyhow::Result<Repo> {",
    ] {
        assert!(lib.contains(line), "missing `{line}`\n{lib}");
    }
}

#[test]
fn form_and_multipart_request_bodies_are_sent() {
    let lib = openapi_lib(
        r##""paths": {
            "/charge": { "post": { "operationId": "charge",
              "requestBody": { "required": true, "content": { "application/x-www-form-urlencoded": { "schema": { "type": "object" } } } },
              "responses": { "200": { "description": "ok" } } } },
            "/files": { "post": { "operationId": "upload",
              "requestBody": { "content": { "multipart/form-data": { "schema": { "$ref": "#/components/schemas/Upload" } } } },
              "responses": { "200": { "description": "ok" } } } } },
          "components": { "schemas": { "Upload": { "type": "object", "properties": {
            "file": { "type": "string", "format": "binary" }, "purpose": { "type": "string" } } } } }"##,
    );
    for line in [
        "pub async fn charge(&self, body: serde_json::Value) -> anyhow::Result<serde_json::Value> {",
        "{ let v = &body; req = req.form(&Self::oxide_form_pairs(&serde_json::to_value(v)?)); }",
        "pub async fn upload(&self, body: Option<Upload>) -> anyhow::Result<serde_json::Value> {",
        "if let Some(v) = body.as_ref() { req = req.multipart(Self::oxide_multipart(&serde_json::to_value(v)?, &[\"file\"])?); }",
        "fn oxide_form_pairs(value: &serde_json::Value) -> Vec<(String, String)> {",
        "fn oxide_multipart(value: &serde_json::Value, binary_fields: &[&str])",
    ] {
        assert!(lib.contains(line), "missing `{line}`\n{lib}");
    }
}

#[test]
fn json_bodies_need_no_form_helpers_and_raw_bodies_are_left_out() {
    let lib = openapi_lib(
        r#""paths": {
            "/a": { "post": { "operationId": "a",
              "requestBody": { "required": true, "content": {
                "application/x-www-form-urlencoded": { "schema": { "type": "object" } },
                "application/json": { "schema": { "type": "object" } } } },
              "responses": { "200": { "description": "ok" } } } },
            "/b": { "post": { "operationId": "b",
              "requestBody": { "content": { "application/octet-stream": { "schema": { "type": "string", "format": "binary" } } } },
              "responses": { "200": { "description": "ok" } } } } }"#,
    );
    // JSON wins when a body offers both.
    assert!(
        lib.contains("{ let v = &body; req = req.json(v); }"),
        "{lib}"
    );
    assert!(!lib.contains("oxide_form_pairs"), "{lib}");
    assert!(
        lib.contains("pub async fn b(&self) -> anyhow::Result<serde_json::Value> {"),
        "{lib}"
    );
}

#[test]
fn clashing_names_are_made_unique() {
    let lib = openapi_lib(
        r##""paths": { "/calls": { "get": { "operationId": "list",
            "parameters": [
              { "name": "StartTime", "in": "query", "schema": { "type": "string" } },
              { "name": "StartTime<", "in": "query", "schema": { "type": "string" } },
              { "name": "StartTime>", "in": "query", "schema": { "type": "string" } },
              { "name": "url", "in": "query", "schema": { "type": "string" } },
              { "name": "req", "in": "query", "required": true, "schema": { "type": "string" } }
            ],
            "responses": { "200": { "description": "ok",
              "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Client" } } } } } },
            "post": { "operationId": "List", "responses": { "200": { "description": "ok" } } } } },
          "components": { "schemas": {
            "Client": { "type": "object", "properties": {
              "1": { "type": "integer" }, "-1": { "type": "integer" }, "+1": { "type": "integer" },
              "missing": { "$ref": "#/components/schemas/Nowhere" },
              "option": { "$ref": "#/components/schemas/Option" } } },
            "client": { "type": "string", "enum": ["a", "A", "b"] },
            "Option": { "type": "object", "properties": { "v": { "type": "string" } } } } }"##,
    );
    for line in [
        // Parameters: same snake_case name, and names of generated locals.
        "start_time: Option<String>, start_time_2: Option<String>, start_time_3: Option<String>, url_2: Option<String>, req_2: String",
        "if let Some(v) = start_time_3.as_ref() { req = req.query(&[(\"StartTime>\", v.to_string())]); }",
        "if let Some(v) = url_2.as_ref() { req = req.query(&[(\"url\", v.to_string())]); }",
        "req = req.query(&[(\"req\", req_2.to_string())]);",
        // Operation ids.
        "pub async fn list(&self",
        "pub async fn list_2(&self)",
        // Types: reserved names and duplicates; references follow.
        "pub struct Client2 {",
        "pub enum Client3 {",
        "pub struct Option2 {",
        "pub option: Option<Option2>,",
        "-> anyhow::Result<Client2> {",
        // Fields and variants.
        "pub _1: Option<i64>,",
        "pub _1_2: Option<i64>,",
        "pub _1_3: Option<i64>,",
        "    A,\n    #[serde(rename = \"A\")]\n    A2,",
        // A reference to a schema that does not exist.
        "pub missing: Option<serde_json::Value>,",
    ] {
        assert!(lib.contains(line), "missing `{line}`\n{lib}");
    }
    let main = oxide_gen::emit::rust_cli::render(
        &openapi::parse(
            r#"{ "openapi": "3.0.0", "info": { "title": "T", "version": "1.0.0" },
                 "paths": { "/a": {
                   "get": { "operationId": "list", "responses": { "200": { "description": "ok" } } },
                   "post": { "operationId": "List", "responses": { "200": { "description": "ok" } } } } } }"#,
        )
        .unwrap(),
    );
    syn::parse_file(&main).expect("main.rs parses");
    assert!(main.contains("Command::List {} =>"), "{main}");
    assert!(main.contains("Command::List2 {} =>"), "{main}");
    assert!(main.contains("client.list_2().await?"), "{main}");
}

#[test]
fn recursive_types_are_boxed() {
    let lib = openapi_lib(
        r##""paths": {},
          "components": { "schemas": {
            "Node": { "type": "object", "required": ["next"], "properties": {
              "next": { "$ref": "#/components/schemas/Node" },
              "parent": { "$ref": "#/components/schemas/Node" },
              "children": { "type": "array", "items": { "$ref": "#/components/schemas/Node" } },
              "leaf": { "$ref": "#/components/schemas/Leaf" } } },
            "Leaf": { "type": "object", "properties": { "name": { "type": "string" } } },
            "A": { "type": "object", "properties": { "b": { "$ref": "#/components/schemas/BAlias" } } },
            "BAlias": { "$ref": "#/components/schemas/B" },
            "B": { "type": "object", "properties": { "a": { "$ref": "#/components/schemas/A" } } },
            "Loop1": { "$ref": "#/components/schemas/Loop2" },
            "Loop2": { "$ref": "#/components/schemas/Loop1" } } }"##,
    );
    for line in [
        "pub next: Box<Node>,",
        "pub parent: Option<Box<Node>>,",
        // A list is already behind a pointer.
        "pub children: Option<Vec<Node>>,",
        "pub leaf: Option<Leaf>,",
        // A cycle through an alias.
        "pub b: Option<Box<BAlias>>,",
        "pub a: Option<Box<A>>,",
        // Aliases that only point at each other.
        "pub type Loop1 = serde_json::Value;",
        "pub type Loop2 = Loop1;",
    ] {
        assert!(lib.contains(line), "missing `{line}`\n{lib}");
    }
}

#[test]
fn graphql_interfaces_unions_and_scalars() {
    let lib = graphql_lib(
        r#"
        scalar DateTime
        interface Node { id: ID! }
        union SearchResult = User | Repo
        type User implements Node { id: ID! createdAt: DateTime! best: Repo manager: User }
        type Repo implements Node { id: ID! owner: User! topics: [Topic!] }
        type Query {
          node(id: ID!): Node
          search(query: String!, firstName: String): [SearchResult!]!
        }
        "#,
    );
    for line in [
        "pub type DateTime = serde_json::Value;",
        "pub struct Node {",
        "pub type SearchResult = serde_json::Value;",
        // User -> Repo -> User is a cycle; so is User -> User.
        "pub best: Option<Box<Repo>>,",
        "pub manager: Option<Box<User>>,",
        // An object-typed field can be left out of a default selection
        // set, so it is optional even when the schema says `User!`.
        "pub owner: Option<Box<User>>,",
        // `Topic` is not defined anywhere.
        "pub topics: Option<Vec<serde_json::Value>>,",
        // `node` is nullable: no such node gives `None`.
        "pub async fn node(&self, id: String) -> anyhow::Result<Option<Node>> {",
        // An argument named like a generated local is renamed; the GraphQL
        // document and the variables keep the schema's names.
        "pub async fn search(&self, query_2: String, first_name: Option<String>) -> anyhow::Result<Vec<SearchResult>> {",
        "vars.insert(\"query\".to_string(), serde_json::to_value(&query_2)?);",
        "vars.insert(\"firstName\".to_string(), serde_json::to_value(v)?);",
        "search(query: $query, firstName: $firstName)",
        // Variables use the schema's GraphQL types; the union selects
        // `__typename`, the interface its fields.
        "query search($query: String!, $firstName: String) { search(query: $query, firstName: $firstName) { __typename } }",
        "query node($id: ID!) { node(id: $id) { id } }",
    ] {
        assert!(lib.contains(line), "missing `{line}`\n{lib}");
    }
}
