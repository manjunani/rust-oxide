//! GraphQL SDL parser.
//!
//! Walks the CST produced by [`apollo_parser`] and emits the corresponding
//! [`ApiSpec`].
//!
//! The parser supports:
//!
//! * Object type definitions  → Rust struct
//! * Input object definitions → Rust struct
//! * Enum type definitions    → Rust enum
//! * Interface definitions    → Rust struct with the shared fields
//! * Union definitions        → Rust alias to `serde_json::Value`
//! * Custom scalar definitions → Rust alias to `serde_json::Value`
//! * Fields on the query, mutation and subscription root types (`Query`,
//!   `Mutation`, `Subscription`, or the types a `schema { … }` block names)
//!   → [`Operation`]s with [`Protocol::GraphQl`] and HTTP `POST /graphql`.
//!
//! Every operation carries a full GraphQL document
//! ([`Operation::graphql_document`]): variables declared with their schema
//! types (`$id: ID!`, `$tags: [String!]`) and a default selection set. The
//! selection set holds every scalar and enum field of the returned type and
//! of the object types it reaches, two object levels deep; fields with a
//! required argument are skipped, a union selects `__typename`. Because a
//! default selection may leave out object-typed fields and fields with
//! required arguments, those fields are `Option` in the generated structs
//! even when the schema marks them non-null.
//!
//! A nullable root field returns `Option<T>` from the generated client.
//!
//! Directives and type extensions emit no IR. A
//! reference to a type that is not defined falls back to
//! `serde_json::Value` when the crate is emitted.

use std::collections::{HashMap, HashSet};

use apollo_parser::cst::{
    self, CstNode, Definition, FieldDefinition, InputValueDefinition, Type as GqlType,
};
use apollo_parser::Parser;

use crate::error::{GenError, Result};
use crate::ir::{
    ApiKind, ApiSpec, EnumVariant, Field, HttpMethod, Operation, Param, ParamLocation, Protocol,
    StreamingMode, TypeDef,
};
use crate::parsers::naming::{crate_name, pascal_ident, snake_ident};

/// How many object levels a default selection set goes into.
const SELECTION_DEPTH: usize = 2;

/// What a named GraphQL type is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Scalar,
    Enum,
    Object,
    Interface,
    Union,
    Input,
}

impl Kind {
    /// Needs a selection set when returned from a field.
    fn is_composite(self) -> bool {
        matches!(self, Kind::Object | Kind::Interface | Kind::Union)
    }
}

/// One output field, as needed to build selection sets.
#[derive(Debug, Clone)]
struct FieldInfo {
    name: String,
    named_type: String,
    has_required_args: bool,
}

/// Everything the second pass needs to know about the schema.
#[derive(Debug, Default)]
struct Schema {
    kinds: HashMap<String, Kind>,
    fields: HashMap<String, Vec<FieldInfo>>,
    /// GraphQL type name → unique Rust type name.
    rust_names: HashMap<String, String>,
    query: String,
    mutation: String,
    subscription: String,
}

impl Schema {
    fn kind(&self, name: &str) -> Kind {
        match name {
            "ID" | "String" | "Int" | "Float" | "Boolean" => Kind::Scalar,
            // An undefined type is treated as a scalar: selecting fields of
            // a type we know nothing about would be guesswork.
            other => self.kinds.get(other).copied().unwrap_or(Kind::Scalar),
        }
    }

    fn rust_name(&self, name: &str) -> String {
        match name {
            "Int" => "i32".into(),
            "Float" => "f64".into(),
            "String" | "ID" => "String".into(),
            "Boolean" => "bool".into(),
            other => self
                .rust_names
                .get(other)
                .cloned()
                .unwrap_or_else(|| pascal_ident(other)),
        }
    }

    /// The default selection set for a value of type `name` at `depth`
    /// (1 for the operation's own field), or `None` for a leaf type.
    fn selection(&self, name: &str, depth: usize) -> Option<String> {
        match self.kind(name) {
            Kind::Union => Some("{ __typename }".into()),
            Kind::Object | Kind::Interface => {
                let mut parts = Vec::new();
                for f in self.fields.get(name).into_iter().flatten() {
                    if f.has_required_args {
                        continue;
                    }
                    if !self.kind(&f.named_type).is_composite() {
                        parts.push(f.name.clone());
                    } else if depth < SELECTION_DEPTH {
                        if let Some(sub) = self.selection(&f.named_type, depth + 1) {
                            parts.push(format!("{} {sub}", f.name));
                        }
                    }
                }
                if parts.is_empty() {
                    parts.push("__typename".into());
                }
                Some(format!("{{ {} }}", parts.join(" ")))
            }
            Kind::Scalar | Kind::Enum | Kind::Input => None,
        }
    }
}

/// Parse a GraphQL schema string into an [`ApiSpec`].
pub fn parse(raw: &str) -> Result<ApiSpec> {
    let parser = Parser::new(raw);
    let cst = parser.parse();
    if !cst.errors().count().eq(&0) {
        let msg = cst
            .errors()
            .map(|e| e.message().to_string())
            .collect::<Vec<_>>()
            .join("; ");
        return Err(GenError::Parse {
            kind: "graphql",
            message: msg,
        });
    }

    let document = cst.document();
    let schema = index_schema(&document);
    let mut types: Vec<TypeDef> = Vec::new();
    let mut operations: Vec<Operation> = Vec::new();

    for def in document.definitions() {
        match def {
            Definition::ObjectTypeDefinition(obj) => {
                let name = node_name(obj.name());
                let root = if name == schema.query {
                    Some(("query", StreamingMode::Unary))
                } else if name == schema.mutation {
                    Some(("mutation", StreamingMode::Unary))
                } else if name == schema.subscription {
                    Some(("subscription", StreamingMode::ServerStream))
                } else {
                    None
                };
                if let Some((op_word, streaming)) = root {
                    if let Some(fd) = obj.fields_definition() {
                        for field in fd.field_definitions() {
                            operations
                                .push(field_to_operation(&schema, &field, op_word, streaming));
                        }
                    }
                } else {
                    types.push(TypeDef::Struct {
                        name: schema.rust_name(&name),
                        description: description_of(obj.description()),
                        fields: object_fields(&schema, obj.fields_definition()),
                    });
                }
            }
            Definition::InputObjectTypeDefinition(inp) => {
                let name = node_name(inp.name());
                types.push(TypeDef::Struct {
                    name: schema.rust_name(&name),
                    description: description_of(inp.description()),
                    fields: input_fields(&schema, inp.input_fields_definition()),
                });
            }
            Definition::EnumTypeDefinition(en) => {
                let name = node_name(en.name());
                let variants: Vec<EnumVariant> = en
                    .enum_values_definition()
                    .into_iter()
                    .flat_map(|evd| {
                        evd.enum_value_definitions().map(|v| {
                            let original = node_name(v.enum_value().and_then(|ev| ev.name()));
                            let pascal = pascal_ident(&original);
                            let serde_rename = (pascal != original).then_some(original);
                            EnumVariant {
                                name: pascal,
                                serde_rename,
                            }
                        })
                    })
                    .collect();
                types.push(TypeDef::Enum {
                    name: schema.rust_name(&name),
                    description: description_of(en.description()),
                    variants,
                });
            }
            Definition::ScalarTypeDefinition(s) => {
                let name = node_name(s.name());
                if matches!(name.as_str(), "ID" | "String" | "Int" | "Float" | "Boolean") {
                    continue;
                }
                // A custom scalar can be any JSON value on the wire.
                types.push(TypeDef::Alias {
                    name: schema.rust_name(&name),
                    target: "serde_json::Value".into(),
                });
            }
            Definition::InterfaceTypeDefinition(iface) => {
                // The fields every implementing type shares. Which concrete
                // type a value has is not represented.
                let name = node_name(iface.name());
                types.push(TypeDef::Struct {
                    name: schema.rust_name(&name),
                    description: description_of(iface.description()),
                    fields: object_fields(&schema, iface.fields_definition()),
                });
            }
            Definition::UnionTypeDefinition(union) => {
                // No sum types in the IR: a union value stays raw JSON.
                let name = node_name(union.name());
                types.push(TypeDef::Alias {
                    name: schema.rust_name(&name),
                    target: "serde_json::Value".into(),
                });
            }
            _ => {} // directives, schema definitions, extensions: no IR
        }
    }

    Ok(ApiSpec {
        name: crate_name("graphql_api"),
        display_name: "GraphQL API".to_string(),
        version: "0.1.0".to_string(),
        description: None,
        kind: ApiKind::GraphQl,
        base_url: None,
        types,
        operations,
        raw_spec: None,
        proto: None,
        auth: Vec::new(),
    })
}

/// First pass: what each named type is, the output fields of object and
/// interface types, the root operation types and unique Rust type names.
fn index_schema(document: &cst::Document) -> Schema {
    let mut schema = Schema {
        query: "Query".into(),
        mutation: "Mutation".into(),
        subscription: "Subscription".into(),
        ..Schema::default()
    };
    let mut ordered: Vec<String> = Vec::new();
    let mut add = |schema: &mut Schema, name: String, kind: Kind| {
        if !schema.kinds.contains_key(&name) {
            ordered.push(name.clone());
        }
        schema.kinds.insert(name, kind);
    };
    let field_infos = |fd: Option<cst::FieldsDefinition>| -> Vec<FieldInfo> {
        fd.into_iter()
            .flat_map(|fd| fd.field_definitions())
            .map(|f| FieldInfo {
                name: node_name(f.name()),
                named_type: f.ty().map(|t| innermost_name(&t)).unwrap_or_default(),
                has_required_args: f.arguments_definition().is_some_and(|args| {
                    args.input_value_definitions().any(|a| {
                        a.default_value().is_none()
                            && matches!(a.ty(), Some(GqlType::NonNullType(_)))
                    })
                }),
            })
            .collect()
    };
    for def in document.definitions() {
        match def {
            Definition::SchemaDefinition(sd) => {
                for root in sd.root_operation_type_definitions() {
                    let Some(ty) = root.named_type().map(|n| node_name(n.name())) else {
                        continue;
                    };
                    let Some(op) = root.operation_type() else {
                        continue;
                    };
                    if op.query_token().is_some() {
                        schema.query = ty;
                    } else if op.mutation_token().is_some() {
                        schema.mutation = ty;
                    } else if op.subscription_token().is_some() {
                        schema.subscription = ty;
                    }
                }
            }
            Definition::ObjectTypeDefinition(obj) => {
                let name = node_name(obj.name());
                schema
                    .fields
                    .insert(name.clone(), field_infos(obj.fields_definition()));
                add(&mut schema, name, Kind::Object);
            }
            Definition::InterfaceTypeDefinition(iface) => {
                let name = node_name(iface.name());
                schema
                    .fields
                    .insert(name.clone(), field_infos(iface.fields_definition()));
                add(&mut schema, name, Kind::Interface);
            }
            Definition::InputObjectTypeDefinition(inp) => {
                add(&mut schema, node_name(inp.name()), Kind::Input)
            }
            Definition::EnumTypeDefinition(en) => {
                add(&mut schema, node_name(en.name()), Kind::Enum)
            }
            Definition::ScalarTypeDefinition(s) => {
                add(&mut schema, node_name(s.name()), Kind::Scalar)
            }
            Definition::UnionTypeDefinition(u) => {
                add(&mut schema, node_name(u.name()), Kind::Union)
            }
            _ => {}
        }
    }
    // GraphQL names are case-sensitive (`user` and `User` are two types);
    // the Rust names must still differ.
    // Names the generated code defines itself are taken from the start.
    let mut taken: HashSet<String> = crate::emit::safe::RESERVED_TYPE_NAMES
        .iter()
        .map(|s| s.to_string())
        .collect();
    for name in ordered {
        if matches!(name.as_str(), "ID" | "String" | "Int" | "Float" | "Boolean") {
            continue;
        }
        let base = pascal_ident(&name);
        let mut rust = base.clone();
        let mut n = 2usize;
        while !taken.insert(rust.clone()) {
            rust = format!("{base}{n}");
            n += 1;
        }
        schema.rust_names.insert(name, rust);
    }
    schema
}

fn description_of(desc: Option<cst::Description>) -> Option<String> {
    let d = desc?;
    let sv = d.string_value()?;
    Some(sv.source_string().trim_matches('"').to_string())
}

fn node_name(name: Option<cst::Name>) -> String {
    name.map(|n| n.text().to_string()).unwrap_or_default()
}

fn object_fields(schema: &Schema, fd: Option<cst::FieldsDefinition>) -> Vec<Field> {
    let Some(fd) = fd else { return Vec::new() };
    fd.field_definitions()
        .map(|field| {
            let raw_name = node_name(field.name());
            let snake = snake_ident(&raw_name);
            let serde_rename =
                (snake.trim_start_matches("r#") != raw_name).then(|| raw_name.clone());
            let (inner, non_null) = field
                .ty()
                .map(|t| render_type(schema, &t))
                .unwrap_or_else(|| ("serde_json::Value".to_string(), false));
            // A default selection set can leave this field out (see the
            // module docs), so it must be allowed to be missing.
            let may_be_left_out = field
                .ty()
                .is_some_and(|t| schema.kind(&innermost_name(&t)).is_composite())
                || field.arguments_definition().is_some_and(|args| {
                    args.input_value_definitions().any(|a| {
                        a.default_value().is_none()
                            && matches!(a.ty(), Some(GqlType::NonNullType(_)))
                    })
                });
            let required = non_null && !may_be_left_out;
            let rust_type = if required {
                inner
            } else {
                format!("Option<{inner}>")
            };
            Field {
                name: snake,
                serde_rename,
                rust_type,
                optional: !required,
                description: description_of(field.description()),
            }
        })
        .collect()
}

fn input_fields(schema: &Schema, idef: Option<cst::InputFieldsDefinition>) -> Vec<Field> {
    let Some(idef) = idef else { return Vec::new() };
    idef.input_value_definitions()
        .map(|ivd| input_value_to_field(schema, ivd))
        .collect()
}

fn input_value_to_field(schema: &Schema, ivd: InputValueDefinition) -> Field {
    let raw_name = node_name(ivd.name());
    let snake = snake_ident(&raw_name);
    let serde_rename = (snake.trim_start_matches("r#") != raw_name).then(|| raw_name.clone());
    let (inner, required) = ivd
        .ty()
        .map(|t| render_type(schema, &t))
        .unwrap_or_else(|| ("serde_json::Value".to_string(), false));
    let rust_type = if required {
        inner
    } else {
        format!("Option<{inner}>")
    };
    Field {
        name: snake,
        serde_rename,
        rust_type,
        optional: !required,
        description: description_of(ivd.description()),
    }
}

fn field_to_operation(
    schema: &Schema,
    field: &FieldDefinition,
    op_word: &str,
    streaming: StreamingMode,
) -> Operation {
    let http_method = HttpMethod::Post;
    let original_id = node_name(field.name());
    let id = snake_ident(&original_id);
    // A nullable field can answer `null` (for example `user(id:)` when there
    // is no such user), so its return type is an `Option`.
    let return_type = match field.ty().map(|t| render_type(schema, &t)) {
        Some((ty, true)) => ty,
        Some((ty, false)) => format!("Option<{ty}>"),
        None => "Option<serde_json::Value>".to_string(),
    };

    let mut params = Vec::new();
    let mut var_decls = Vec::new();
    let mut args = Vec::new();
    if let Some(arg_defs) = field.arguments_definition() {
        for ivd in arg_defs.input_value_definitions() {
            let raw_name = node_name(ivd.name());
            let (rust_type, non_null) = ivd
                .ty()
                .map(|t| render_type(schema, &t))
                .unwrap_or_else(|| ("serde_json::Value".to_string(), false));
            let mut gql_type = ivd
                .ty()
                .map(|t| graphql_type(&t))
                .unwrap_or_else(|| "String".to_string());
            // An argument with a default value may be left out, so its
            // variable is nullable (allowed for a location with a default).
            if ivd.default_value().is_some() {
                if let Some(nullable) = gql_type.strip_suffix('!') {
                    gql_type = nullable.to_string();
                }
            }
            var_decls.push(format!("${raw_name}: {gql_type}"));
            args.push(format!("{raw_name}: ${raw_name}"));
            params.push(Param {
                name: snake_ident(&raw_name),
                original_name: raw_name,
                rust_type,
                location: ParamLocation::GraphQlVariable,
                // An argument with a default value may be left out.
                required: non_null && ivd.default_value().is_none(),
                description: description_of(ivd.description()),
            });
        }
    }

    let mut document = format!("{op_word} {original_id}");
    if !var_decls.is_empty() {
        document.push_str(&format!("({})", var_decls.join(", ")));
    }
    document.push_str(&format!(" {{ {original_id}"));
    if !args.is_empty() {
        document.push_str(&format!("({})", args.join(", ")));
    }
    let returned = field.ty().map(|t| innermost_name(&t)).unwrap_or_default();
    if let Some(selection) = schema.selection(&returned, 1) {
        document.push(' ');
        document.push_str(&selection);
    }
    document.push_str(" }");

    Operation {
        id,
        original_id,
        description: description_of(field.description()),
        protocol: Protocol::GraphQl,
        endpoint: format!("{} /graphql", http_method.as_str()),
        http_method,
        params,
        return_type,
        streaming,
        body_encoding: Default::default(),
        graphql_document: Some(document),
    }
}

/// The named type inside any list and non-null wrappers.
fn innermost_name(ty: &GqlType) -> String {
    match ty {
        GqlType::NamedType(n) => node_name(n.name()),
        GqlType::ListType(l) => l.ty().map(|t| innermost_name(&t)).unwrap_or_default(),
        GqlType::NonNullType(n) => {
            if let Some(named) = n.named_type() {
                node_name(named.name())
            } else if let Some(list) = n.list_type() {
                list.ty().map(|t| innermost_name(&t)).unwrap_or_default()
            } else {
                String::new()
            }
        }
    }
}

/// The GraphQL type as written in a variable declaration (`[ID!]!`).
fn graphql_type(ty: &GqlType) -> String {
    match ty {
        GqlType::NamedType(n) => node_name(n.name()),
        GqlType::ListType(l) => format!(
            "[{}]",
            l.ty()
                .map(|t| graphql_type(&t))
                .unwrap_or_else(|| "String".into())
        ),
        GqlType::NonNullType(n) => {
            if let Some(named) = n.named_type() {
                format!("{}!", node_name(named.name()))
            } else if let Some(list) = n.list_type() {
                format!(
                    "[{}]!",
                    list.ty()
                        .map(|t| graphql_type(&t))
                        .unwrap_or_else(|| "String".into())
                )
            } else {
                "String".into()
            }
        }
    }
}

/// Render a GraphQL type to a Rust type string + whether the outermost type
/// is non-null (required).
fn render_type(schema: &Schema, ty: &GqlType) -> (String, bool) {
    match ty {
        GqlType::NamedType(n) => {
            let name = node_name(n.name());
            (schema.rust_name(&name), false)
        }
        GqlType::ListType(l) => {
            let inner = l.ty().map(|t| render_type(schema, &t));
            let inner_str = match inner {
                Some((s, true)) => s,
                Some((s, false)) => format!("Option<{s}>"),
                None => "serde_json::Value".to_string(),
            };
            (format!("Vec<{inner_str}>"), false)
        }
        GqlType::NonNullType(n) => {
            // NonNullType always wraps either a NamedType or a ListType.
            if let Some(named) = n.named_type() {
                let name = node_name(named.name());
                (schema.rust_name(&name), true)
            } else if let Some(list) = n.list_type() {
                // Recurse into the list, then mark required.
                let inner = list.ty().map(|t| render_type(schema, &t));
                let inner_str = match inner {
                    Some((s, true)) => s,
                    Some((s, false)) => format!("Option<{s}>"),
                    None => "serde_json::Value".to_string(),
                };
                (format!("Vec<{inner_str}>"), true)
            } else {
                ("serde_json::Value".to_string(), true)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SCHEMA: &str = include_str!("../../tests/fixtures/schema.graphql");

    #[test]
    fn parses_object_types_and_enums() {
        let spec = parse(SCHEMA).unwrap();
        let user = spec.types.iter().find(|t| t.name() == "User").unwrap();
        match user {
            TypeDef::Struct { fields, .. } => {
                let id_field = fields.iter().find(|f| f.name == "id").unwrap();
                assert!(!id_field.optional);
                let email_field = fields.iter().find(|f| f.name == "email").unwrap();
                assert!(email_field.optional);
                assert!(email_field.rust_type.starts_with("Option<"));
            }
            _ => panic!("expected struct"),
        }

        let role = spec.types.iter().find(|t| t.name() == "Role").unwrap();
        match role {
            TypeDef::Enum { variants, .. } => {
                assert!(variants.iter().any(|v| v.name == "Admin"));
                assert!(variants.iter().any(|v| v.name == "Member"));
            }
            _ => panic!("expected enum"),
        }
    }

    #[test]
    fn extracts_query_and_mutation_ops() {
        let spec = parse(SCHEMA).unwrap();
        let ops: Vec<_> = spec
            .operations
            .iter()
            .map(|o| o.original_id.as_str())
            .collect();
        assert!(ops.contains(&"user"));
        assert!(ops.contains(&"posts"));
        assert!(ops.contains(&"createPost"));

        let user_op = spec
            .operations
            .iter()
            .find(|o| o.original_id == "user")
            .unwrap();
        assert_eq!(user_op.protocol, Protocol::GraphQl);
        let id_arg = user_op
            .params
            .iter()
            .find(|p| p.original_name == "id")
            .unwrap();
        assert!(id_arg.required);
        assert_eq!(id_arg.location, ParamLocation::GraphQlVariable);
        assert_eq!(user_op.streaming, StreamingMode::Unary);
    }

    #[test]
    fn subscription_fields_become_server_streams() {
        let spec = parse(SCHEMA).unwrap();
        let sub = spec
            .operations
            .iter()
            .find(|o| o.original_id == "postCreated")
            .expect("subscription field");
        assert_eq!(sub.streaming, StreamingMode::ServerStream);
        assert_eq!(sub.protocol, Protocol::GraphQl);
    }
}
