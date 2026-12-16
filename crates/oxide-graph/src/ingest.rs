//! Ingestion helpers — turn external records into nodes + edges.
//!
//! `RecordRef` is a small adapter so we don't need to depend on `oxide-mirror`
//! directly. Callers that already have a `MirroredRecord` can construct one in
//! one line.
//!
//! # References
//!
//! A string field is a reference when it has the form `<resource>:<id>`:
//! `resource` an identifier (a letter or `_`, then letters, digits, `_` or
//! `-`) and `id` non-empty with no whitespace and not starting with `/`, and
//! when `resource` is known:
//!
//! * With [`IngestOptions::resources`] set, `resource` must be one of them.
//!   A reference to a record not ingested yet gets a placeholder node.
//! * Otherwise ([`ingest_record`]), the string must name a node already in
//!   the graph that is not a placeholder: ingest referenced records first.
//!
//! So `"Error: timeout"`, `"12:34"` and `"mailto:x"` stay plain properties.
//! Every field, references included, is kept in the node's properties.
//!
//! # Re-ingesting
//!
//! Each reference becomes one edge from the record's node, labelled with the
//! field name, whose id is derived from its endpoints and label (see
//! [`ingest_edge_id`]). Re-ingesting a record replaces the edges it
//! produced last time: unchanged references keep their edge, changed or
//! removed ones lose it. Other edges on the node are left alone. Placeholder
//! nodes that no longer have a reference stay in the graph.

use std::collections::HashSet;

use serde::Serialize;

use crate::error::Result;
use crate::graph::{Edge, EdgeId, GraphStore, Node, NodeId};

/// Prefix of the ids of edges created by [`ingest_record`].
pub const INGEST_EDGE_PREFIX: &str = "ingest:";

/// Reference to an external record being ingested.
#[derive(Debug, Clone, Serialize)]
pub struct RecordRef<'a> {
    /// Resource / table name (becomes the node label).
    pub resource: &'a str,
    /// Stable id within the resource.
    pub record_id: &'a str,
    /// Payload — every top-level field becomes a node property; string
    /// values that are references (see the [module docs](self)) also become
    /// edges.
    pub payload: &'a serde_json::Value,
    /// Originating source id (recorded on the node for provenance).
    pub source: &'a str,
}

/// Options for [`ingest_record_with`].
#[derive(Debug, Clone, Default)]
pub struct IngestOptions<'a> {
    /// Resource names that string fields may reference, normally the
    /// resources a mirror holds. `None`: only strings naming a node already
    /// in the graph are references.
    pub resources: Option<&'a [&'a str]>,
}

/// Id of the edge [`ingest_record`] creates from `from` to `to` for field
/// `label`. The same reference always gets the same id.
pub fn ingest_edge_id(from: &str, label: &str, to: &str) -> EdgeId {
    // A JSON array keeps the parts apart whatever characters they contain.
    format!(
        "{INGEST_EDGE_PREFIX}{}",
        serde_json::json!([from, label, to])
    )
}

/// Materialise `record` into the graph, plus its reference edges. Strings
/// are references only if they name a node already in the graph; see the
/// [module docs](self).
pub async fn ingest_record(store: &dyn GraphStore, record: RecordRef<'_>) -> Result<NodeId> {
    ingest_record_with(store, record, &IngestOptions::default()).await
}

/// [`ingest_record`] with explicit [`IngestOptions`].
pub async fn ingest_record_with(
    store: &dyn GraphStore,
    record: RecordRef<'_>,
    options: &IngestOptions<'_>,
) -> Result<NodeId> {
    let id: NodeId = format!("{}:{}", record.resource, record.record_id);

    let mut node = Node::new(id.clone(), record.resource)
        .with_property("__source", serde_json::json!(record.source));

    let mut references: Vec<(String, String)> = Vec::new();

    if let Some(obj) = record.payload.as_object() {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                if is_reference(store, s, options).await? {
                    references.push((k.clone(), s.to_string()));
                }
            }
            node.properties.insert(k.clone(), v.clone());
        }
    }

    store.upsert_node(node).await?;

    let mut current: HashSet<EdgeId> = HashSet::new();
    for (label, target) in references {
        // Ensure the target node exists so `add_edge` does not reject the
        // reference; we materialise it as an empty placeholder typed by the
        // resource component of the id.
        if store.get_node(&target).await?.is_none() {
            if let Some((res, rid)) = parse_record_ref(&target) {
                let placeholder = Node::new(target.clone(), res)
                    .with_property("__placeholder", serde_json::json!(true))
                    .with_property("__record_id", serde_json::json!(rid));
                store.upsert_node(placeholder).await?;
            }
        }
        let mut edge = Edge::new(id.clone(), target.clone(), label.clone());
        edge.id = ingest_edge_id(&id, &label, &target);
        current.insert(store.add_edge(edge).await?);
    }

    // Drop the edges an earlier ingest of this record made that it no
    // longer has.
    for edge in store.edges_from(&id, None).await? {
        if edge.id.starts_with(INGEST_EDGE_PREFIX) && !current.contains(&edge.id) {
            store.remove_edge(&edge.id).await?;
        }
    }

    Ok(id)
}

async fn is_reference(
    store: &dyn GraphStore,
    s: &str,
    options: &IngestOptions<'_>,
) -> Result<bool> {
    let Some((resource, _)) = parse_record_ref(s) else {
        return Ok(false);
    };
    match options.resources {
        Some(known) => Ok(known.contains(&resource)),
        None => Ok(store
            .get_node(&s.to_string())
            .await?
            .is_some_and(|n| !n.properties.contains_key("__placeholder"))),
    }
}

/// Split `"<resource>:<id>"`, or `None` if `s` does not have that form.
fn parse_record_ref(s: &str) -> Option<(&str, &str)> {
    let (resource, record_id) = s.split_once(':')?;
    let mut chars = resource.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return None;
    }
    // Skip URLs (`https://...`) and prose (`Error: timeout`).
    if record_id.is_empty()
        || record_id.starts_with('/')
        || record_id.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some((resource, record_id))
}

/// Ingest scenarios run against every [`GraphStore`] implementation.
#[cfg(test)]
pub(crate) mod scenarios {
    use super::*;
    use serde_json::json;

    async fn put(g: &dyn GraphStore, resource: &str, id: &str, payload: serde_json::Value) {
        ingest_record(
            g,
            RecordRef {
                resource,
                record_id: id,
                payload: &payload,
                source: "test",
            },
        )
        .await
        .unwrap();
    }

    /// Ingesting the same records twice leaves the same edges.
    pub(crate) async fn reingest_is_idempotent(g: &dyn GraphStore) {
        put(g, "owner", "1", json!({"name": "Alice"})).await;
        put(g, "pet", "1", json!({"name": "Rex", "owner": "owner:1"})).await;
        let first = g.stats().await.unwrap();
        put(g, "owner", "1", json!({"name": "Alice"})).await;
        put(g, "pet", "1", json!({"name": "Rex", "owner": "owner:1"})).await;
        assert_eq!(g.stats().await.unwrap(), first);
        assert_eq!(first, (2, 1));
        let edges = g.edges_from(&"pet:1".into(), None).await.unwrap();
        assert_eq!(edges.len(), 1);
    }

    /// Changing a record's foreign key moves its edge; no stale edge stays.
    pub(crate) async fn changed_foreign_key_moves_the_edge(g: &dyn GraphStore) {
        put(g, "owner", "1", json!({"name": "Alice"})).await;
        put(g, "owner", "2", json!({"name": "Bob"})).await;
        put(g, "pet", "1", json!({"owner": "owner:1"})).await;
        put(g, "pet", "1", json!({"owner": "owner:2"})).await;
        let edges = g.edges_from(&"pet:1".into(), None).await.unwrap();
        assert_eq!(edges.len(), 1, "{edges:?}");
        assert_eq!(edges[0].to, "owner:2");
        assert!(g
            .edges_to(&"owner:1".into(), None)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(g.stats().await.unwrap().1, 1);
        // Dropping the field drops the edge.
        put(g, "pet", "1", json!({"name": "Rex"})).await;
        assert!(g
            .edges_from(&"pet:1".into(), None)
            .await
            .unwrap()
            .is_empty());
    }

    /// Strings that merely contain a colon stay properties.
    pub(crate) async fn colon_strings_stay_properties(g: &dyn GraphStore) {
        let payload = json!({
            "last_error": "Error: timeout",
            "time": "12:34",
            "contact": "mailto:x",
            "owner": "owner:1",
        });
        put(g, "pet", "1", payload.clone()).await;
        assert_eq!(g.stats().await.unwrap(), (1, 0));
        let node = g.get_node(&"pet:1".into()).await.unwrap().unwrap();
        for key in ["last_error", "time", "contact", "owner"] {
            assert_eq!(node.properties[key], payload[key], "{key}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::InMemoryGraph;
    use serde_json::json;

    #[tokio::test]
    async fn ingest_creates_node_with_properties() {
        let g = InMemoryGraph::new();
        let payload = json!({"name": "Rex", "age": 4});
        ingest_record(
            &g,
            RecordRef {
                resource: "pet",
                record_id: "1",
                payload: &payload,
                source: "petstore",
            },
        )
        .await
        .unwrap();

        let node = g.get_node(&"pet:1".into()).await.unwrap().unwrap();
        assert_eq!(node.labels, vec!["pet"]);
        assert_eq!(node.properties["name"], json!("Rex"));
        assert_eq!(node.properties["__source"], json!("petstore"));
    }

    #[tokio::test]
    async fn record_ref_strings_become_edges() {
        let g = InMemoryGraph::new();
        let owner_payload = json!({"name": "Alice"});
        ingest_record(
            &g,
            RecordRef {
                resource: "owner",
                record_id: "1",
                payload: &owner_payload,
                source: "crm",
            },
        )
        .await
        .unwrap();
        let pet_payload = json!({"name": "Rex", "owner": "owner:1"});
        ingest_record(
            &g,
            RecordRef {
                resource: "pet",
                record_id: "1",
                payload: &pet_payload,
                source: "petstore",
            },
        )
        .await
        .unwrap();

        let edges = g.edges_from(&"pet:1".into(), Some("owner")).await.unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].to, "owner:1");
        // The reference is still a property too.
        let pet = g.get_node(&"pet:1".into()).await.unwrap().unwrap();
        assert_eq!(pet.properties["owner"], json!("owner:1"));
    }

    #[tokio::test]
    async fn missing_target_is_placeheld() {
        let g = InMemoryGraph::new();
        let payload = json!({"owner": "owner:99", "contact": "mailto:x"});
        ingest_record_with(
            &g,
            RecordRef {
                resource: "pet",
                record_id: "1",
                payload: &payload,
                source: "petstore",
            },
            &IngestOptions {
                resources: Some(&["pet", "owner"]),
            },
        )
        .await
        .unwrap();
        // `mailto` is not a declared resource.
        assert_eq!(g.stats().await.unwrap(), (2, 1));
        let placeholder = g.get_node(&"owner:99".into()).await.unwrap().unwrap();
        assert_eq!(placeholder.properties["__placeholder"], json!(true));
    }

    #[test]
    fn parse_record_ref_rejects_urls_and_times() {
        assert!(parse_record_ref("https://x").is_none());
        assert!(parse_record_ref("12:34").is_none());
        assert!(parse_record_ref("Error: timeout").is_none());
        assert!(parse_record_ref("pet:1").is_some());
        assert!(parse_record_ref(":1").is_none());
        assert!(parse_record_ref("pet:").is_none());
    }

    #[tokio::test]
    async fn reingest_is_idempotent() {
        scenarios::reingest_is_idempotent(&InMemoryGraph::new()).await;
    }

    #[tokio::test]
    async fn changed_foreign_key_moves_the_edge() {
        scenarios::changed_foreign_key_moves_the_edge(&InMemoryGraph::new()).await;
    }

    #[tokio::test]
    async fn colon_strings_stay_properties() {
        scenarios::colon_strings_stay_properties(&InMemoryGraph::new()).await;
    }
}
