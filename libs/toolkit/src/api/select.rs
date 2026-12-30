//! Field projection support for `$select` `OData` queries.
//!
//! This gear provides utilities for projecting DTOs based on selected fields.
//! It allows handlers to filter response objects to only include requested fields.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use std::collections::HashSet;

/// Project a JSON value to only include selected fields.
///
/// Supports dot notation for nested field selection (e.g., `access_control.read`).
/// For objects, recursively includes only the specified fields.
/// For arrays, projects each element.
/// For other types, returns the value unchanged.
///
/// # Arguments
///
/// * `value` - The JSON value to project
/// * `selected_fields` - Set of field names to include (case-insensitive, supports dot notation)
///
/// # Returns
///
/// A new JSON value containing only the selected fields
///
/// # Examples
///
/// ```ignore
/// // Select top-level field
/// $select=id,name
///
/// // Select nested field (includes entire nested object)
/// $select=access_control
///
/// // Select specific nested field
/// $select=access_control.read,access_control.write
/// ```
#[allow(clippy::implicit_hasher)] // we don't care for now about the hasher of the hashset
#[must_use]
pub fn project_json(value: &Value, selected_fields: &HashSet<String>) -> Value {
    match value {
        Value::Object(map) => {
            let mut projected = Map::new();
            for (key, val) in map {
                let key_lower = key.to_lowercase();

                // Check if this exact field is selected
                if selected_fields.contains(&key_lower) {
                    // Include entire field (no further filtering)
                    projected.insert(key.clone(), val.clone());
                } else {
                    // Check if any nested fields are selected (dot notation)
                    let nested_fields = extract_nested_fields(&key_lower, selected_fields);
                    if !nested_fields.is_empty() {
                        // Recursively project nested fields
                        projected.insert(key.clone(), project_json(val, &nested_fields));
                    }
                }
            }
            Value::Object(projected)
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|v| project_json(v, selected_fields))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Extract nested field selectors for a given parent field.
///
/// For example, if `selected_fields` contains `access_control.read` and `access_control.write`,
/// this function returns a set containing `read` and `write` when called with `access_control`.
fn extract_nested_fields(parent_key: &str, selected_fields: &HashSet<String>) -> HashSet<String> {
    let prefix = format!("{parent_key}.");
    selected_fields
        .iter()
        .filter(|field| field.starts_with(&prefix))
        .map(|field| field[prefix.len()..].to_string())
        .collect()
}

/// Helper function to apply field projection to a serializable value.
///
/// # Arguments
///
/// * `value` - The value to project
/// * `selected_fields` - Optional slice of field names to include
///
/// # Returns
///
/// The projected JSON value, or the original value if no fields are selected
pub fn apply_select<T: serde::Serialize>(value: T, selected_fields: Option<&[String]>) -> Value {
    match selected_fields {
        Some(fields) if !fields.is_empty() => {
            let fields_set: HashSet<String> = fields.iter().map(|f| f.to_lowercase()).collect();
            match serde_json::to_value(value) {
                Ok(v) => project_json(&v, &fields_set),
                Err(e) => {
                    tracing::warn!(error = %e, "DTO serialization failed in apply_select; returning empty object");
                    json!({})
                }
            }
        }
        _ => serde_json::to_value(value).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "DTO serialization failed in apply_select; returning empty object");
            json!({})
        }),
    }
}

/// Convert a page of items to a page of projected JSON values.
///
/// This is a convenience function that combines serialization and projection
/// for paginated responses. It automatically applies `$select` projection if specified.
///
/// # Arguments
///
/// * `page` - The page containing items to project
/// * `selected_fields` - Optional slice of field names to include
///
/// # Returns
///
/// A `toolkit_odata::Page<Value>` with projected items
#[must_use]
pub fn page_to_projected_json<T: serde::Serialize>(
    page: &toolkit_odata::Page<T>,
    selected_fields: Option<&[String]>,
) -> toolkit_odata::Page<Value> {
    let projected_items: Vec<Value> = page
        .items
        .iter()
        .map(|item| apply_select(item, selected_fields))
        .collect();

    toolkit_odata::Page {
        items: projected_items,
        page_info: page.page_info.clone(),
    }
}

/// JSON response of a page, its items narrowed to `selected` when `$select`
/// was given. Without it, or with an empty list, the page is serialized as is.
/// An item that cannot be serialized is a 500 in both cases.
#[must_use]
pub fn selected_page_response<T: serde::Serialize>(
    page: toolkit_odata::Page<T>,
    selected: Option<&[String]>,
) -> Response {
    let Some(fields) = selected.and_then(field_set) else {
        return Json(page).into_response();
    };
    let items = page.items.iter().map(|item| narrowed(item, &fields));
    json_response(
        items
            .collect::<Result<Vec<_>, _>>()
            .map(|items| toolkit_odata::Page {
                items,
                page_info: page.page_info,
            }),
    )
}

/// JSON response of one object, narrowed to `selected` when `$select` was
/// given. Without it, or with an empty list, the object is serialized as is. An
/// object that cannot be serialized is a 500 in both cases.
#[must_use]
pub fn selected_response<T: serde::Serialize>(value: T, selected: Option<&[String]>) -> Response {
    match selected.and_then(field_set) {
        Some(fields) => json_response(narrowed(value, &fields)),
        None => Json(value).into_response(),
    }
}

/// The result of a generated route with `$select`. A macro sees only how a type
/// is spelled, so it leaves the choice of the renderer to method lookup, which
/// sees through aliases: the inherent method exists for a page and wins there,
/// and any other type gets the one of [`SelectWhole`].
#[doc(hidden)]
pub struct Selectable<T>(pub T);

impl<T: serde::Serialize> Selectable<toolkit_odata::Page<T>> {
    #[must_use]
    pub fn into_selected_response(self, selected: Option<&[String]>) -> Response {
        selected_page_response(self.0, selected)
    }
}

/// The fallback of [`Selectable`] for a type that is not a page.
#[doc(hidden)]
pub trait SelectWhole {
    #[must_use]
    fn into_selected_response(self, selected: Option<&[String]>) -> Response;
}

impl<T: serde::Serialize> SelectWhole for Selectable<T> {
    fn into_selected_response(self, selected: Option<&[String]>) -> Response {
        selected_response(self.0, selected)
    }
}

/// The keys to keep; none for an empty list, which selects nothing in
/// particular, as in [`apply_select`].
fn field_set(selected: &[String]) -> Option<HashSet<String>> {
    (!selected.is_empty()).then(|| selected.iter().map(|field| field.to_lowercase()).collect())
}

fn narrowed<T: serde::Serialize>(
    value: T,
    fields: &HashSet<String>,
) -> Result<Value, serde_json::Error> {
    serde_json::to_value(value).map(|value| project_json(&value, fields))
}

/// `Json`, or what `Json` answers when it fails to serialize.
fn json_response<T: serde::Serialize>(value: Result<T, serde_json::Error>) -> Response {
    match value {
        Ok(value) => Json(value).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_project_json_object() {
        let value = json!({
            "id": "123",
            "name": "John",
            "email": "john@example.com",
            "age": 30
        });

        let selected = ["id".to_owned(), "name".to_owned()];
        let fields_set: HashSet<String> = selected.iter().map(|f| f.to_lowercase()).collect();

        let projected = project_json(&value, &fields_set);

        assert_eq!(projected.get("id").and_then(|v| v.as_str()), Some("123"));
        assert_eq!(projected.get("name").and_then(|v| v.as_str()), Some("John"));
        assert!(projected.get("email").is_none());
        assert!(projected.get("age").is_none());
    }

    #[test]
    fn test_project_json_case_insensitive() {
        let value = json!({
            "Id": "123",
            "Name": "John"
        });

        let selected = ["id".to_owned(), "name".to_owned()];
        let fields_set: HashSet<String> = selected.iter().map(|f| f.to_lowercase()).collect();

        let projected = project_json(&value, &fields_set);

        assert_eq!(projected.get("Id").and_then(|v| v.as_str()), Some("123"));
        assert_eq!(projected.get("Name").and_then(|v| v.as_str()), Some("John"));
    }

    #[test]
    fn test_project_json_array() {
        let value = json!([
            {"id": "1", "name": "John"},
            {"id": "2", "name": "Jane"}
        ]);

        let selected = ["id".to_owned()];
        let fields_set: HashSet<String> = selected.iter().map(|f| f.to_lowercase()).collect();

        let projected = project_json(&value, &fields_set);

        let arr = projected.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0].get("id").and_then(|v| v.as_str()), Some("1"));
        assert!(arr[0].get("name").is_none());
    }

    #[test]
    fn test_project_json_nested() {
        let value = json!({
            "id": "123",
            "user": {
                "name": "John",
                "email": "john@example.com"
            }
        });

        let selected = ["id".to_owned(), "user".to_owned()];
        let fields_set: HashSet<String> = selected.iter().map(|f| f.to_lowercase()).collect();

        let projected = project_json(&value, &fields_set);

        assert_eq!(projected.get("id").and_then(|v| v.as_str()), Some("123"));
        assert!(projected.get("user").is_some());
    }

    #[test]
    fn test_apply_select_with_fields() {
        #[derive(serde::Serialize)]
        struct User {
            id: String,
            name: String,
            email: String,
        }

        let user = User {
            id: "123".to_owned(),
            name: "John".to_owned(),
            email: "john@example.com".to_owned(),
        };

        let selected = vec!["id".to_owned(), "name".to_owned()];
        let result = apply_select(&user, Some(&selected));

        assert_eq!(result.get("id").and_then(|v| v.as_str()), Some("123"));
        assert_eq!(result.get("name").and_then(|v| v.as_str()), Some("John"));
        assert!(result.get("email").is_none());
    }

    async fn body(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn responses_are_narrowed_only_when_fields_are_selected() {
        let row = json!({"id": 1, "name": "a", "meta": {"x": 1, "y": 2}});
        let page = || {
            let info = toolkit_odata::PageInfo {
                next_cursor: Some("next".to_owned()),
                prev_cursor: None,
                limit: 1,
            };
            toolkit_odata::Page::new(vec![row.clone()], info)
        };
        let fields = ["id".to_owned(), "meta.y".to_owned()];
        let narrow = json!({"id": 1, "meta": {"y": 2}});

        assert_eq!(
            body(selected_response(row.clone(), Some(&fields))).await,
            narrow
        );
        let whole = serde_json::to_value(page()).unwrap();
        // An empty list is no selection, as for `apply_select`.
        for none in [None, Some(&[][..])] {
            assert_eq!(body(selected_response(row.clone(), none)).await, row);
            assert_eq!(body(selected_page_response(page(), none)).await, whole);
            assert_eq!(apply_select(&row, none), row);
        }
        let selected = body(selected_page_response(page(), Some(&fields))).await;
        assert_eq!(selected["items"], json!([narrow]));
        assert_eq!(selected["page_info"], whole["page_info"]);
    }

    #[tokio::test]
    async fn selectable_knows_a_page_by_its_type() {
        type Rows = toolkit_odata::Page<Value>;
        /// Has the keys of a page and is not one.
        #[derive(serde::Serialize)]
        struct Lookalike {
            items: Vec<Value>,
            page_info: u8,
        }

        let row = json!({"id": 1, "name": "a"});
        let info = toolkit_odata::PageInfo {
            next_cursor: None,
            prev_cursor: None,
            limit: 1,
        };
        let page: Rows = toolkit_odata::Page::new(vec![row.clone()], info.clone());
        let lookalike = Lookalike {
            items: vec![row.clone()],
            page_info: 1,
        };
        let fields = ["id".to_owned()];

        let selected = body(Selectable(page).into_selected_response(Some(&fields))).await;
        assert_eq!(selected, json!({"items": [{"id": 1}], "page_info": info}));
        let selected = body(Selectable(lookalike).into_selected_response(Some(&fields))).await;
        assert_eq!(selected, json!({}));
        let selected = body(Selectable(row).into_selected_response(Some(&fields))).await;
        assert_eq!(selected, json!({"id": 1}));
    }

    /// `$select` must not turn a failure into an empty object.
    #[tokio::test]
    async fn an_unserializable_value_fails_the_same_with_and_without_select() {
        #[derive(Clone)]
        struct Broken;
        impl serde::Serialize for Broken {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("broken"))
            }
        }
        async fn answer(response: Response) -> (u16, axum::http::HeaderMap, String) {
            let (head, body) = response.into_parts();
            let body = axum::body::to_bytes(body, 4096).await.unwrap();
            let text = String::from_utf8(body.to_vec()).unwrap();
            (head.status.as_u16(), head.headers, text)
        }

        let fields = ["id".to_owned()];
        let page = || {
            let info = toolkit_odata::PageInfo {
                next_cursor: None,
                prev_cursor: None,
                limit: 1,
            };
            toolkit_odata::Page::new(vec![Broken], info)
        };
        let plain = answer(Json(Broken).into_response()).await;
        assert_eq!((plain.0, plain.2.as_str()), (500, "broken"));
        for selected in [None, Some(&fields[..])] {
            assert_eq!(answer(selected_response(Broken, selected)).await, plain);
            assert_eq!(
                answer(selected_page_response(page(), selected)).await,
                plain
            );
        }
        // The published helper keeps its answer.
        assert_eq!(apply_select(Broken, Some(&fields)), json!({}));
    }

    #[test]
    fn test_apply_select_without_fields() {
        #[derive(serde::Serialize)]
        struct User {
            id: String,
            name: String,
        }

        let user = User {
            id: "123".to_owned(),
            name: "John".to_owned(),
        };

        let result = apply_select(&user, None);

        assert_eq!(result.get("id").and_then(|v| v.as_str()), Some("123"));
        assert_eq!(result.get("name").and_then(|v| v.as_str()), Some("John"));
    }
}
