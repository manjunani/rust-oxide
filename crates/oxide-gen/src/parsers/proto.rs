//! Protocol Buffers / gRPC parser built on compiled descriptors.
//!
//! The `.proto` source is compiled by [`protox`] (a pure-Rust protobuf
//! compiler, so no `protoc` binary is needed) into a `FileDescriptorSet`.
//! The IR is then read from the descriptors, which means everything the
//! protobuf language allows is parsed by a real compiler: proto2 and proto3,
//! nested messages and enums, `oneof`, `map<K, V>`, `optional`, `repeated`,
//! imports and the `google/protobuf/*.proto` well-known types.
//!
//! What the IR cannot express is mapped as follows:
//!
//! * `oneof` — every member becomes an optional field (`Option<T>`) whose
//!   description names the `oneof` group. The "exactly one is set" rule is
//!   not represented.
//! * Nested types — flattened to one name (`Outer.Inner` → `OuterInner`).
//! * Enums — string enums with one variant per value; numbers and
//!   `allow_alias` duplicates are dropped.
//! * proto2 groups — treated as nested messages. proto2 extensions, default
//!   values and extension ranges are not represented.
//! * Custom options (for example `google.api.http`) are not represented.
//!
//! Imports are looked up in the directory of the spec file and in any extra
//! include directories; nothing outside those directories is read. The
//! compiled descriptor set (spec file plus imports, comments removed) is
//! attached to the IR as a [`ProtoBundle`] so the generated crate can build
//! its `prost`/`tonic` types from it without `protoc`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use heck::{ToSnakeCase, ToUpperCamelCase};
use prost::Message as _;
use prost_types::field_descriptor_proto::{Label, Type};
use prost_types::{
    DescriptorProto, EnumDescriptorProto, FieldDescriptorProto, FileDescriptorProto,
    FileDescriptorSet,
};
use protox::file::{File, FileResolver, GoogleFileResolver};

use crate::error::{GenError, Result};
use crate::ir::{
    ApiKind, ApiSpec, EnumVariant, Field, HttpMethod, Operation, Param, ParamLocation, ProtoBundle,
    ProtoTypePath, Protocol, StreamingMode, TypeDef,
};
use crate::parsers::naming::{crate_name, pascal_ident, snake_ident};

/// File name given to a spec that is parsed from a string.
const INLINE_NAME: &str = "spec.proto";

/// Type used when a reference cannot be resolved.
const FALLBACK_TYPE: &str = "serde_json::Value";

/// Names a generated type must not take: they are used by the generated
/// `lib.rs` / `main.rs` themselves or would shadow the Rust prelude.
const RESERVED_TYPE_NAMES: &[&str] = &[
    "Client",
    "Serialize",
    "Deserialize",
    "Cli",
    "Command",
    "Parser",
    "Subcommand",
    "Option",
    "Vec",
    "String",
    "Box",
    "Result",
    "Some",
    "None",
    "Ok",
    "Err",
    "Self",
];

/// Parse a `.proto` source string into an [`ApiSpec`].
///
/// Only the `google/protobuf/*.proto` well-known types can be imported; use
/// [`parse_file`] for specs that import other files.
pub fn parse(raw: &str) -> Result<ApiSpec> {
    compile_and_build(raw, INLINE_NAME, Vec::new())
}

/// Parse the `.proto` file at `path` into an [`ApiSpec`].
///
/// Imports are resolved against each directory in `include_dirs` (in order)
/// and then against the directory of `path`. The well-known types
/// (`google/protobuf/*.proto`) are built in.
pub fn parse_file(path: &Path, include_dirs: &[PathBuf]) -> Result<ApiSpec> {
    let raw = std::fs::read_to_string(path).map_err(|source| GenError::ReadSpec {
        path: path.to_path_buf(),
        source,
    })?;
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut roots: Vec<PathBuf> = include_dirs
        .iter()
        .map(|d| d.canonicalize().unwrap_or_else(|_| d.clone()))
        .collect();
    if let Some(dir) = canonical.parent() {
        roots.push(dir.to_path_buf());
    }
    // The file's protobuf name is its path below the first include root that
    // holds it, so `import "a/b.proto"` and the spec `a/b.proto` agree.
    let name = roots
        .iter()
        .find_map(|root| {
            let rel = canonical.strip_prefix(root).ok()?;
            let parts: Option<Vec<&str>> = rel.iter().map(|c| c.to_str()).collect();
            Some(parts?.join("/"))
        })
        .filter(|n| is_safe_import_name(n))
        .unwrap_or_else(|| INLINE_NAME.to_string());
    compile_and_build(&raw, &name, roots)
}

// ---------------------------------------------------------------------------
// Compilation
// ---------------------------------------------------------------------------

/// Resolves the spec itself, the built-in well-known types, and imports that
/// live below one of the include roots.
struct SpecResolver {
    main_name: String,
    main_source: String,
    roots: Vec<PathBuf>,
    google: GoogleFileResolver,
}

impl FileResolver for SpecResolver {
    fn open_file(&self, name: &str) -> std::result::Result<File, protox::Error> {
        if name == self.main_name {
            return File::from_source(name, &self.main_source);
        }
        if name.starts_with("google/protobuf/") {
            if let Ok(file) = self.google.open_file(name) {
                return Ok(file);
            }
        }
        if !is_safe_import_name(name) {
            return Err(protox::Error::file_not_found(name));
        }
        for root in &self.roots {
            let candidate = root.join(name);
            if candidate.is_file() {
                return File::open(name, &candidate);
            }
        }
        Err(protox::Error::file_not_found(name))
    }
}

/// An import may only name a file below an include root: a relative path
/// with `/` separators and no `.`/`..` parts.
fn is_safe_import_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('\\')
        && !name.contains(':')
        && name
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn proto_error(message: impl std::fmt::Display) -> GenError {
    GenError::Parse {
        kind: "proto",
        message: message.to_string(),
    }
}

fn compile_and_build(raw: &str, name: &str, roots: Vec<PathBuf>) -> Result<ApiSpec> {
    let resolver = SpecResolver {
        main_name: name.to_string(),
        main_source: raw.to_string(),
        roots,
        google: GoogleFileResolver::new(),
    };
    let mut compiler = protox::Compiler::with_file_resolver(resolver);
    compiler.include_imports(true).include_source_info(true);
    compiler.open_file(name).map_err(|e| {
        // The short message names the problem; the debug report adds the
        // file, line and column.
        proto_error(format!("{e}\n{e:?}"))
    })?;
    let fds = compiler.file_descriptor_set();
    build_spec(&fds, name)
}

// ---------------------------------------------------------------------------
// Descriptor set → IR
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum SymbolKind<'a> {
    Message(&'a DescriptorProto),
    Enum(&'a EnumDescriptorProto),
}

/// One message or enum found in the descriptor set.
struct Symbol<'a> {
    kind: SymbolKind<'a>,
    /// Index of the defining file in the descriptor set.
    file: usize,
    package: &'a str,
    /// Names of the enclosing messages, outermost first.
    parents: Vec<&'a str>,
    name: &'a str,
    /// Location path in the file's `SourceCodeInfo`.
    source_path: Vec<i32>,
}

impl Symbol<'_> {
    fn is_map_entry(&self) -> bool {
        match self.kind {
            SymbolKind::Message(m) => m
                .options
                .as_ref()
                .and_then(|o| o.map_entry)
                .unwrap_or(false),
            SymbolKind::Enum(_) => false,
        }
    }

    /// Path of the type `prost-build` generates, from the root of its module
    /// tree: package and enclosing messages become snake_case modules.
    fn rust_path(&self) -> String {
        let mut parts = package_module_parts(self.package);
        parts.extend(self.parents.iter().map(|p| prost_snake(p)));
        parts.push(prost_upper_camel(self.name));
        parts.join("::")
    }
}

fn package_module_parts(package: &str) -> Vec<String> {
    package
        .split('.')
        .filter(|p| !p.is_empty())
        .map(prost_snake)
        .collect()
}

/// `prost-build`'s keyword handling for generated identifiers.
fn prost_sanitize(ident: String) -> String {
    match ident.as_str() {
        "as" | "break" | "const" | "continue" | "else" | "enum" | "false" | "fn" | "for" | "if"
        | "impl" | "in" | "let" | "loop" | "match" | "mod" | "move" | "mut" | "pub" | "ref"
        | "return" | "static" | "struct" | "trait" | "true" | "type" | "unsafe" | "use"
        | "where" | "while" | "dyn" | "abstract" | "become" | "box" | "do" | "final" | "macro"
        | "override" | "priv" | "typeof" | "unsized" | "virtual" | "yield" | "async" | "await"
        | "try" => format!("r#{ident}"),
        "_" | "super" | "self" | "Self" | "extern" | "crate" => format!("{ident}_"),
        s if s.starts_with(|c: char| c.is_numeric()) => format!("_{ident}"),
        _ => ident,
    }
}

fn prost_snake(s: &str) -> String {
    prost_sanitize(s.to_snake_case())
}

fn prost_upper_camel(s: &str) -> String {
    prost_sanitize(s.to_upper_camel_case())
}

fn fq_name(package: &str, parents: &[&str], name: &str) -> String {
    let mut out = String::new();
    for part in std::iter::once(package)
        .chain(parents.iter().copied())
        .chain(std::iter::once(name))
    {
        if !part.is_empty() {
            out.push('.');
            out.push_str(part);
        }
    }
    out
}

fn collect_symbols<'a>(
    fds: &'a FileDescriptorSet,
) -> (HashMap<String, Symbol<'a>>, Vec<Vec<String>>) {
    let mut symbols = HashMap::new();
    // Per file: fully-qualified names in declaration order (a message, then
    // everything nested in it).
    let mut order = Vec::new();
    for (file_idx, file) in fds.file.iter().enumerate() {
        let mut names = Vec::new();
        let package = file.package();
        for (i, msg) in file.message_type.iter().enumerate() {
            collect_message(
                &mut symbols,
                &mut names,
                file_idx,
                package,
                &[],
                msg,
                vec![4, i as i32],
            );
        }
        for (i, en) in file.enum_type.iter().enumerate() {
            collect_enum(
                &mut symbols,
                &mut names,
                file_idx,
                package,
                &[],
                en,
                vec![5, i as i32],
            );
        }
        order.push(names);
    }
    (symbols, order)
}

fn collect_message<'a>(
    symbols: &mut HashMap<String, Symbol<'a>>,
    names: &mut Vec<String>,
    file: usize,
    package: &'a str,
    parents: &[&'a str],
    msg: &'a DescriptorProto,
    source_path: Vec<i32>,
) {
    let fq = fq_name(package, parents, msg.name());
    names.push(fq.clone());
    let mut inner_parents = parents.to_vec();
    inner_parents.push(msg.name());
    for (i, nested) in msg.nested_type.iter().enumerate() {
        let mut path = source_path.clone();
        path.extend([3, i as i32]);
        collect_message(symbols, names, file, package, &inner_parents, nested, path);
    }
    for (i, en) in msg.enum_type.iter().enumerate() {
        let mut path = source_path.clone();
        path.extend([4, i as i32]);
        collect_enum(symbols, names, file, package, &inner_parents, en, path);
    }
    symbols.insert(
        fq,
        Symbol {
            kind: SymbolKind::Message(msg),
            file,
            package,
            parents: parents.to_vec(),
            name: msg.name(),
            source_path,
        },
    );
}

fn collect_enum<'a>(
    symbols: &mut HashMap<String, Symbol<'a>>,
    names: &mut Vec<String>,
    file: usize,
    package: &'a str,
    parents: &[&'a str],
    en: &'a EnumDescriptorProto,
    source_path: Vec<i32>,
) {
    let fq = fq_name(package, parents, en.name());
    names.push(fq.clone());
    symbols.insert(
        fq,
        Symbol {
            kind: SymbolKind::Enum(en),
            file,
            package,
            parents: parents.to_vec(),
            name: en.name(),
            source_path,
        },
    );
}

/// Leading (or else trailing) comments of every declaration in a file,
/// keyed by `SourceCodeInfo` path.
fn collect_comments(file: &FileDescriptorProto) -> HashMap<Vec<i32>, String> {
    let mut out = HashMap::new();
    let Some(info) = &file.source_code_info else {
        return out;
    };
    for loc in &info.location {
        let text = loc
            .leading_comments
            .as_deref()
            .filter(|c| !c.trim().is_empty())
            .or(loc.trailing_comments.as_deref())
            .unwrap_or("");
        let text = text
            .lines()
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
        if !text.is_empty() {
            out.insert(loc.path.clone(), text);
        }
    }
    out
}

/// Gives every message and enum that reaches the IR one unique Rust name.
struct Namer<'a> {
    symbols: &'a HashMap<String, Symbol<'a>>,
    names: HashMap<String, String>,
    used: HashSet<String>,
    /// Types named so far whose definition has not been emitted yet.
    pending: VecDeque<String>,
}

impl Namer<'_> {
    /// IR type name for the fully-qualified protobuf name `fq`, assigning
    /// one (and queueing the type for emission) on first use.
    fn type_ref(&mut self, fq: &str) -> String {
        if let Some(name) = self.names.get(fq) {
            return name.clone();
        }
        let Some(symbol) = self.symbols.get(fq) else {
            return FALLBACK_TYPE.to_string();
        };
        let flat: String = symbol
            .parents
            .iter()
            .chain(std::iter::once(&symbol.name))
            .map(|part| pascal_ident(part))
            .collect();
        let mut candidates = vec![flat.clone()];
        if !symbol.package.is_empty() {
            candidates.push(format!("{}{flat}", pascal_ident(symbol.package)));
        }
        let name = candidates
            .into_iter()
            .find(|c| self.is_free(c))
            .unwrap_or_else(|| {
                let mut n = 2usize;
                loop {
                    let candidate = format!("{flat}{n}");
                    if self.is_free(&candidate) {
                        break candidate;
                    }
                    n += 1;
                }
            });
        self.used.insert(name.clone());
        self.names.insert(fq.to_string(), name.clone());
        self.pending.push_back(fq.to_string());
        name
    }

    fn is_free(&self, name: &str) -> bool {
        !RESERVED_TYPE_NAMES.contains(&name) && !self.used.contains(name)
    }
}

fn scalar_type(ty: Type) -> Option<&'static str> {
    Some(match ty {
        Type::Double => "f64",
        Type::Float => "f32",
        Type::Int32 | Type::Sint32 | Type::Sfixed32 => "i32",
        Type::Int64 | Type::Sint64 | Type::Sfixed64 => "i64",
        Type::Uint32 | Type::Fixed32 => "u32",
        Type::Uint64 | Type::Fixed64 => "u64",
        Type::Bool => "bool",
        Type::String => "String",
        Type::Bytes => "Vec<u8>",
        Type::Message | Type::Group | Type::Enum => return None,
    })
}

/// Rust type of one value of the field, ignoring its label.
fn value_type(namer: &mut Namer<'_>, field: &FieldDescriptorProto) -> String {
    match scalar_type(field.r#type()) {
        Some(scalar) => scalar.to_string(),
        None => namer.type_ref(field.type_name()),
    }
}

fn build_field(
    namer: &mut Namer<'_>,
    msg: &DescriptorProto,
    field: &FieldDescriptorProto,
    proto2: bool,
    comment: Option<String>,
    used_names: &mut HashSet<String>,
) -> Field {
    let is_message = matches!(field.r#type(), Type::Message | Type::Group);
    let label = field.label();
    let in_oneof = field.oneof_index.is_some() && !field.proto3_optional();

    let map_entry = (is_message && label == Label::Repeated)
        .then(|| namer.symbols.get(field.type_name()))
        .flatten()
        .filter(|s| s.is_map_entry())
        .and_then(|s| match s.kind {
            SymbolKind::Message(entry) => Some(entry),
            SymbolKind::Enum(_) => None,
        });

    let (rust_type, optional) = if let Some(entry) = map_entry {
        let part = |namer: &mut Namer<'_>, number: i32| {
            entry
                .field
                .iter()
                .find(|f| f.number() == number)
                .map(|f| value_type(namer, f))
                .unwrap_or_else(|| FALLBACK_TYPE.to_string())
        };
        let key = part(namer, 1);
        let value = part(namer, 2);
        (format!("std::collections::HashMap<{key}, {value}>"), false)
    } else {
        let inner = value_type(namer, field);
        if label == Label::Repeated {
            (format!("Vec<{inner}>"), false)
        } else {
            // Presence is tracked for oneof members, `optional` fields,
            // proto2 optional fields and every singular message field.
            let optional = in_oneof
                || field.proto3_optional()
                || (proto2 && label == Label::Optional)
                || (is_message && label != Label::Required);
            if optional {
                (format!("Option<{inner}>"), true)
            } else {
                (inner, false)
            }
        }
    };

    let oneof_note = in_oneof
        .then(|| {
            msg.oneof_decl
                .get(field.oneof_index() as usize)
                .map(|o| format!("Member of oneof `{}`: at most one member is set.", o.name()))
        })
        .flatten();
    let description = match (comment, oneof_note) {
        (Some(c), Some(n)) => Some(format!("{c}\n{n}")),
        (c, n) => c.or(n),
    };

    let original = field.name();
    let mut name = snake_ident(original);
    let mut n = 2usize;
    while !used_names.insert(name.clone()) {
        name = format!("{}_{n}", snake_ident(original).trim_start_matches("r#"));
        n += 1;
    }
    let serde_rename = (name.trim_start_matches("r#") != original).then(|| original.to_string());

    Field {
        name,
        serde_rename,
        rust_type,
        optional,
        description,
    }
}

fn build_enum(name: String, en: &EnumDescriptorProto, description: Option<String>) -> TypeDef {
    let mut used = HashSet::new();
    let mut variants = Vec::new();
    for value in &en.value {
        let original = value.name();
        let variant = pascal_ident(original);
        // `allow_alias` values and names that differ only in case collapse
        // to one variant.
        if !used.insert(variant.clone()) {
            continue;
        }
        variants.push(EnumVariant {
            serde_rename: (variant != original).then(|| original.to_string()),
            name: variant,
        });
    }
    TypeDef::Enum {
        name,
        description,
        variants,
    }
}

fn build_spec(fds: &FileDescriptorSet, main_name: &str) -> Result<ApiSpec> {
    let main_idx = fds
        .file
        .iter()
        .position(|f| f.name() == main_name)
        .ok_or_else(|| proto_error(format!("compiled descriptors do not contain {main_name}")))?;
    let main = &fds.file[main_idx];
    let package = main.package().to_string();

    let (symbols, order) = collect_symbols(fds);
    let comments: Vec<HashMap<Vec<i32>, String>> = fds.file.iter().map(collect_comments).collect();
    let mut namer = Namer {
        symbols: &symbols,
        names: HashMap::new(),
        used: HashSet::new(),
        pending: VecDeque::new(),
    };

    // The spec's own types get their names first, in declaration order.
    for fq in &order[main_idx] {
        if !symbols[fq].is_map_entry() {
            namer.type_ref(fq);
        }
    }

    // Services of the spec file. Their request and response types may live
    // in imported files; `type_ref` queues those.
    let mut operations = Vec::new();
    let mut used_ids: HashSet<String> = HashSet::new();
    let mut used_commands: HashSet<String> = HashSet::new();
    for (si, service) in main.service.iter().enumerate() {
        for (mi, method) in service.method.iter().enumerate() {
            let streaming = match (method.client_streaming(), method.server_streaming()) {
                (false, false) => StreamingMode::Unary,
                (false, true) => StreamingMode::ServerStream,
                (true, false) => StreamingMode::ClientStream,
                (true, true) => StreamingMode::BidiStream,
            };
            // Two services may share a method name; the second one is
            // prefixed with its service.
            let mut id = snake_ident(method.name());
            let mut original_id = method.name().to_string();
            if used_ids.contains(&id) || used_commands.contains(&pascal_ident(&original_id)) {
                original_id = format!("{}{}", service.name(), method.name());
                id = snake_ident(&original_id);
            }
            let mut n = 2usize;
            while used_ids.contains(&id) || used_commands.contains(&pascal_ident(&original_id)) {
                original_id = format!("{}{}{n}", service.name(), method.name());
                id = snake_ident(&original_id);
                n += 1;
            }
            used_ids.insert(id.clone());
            used_commands.insert(pascal_ident(&original_id));

            operations.push(Operation {
                id,
                original_id,
                description: comments[main_idx]
                    .get(&vec![6, si as i32, 2, mi as i32])
                    .cloned(),
                protocol: Protocol::Grpc,
                endpoint: format!("/{}/{}", service.name(), method.name()),
                http_method: HttpMethod::None,
                params: vec![Param {
                    name: "request".into(),
                    original_name: "request".into(),
                    rust_type: namer.type_ref(method.input_type()),
                    location: ParamLocation::GrpcField,
                    required: true,
                    description: None,
                }],
                return_type: namer.type_ref(method.output_type()),
                streaming,
                body_encoding: Default::default(),
                graphql_document: None,
            });
        }
    }

    // Emit every named type; fields may name (and queue) further types.
    let mut types = Vec::new();
    let mut type_paths = Vec::new();
    while let Some(fq) = namer.pending.pop_front() {
        let symbol = &symbols[&fq];
        let name = namer.names[&fq].clone();
        let file = &fds.file[symbol.file];
        let file_comments = &comments[symbol.file];
        let description = file_comments.get(&symbol.source_path).cloned();
        type_paths.push(ProtoTypePath {
            name: name.clone(),
            path: symbol.rust_path(),
        });
        match symbol.kind {
            SymbolKind::Enum(en) => types.push(build_enum(name, en, description)),
            SymbolKind::Message(msg) => {
                let proto2 = file.syntax.as_deref().is_none_or(|s| s == "proto2");
                let mut used_names = HashSet::new();
                let fields = msg
                    .field
                    .iter()
                    .enumerate()
                    .map(|(i, field)| {
                        let mut path = symbol.source_path.clone();
                        path.extend([2, i as i32]);
                        build_field(
                            &mut namer,
                            msg,
                            field,
                            proto2,
                            file_comments.get(&path).cloned(),
                            &mut used_names,
                        )
                    })
                    .collect();
                types.push(TypeDef::Struct {
                    name,
                    description,
                    fields,
                });
            }
        }
    }

    // `prost-build` only writes a module for a package that defines
    // something.
    let package_has_code = fds.file.iter().any(|f| {
        f.package() == package
            && !(f.message_type.is_empty() && f.enum_type.is_empty() && f.service.is_empty())
    });

    // The generated crate compiles this set in its build script. Comments
    // are dropped so text from the spec never becomes rustdoc there.
    let mut stripped = fds.clone();
    for file in &mut stripped.file {
        file.source_code_info = None;
    }

    let display = if package.is_empty() {
        "grpc_service".to_string()
    } else {
        package.clone()
    };
    Ok(ApiSpec {
        name: crate_name(&display),
        display_name: display,
        version: "0.1.0".to_string(),
        description: main
            .service
            .first()
            .map(|s| format!("gRPC service: {}", s.name())),
        kind: ApiKind::Grpc,
        base_url: None,
        types,
        operations,
        raw_spec: None,
        proto: Some(ProtoBundle {
            descriptor_set: stripped.encode_to_vec(),
            package_module: package_has_code.then(|| package_module_parts(&package).join("::")),
            type_paths,
        }),
        auth: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ECHO: &str = include_str!("../../tests/fixtures/echo.proto");

    fn struct_fields<'a>(spec: &'a ApiSpec, name: &str) -> &'a [Field] {
        match spec.types.iter().find(|t| t.name() == name) {
            Some(TypeDef::Struct { fields, .. }) => fields,
            other => panic!("expected struct {name}, got {other:?}"),
        }
    }

    fn field<'a>(spec: &'a ApiSpec, ty: &str, name: &str) -> &'a Field {
        struct_fields(spec, ty)
            .iter()
            .find(|f| f.name == name)
            .unwrap_or_else(|| panic!("no field {ty}.{name}"))
    }

    #[test]
    fn parses_messages_and_fields() {
        let spec = parse(ECHO).unwrap();
        assert_eq!(spec.name, "demo");
        assert_eq!(spec.display_name, "demo");
        assert_eq!(spec.description.as_deref(), Some("gRPC service: Echo"));
        assert_eq!(field(&spec, "SayRequest", "text").rust_type, "String");
        assert_eq!(field(&spec, "SayRequest", "repeat").rust_type, "i32");
        let names: Vec<&str> = spec.types.iter().map(|t| t.name()).collect();
        assert_eq!(names, ["SayRequest", "SayResponse"]);
    }

    #[test]
    fn parses_service_rpcs() {
        let spec = parse(ECHO).unwrap();
        let op = spec
            .operations
            .iter()
            .find(|o| o.original_id == "Say")
            .expect("Say rpc");
        assert_eq!(op.id, "say");
        assert_eq!(op.protocol, Protocol::Grpc);
        assert_eq!(op.endpoint, "/Echo/Say");
        assert_eq!(op.params[0].rust_type, "SayRequest");
        assert_eq!(op.return_type, "SayResponse");
        assert_eq!(op.streaming, StreamingMode::Unary);
        assert_eq!(
            op.description.as_deref(),
            Some("Echo a single message back to the caller.")
        );
    }

    #[test]
    fn detects_streaming_modes() {
        let spec = parse(ECHO).unwrap();
        let mode = |id: &str| {
            spec.operations
                .iter()
                .find(|o| o.original_id == id)
                .unwrap()
                .streaming
        };
        assert_eq!(mode("StreamBack"), StreamingMode::ServerStream);
        assert_eq!(mode("Chat"), StreamingMode::BidiStream);
        let spec = parse(
            r#"syntax = "proto3";
               message M {}
               service S { rpc Up (stream M) returns (M); }"#,
        )
        .unwrap();
        assert_eq!(spec.operations[0].streaming, StreamingMode::ClientStream);
        assert_eq!(spec.name, "grpc_service");
    }

    #[test]
    fn repeated_fields_become_vec() {
        let spec = parse(
            r#"syntax = "proto3";
               message Listing {
                 repeated string tags = 1;
                 int32 count = 2;
               }"#,
        )
        .unwrap();
        assert_eq!(field(&spec, "Listing", "tags").rust_type, "Vec<String>");
        assert_eq!(field(&spec, "Listing", "count").rust_type, "i32");
    }

    #[test]
    fn bundle_names_the_prost_paths() {
        let spec = parse(ECHO).unwrap();
        let bundle = spec.proto.as_ref().expect("bundle");
        assert_eq!(bundle.package_module.as_deref(), Some("demo"));
        assert_eq!(bundle.type_paths[0].name, "SayRequest");
        assert_eq!(bundle.type_paths[0].path, "demo::SayRequest");
        let fds = FileDescriptorSet::decode(bundle.descriptor_set.as_slice()).unwrap();
        assert_eq!(fds.file.len(), 1);
        assert!(fds.file[0].source_code_info.is_none());
    }

    #[test]
    fn syntax_errors_are_reported() {
        let err = parse("syntax = \"proto3\";\nmessage Broken { string = 1; }").unwrap_err();
        let text = err.to_string();
        assert!(text.starts_with("parse error (proto):"), "{text}");
    }

    #[test]
    fn unknown_imports_are_reported() {
        let err = parse("syntax = \"proto3\";\nimport \"other.proto\";").unwrap_err();
        assert!(err.to_string().contains("other.proto"), "{err}");
    }

    #[test]
    fn import_names_cannot_leave_the_include_roots() {
        for bad in ["../x.proto", "/etc/x.proto", "a/../../x.proto", "a\\b", ""] {
            assert!(!is_safe_import_name(bad), "{bad}");
        }
        assert!(is_safe_import_name("a/b/c.proto"));
    }

    #[test]
    fn prost_paths_follow_prost_build() {
        assert_eq!(prost_snake("HTTPRule"), "http_rule");
        assert_eq!(prost_snake("type"), "r#type");
        assert_eq!(prost_snake("Self"), "self_");
        assert_eq!(prost_upper_camel("self"), "Self_");
        assert_eq!(prost_upper_camel("say_request"), "SayRequest");
    }
}
