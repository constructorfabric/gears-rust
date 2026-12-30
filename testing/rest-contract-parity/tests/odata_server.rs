//! A generated server with `OData`: typed filters, order, paging and `$select`
//! over a page and over one object, called by the generated client and by hand.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use toolkit::api::{OpenApiInfo, OpenApiRegistryImpl};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_odata::{CursorV1, ODataOrderBy, ODataQuery, Page, PageInfo, parse_filter_string};
use toolkit_odata_macros::ODataFilterable;
use toolkit_security::SecurityContext;
use tower::ServiceExt as _;

/// A nested object, to select a part of it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Author {
    /// Display name.
    pub name: String,
    /// Address.
    pub email: String,
}

/// The item of the list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Note {
    /// Key.
    pub id: u64,
    /// Its JSON key is capitalized.
    #[serde(rename = "Title")]
    pub title: String,
    /// Who wrote it.
    pub author: Author,
    /// Sent as `null` when unknown.
    pub archived: Option<bool>,
}

impl toolkit::api::api_dto::ResponseApiDto for Note {}

/// A page of notes in a type of the contract's own, not spelled `Page`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Shelf(pub Page<Note>);

/// What the route sends for a note of a [`Shelf`].
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ShelfNote {
    /// Key.
    pub id: u64,
    /// Its JSON key is capitalized.
    #[serde(rename = "Title")]
    pub title: String,
    /// Who wrote it.
    pub author: Author,
    /// Made by the conversion; the contract does not have it.
    pub label: String,
}

impl toolkit::api::api_dto::ResponseApiDto for ShelfNote {}

/// The page a [`Shelf`] is sent as, by a name that does not say `Page<..>`.
pub type ShelfPage = Page<ShelfNote>;

impl From<Shelf> for Page<ShelfNote> {
    fn from(shelf: Shelf) -> Self {
        shelf.0.map_items(|note| ShelfNote {
            id: note.id,
            title: note.title,
            author: note.author,
            label: format!("#{}", note.id),
        })
    }
}

#[derive(ODataFilterable)]
#[allow(dead_code)]
struct NoteQuery {
    #[odata(filter(kind = "I64"))]
    id: i64,
    #[odata(filter(kind = "String", orderable = false))]
    title: String,
}

/// A list and one object, both with `$select`, and a scalar.
#[toolkit::contract(gear = "notes", version = "v1", rest(base_path = "/notes/v1"))]
pub trait NotesApi: Send + Sync {
    /// The title of a note, if there is one.
    #[idempotency(SafeRead)]
    #[get("/notes/{id}/title")]
    async fn note_title(
        &self,
        ctx: &SecurityContext,
        id: u64,
    ) -> Result<Option<String>, CanonicalError>;

    /// How many notes there are.
    #[idempotency(SafeRead)]
    #[get("/count")]
    async fn count_notes(&self, ctx: &SecurityContext) -> Result<u64, CanonicalError>;

    /// The score of a note, not a finite number for the first two.
    #[idempotency(SafeRead)]
    #[get("/notes/{id}/score")]
    async fn note_score(&self, ctx: &SecurityContext, id: u64) -> Result<f64, CanonicalError>;

    /// A page of notes.
    #[idempotency(SafeRead)]
    #[get("/notes")]
    #[rest(odata(filter = NoteQueryFilterField, orderby = NoteQueryFilterField, select))]
    async fn list_notes(
        &self,
        ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<Note>, CanonicalError>;

    /// One note.
    #[idempotency(SafeRead)]
    #[get("/notes/{id}")]
    #[rest(odata(select))]
    async fn get_note(
        &self,
        ctx: &SecurityContext,
        id: u64,
        query: &ODataQuery,
    ) -> Result<Note, CanonicalError>;

    /// The notes of a shelf, sent as a page.
    #[idempotency(SafeRead)]
    #[get("/shelf")]
    #[rest(response_type = Page<ShelfNote>, odata(select))]
    async fn shelf(
        &self,
        ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Shelf, CanonicalError>;

    /// The same page, its type named by an alias.
    #[idempotency(SafeRead)]
    #[get("/aliased-shelf")]
    #[rest(response_type = ShelfPage, odata(select))]
    async fn aliased_shelf(
        &self,
        ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Shelf, CanonicalError>;
}

/// Answers with fixed notes and keeps the queries it got.
#[derive(Default)]
struct Notes(Mutex<Vec<ODataQuery>>);

fn note(id: u64) -> Note {
    Note {
        id,
        title: format!("note {id}"),
        author: Author {
            name: "Ann".to_owned(),
            email: "ann@example.com".to_owned(),
        },
        archived: None,
    }
}

fn page() -> Page<Note> {
    Page {
        items: vec![note(2), note(1)],
        page_info: PageInfo {
            next_cursor: Some("next".to_owned()),
            prev_cursor: None,
            limit: 2,
        },
    }
}

#[async_trait]
impl NotesApi for Notes {
    async fn note_title(
        &self,
        _ctx: &SecurityContext,
        id: u64,
    ) -> Result<Option<String>, CanonicalError> {
        Ok((id != 0).then(|| note(id).title))
    }

    async fn count_notes(&self, _ctx: &SecurityContext) -> Result<u64, CanonicalError> {
        Ok(2)
    }

    async fn note_score(&self, _ctx: &SecurityContext, id: u64) -> Result<f64, CanonicalError> {
        Ok(match id {
            0 => f64::NAN,
            1 => f64::INFINITY,
            _ => 1.5,
        })
    }

    async fn list_notes(
        &self,
        _ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<Note>, CanonicalError> {
        self.0.lock().push(query.clone());
        Ok(page())
    }

    async fn get_note(
        &self,
        _ctx: &SecurityContext,
        id: u64,
        query: &ODataQuery,
    ) -> Result<Note, CanonicalError> {
        self.0.lock().push(query.clone());
        Ok(note(id))
    }

    async fn shelf(
        &self,
        _ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Shelf, CanonicalError> {
        self.0.lock().push(query.clone());
        Ok(Shelf(page()))
    }

    async fn aliased_shelf(
        &self,
        ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Shelf, CanonicalError> {
        self.shelf(ctx, query).await
    }
}

struct Server {
    notes: Arc<Notes>,
    router: Router,
    openapi: Value,
}

fn server() -> Server {
    let notes = Arc::new(Notes::default());
    let openapi = OpenApiRegistryImpl::new();
    let router = register_notes_api_rest_routes(Router::new(), &openapi, notes.clone())
        .layer(axum::Extension(SecurityContext::anonymous()));
    let document = openapi.build_openapi(&OpenApiInfo::default()).unwrap();
    Server {
        notes,
        router,
        openapi: serde_json::to_value(document).unwrap(),
    }
}

impl Server {
    async fn get(&self, path: &str) -> (u16, Value) {
        let request = Request::get(path).body(Body::empty()).unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }
}

#[tokio::test]
async fn select_narrows_the_items_and_keeps_the_page() {
    let server = server();
    let info = json!({ "next_cursor": "next", "prev_cursor": null, "limit": 2 });
    for (select, first) in [
        ("id", json!({ "id": 2 })),
        // Names are case-insensitive; the keys keep their spelling.
        ("ID,title", json!({ "id": 2, "Title": "note 2" })),
        ("author.name", json!({ "author": { "name": "Ann" } })),
        (
            "author",
            json!({ "author": { "name": "Ann", "email": "ann@example.com" } }),
        ),
        // An explicit null is kept, an unknown name selects nothing.
        ("archived", json!({ "archived": null })),
        ("no_such_field", json!({})),
    ] {
        let (status, body) = server
            .get(&format!("/notes/v1/notes?$select={select}"))
            .await;
        assert_eq!(status, 200, "{select}: {body}");
        assert_eq!(body["items"][0], first, "{select}");
        assert_eq!(body["items"].as_array().unwrap().len(), 2, "{select}");
        assert_eq!(body["page_info"], info, "{select}");
    }
}

#[tokio::test]
async fn without_select_the_response_is_complete() {
    let server = server();
    let (_, list) = server.get("/notes/v1/notes").await;
    assert_eq!(list, serde_json::to_value(page()).unwrap());
    let (_, one) = server.get("/notes/v1/notes/7").await;
    assert_eq!(one, serde_json::to_value(note(7)).unwrap());
}

#[tokio::test]
async fn select_narrows_one_object() {
    let server = server();
    let (status, body) = server
        .get("/notes/v1/notes/7?$select=id,author.email")
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        body,
        json!({ "id": 7, "author": { "email": "ann@example.com" } })
    );
}

/// The contract returns a type that is not a `Page`, and the route sends it as
/// one: `$select` narrows the items and keeps the envelope, also when the
/// setting names the page by an alias.
#[tokio::test]
async fn select_narrows_a_page_made_by_the_response_type() {
    let server = server();
    for path in ["/notes/v1/shelf", "/notes/v1/aliased-shelf"] {
        let (status, body) = server.get(&format!("{path}?$select=id,label")).await;
        assert_eq!(status, 200, "{path}: {body}");
        assert_eq!(
            body,
            json!({
                "items": [{ "id": 2, "label": "#2" }, { "id": 1, "label": "#1" }],
                "page_info": { "next_cursor": "next", "prev_cursor": null, "limit": 2 },
            }),
            "{path}"
        );

        // Complete without `$select`, and still the contract's type for a client.
        let (_, body) = server.get(path).await;
        assert_eq!(body["items"][0]["label"], "#2", "{path}");
        let shelf: Shelf = serde_json::from_value(body).unwrap();
        assert_eq!(shelf, Shelf(page()), "{path}");

        let ok = &server.openapi["paths"][path]["get"]["responses"]["200"];
        assert_eq!(
            ok["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/Page_ShelfNote",
            "{path}"
        );
    }
}

#[tokio::test]
async fn malformed_options_are_refused_before_dispatch() {
    let server = server();
    for query in [
        "$select=",
        "$select=,",
        "$filter=id%20eq",
        "$orderby=id%20up",
        "limit=0",
        "cursor=x",
        "$skip=1",
    ] {
        let (status, body) = server.get(&format!("/notes/v1/notes?{query}")).await;
        assert_eq!(status, 400, "{query}: {body}");
        assert!(
            body["context"]["field_violations"][0].is_object(),
            "{query}"
        );
    }
    assert_eq!(server.notes.0.lock().len(), 0);
}

/// The generated client sends what the service would get from a local caller.
#[tokio::test]
async fn the_client_and_the_server_agree_on_the_query() {
    let server = server();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = server.router.clone();
    tokio::spawn(async move { axum::serve(listener, router).await });
    let config = ClientConfig::new(format!("http://{address}"));
    let client: Box<dyn NotesApi> = Box::new(NotesApiRestClient::new(config).unwrap());

    let text = "(id gt 1 or title eq 'it''s') and not contains(title,'100% \u{dc}&=')";
    let filter = parse_filter_string(text).unwrap().into_expr();
    let hash = toolkit_odata::short_filter_hash(Some(&filter));
    let order = ODataOrderBy::from_signed_tokens("-id").unwrap();
    let first = ODataQuery::new()
        .with_filter(filter.clone())
        .with_order(order.clone())
        .with_limit(2);
    let cursor = CursorV1 {
        k: vec!["2".to_owned()],
        o: toolkit_odata::SortDir::Desc,
        s: "-id".to_owned(),
        f: hash.clone(),
        d: "fwd".to_owned(),
    };
    let next = first.clone().with_cursor(cursor.clone());

    let ctx = SecurityContext::anonymous();
    for query in [&first, &next] {
        assert_eq!(client.list_notes(&ctx, query).await.unwrap(), page());
    }
    assert_eq!(
        client.get_note(&ctx, 3, &ODataQuery::new()).await.unwrap(),
        note(3)
    );

    let got = server.notes.0.lock().clone();
    for query in &got[..2] {
        assert_eq!(query.filter(), Some(&filter));
        assert_eq!((query.limit, &query.filter_hash), (Some(2), &hash));
    }
    assert_eq!((&got[0].order, &got[0].cursor), (&order, &None));
    // The cursor carries the order.
    assert!(got[1].order.is_empty());
    assert_eq!(got[1].cursor, Some(cursor));
}

/// The document says what the body of a scalar response is.
#[tokio::test]
async fn a_scalar_response_matches_its_document() {
    let server = server();
    for (uri, path, body, schema) in [
        (
            "/notes/v1/count",
            "/notes/v1/count",
            json!(2),
            json!("integer"),
        ),
        (
            "/notes/v1/notes/7/title",
            "/notes/v1/notes/{id}/title",
            json!("note 7"),
            json!(["string", "null"]),
        ),
        (
            "/notes/v1/notes/0/title",
            "/notes/v1/notes/{id}/title",
            Value::Null,
            json!(["string", "null"]),
        ),
        (
            "/notes/v1/notes/7/score",
            "/notes/v1/notes/{id}/score",
            json!(1.5),
            json!(["number", "null"]),
        ),
        // JSON has no NaN and no infinity.
        (
            "/notes/v1/notes/0/score",
            "/notes/v1/notes/{id}/score",
            Value::Null,
            json!(["number", "null"]),
        ),
        (
            "/notes/v1/notes/1/score",
            "/notes/v1/notes/{id}/score",
            Value::Null,
            json!(["number", "null"]),
        ),
    ] {
        assert_eq!(server.get(uri).await, (200, body), "{uri}");
        let documented = &server.openapi["paths"][path]["get"]["responses"]["200"];
        let reference = documented["content"]["application/json"]["schema"]["$ref"]
            .as_str()
            .unwrap();
        assert_eq!(
            server.openapi.pointer(reference.trim_start_matches('#')),
            Some(&json!({ "type": schema })),
            "{uri}"
        );
    }
}

#[test]
fn only_the_declared_options_are_documented() {
    let document = server().openapi;
    let names = |path: &str| -> Vec<String> {
        document["paths"][path]["get"]["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        names("/notes/v1/notes"),
        ["limit", "cursor", "$filter", "$orderby", "$select"]
    );
    let list = &document["paths"]["/notes/v1/notes"]["get"];
    assert!(
        list["x-odata-filter"]["allowedFields"]["title"].is_array(),
        "{list}"
    );
    let order = list["x-odata-orderby"].to_string();
    assert!(
        order.contains("id asc") && !order.contains("title"),
        "{order}"
    );

    let one = &document["paths"]["/notes/v1/notes/{id}"]["get"];
    assert!(one["x-odata-filter"].is_null() && one["x-odata-orderby"].is_null());
}
