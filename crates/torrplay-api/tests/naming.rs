// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Native API naming rules that casing checks alone cannot enforce.

use serde_json::Value;

const DOCUMENT: &str = include_str!("../../../api/openapi.yaml");

fn valid_operation(method: &str, id: &str) -> bool {
    let verbs: &[&str] = match method {
        "get" => &["get", "list"],
        "head" => &["head"],
        "post" if id == "saveTitleEstimate" => return true,
        "post" => &["create"],
        "put" => &["set"],
        "patch" => &["update"],
        "delete" => &["delete"],
        _ => return false,
    };
    verbs.iter().any(|verb| {
        id.strip_prefix(verb)
            .and_then(|resource| resource.chars().next())
            .is_some_and(|c| c.is_ascii_uppercase())
    })
}

#[test]
fn operation_verbs_match_the_http_method() {
    let document: Value = serde_saphyr::from_str(DOCUMENT).unwrap();
    for (path, item) in document["paths"].as_object().unwrap() {
        for (method, operation) in item.as_object().unwrap() {
            if let Some(id) = operation["operationId"].as_str() {
                assert!(valid_operation(method, id), "{method} {path}: {id}");
            }
        }
    }
}

#[test]
fn verbs_end_at_a_word_boundary_and_save_is_specific_to_estimates() {
    assert!(!valid_operation("get", "getterProfile"));
    assert!(!valid_operation("get", "get"));
    assert!(!valid_operation("post", "saveProfile"));
    assert!(!valid_operation("put", "saveTitleEstimate"));
    assert!(valid_operation("post", "saveTitleEstimate"));
}

fn includes_type(schema: &Value, kind: &str) -> bool {
    let ty = &schema["type"];
    ty == kind
        || ty
            .as_array()
            .is_some_and(|types| types.iter().any(|t| t == kind))
}

// A nullable field may also be null, but no other wire type is compatible.
fn has_type(schema: &Value, kind: &str) -> bool {
    includes_type(schema, kind)
        && schema["type"]
            .as_array()
            .is_none_or(|types| types.iter().all(|ty| ty == kind || ty == "null"))
}

// Every numeric field needs a unit or an explicit reason for being unitless.
// This catches a dropped suffix even when the remaining name is valid snake_case.
fn valid_quantity(name: &str, schema: &Value) -> bool {
    if name.ends_with("_ratio") {
        return has_type(schema, "number")
            && schema["minimum"].as_f64() == Some(0.0)
            && schema["maximum"].as_f64() == Some(1.0)
            && schema.get("exclusiveMinimum").is_none()
            && schema.get("exclusiveMaximum").is_none();
    }
    if matches!(name, "position_seconds" | "duration_seconds") {
        return has_type(schema, "number") && schema["format"] == "double";
    }
    let integer = has_type(schema, "integer");
    if name.ends_with("_bytes_per_second") {
        return integer;
    }
    // A rate needs the time denominator. A rate window or limit is a
    // different quantity and takes its own suffix.
    if ["_bytes", "_seconds", "_milliseconds"].iter().any(|unit| {
        name.strip_suffix(unit)
            .is_some_and(|stem| stem == "rate" || stem.ends_with("_rate"))
    }) {
        return false;
    }
    if [
        "_bytes",
        "_seconds",
        "_milliseconds",
        "_count",
        "_index",
        "_limit",
    ]
    .iter()
    .any(|suffix| name.ends_with(suffix))
    {
        return integer;
    }
    if integer {
        return matches!(
            name,
            "year"
                | "season"
                | "number"
                | "format_version"
                | "status"
                | "sequence"
                | "oldest_sequence"
                | "latest_sequence"
                | "after_sequence"
                | "page_size"
        );
    }
    !includes_type(schema, "number") && !includes_type(schema, "integer")
}

fn valid_enum(path: &str, value: &str) -> bool {
    if path == "openapi.components.schemas.ImageMediaType" {
        return matches!(
            value,
            "image/avif" | "image/gif" | "image/jpeg" | "image/png" | "image/webp"
        );
    }
    value.starts_with(|c: char| c.is_ascii_lowercase())
        && value.split('_').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

fn valid_identifier(name: &str, schema: &Value) -> bool {
    if name == "id" || name.ends_with("_id") {
        return has_type(schema, "string");
    }
    name != "identifier" && !name.ends_with("_identifier")
}

fn valid_field(name: &str, schema: &Value) -> bool {
    let timestamp = schema["format"] == "date-time";
    name.ends_with("_at") == timestamp
        && (!timestamp || has_type(schema, "string"))
        && valid_quantity(name, schema)
        && valid_identifier(name, schema)
        && name != "count"
        && !(name.starts_with("is_") && includes_type(schema, "boolean"))
}

fn resolve<'a>(document: &'a Value, schema: &'a Value, path: &str) -> &'a Value {
    match schema["$ref"].as_str() {
        Some(reference) => reference
            .strip_prefix('#')
            .and_then(|pointer| document.pointer(pointer))
            .unwrap_or_else(|| panic!("{path}: unresolved schema {reference}")),
        None => schema,
    }
}

// Check the member name at the reference site. The referenced object's
// own properties are visited separately under components.schemas.
fn check_fields(document: &Value, node: &Value, path: &str) {
    if let Some(values) = node["enum"].as_array() {
        for value in values {
            if value.is_null() && includes_type(node, "null") {
                continue;
            }
            assert!(
                value.as_str().is_some_and(|text| valid_enum(path, text)),
                "{path}: {value}"
            );
        }
    }
    if matches!(node["in"].as_str(), Some("path" | "query")) {
        let Some(name) = node["name"].as_str() else {
            panic!("{path}: missing parameter name")
        };
        let schema = resolve(document, &node["schema"], path);
        assert!(valid_field(name, schema), "{path}: {name}");
    }
    if let Some(properties) = node["properties"].as_object() {
        for (name, property) in properties {
            let schema = resolve(document, property, path);
            assert!(valid_field(name, schema), "{path}.{name}");
        }
    }
    match node {
        Value::Object(map) => {
            for (key, child) in map {
                if !matches!(key.as_str(), "example" | "examples") {
                    check_fields(document, child, &format!("{path}.{key}"));
                }
            }
        }
        Value::Array(items) => {
            for child in items {
                check_fields(document, child, path);
            }
        }
        _ => {}
    }
}

#[test]
fn fields_parameters_and_enums_follow_the_naming_rules() {
    let document: Value = serde_saphyr::from_str(DOCUMENT).unwrap();
    check_fields(&document, &document, "openapi");
}

#[test]
fn field_rules_distinguish_nullable_values_and_dates() {
    use serde_json::json;
    let timestamp = json!({"type": ["string", "null"], "format": "date-time"});
    assert!(valid_field("ended_at", &timestamp));
    assert!(!valid_field("ended", &timestamp));
    assert!(valid_field(
        "commit_date",
        &json!({"type":"string","format":"date"})
    ));
    assert!(!valid_field("count", &json!({"type":"integer"})));
    assert!(!valid_field("file_count", &json!({"type":"number"})));
    assert!(!valid_field(
        "is_viewed",
        &json!({"type":["boolean","null"]})
    ));
}

#[test]
fn facets_name_the_counted_resource_and_the_listing_version() {
    let document: Value = serde_saphyr::from_str(DOCUMENT).unwrap();
    let schemas = &document["components"]["schemas"];
    for (schema, name) in [
        ("TorrentFacets", "uncategorized_count"),
        ("TorrentFacets", "listing_version"),
        ("LabelCount", "torrent_count"),
    ] {
        assert!(
            schemas[schema]["properties"].get(name).is_some(),
            "{schema}.{name}"
        );
        assert!(
            schemas[schema]["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|field| field == name),
            "{schema}.{name}"
        );
    }
}

#[test]
fn unitless_values_and_playback_seconds_are_distinct_from_whole_durations() {
    use serde_json::json;
    let integer = json!({"type":["integer","null"]});
    let fractional = json!({"type":"number","format":"double"});
    for name in [
        "offset_bytes",
        "download_rate_bytes_per_second",
        "download_rate_window_seconds",
        "sample_rate_limit",
        "expires_in_seconds",
        "delay_milliseconds",
        "piece_index",
        "page_size",
    ] {
        assert!(valid_field(name, &integer), "{name}");
        assert!(!valid_field(name, &fractional), "{name}");
    }
    for name in [
        "offset",
        "download_rate_bytes",
        "rate_bytes",
        "download_rate_per_second",
        "expires_in",
        "timeout_ms",
        "duration_seconds",
    ] {
        assert!(!valid_field(name, &integer), "{name}");
    }
    assert!(valid_field("position_seconds", &fractional));
    assert!(!valid_field("size_bytes", &json!({"type":"string"})));
}

#[test]
fn per_torrent_limits_put_the_scope_first() {
    let integer = serde_json::json!({"type": "integer"});
    assert!(valid_field("torrent_idle_reader_limit", &integer));
    assert!(!valid_field("idle_reader_limit_per_torrent", &integer));
}

#[test]
fn ratios_include_both_endpoints() {
    use serde_json::json;
    let ratio = json!({"type":["number","null"],"minimum":0.0,"maximum":1});
    assert!(valid_field("completion_ratio", &ratio));
    assert!(!valid_field("completion", &ratio));
    for (key, value) in [
        ("type", json!("integer")),
        ("type", json!(["number", "string"])),
        ("minimum", json!(-1)),
        ("maximum", json!(100)),
        ("maximum", Value::Null),
        ("exclusiveMinimum", json!(0)),
        ("exclusiveMaximum", json!(1)),
    ] {
        let mut invalid = ratio.clone();
        invalid[key] = value;
        assert!(!valid_field("completion_ratio", &invalid), "{key}");
    }
}

#[test]
fn identifiers_are_strings_and_resource_parameters_name_the_resource() {
    use serde_json::json;
    let document: Value = serde_saphyr::from_str(DOCUMENT).unwrap();
    for (component, parameter) in document["components"]["parameters"].as_object().unwrap() {
        if component.ends_with("Id") {
            let name = parameter["name"].as_str().unwrap();
            assert!(name.ends_with("_id"), "{component}: {name}");
            let expected = name
                .split('_')
                .map(|part| {
                    let mut chars = part.chars();
                    let first = chars.next().unwrap().to_ascii_uppercase();
                    format!("{first}{}", chars.as_str())
                })
                .collect::<String>();
            assert_eq!(component, &expected);
        }
    }
    let string = json!({"type":["string","null"]});
    for name in ["id", "file_id", "torrent_id"] {
        assert!(valid_field(name, &string));
        assert!(!valid_field(name, &json!({"type":"integer"})));
        assert!(!valid_field(name, &json!({"type":["string", "integer"]})));
    }
    assert!(!valid_field("file_identifier", &string));
}

#[test]
fn only_image_media_types_use_mime_values() {
    let path = "openapi.components.schemas.ObservedState";
    for value in ["next_episode", "sha1", "idle"] {
        assert!(valid_enum(path, value));
    }
    for value in [
        "",
        "inGrace",
        "in-grace",
        "in__grace",
        "idle_",
        "_idle",
        "image/png",
    ] {
        assert!(!valid_enum(path, value), "{value}");
    }
    let images = "openapi.components.schemas.ImageMediaType";
    assert!(valid_enum(images, "image/png"));
    assert!(!valid_enum(images, "invalid"));
}

#[test]
#[should_panic(expected = "openapi.components.schemas.State: 1")]
fn numeric_enum_values_cannot_bypass_the_naming_rules() {
    let document = serde_json::json!({
        "components": {"schemas": {"State": {"type": "integer", "enum": [1, 2]}}}
    });
    check_fields(&document, &document, "openapi");
}

#[test]
fn nullable_enums_allow_an_explicit_null() {
    let schema = serde_json::json!({"type": ["string", "null"], "enum": ["idle", null]});
    check_fields(&schema, &schema, "openapi.components.schemas.State");
}
