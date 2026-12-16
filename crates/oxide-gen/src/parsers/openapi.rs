//! OpenAPI 3.x parser.
//!
//! Translates an OpenAPI document (JSON or YAML) into our [`ApiSpec`] IR. The
//! parser intentionally covers the common case — primitive types, simple
//! object schemas, `$ref`s to component schemas, parameters, request bodies
//! and responses, and JSON request and response bodies.
//! Anything more exotic (`oneOf`/`anyOf`/`allOf`, polymorphism, nested
//! anonymous object schemas) degrades to `serde_json::Value` so the
//! generated crate still compiles. Request bodies are sent as JSON, as
//! `application/x-www-form-urlencoded` or as `multipart/form-data`, in that
//! order of preference; other bodies (raw binary, XML) are left out of the
//! generated method.
//!
//! Two component schemas whose names give the same Rust type name
//! (`Pet` and `pet`) get distinct names (`Pet`, `Pet2`), and every `$ref`
//! points at the right one.

use openapiv3::{
    APIKeyLocation, ArrayType, Components, IntegerFormat, MediaType, NumberFormat, ObjectType,
    OpenAPI, Operation as OpenApiOp, Parameter, ParameterSchemaOrContent, PathItem, ReferenceOr,
    Schema, SchemaKind, SecurityScheme, StatusCode, Type as SchemaType, VariantOrUnknownOrEmpty,
};

use crate::error::Result;
use crate::ir::{
    ApiKind, ApiSpec, AuthKind, AuthScheme, BodyEncoding, EnumVariant, Field, HttpMethod,
    Operation, Param, ParamLocation, Protocol, StreamingMode, TypeDef,
};
use crate::parsers::naming::{crate_name, pascal_ident, snake_ident};

/// Parse an OpenAPI spec from a JSON or YAML string.
pub fn parse(raw: &str) -> Result<ApiSpec> {
    let doc: serde_json::Value = if looks_like_json(raw) {
        serde_json::from_str(raw)?
    } else {
        serde_yaml::from_str(raw)?
    };
    let api: OpenAPI = if is_openapi_31(&doc) {
        // 3.1 goes through a JSON value to be rewritten; serde_json's map
        // sorts keys, so paths and schemas are read in sorted order here.
        let mut doc = doc;
        downgrade_31(&mut doc);
        serde_json::from_value(doc)?
    } else if looks_like_json(raw) {
        // Parse 3.0 straight from the text to keep the spec's own order
        // of paths and schemas (it decides which clashing name gets a
        // suffix).
        serde_json::from_str(raw)?
    } else {
        serde_yaml::from_str(raw)?
    };

    let title = api.info.title.clone();
    let version = if api.info.version.is_empty() {
        "0.1.0".to_string()
    } else {
        api.info.version.clone()
    };
    let description = api.info.description.clone();
    let base_url = api.servers.first().map(|s| strip_template(&s.url));

    // One Rust name per component schema, unique even when two keys give
    // the same PascalCase name.
    let mut names = std::collections::HashMap::new();
    // Names the generated code defines itself are taken from the start.
    let mut taken: std::collections::HashSet<String> = crate::emit::safe::RESERVED_TYPE_NAMES
        .iter()
        .map(|s| s.to_string())
        .collect();
    if let Some(components) = api.components.as_ref() {
        for key in components.schemas.keys() {
            let base = pascal_ident(key);
            let mut name = base.clone();
            let mut n = 2usize;
            while !taken.insert(name.clone()) {
                name = format!("{base}{n}");
                n += 1;
            }
            names.insert(key.clone(), name);
        }
    }
    let _names = SchemaNames::set(names);

    let mut types = Vec::new();
    if let Some(components) = api.components.as_ref() {
        for (name, schema_ref) in &components.schemas {
            if let Some(td) = schema_to_typedef(name, schema_ref) {
                types.push(td);
            }
        }
    }

    let auth = security_schemes(&api, &crate_name(&title));

    let mut operations = Vec::new();
    for (path, item_ref) in &api.paths.paths {
        let ReferenceOr::Item(item) = item_ref else {
            continue;
        };
        collect_operations(path, item, api.components.as_ref(), &mut operations);
    }

    Ok(ApiSpec {
        name: crate_name(&title),
        display_name: title,
        version,
        description,
        kind: ApiKind::OpenApi,
        base_url,
        types,
        operations,
        raw_spec: None,
        proto: None,
        auth,
    })
}

/// Collect the spec's `securitySchemes` as [`AuthScheme`]s. Each gets the
/// environment variable `<CRATE>_<SCHEME>` (upper case, `[A-Z0-9_]` only).
/// Schemes that are only `$ref`s are skipped.
fn security_schemes(api: &OpenAPI, crate_name: &str) -> Vec<AuthScheme> {
    let Some(components) = api.components.as_ref() else {
        return Vec::new();
    };
    let mut out: Vec<AuthScheme> = Vec::new();
    for (key, scheme_ref) in &components.security_schemes {
        let ReferenceOr::Item(scheme) = scheme_ref else {
            continue;
        };
        let kind = match scheme {
            SecurityScheme::APIKey { location, name, .. } => match location {
                APIKeyLocation::Header => AuthKind::Header { name: name.clone() },
                APIKeyLocation::Query => AuthKind::Query { name: name.clone() },
                APIKeyLocation::Cookie => AuthKind::Cookie { name: name.clone() },
            },
            SecurityScheme::HTTP { scheme, .. } => {
                if scheme.eq_ignore_ascii_case("basic") {
                    AuthKind::Basic
                } else {
                    AuthKind::Bearer
                }
            }
            SecurityScheme::OAuth2 { .. } | SecurityScheme::OpenIDConnect { .. } => {
                AuthKind::Bearer
            }
        };
        let mut env_var = env_var_name(&format!("{crate_name}_{key}"));
        let base = env_var.clone();
        let mut n = 2usize;
        while out.iter().any(|a| a.env_var == env_var) {
            env_var = format!("{base}_{n}");
            n += 1;
        }
        out.push(AuthScheme {
            name: key.clone(),
            env_var,
            kind,
        });
    }
    out
}

/// `pet-store_apiKey` → `PET_STORE_API_KEY`: shouty snake case, with every
/// character outside `[A-Z0-9_]` dropped, never starting with a digit.
pub(crate) fn env_var_name(raw: &str) -> String {
    use heck::ToShoutySnakeCase;
    let mut out: String = raw
        .to_shouty_snake_case()
        .chars()
        .filter(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
        .collect();
    if out.is_empty() || out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert_str(0, "API_");
    }
    out
}

/// `true` when the document declares OpenAPI 3.1.x.
fn is_openapi_31(doc: &serde_json::Value) -> bool {
    doc.get("openapi")
        .and_then(|v| v.as_str())
        .is_some_and(|v| v.starts_with("3.1"))
}

/// Rewrite an OpenAPI 3.1 document into the 3.0 shape the parser reads.
///
/// * `type: [T, "null"]` becomes `type: T` plus `nullable: true` (a list
///   with several non-null types drops `type`, so the value is untyped).
/// * `const: v` becomes `enum: [v]`.
/// * numeric `exclusiveMinimum` / `exclusiveMaximum` become `minimum` /
///   `maximum` with the 3.0 boolean flag.
/// * schema `examples` lists, `$schema`, `jsonSchemaDialect`, `webhooks`,
///   `pathItems`, `license.identifier` and security schemes of types 3.0
///   does not know (`mutualTLS`) are dropped; a missing `paths` becomes `{}`.
fn downgrade_31(doc: &mut serde_json::Value) {
    use serde_json::Value;
    if let Some(obj) = doc.as_object_mut() {
        obj.insert("openapi".into(), Value::String("3.0.3".into()));
        obj.remove("jsonSchemaDialect");
        obj.remove("webhooks");
        obj.entry("paths")
            .or_insert_with(|| Value::Object(Default::default()));
        if let Some(license) = obj
            .get_mut("info")
            .and_then(|i| i.get_mut("license"))
            .and_then(|l| l.as_object_mut())
        {
            license.remove("identifier");
        }
        if let Some(components) = obj.get_mut("components").and_then(|c| c.as_object_mut()) {
            components.remove("pathItems");
            if let Some(schemes) = components
                .get_mut("securitySchemes")
                .and_then(|s| s.as_object_mut())
            {
                schemes.retain(|_, v| {
                    matches!(
                        v.get("type").and_then(|t| t.as_str()),
                        Some("apiKey" | "http" | "oauth2" | "openIdConnect") | None
                    )
                });
            }
        }
    }
    downgrade_schema_keywords(doc);
}

/// Keys whose value is a map from user-chosen names to objects (property
/// names, schema names, paths, …). The map itself is not a schema, so the
/// keyword rewrites must not run on it: a property called `const` or `type`
/// stays as it is.
const NAME_MAPS: &[&str] = &[
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "schemas",
    "paths",
    "responses",
    "securitySchemes",
    "headers",
    "content",
    "examples",
    "links",
    "callbacks",
    "requestBodies",
    "variables",
    "mapping",
    "encoding",
    "scopes",
];

fn downgrade_schema_keywords(value: &mut serde_json::Value) {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            map.remove("$schema");
            if let Some(Value::Array(types)) = map.get("type").cloned() {
                let non_null: Vec<&Value> = types
                    .iter()
                    .filter(|t| t.as_str() != Some("null"))
                    .collect();
                if non_null.len() < types.len() {
                    map.insert("nullable".into(), Value::Bool(true));
                }
                match non_null.as_slice() {
                    [one] => {
                        map.insert("type".into(), (*one).clone());
                    }
                    _ => {
                        map.remove("type");
                    }
                }
            }
            if !map.get("const").is_some_and(Value::is_object) {
                if let Some(c) = map.remove("const") {
                    map.insert("enum".into(), Value::Array(vec![c]));
                }
            }
            for (exclusive, bound) in [
                ("exclusiveMinimum", "minimum"),
                ("exclusiveMaximum", "maximum"),
            ] {
                if let Some(Value::Number(n)) = map.get(exclusive).cloned() {
                    map.insert(bound.into(), Value::Number(n));
                    map.insert(exclusive.into(), Value::Bool(true));
                }
            }
            if matches!(map.get("examples"), Some(Value::Array(_))) {
                map.remove("examples");
            }
            for (key, v) in map.iter_mut() {
                if NAME_MAPS.contains(&key.as_str()) {
                    if let Value::Object(named) = v {
                        for child in named.values_mut() {
                            downgrade_schema_keywords(child);
                        }
                        continue;
                    }
                }
                downgrade_schema_keywords(v);
            }
        }
        Value::Array(items) => {
            for v in items {
                downgrade_schema_keywords(v);
            }
        }
        _ => {}
    }
}

fn looks_like_json(raw: &str) -> bool {
    raw.trim_start().starts_with('{')
}

fn strip_template(url: &str) -> String {
    // Strip server-template parameters like `{scheme}://{host}` — we only need
    // a usable default. If templates dominate we just keep the raw string.
    url.to_string()
}

// ---------------------------------------------------------------------------
// Schemas → TypeDef
// ---------------------------------------------------------------------------

fn schema_to_typedef(name: &str, schema_ref: &ReferenceOr<Schema>) -> Option<TypeDef> {
    let schema = match schema_ref {
        ReferenceOr::Item(s) => s,
        // A top-level alias `Foo: $ref Bar` is rare; emit as a Rust alias.
        ReferenceOr::Reference { reference } => {
            return Some(TypeDef::Alias {
                name: schema_name(name),
                target: reference_name(reference),
            });
        }
    };

    let description = schema_description(schema);
    let rust_name = schema_name(name);

    match &schema.schema_kind {
        SchemaKind::Type(SchemaType::String(s)) => {
            if !s.enumeration.is_empty() {
                let variants: Vec<EnumVariant> = s
                    .enumeration
                    .iter()
                    .filter_map(|v| {
                        v.as_ref().map(|orig| {
                            let pascal = pascal_ident(orig);
                            let serde_rename = (pascal != *orig).then(|| orig.clone());
                            EnumVariant {
                                name: pascal,
                                serde_rename,
                            }
                        })
                    })
                    .collect();
                if !variants.is_empty() {
                    return Some(TypeDef::Enum {
                        name: rust_name,
                        description,
                        variants,
                    });
                }
            }
            Some(TypeDef::Alias {
                name: rust_name,
                target: "String".into(),
            })
        }
        SchemaKind::Type(SchemaType::Object(obj)) => Some(TypeDef::Struct {
            name: rust_name,
            description,
            fields: object_fields(obj),
        }),
        SchemaKind::Type(SchemaType::Array(arr)) => Some(TypeDef::Alias {
            name: rust_name,
            target: format!("Vec<{}>", array_item_type(arr)),
        }),
        SchemaKind::Type(SchemaType::Integer(_)) => Some(TypeDef::Alias {
            name: rust_name,
            target: "i64".into(),
        }),
        SchemaKind::Type(SchemaType::Number(_)) => Some(TypeDef::Alias {
            name: rust_name,
            target: "f64".into(),
        }),
        SchemaKind::Type(SchemaType::Boolean(_)) => Some(TypeDef::Alias {
            name: rust_name,
            target: "bool".into(),
        }),
        // OneOf/AnyOf/AllOf/Any → fall back to a JSON Value alias.
        _ => Some(TypeDef::Alias {
            name: rust_name,
            target: "serde_json::Value".into(),
        }),
    }
}

fn schema_description(schema: &Schema) -> Option<String> {
    schema.schema_data.description.clone()
}

fn object_fields(obj: &ObjectType) -> Vec<Field> {
    let mut fields = Vec::with_capacity(obj.properties.len());
    for (name, prop_ref) in &obj.properties {
        let required = obj.required.iter().any(|r| r == name);
        let inner_ty = rust_type_for_property(prop_ref);
        let rust_type = if required {
            inner_ty
        } else {
            format!("Option<{inner_ty}>")
        };
        let snake = snake_ident(name);
        let serde_rename = if snake.trim_start_matches("r#") != name {
            Some(name.clone())
        } else {
            None
        };
        fields.push(Field {
            name: snake,
            serde_rename,
            rust_type,
            optional: !required,
            description: None,
        });
    }
    fields
}

fn rust_type_for_property(prop: &ReferenceOr<Box<Schema>>) -> String {
    match prop {
        ReferenceOr::Reference { reference } => reference_name(reference),
        ReferenceOr::Item(schema) => rust_type_for_schema(schema),
    }
}

fn rust_type_for_schema(schema: &Schema) -> String {
    match &schema.schema_kind {
        SchemaKind::Type(SchemaType::String(s)) => match &s.format {
            VariantOrUnknownOrEmpty::Item(openapiv3::StringFormat::Byte)
            | VariantOrUnknownOrEmpty::Item(openapiv3::StringFormat::Binary) => "Vec<u8>".into(),
            _ => "String".into(),
        },
        SchemaKind::Type(SchemaType::Integer(i)) => match &i.format {
            VariantOrUnknownOrEmpty::Item(IntegerFormat::Int32) => "i32".into(),
            VariantOrUnknownOrEmpty::Item(IntegerFormat::Int64) => "i64".into(),
            _ => "i64".into(),
        },
        SchemaKind::Type(SchemaType::Number(n)) => match &n.format {
            VariantOrUnknownOrEmpty::Item(NumberFormat::Float) => "f32".into(),
            VariantOrUnknownOrEmpty::Item(NumberFormat::Double) => "f64".into(),
            _ => "f64".into(),
        },
        SchemaKind::Type(SchemaType::Boolean(_)) => "bool".into(),
        SchemaKind::Type(SchemaType::Array(arr)) => {
            format!("Vec<{}>", array_item_type(arr))
        }
        SchemaKind::Type(SchemaType::Object(_)) => "serde_json::Value".into(),
        _ => "serde_json::Value".into(),
    }
}

fn array_item_type(arr: &ArrayType) -> String {
    match arr.items.as_ref() {
        Some(ReferenceOr::Reference { reference }) => reference_name(reference),
        Some(ReferenceOr::Item(schema)) => rust_type_for_schema(schema),
        None => "serde_json::Value".into(),
    }
}

thread_local! {
    /// Component schema key → unique Rust type name, for the document being
    /// parsed on this thread.
    static SCHEMA_NAMES: std::cell::RefCell<std::collections::HashMap<String, String>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Holds [`SCHEMA_NAMES`] for one [`parse`] call and clears it on drop.
struct SchemaNames;

impl SchemaNames {
    fn set(names: std::collections::HashMap<String, String>) -> Self {
        SCHEMA_NAMES.with(|m| *m.borrow_mut() = names);
        SchemaNames
    }
}

impl Drop for SchemaNames {
    fn drop(&mut self) {
        SCHEMA_NAMES.with(|m| m.borrow_mut().clear());
    }
}

/// Rust type name of the component schema `key`.
fn schema_name(key: &str) -> String {
    SCHEMA_NAMES
        .with(|m| m.borrow().get(key).cloned())
        .unwrap_or_else(|| pascal_ident(key))
}

fn reference_name(reference: &str) -> String {
    match component_key(reference, "schemas") {
        Some(key) => schema_name(key),
        None => pascal_ident(reference.rsplit('/').next().unwrap_or(reference)),
    }
}

// ---------------------------------------------------------------------------
// Paths → Operation
// ---------------------------------------------------------------------------

fn collect_operations(
    path: &str,
    item: &PathItem,
    components: Option<&Components>,
    out: &mut Vec<Operation>,
) {
    let entries = [
        (HttpMethod::Get, item.get.as_ref()),
        (HttpMethod::Post, item.post.as_ref()),
        (HttpMethod::Put, item.put.as_ref()),
        (HttpMethod::Patch, item.patch.as_ref()),
        (HttpMethod::Delete, item.delete.as_ref()),
        (HttpMethod::Head, item.head.as_ref()),
        (HttpMethod::Options, item.options.as_ref()),
    ];
    for (method, op_opt) in entries {
        if let Some(op) = op_opt {
            out.push(build_operation(
                path,
                method,
                op,
                &item.parameters,
                components,
            ));
        }
    }
}

/// Last segment of a `#/components/<section>/<name>` reference.
fn component_key<'a>(reference: &'a str, section: &str) -> Option<&'a str> {
    reference
        .strip_prefix("#/components/")?
        .strip_prefix(section)?
        .strip_prefix('/')
}

/// Follow `$ref`s into one section of `components` (a reference may point
/// at another reference). `None` when the target does not exist.
fn resolve<'a, T>(
    mut item: &'a ReferenceOr<T>,
    section: &str,
    lookup: impl Fn(&str) -> Option<&'a ReferenceOr<T>>,
) -> Option<&'a T> {
    for _ in 0..8 {
        match item {
            ReferenceOr::Item(value) => return Some(value),
            ReferenceOr::Reference { reference } => {
                item = lookup(component_key(reference, section)?)?;
            }
        }
    }
    None
}

/// The schema of a JSON body: `application/json` first, then any other
/// JSON media type (`application/vnd.github+json`, …).
fn json_media<'a, I>(content: I) -> Option<&'a MediaType>
where
    I: IntoIterator<Item = (&'a String, &'a MediaType)> + Copy,
{
    let find = |exact: bool| {
        content
            .into_iter()
            .find(|(name, _)| {
                if exact {
                    name.as_str() == "application/json"
                } else {
                    name.to_ascii_lowercase().contains("json")
                }
            })
            .map(|(_, media)| media)
    };
    find(true).or_else(|| find(false))
}

fn build_operation(
    path: &str,
    method: HttpMethod,
    op: &OpenApiOp,
    path_parameters: &[ReferenceOr<Parameter>],
    components: Option<&Components>,
) -> Operation {
    let original_id = op
        .operation_id
        .clone()
        .unwrap_or_else(|| default_op_id(method, path));
    let id = snake_ident(&original_id);
    let description = op.summary.clone().or_else(|| op.description.clone());

    // Parameters of the operation, then those of the path item that the
    // operation does not override (same name and location).
    let mut params: Vec<Param> = Vec::new();
    for p in op.parameters.iter().chain(path_parameters) {
        let Some(parameter) = resolve(p, "parameters", |key| components?.parameters.get(key))
        else {
            continue;
        };
        if let Some(param) = parameter_to_ir(parameter) {
            let duplicate = params
                .iter()
                .any(|q| q.original_name == param.original_name && q.location == param.location);
            if !duplicate {
                params.push(param);
            }
        }
    }

    let body = op.request_body.as_ref().and_then(|b| {
        resolve(b, "requestBodies", |key| {
            components?.request_bodies.get(key)
        })
    });
    let mut body_encoding = BodyEncoding::Json;
    if let Some(body) = body {
        // JSON first, then form, then multipart; raw binary and other media
        // types are left out of the generated method.
        let chosen = json_media(&body.content)
            .map(|m| (m, BodyEncoding::Json))
            .or_else(|| {
                media_with_prefix(&body.content, "application/x-www-form-urlencoded")
                    .map(|m| (m, BodyEncoding::Form))
            })
            .or_else(|| {
                media_with_prefix(&body.content, "multipart/form-data").map(|m| {
                    let binary_fields = binary_properties(m.schema.as_ref(), components);
                    (m, BodyEncoding::Multipart { binary_fields })
                })
            });
        if let Some((media, encoding)) = chosen {
            body_encoding = encoding;
            let rust_type = media
                .schema
                .as_ref()
                .map(|s| match s {
                    ReferenceOr::Reference { reference } => reference_name(reference),
                    ReferenceOr::Item(schema) => rust_type_for_schema(schema),
                })
                .unwrap_or_else(|| "serde_json::Value".into());
            params.push(Param {
                name: "body".into(),
                original_name: "body".into(),
                rust_type,
                location: ParamLocation::Body,
                required: body.required,
                description: None,
            });
        }
    }

    let return_type = response_type(op, components).unwrap_or_else(|| "serde_json::Value".into());

    Operation {
        id,
        original_id,
        description,
        protocol: Protocol::Rest,
        endpoint: format!("{} {}", method.as_str(), path),
        http_method: method,
        params,
        return_type,
        streaming: StreamingMode::Unary,
        body_encoding,
        graphql_document: None,
    }
}

/// The media type whose name starts with `prefix` (case-insensitive, so
/// `multipart/form-data; boundary=…` matches `multipart/form-data`).
fn media_with_prefix<'a>(content: &'a openapiv3::Content, prefix: &str) -> Option<&'a MediaType> {
    content
        .iter()
        .find(|(name, _)| name.to_ascii_lowercase().starts_with(prefix))
        .map(|(_, media)| media)
}

/// Wire names of the top-level properties of a multipart body schema that
/// hold binary data (`type: string, format: binary`).
fn binary_properties(
    schema: Option<&ReferenceOr<Schema>>,
    components: Option<&Components>,
) -> Vec<String> {
    let Some(schema) =
        schema.and_then(|s| resolve(s, "schemas", |key| components?.schemas.get(key)))
    else {
        return Vec::new();
    };
    let SchemaKind::Type(SchemaType::Object(obj)) = &schema.schema_kind else {
        return Vec::new();
    };
    obj.properties
        .iter()
        .filter(|(_, prop)| {
            let prop = match prop {
                ReferenceOr::Item(item) => Some(item.as_ref()),
                ReferenceOr::Reference { reference } => component_key(reference, "schemas")
                    .and_then(|key| components?.schemas.get(key))
                    .and_then(|r| resolve(r, "schemas", |key| components?.schemas.get(key))),
            };
            prop.is_some_and(|p| {
                matches!(
                    &p.schema_kind,
                    SchemaKind::Type(SchemaType::String(s))
                        if matches!(s.format, VariantOrUnknownOrEmpty::Item(openapiv3::StringFormat::Binary))
                )
            })
        })
        .map(|(name, _)| name.clone())
        .collect()
}

fn default_op_id(method: HttpMethod, path: &str) -> String {
    let safe: String = path
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("{}{}", method.as_str().to_lowercase(), safe)
}

fn parameter_to_ir(parameter: &Parameter) -> Option<Param> {
    let (data, location) = match parameter {
        Parameter::Query { parameter_data, .. } => (parameter_data, ParamLocation::Query),
        Parameter::Path { parameter_data, .. } => (parameter_data, ParamLocation::Path),
        Parameter::Header { parameter_data, .. } => (parameter_data, ParamLocation::Header),
        Parameter::Cookie { parameter_data, .. } => (parameter_data, ParamLocation::Header),
    };
    let rust_type = match &data.format {
        ParameterSchemaOrContent::Schema(schema_ref) => match schema_ref {
            ReferenceOr::Reference { reference } => reference_name(reference),
            ReferenceOr::Item(schema) => rust_type_for_schema(schema),
        },
        ParameterSchemaOrContent::Content(_) => "String".into(),
    };

    Some(Param {
        name: snake_ident(&data.name),
        original_name: data.name.clone(),
        rust_type,
        location,
        required: data.required,
        description: data.description.clone(),
    })
}

fn response_type(op: &OpenApiOp, components: Option<&Components>) -> Option<String> {
    // Prefer a 2xx response, falling back to default.
    let candidate = op
        .responses
        .responses
        .iter()
        .find(|(code, _)| match code {
            StatusCode::Code(c) => (200..300).contains(c),
            _ => false,
        })
        .or_else(|| op.responses.responses.iter().next())?;

    let resp = resolve(candidate.1, "responses", |key| {
        components?.responses.get(key)
    })?;
    let json = json_media(&resp.content)?;
    let schema = json.schema.as_ref()?;
    Some(match schema {
        ReferenceOr::Reference { reference } => reference_name(reference),
        ReferenceOr::Item(s) => rust_type_for_schema(s),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PETSTORE: &str = include_str!("../../tests/fixtures/petstore.yaml");

    #[test]
    fn parses_petstore_metadata() {
        let spec = parse(PETSTORE).unwrap();
        assert_eq!(spec.kind, ApiKind::OpenApi);
        assert_eq!(spec.display_name, "Pet Store");
        assert_eq!(spec.name, "pet_store");
        assert!(spec.base_url.as_deref().unwrap().contains("petstore"));
    }

    #[test]
    fn extracts_component_schemas() {
        let spec = parse(PETSTORE).unwrap();
        let pet = spec
            .types
            .iter()
            .find(|t| t.name() == "Pet")
            .expect("Pet type");
        match pet {
            TypeDef::Struct { fields, .. } => {
                let names: Vec<_> = fields.iter().map(|f| f.name.as_str()).collect();
                assert!(names.contains(&"id"));
                assert!(names.contains(&"name"));
                // `tag` is optional.
                let tag = fields.iter().find(|f| f.name == "tag").unwrap();
                assert!(tag.optional);
                assert!(tag.rust_type.starts_with("Option<"));
            }
            other => panic!("expected struct, got {other:?}"),
        }
    }

    #[test]
    fn extracts_operations() {
        let spec = parse(PETSTORE).unwrap();
        let ids: Vec<_> = spec
            .operations
            .iter()
            .map(|o| o.original_id.as_str())
            .collect();
        assert!(ids.contains(&"listPets"));
        assert!(ids.contains(&"createPet"));
        assert!(ids.contains(&"getPet"));

        let get_pet = spec
            .operations
            .iter()
            .find(|o| o.original_id == "getPet")
            .unwrap();
        assert_eq!(get_pet.http_method, HttpMethod::Get);
        let pet_id = get_pet
            .params
            .iter()
            .find(|p| p.original_name == "petId")
            .expect("petId param");
        assert_eq!(pet_id.location, ParamLocation::Path);
        assert!(pet_id.required);
    }

    #[test]
    fn parses_json_spec() {
        let json = r#"{
          "openapi": "3.0.0",
          "info": { "title": "Tiny", "version": "1.0" },
          "paths": {
            "/ping": {
              "get": {
                "operationId": "ping",
                "responses": { "200": { "description": "ok" } }
              }
            }
          }
        }"#;
        let spec = parse(json).unwrap();
        assert_eq!(spec.name, "tiny");
        assert_eq!(spec.operations.len(), 1);
        assert_eq!(spec.operations[0].id, "ping");
    }
}
