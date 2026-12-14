//! Descriptor-based `.proto` parsing (backlog item P-02): `oneof`, `map`,
//! nested types, `optional`, imports, well-known types, streaming RPCs and a
//! proto2 file all reach the IR, and the generated crate refers to the
//! `prost` types by the right paths.

use std::path::{Path, PathBuf};

use oxide_gen::ir::{ApiSpec, Field, StreamingMode, TypeDef};
use oxide_gen::parsers::proto::{parse, parse_file};
use oxide_gen::{generate_from_path, generate_from_path_with, GenerateOptions};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn fields<'a>(spec: &'a ApiSpec, ty: &str) -> &'a [Field] {
    match spec.types.iter().find(|t| t.name() == ty) {
        Some(TypeDef::Struct { fields, .. }) => fields,
        other => panic!("expected struct {ty}, got {other:?}"),
    }
}

fn field<'a>(spec: &'a ApiSpec, ty: &str, name: &str) -> &'a Field {
    fields(spec, ty)
        .iter()
        .find(|f| f.name == name)
        .unwrap_or_else(|| panic!("no field {ty}.{name}"))
}

fn variants(spec: &ApiSpec, ty: &str) -> Vec<(String, Option<String>)> {
    match spec.types.iter().find(|t| t.name() == ty) {
        Some(TypeDef::Enum { variants, .. }) => variants
            .iter()
            .map(|v| (v.name.clone(), v.serde_rename.clone()))
            .collect(),
        other => panic!("expected enum {ty}, got {other:?}"),
    }
}

fn shapes() -> ApiSpec {
    parse_file(&fixture("shapes.proto"), &[]).expect("shapes.proto")
}

#[test]
fn nested_messages_and_enums_are_flattened() {
    let spec = shapes();
    let names: Vec<&str> = spec.types.iter().map(|t| t.name()).collect();
    assert_eq!(
        names,
        [
            // The spec's own types, in declaration order.
            "Order",
            "OrderLine",
            "OrderLineKind",
            "OrderStatus",
            "GetOrderRequest",
            "ListOrdersRequest",
            // Imported types that an RPC or a field uses.
            "Money",
            "Empty",
            "Timestamp",
            "Region",
        ]
    );
    assert_eq!(field(&spec, "Order", "lines").rust_type, "Vec<OrderLine>");
    assert_eq!(field(&spec, "Order", "status").rust_type, "OrderStatus");
    assert_eq!(field(&spec, "OrderLine", "kind").rust_type, "OrderLineKind");
    assert_eq!(
        variants(&spec, "OrderStatus"),
        [
            (
                "StatusUnspecified".into(),
                Some("STATUS_UNSPECIFIED".into())
            ),
            ("StatusOpen".into(), Some("STATUS_OPEN".into())),
            ("StatusPaid".into(), Some("STATUS_PAID".into())),
        ]
    );
}

#[test]
fn map_fields_become_hash_maps() {
    let spec = shapes();
    assert_eq!(
        field(&spec, "Order", "labels").rust_type,
        "std::collections::HashMap<String, String>"
    );
    assert_eq!(
        field(&spec, "Order", "lines_by_slot").rust_type,
        "std::collections::HashMap<i32, OrderLine>"
    );
    // The synthetic map-entry messages are not types of their own.
    assert!(!spec.types.iter().any(|t| t.name().contains("Entry")));
}

#[test]
fn oneof_members_become_optional_fields() {
    let spec = shapes();
    for (name, ty) in [
        ("card_token", "Option<String>"),
        ("cash", "Option<Money>"),
        ("voucher", "Option<OrderLine>"),
    ] {
        let f = field(&spec, "Order", name);
        assert_eq!(f.rust_type, ty);
        assert!(f.optional);
        assert!(
            f.description
                .as_deref()
                .unwrap()
                .contains("Member of oneof `payment`"),
            "{f:?}"
        );
    }
}

#[test]
fn optional_message_and_scalar_fields() {
    let spec = shapes();
    let note = field(&spec, "Order", "note");
    assert_eq!(
        (note.rust_type.as_str(), note.optional),
        ("Option<String>", true)
    );
    // A plain proto3 scalar has no presence.
    let id = field(&spec, "Order", "id");
    assert_eq!((id.rust_type.as_str(), id.optional), ("String", false));
    // Singular message fields always have presence.
    let parent = field(&spec, "Order", "parent");
    assert_eq!(
        (parent.rust_type.as_str(), parent.optional),
        ("Option<Order>", true)
    );
    assert_eq!(field(&spec, "Order", "signature").rust_type, "Vec<u8>");
    // Keyword field names are raw identifiers; the wire name is unchanged.
    let ty = field(&spec, "Order", "r#type");
    assert_eq!(ty.serde_rename, None);
}

#[test]
fn imports_and_well_known_types_are_followed() {
    let spec = shapes();
    assert_eq!(
        field(&spec, "Order", "created_at").rust_type,
        "Option<Timestamp>"
    );
    assert_eq!(field(&spec, "Timestamp", "seconds").rust_type, "i64");
    assert_eq!(
        field(&spec, "OrderLine", "price").rust_type,
        "Option<Money>"
    );
    assert_eq!(field(&spec, "Money", "units").rust_type, "i64");
    assert_eq!(field(&spec, "Order", "region").rust_type, "Region");

    let bundle = spec.proto.as_ref().expect("bundle");
    assert_eq!(bundle.package_module.as_deref(), Some("demo::shapes::v1"));
    let path = |name: &str| {
        bundle
            .type_paths
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("no path for {name}"))
            .path
            .as_str()
    };
    assert_eq!(path("OrderLineKind"), "demo::shapes::v1::order::line::Kind");
    assert_eq!(path("Money"), "demo::common::Money");
    assert_eq!(path("Timestamp"), "google::protobuf::Timestamp");
}

#[test]
fn comments_become_descriptions() {
    let spec = shapes();
    let order = spec.types.iter().find(|t| t.name() == "Order").unwrap();
    let TypeDef::Struct { description, .. } = order else {
        panic!("struct")
    };
    assert_eq!(
        description.as_deref(),
        Some("An order with every field shape the generator supports.")
    );
    let op = spec
        .operations
        .iter()
        .find(|o| o.id == "get_order")
        .unwrap();
    assert_eq!(op.description.as_deref(), Some("Fetch one order."));
}

#[test]
fn unary_and_streaming_rpcs() {
    let spec = shapes();
    let op = |id: &str| {
        spec.operations
            .iter()
            .find(|o| o.id == id)
            .unwrap_or_else(|| panic!("no op {id}"))
    };
    assert_eq!(op("get_order").streaming, StreamingMode::Unary);
    assert_eq!(op("list_orders").streaming, StreamingMode::ServerStream);
    assert_eq!(op("import_orders").streaming, StreamingMode::ClientStream);
    assert_eq!(op("sync_orders").streaming, StreamingMode::BidiStream);
    assert_eq!(op("import_orders").return_type, "Money");
    assert_eq!(op("ping").params[0].rust_type, "Empty");
    assert_eq!(op("ping").return_type, "Empty");
    // The second service repeats a method name; it gets a service prefix.
    let admin = op("admin_get_order");
    assert_eq!(admin.original_id, "AdminGetOrder");
    assert_eq!(admin.endpoint, "/Admin/GetOrder");
    assert_eq!(spec.operations.len(), 6);
}

#[test]
fn imports_are_only_read_from_include_dirs() {
    // The same file parsed from a string has no directory to import from.
    let raw = std::fs::read_to_string(fixture("shapes.proto")).unwrap();
    let err = parse(&raw).unwrap_err().to_string();
    assert!(err.contains("common/types.proto"), "{err}");

    // An explicit include directory works when the spec lives elsewhere.
    let tmp = tempfile::tempdir().unwrap();
    let moved = tmp.path().join("moved.proto");
    std::fs::write(&moved, &raw).unwrap();
    assert!(parse_file(&moved, &[]).is_err());
    let spec = parse_file(&moved, &[fixture("")]).expect("with include dir");
    assert_eq!(spec.name, "demo_shapes_v1");

    // Imports cannot climb out of the include directories.
    let escape = tmp.path().join("escape.proto");
    std::fs::write(
        &escape,
        "syntax = \"proto3\";\nimport \"../moved.proto\";\n",
    )
    .unwrap();
    assert!(parse_file(&escape, &[]).is_err());
}

#[test]
fn proto2_is_supported() {
    let spec = parse_file(&fixture("legacy.proto"), &[]).expect("legacy.proto");
    let id = field(&spec, "Record", "id");
    assert_eq!((id.rust_type.as_str(), id.optional), ("String", false));
    let count = field(&spec, "Record", "count");
    assert_eq!(
        (count.rust_type.as_str(), count.optional),
        ("Option<i32>", true)
    );
    assert_eq!(field(&spec, "Record", "tags").rust_type, "Vec<String>");
    assert_eq!(field(&spec, "Record", "level").rust_type, "Option<Level>");
    // A group is a nested message.
    assert_eq!(
        field(&spec, "Record", "meta").rust_type,
        "Option<RecordMeta>"
    );
    assert_eq!(
        field(&spec, "RecordMeta", "author").rust_type,
        "Option<String>"
    );
    // A required message field has no `Option`.
    assert_eq!(field(&spec, "Record", "inner").rust_type, "RecordInner");
    // Extensions are not part of the message.
    assert!(!fields(&spec, "Record").iter().any(|f| f.name == "comment"));
    assert_eq!(spec.operations[0].endpoint, "/Records/Put");
}

#[test]
fn generated_crate_uses_prost_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let report =
        generate_from_path(&fixture("shapes.proto"), None, tmp.path(), None).expect("generation");
    assert!(report.file_named("descriptor.bin").is_some());

    let lib = std::fs::read_to_string(tmp.path().join("src/lib.rs")).unwrap();
    syn::parse_file(&lib).expect("lib.rs parses");
    let main = std::fs::read_to_string(tmp.path().join("src/main.rs")).unwrap();
    syn::parse_file(&main).expect("main.rs parses");
    for line in [
        "include!(concat!(env!(\"OUT_DIR\"), \"/oxide_protos.rs\"));",
        "pub use super::proto_tree::demo::shapes::v1::*;",
        "pub use proto::Order;",
        "pub use proto::order::Line as OrderLine;",
        "pub use proto::order::line::Kind as OrderLineKind;",
        "pub use proto_tree::demo::common::Money;",
        "pub use proto_tree::google::protobuf::Timestamp;",
        // Client streaming: a stream goes in, one message comes back.
        "pub async fn import_orders(&self, request: impl futures_util::Stream<Item = Order> + Send + 'static) -> anyhow::Result<Money> {",
        "proto::admin_client::AdminClient::connect",
    ] {
        assert!(lib.contains(line), "missing `{line}`\n{lib}");
    }

    let cargo = std::fs::read_to_string(tmp.path().join("Cargo.toml")).unwrap();
    assert!(cargo.contains("[build-dependencies]\ntonic-build = \"0.12\"\nprost = \"0.13\"\nprost-types = \"0.13\"\n"), "{cargo}");
    let build = std::fs::read_to_string(tmp.path().join("build.rs")).unwrap();
    assert!(build.contains(".compile_fds(descriptors)?"), "{build}");

    // The descriptor set holds the spec, its imports and the well-known
    // types it uses.
    use prost::Message as _;
    let bytes = std::fs::read(tmp.path().join("proto/descriptor.bin")).unwrap();
    let set = prost_types::FileDescriptorSet::decode(bytes.as_slice()).unwrap();
    let mut files: Vec<&str> = set.file.iter().map(|f| f.name()).collect();
    files.sort_unstable();
    assert_eq!(
        files,
        [
            "common/types.proto",
            "google/protobuf/empty.proto",
            "google/protobuf/timestamp.proto",
            "shapes.proto",
        ]
    );
}

#[test]
fn include_dirs_reach_the_cli_entry_point() {
    let tmp = tempfile::tempdir().unwrap();
    let moved = tmp.path().join("moved.proto");
    std::fs::copy(fixture("shapes.proto"), &moved).unwrap();
    let out = tmp.path().join("out");
    assert!(generate_from_path(&moved, None, &out, None).is_err());
    let mut options = GenerateOptions::default();
    options.proto_include_dirs = vec![fixture("")];
    generate_from_path_with(&moved, None, &out, None, &options).expect("generation");
    assert!(out.join("proto/descriptor.bin").exists());
}
