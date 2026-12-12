// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0
//! Agent Card validation against the vendored A2A JSON Schema (§10.1).

use serde::Serialize;
use serde_json::{Map, Value};

/// The A2A schema bundle, regenerated from the pinned proto by
/// `scripts/sync_card_schema.sh` with upstream's own generator, so it matches
/// what the A2A docs site publishes and a reviewer can diff it.
const BUNDLE: &str = include_str!("../schema/a2a.json");

/// Which A2A the vendored bundle came from: "valid" says nothing without
/// naming what it was valid against.
pub const SCHEMA_A2A_VERSION: &str = "v1.1.0-rc-8-g97914c1b";

/// The bundle's name for an Agent Card.
const AGENT_CARD: &str = "AgentCard";

const DEFS_PREFIX: &str = "#/$defs/";

/// One schema violation, located by JSON pointer into the card.
///
/// `Serialize` derives directly, rather than through a second CLI-side type:
/// this is exactly the shape `-o json` reports each violation as under
/// `card get --validate`'s error envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Violation {
    /// JSON pointer to the offending value; empty for the card itself.
    pub path: String,
    pub message: String,
}

/// Collects every `$ref` that does not name one of `defs`, so a bundle
/// update cannot silently leave part of the card unvalidated.
fn unresolved_refs(node: &Value, defs: &Map<String, Value>, unresolved: &mut Vec<String>) {
    match node {
        Value::Object(map) => {
            if let Some(Value::String(reference)) = map.get("$ref") {
                let known = reference
                    .strip_prefix(DEFS_PREFIX)
                    .is_some_and(|name| defs.contains_key(name));
                if !known {
                    unresolved.push(reference.clone());
                }
            }
            for value in map.values() {
                unresolved_refs(value, defs, unresolved);
            }
        }
        Value::Array(items) => {
            for item in items {
                unresolved_refs(item, defs, unresolved);
            }
        }
        _ => {}
    }
}

/// The Agent Card schema, as a self-contained document.
fn agent_card_schema() -> Result<Value, String> {
    let bundle: Value =
        serde_json::from_str(BUNDLE).map_err(|e| format!("vendored schema is not JSON: {e}"))?;
    build_schema(bundle)
}

/// The guts of [`agent_card_schema`], taking the bundle as a `Value` rather
/// than reading the vendored file, so its defensive paths -- a bundle update
/// that drops the `AgentCard` definition, or adds a `$ref` nothing defines --
/// are exercised against a deliberately broken fixture instead of staying
/// dead code no real (i.e. currently valid) bundle would reach.
fn build_schema(bundle: Value) -> Result<Value, String> {
    let defs = bundle
        .get("$defs")
        .and_then(Value::as_object)
        .ok_or("vendored schema has no $defs")?;
    if !defs.contains_key(AGENT_CARD) {
        return Err(format!("vendored schema has no {AGENT_CARD} definition"));
    }

    let mut unresolved = Vec::new();
    unresolved_refs(&bundle, defs, &mut unresolved);
    if !unresolved.is_empty() {
        unresolved.sort();
        unresolved.dedup();
        return Err(format!(
            "vendored schema has unresolved references: {}",
            unresolved.join(", ")
        ));
    }

    let mut document = Map::new();
    document.insert(
        "$schema".to_string(),
        Value::String("https://json-schema.org/draft/2020-12/schema".to_string()),
    );
    document.insert(
        "$ref".to_string(),
        Value::String(format!("{DEFS_PREFIX}{AGENT_CARD}")),
    );
    document.insert("$defs".to_string(), Value::Object(defs.clone()));
    Ok(Value::Object(document))
}

/// Every violation in `card`, ordered by position so the report is stable.
///
/// All of them, not just the first: a card with three problems should take
/// one run to diagnose.
pub fn validate_agent_card(card: &Value) -> Result<Vec<Violation>, String> {
    let schema = agent_card_schema()?;
    let validator = jsonschema::validator_for(&schema)
        .map_err(|e| format!("vendored schema does not compile: {e}"))?;

    let mut violations: Vec<Violation> = validator
        .iter_errors(card)
        .map(|error| Violation {
            path: error.instance_path().to_string(),
            message: error.to_string(),
        })
        .collect();
    violations.sort_by(|a, b| (&a.path, &a.message).cmp(&(&b.path, &b.message)));
    violations.dedup();
    Ok(violations)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn valid_card() -> Value {
        json!({
            "name": "Fixture Agent",
            "description": "a card that satisfies the schema",
            "version": "1.0.0",
            "supportedInterfaces": [
                {"url": "http://localhost:3000/jsonrpc", "protocolBinding": "JSONRPC"}
            ],
            "capabilities": {"streaming": true},
            "defaultInputModes": ["text/plain"],
            "defaultOutputModes": ["text/plain"],
            "skills": []
        })
    }

    #[test]
    fn every_reference_in_the_bundle_resolves() {
        let schema = agent_card_schema().expect("bundle should load");
        assert!(jsonschema::validator_for(&schema).is_ok());
    }

    /// The real vendored bundle always has an `AgentCard` definition, so
    /// this defensive check needs a fixture that deliberately lacks one.
    #[test]
    fn a_bundle_missing_the_agent_card_definition_is_rejected() {
        let bundle = json!({
            "$defs": {
                "SomethingElse": {"type": "object"}
            }
        });
        let error = build_schema(bundle).unwrap_err();
        assert!(error.contains("AgentCard"), "{error}");
    }

    #[test]
    fn a_bundle_without_defs_is_rejected() {
        let error = build_schema(json!({"definitions": {}})).unwrap_err();
        assert!(error.contains("$defs"), "{error}");
    }

    /// Likewise, the real bundle's refs always resolve; this needs one that
    /// deliberately doesn't.
    #[test]
    fn a_bundle_with_an_unresolved_reference_is_rejected() {
        let bundle = json!({
            "$defs": {
                "AgentCard": {"$ref": "#/$defs/NoSuchType"},
                "Other": {"$ref": "a2a.v1.Other.jsonschema.json"}
            }
        });
        let error = build_schema(bundle).unwrap_err();
        assert!(error.contains("NoSuchType"), "{error}");
        assert!(error.contains("a2a.v1.Other"), "{error}");
    }

    #[test]
    fn a_valid_card_has_no_violations() {
        assert_eq!(validate_agent_card(&valid_card()).unwrap(), vec![]);
    }

    /// 1.1 adds `capabilities.userArtifacts`; a 1.0 bundle rejects it as
    /// an unknown property.
    #[test]
    fn a_1_1_card_declaring_user_artifacts_is_valid() {
        let mut card = valid_card();
        card["capabilities"]["userArtifacts"] = json!(true);
        assert_eq!(validate_agent_card(&card).unwrap(), vec![]);

        card["capabilities"]["userArtifacts"] = json!("yes");
        let violations = validate_agent_card(&card).unwrap();
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert_eq!(violations[0].path, "/capabilities/userArtifacts");
    }

    #[test]
    fn an_unknown_property_is_reported_with_its_path() {
        let mut card = valid_card();
        card["speling"] = json!("mistake");

        let violations = validate_agent_card(&card).unwrap();
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert!(
            violations[0].message.contains("speling"),
            "{:?}",
            violations[0]
        );
    }

    #[test]
    fn a_wrong_type_is_reported_with_its_path() {
        let mut card = valid_card();
        card["name"] = json!(42);

        let violations = validate_agent_card(&card).unwrap();
        assert_eq!(violations.len(), 1, "{violations:?}");
        assert_eq!(violations[0].path, "/name");
    }

    /// The whole point of collecting rather than short-circuiting.
    #[test]
    fn several_violations_are_all_reported_each_with_its_own_path() {
        let mut card = valid_card();
        card["name"] = json!(42);
        card["defaultInputModes"] = json!("text/plain");
        card["nonsense"] = json!(true);

        let violations = validate_agent_card(&card).unwrap();
        let paths: Vec<&str> = violations.iter().map(|v| v.path.as_str()).collect();
        assert!(paths.contains(&"/name"), "{violations:?}");
        assert!(paths.contains(&"/defaultInputModes"), "{violations:?}");
        assert!(violations.len() >= 3, "{violations:?}");
    }

    /// Enums reach the bundle as an `anyOf` of a pattern, an enum and an
    /// integer range, so an unrecognised member still fails every branch.
    #[test]
    fn an_unrecognised_enum_member_is_reported() {
        let mut card = valid_card();
        card["skills"] = json!([{
            "id": "s1",
            "name": "skill",
            "description": "d",
            "tags": [],
            "security": [{"schemes": {"oauth": {"oauth2": {"flows": {"unknownFlow": {}}}}}}]
        }]);

        let violations = validate_agent_card(&card).unwrap();
        assert!(!violations.is_empty(), "an invalid nested shape passed");
        assert!(
            violations.iter().all(|v| v.path.starts_with("/skills")),
            "{violations:?}"
        );
    }

    /// A spec pin bump must regenerate the bundle with
    /// `scripts/sync_card_schema.sh` and update the version here.
    #[test]
    fn the_schema_comes_from_the_pinned_spec() {
        let pin = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../spec/PIN"))
            .expect("spec/PIN should be readable");
        let commit = pin
            .lines()
            .find_map(|line| line.strip_prefix("commit="))
            .expect("spec/PIN should name a commit");
        let suffix = format!("-g{}", &commit[..8]);
        assert!(
            SCHEMA_A2A_VERSION.ends_with(&suffix),
            "{SCHEMA_A2A_VERSION} is not from the pinned {commit}"
        );
    }
}
