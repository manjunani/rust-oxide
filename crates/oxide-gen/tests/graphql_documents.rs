//! GraphQL operation documents (backlog item P-10).
//!
//! Every generated operation must be a valid GraphQL document for its
//! schema: it parses, declares each variable with the argument's schema type,
//! passes every argument, selects only fields that exist, gives every object,
//! interface and union field a selection set and no leaf field one. These
//! checks run against the schema with `apollo-parser`; no GraphQL server is
//! involved.

use std::collections::HashMap;

use apollo_parser::cst::{self, CstNode, Definition, Selection, Type};
use apollo_parser::Parser;
use oxide_gen::ir::ApiSpec;
use oxide_gen::parsers::graphql;

const FIXTURE: &str = include_str!("fixtures/schema.graphql");

/// A deeper schema: recursion, interfaces, unions, custom scalars, enums,
/// lists, fields with required and optional arguments, default values and a
/// `schema { … }` block with non-default root type names.
const RICH: &str = r#"
schema { query: Root mutation: Change }
scalar DateTime
enum Order { ASC DESC }
interface Node { id: ID! }
union Hit = User | Repo
type User implements Node {
  id: ID!
  login: String!
  createdAt: DateTime
  repos(first: Int = 10, order: Order): [Repo!]!
  repo(name: String!): Repo
  friends: [User]
  status: Status
}
type Status { emoji: String message: String since: DateTime }
type Repo implements Node {
  id: ID!
  name: String!
  owner: User!
  stars: Int!
  topics: [String!]
}
input RepoFilter { minStars: Int, order: Order = ASC, tags: [String!] }
type Root {
  viewer: User!
  node(id: ID!): Node
  search(text: String!, filter: RepoFilter, limit: Int = 20, ids: [ID!]!): [Hit!]!
  ping: Boolean!
  orders: [Order!]
}
type Change { star(repoId: ID!, add: Boolean! = true): Repo! }
"#;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Leaf,
    Composite,
    Input,
}

/// Field → (named type, arguments as name → expected variable type).
type Fields = HashMap<String, (String, HashMap<String, String>)>;

#[derive(Default)]
struct Schema {
    kinds: HashMap<String, Kind>,
    /// type → field → (named type, args as name → expected variable type)
    fields: HashMap<String, Fields>,
    roots: HashMap<&'static str, String>,
}

fn type_text(ty: &Type) -> String {
    match ty {
        Type::NamedType(n) => n.name().unwrap().text().to_string(),
        Type::ListType(l) => format!("[{}]", type_text(&l.ty().unwrap())),
        Type::NonNullType(n) => match (n.named_type(), n.list_type()) {
            (Some(named), _) => format!("{}!", named.name().unwrap().text()),
            (_, Some(list)) => format!("[{}]!", type_text(&list.ty().unwrap())),
            _ => panic!("empty non-null type"),
        },
    }
}

fn named(ty: &Type) -> String {
    type_text(ty)
        .trim_matches(|c| matches!(c, '[' | ']' | '!'))
        .to_string()
}

fn index(sdl: &str) -> Schema {
    let cst = Parser::new(sdl).parse();
    assert_eq!(cst.errors().count(), 0);
    let mut s = Schema::default();
    for builtin in ["ID", "String", "Int", "Float", "Boolean"] {
        s.kinds.insert(builtin.into(), Kind::Leaf);
    }
    s.roots.insert("query", "Query".into());
    s.roots.insert("mutation", "Mutation".into());
    s.roots.insert("subscription", "Subscription".into());
    let fields_of = |fd: Option<cst::FieldsDefinition>| {
        fd.into_iter()
            .flat_map(|fd| fd.field_definitions())
            .map(|f| {
                let args = f
                    .arguments_definition()
                    .into_iter()
                    .flat_map(|a| a.input_value_definitions())
                    .map(|a| {
                        // A variable for an argument with a default may be
                        // nullable even if the argument is not.
                        let ty = type_text(&a.ty().unwrap());
                        let ty = match (a.default_value(), ty.strip_suffix('!')) {
                            (Some(_), Some(nullable)) => nullable.to_string(),
                            _ => ty,
                        };
                        (a.name().unwrap().text().to_string(), ty)
                    })
                    .collect();
                (
                    f.name().unwrap().text().to_string(),
                    (named(&f.ty().unwrap()), args),
                )
            })
            .collect::<Fields>()
    };
    for def in cst.document().definitions() {
        match def {
            Definition::SchemaDefinition(sd) => {
                for root in sd.root_operation_type_definitions() {
                    let op = root.operation_type().unwrap();
                    let word = if op.query_token().is_some() {
                        "query"
                    } else if op.mutation_token().is_some() {
                        "mutation"
                    } else {
                        "subscription"
                    };
                    let ty = root
                        .named_type()
                        .unwrap()
                        .name()
                        .unwrap()
                        .text()
                        .to_string();
                    s.roots.insert(word, ty);
                }
            }
            Definition::ObjectTypeDefinition(o) => {
                let name = o.name().unwrap().text().to_string();
                s.fields
                    .insert(name.clone(), fields_of(o.fields_definition()));
                s.kinds.insert(name, Kind::Composite);
            }
            Definition::InterfaceTypeDefinition(i) => {
                let name = i.name().unwrap().text().to_string();
                s.fields
                    .insert(name.clone(), fields_of(i.fields_definition()));
                s.kinds.insert(name, Kind::Composite);
            }
            Definition::UnionTypeDefinition(u) => {
                s.kinds
                    .insert(u.name().unwrap().text().to_string(), Kind::Composite);
            }
            Definition::EnumTypeDefinition(e) => {
                s.kinds
                    .insert(e.name().unwrap().text().to_string(), Kind::Leaf);
            }
            Definition::ScalarTypeDefinition(e) => {
                s.kinds
                    .insert(e.name().unwrap().text().to_string(), Kind::Leaf);
            }
            Definition::InputObjectTypeDefinition(e) => {
                s.kinds
                    .insert(e.name().unwrap().text().to_string(), Kind::Input);
            }
            _ => {}
        }
    }
    s
}

/// Check a selection set against `ty`; returns the number of fields seen.
fn check_selection(s: &Schema, ty: &str, set: &cst::SelectionSet, doc: &str) -> usize {
    let mut seen = 0;
    for sel in set.selections() {
        let Selection::Field(field) = sel else {
            panic!("only plain fields expected: {doc}");
        };
        let name = field.name().unwrap().text().to_string();
        seen += 1;
        if name == "__typename" {
            assert!(field.selection_set().is_none(), "{doc}");
            continue;
        }
        let (field_ty, args) = s
            .fields
            .get(ty)
            .and_then(|f| f.get(&name))
            .unwrap_or_else(|| panic!("`{ty}` has no field `{name}`: {doc}"));
        // Default selections never pass arguments, so no required argument
        // may be skipped.
        assert!(field.arguments().is_none(), "{doc}");
        assert!(
            args.values().all(|t| !t.ends_with('!')) || field.arguments().is_some(),
            "`{ty}.{name}` has a required argument but was selected: {doc}"
        );
        match s.kinds.get(field_ty).copied().unwrap_or(Kind::Leaf) {
            Kind::Composite => {
                let sub = field
                    .selection_set()
                    .unwrap_or_else(|| panic!("`{ty}.{name}` needs a selection set: {doc}"));
                assert!(check_selection(s, field_ty, &sub, doc) > 0, "{doc}");
            }
            _ => assert!(
                field.selection_set().is_none(),
                "leaf `{ty}.{name}` has a selection set: {doc}"
            ),
        }
    }
    seen
}

/// Check every operation of `spec` against the schema `sdl`.
fn check_documents(sdl: &str, spec: &ApiSpec) {
    let s = index(sdl);
    assert!(!spec.operations.is_empty());
    for op in &spec.operations {
        let doc = op
            .graphql_document
            .as_deref()
            .unwrap_or_else(|| panic!("{} has no document", op.original_id));
        let cst = Parser::new(doc).parse();
        let errors: Vec<_> = cst.errors().map(|e| e.message().to_string()).collect();
        assert!(errors.is_empty(), "{doc}: {errors:?}");
        let defs: Vec<_> = cst.document().definitions().collect();
        assert_eq!(defs.len(), 1, "{doc}");
        let Definition::OperationDefinition(def) = &defs[0] else {
            panic!("not an operation: {doc}");
        };
        let word = def.operation_type().unwrap().source_string();
        let root = &s.roots[word.trim()];
        let selections: Vec<_> = def.selection_set().unwrap().selections().collect();
        assert_eq!(selections.len(), 1, "{doc}");
        let Selection::Field(top) = &selections[0] else {
            panic!("{doc}");
        };
        let name = top.name().unwrap().text().to_string();
        assert_eq!(name, op.original_id, "{doc}");
        let (field_ty, args) = &s.fields[root][&name];

        // Variables: one per argument, with the argument's schema type, and
        // passed under the argument's name.
        let vars: HashMap<String, String> = def
            .variable_definitions()
            .into_iter()
            .flat_map(|v| v.variable_definitions())
            .map(|v| {
                (
                    v.variable().unwrap().name().unwrap().text().to_string(),
                    type_text(&v.ty().unwrap()),
                )
            })
            .collect();
        assert_eq!(&vars, args, "variable types: {doc}");
        let passed: HashMap<String, String> = top
            .arguments()
            .into_iter()
            .flat_map(|a| a.arguments())
            .map(|a| {
                (
                    a.name().unwrap().text().to_string(),
                    a.value().unwrap().source_string(),
                )
            })
            .collect();
        assert_eq!(passed.len(), args.len(), "{doc}");
        for (arg, value) in &passed {
            assert_eq!(value.trim(), format!("${arg}"), "{doc}");
        }

        match s.kinds.get(field_ty).copied().unwrap_or(Kind::Leaf) {
            Kind::Composite => {
                let set = top
                    .selection_set()
                    .unwrap_or_else(|| panic!("no selection set: {doc}"));
                assert!(check_selection(&s, field_ty, &set, doc) > 0, "{doc}");
            }
            _ => assert!(top.selection_set().is_none(), "{doc}"),
        }
    }
}

#[test]
fn fixture_documents_are_valid_for_the_schema() {
    let spec = graphql::parse(FIXTURE).unwrap();
    check_documents(FIXTURE, &spec);
    let doc = |id: &str| {
        spec.operations
            .iter()
            .find(|o| o.original_id == id)
            .and_then(|o| o.graphql_document.clone())
            .unwrap()
    };
    assert_eq!(
        doc("user"),
        "query user($id: ID!) { user(id: $id) { id name email role } }"
    );
    assert_eq!(
        doc("posts"),
        "query posts($limit: Int) { posts(limit: $limit) { id title body author { id name email role } } }"
    );
    assert_eq!(
        doc("createPost"),
        "mutation createPost($input: PostInput!) { createPost(input: $input) { id title body author { id name email role } } }"
    );
    assert_eq!(
        doc("postCreated"),
        "subscription postCreated { postCreated { id title body author { id name email role } } }"
    );
}

#[test]
fn rich_schema_documents_are_valid_for_the_schema() {
    let spec = graphql::parse(RICH).unwrap();
    check_documents(RICH, &spec);
    let doc = |id: &str| {
        spec.operations
            .iter()
            .find(|o| o.original_id == id)
            .and_then(|o| o.graphql_document.clone())
            .unwrap()
    };
    // Root types named in the `schema` block; two object levels; the field
    // with a required argument (`repo`) is skipped, the one with only
    // optional arguments (`repos`) is kept.
    assert_eq!(
        doc("viewer"),
        "query viewer { viewer { id login createdAt repos { id name stars topics } friends { id login createdAt } status { emoji message since } } }"
    );
    assert_eq!(
        doc("search"),
        "query search($text: String!, $filter: RepoFilter, $limit: Int, $ids: [ID!]!) { search(text: $text, filter: $filter, limit: $limit, ids: $ids) { __typename } }"
    );
    assert_eq!(
        doc("star"),
        "mutation star($repoId: ID!, $add: Boolean) { star(repoId: $repoId, add: $add) { id name owner { id login createdAt } stars topics } }"
    );
    assert_eq!(doc("ping"), "query ping { ping }");
    assert_eq!(doc("orders"), "query orders { orders }");

    // An argument with a default value may be left out by the caller.
    let star = spec
        .operations
        .iter()
        .find(|o| o.original_id == "star")
        .unwrap();
    let add = star
        .params
        .iter()
        .find(|p| p.original_name == "add")
        .unwrap();
    assert!(!add.required);
}
