#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use crate::api::odata::*;
    use axum::extract::FromRequestParts;
    use axum::http::Request;

    #[test]
    fn test_parse_orderby_simple() {
        let result = parse_orderby("created_at desc").unwrap();
        assert_eq!(result.0.len(), 1);
        assert_eq!(result.0[0].field, "created_at");
        assert_eq!(result.0[0].dir, SortDir::Desc);
    }

    #[test]
    fn test_parse_orderby_multiple_fields() {
        let result = parse_orderby("created_at desc, id asc, name").unwrap();
        assert_eq!(result.0.len(), 3);

        assert_eq!(result.0[0].field, "created_at");
        assert_eq!(result.0[0].dir, SortDir::Desc);

        assert_eq!(result.0[1].field, "id");
        assert_eq!(result.0[1].dir, SortDir::Asc);

        assert_eq!(result.0[2].field, "name");
        assert_eq!(result.0[2].dir, SortDir::Asc); // default
    }

    #[test]
    fn test_parse_orderby_whitespace_tolerance() {
        let result = parse_orderby("  created_at   desc  ,   id   asc  ").unwrap();
        assert_eq!(result.0.len(), 2);
        assert_eq!(result.0[0].field, "created_at");
        assert_eq!(result.0[0].dir, SortDir::Desc);
        assert_eq!(result.0[1].field, "id");
        assert_eq!(result.0[1].dir, SortDir::Asc);
    }

    #[test]
    fn test_parse_orderby_empty() {
        let result = parse_orderby("").unwrap();
        assert!(result.is_empty());

        let result = parse_orderby("   ").unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_parse_orderby_too_long() {
        let long_orderby = "a".repeat(MAX_ORDERBY_LEN + 1);
        let result = parse_orderby(&long_orderby);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            toolkit_odata::Error::InvalidOrderByField(_)
        ));
    }

    #[test]
    fn test_parse_orderby_too_many_fields() {
        let many_fields: Vec<String> = (0..=MAX_ORDER_FIELDS)
            .map(|i| format!("field{i}"))
            .collect();
        let orderby = many_fields.join(", ");

        let result = parse_orderby(&orderby);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            toolkit_odata::Error::InvalidOrderByField(_)
        ));
    }

    #[test]
    fn test_parse_orderby_invalid_clause() {
        let result = parse_orderby("field invalid_direction");
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            toolkit_odata::Error::InvalidOrderByField(_)
        ));
    }

    #[test]
    fn test_parse_orderby_empty_field() {
        let result = parse_orderby(", asc");
        // The new implementation is more lenient and skips empty segments
        // so this now succeeds with one field "asc"
        assert!(result.is_ok());
        let order = result.unwrap();
        assert_eq!(order.0.len(), 1);
        assert_eq!(order.0[0].field, "asc");
    }

    #[tokio::test]
    async fn test_extract_odata_query_full() {
        let uri = "/?%24filter=email%20eq%20%27test%40example.com%27&%24orderby=created_at%20desc&limit=25&cursor=eyJ2IjoxLCJrIjpbInRlc3QiXSwicyI6Ii1jcmVhdGVkX2F0Iiwib28oImFzYyJ9";

        let request = Request::builder().uri(uri).body(()).unwrap();

        let (mut parts, _body) = request.into_parts();

        let result = extract_odata_query(&mut parts, &()).await;
        assert!(result.is_err());
        let canonical = result.unwrap_err();
        // Canonical `InvalidArgument` maps to 400; replaces the legacy 422.
        assert_eq!(canonical.status_code(), 400);
        assert!(canonical.gts_type().contains("invalid_argument"));

        // Should have cursor (even if decode fails, it should try)
        // Note: The cursor in the test is not a valid base64url, but that's OK for this test
    }

    #[tokio::test]
    async fn test_extract_odata_query_filter_only() {
        let uri = "/?%24filter=email%20eq%20%27test%40example.com%27";

        let request = Request::builder().uri(uri).body(()).unwrap();

        let (mut parts, _body) = request.into_parts();

        let query = extract_odata_query(&mut parts, &()).await.unwrap();

        assert!(query.filter.is_some());
        assert!(query.order.is_empty());
        assert_eq!(query.limit, None);
        assert!(query.cursor.is_none());
    }

    #[tokio::test]
    async fn test_extract_odata_query_orderby_only() {
        let uri = "/?%24orderby=created_at%20desc%2C%20id%20asc";

        let request = Request::builder().uri(uri).body(()).unwrap();

        let (mut parts, _body) = request.into_parts();

        let query = extract_odata_query(&mut parts, &()).await.unwrap();

        assert!(query.filter.is_none());
        assert_eq!(query.order.0.len(), 2);
        assert_eq!(query.limit, None);
        assert!(query.cursor.is_none());
    }

    #[tokio::test]
    async fn test_extract_odata_query_empty() {
        let uri = "/";

        let request = Request::builder().uri(uri).body(()).unwrap();

        let (mut parts, _body) = request.into_parts();

        let query = extract_odata_query(&mut parts, &()).await.unwrap();

        assert!(query.filter.is_none());
        assert!(query.order.is_empty());
        assert_eq!(query.limit, None);
        assert!(query.cursor.is_none());
    }

    #[tokio::test]
    async fn test_extract_odata_query_limit_zero_error() {
        let uri = "/?limit=0";

        let request = Request::builder().uri(uri).body(()).unwrap();

        let (mut parts, _body) = request.into_parts();

        let result = extract_odata_query(&mut parts, &()).await;
        assert!(result.is_err());
        let _problem_response = result.unwrap_err();
    }

    #[tokio::test]
    async fn test_extract_odata_query_filter_too_long() {
        let long_filter = "email eq '".to_owned() + &"a".repeat(MAX_FILTER_LEN) + "'";
        let uri = format!("/?%24filter={}", urlencoding::encode(&long_filter));

        let request = Request::builder().uri(uri).body(()).unwrap();

        let (mut parts, _body) = request.into_parts();

        let result = extract_odata_query(&mut parts, &()).await;
        assert!(result.is_err());
        let _problem_response = result.unwrap_err();
    }

    /// A filter of exactly `MAX_FILTER_LEN` bytes is accepted; the limit is
    /// "longer than", not "at least".
    #[tokio::test]
    async fn test_extract_odata_query_filter_at_max_len_accepted() {
        let prefix = "email eq '";
        let filter = prefix.to_owned() + &"a".repeat(MAX_FILTER_LEN - prefix.len() - 1) + "'";
        assert_eq!(filter.len(), MAX_FILTER_LEN);
        let uri = format!("/?%24filter={}", urlencoding::encode(&filter));
        let request = Request::builder().uri(uri).body(()).unwrap();
        let (mut parts, _body) = request.into_parts();

        assert!(extract_odata_query(&mut parts, &()).await.is_ok());
    }

    /// A filter with exactly `MAX_NODES` nodes is accepted, one more term is
    /// rejected.
    #[tokio::test]
    async fn test_extract_odata_query_filter_at_max_nodes() {
        let filter_of = |terms: usize| vec!["a eq 1"; terms].join(" or ");
        let nodes = |terms: usize| {
            toolkit_odata::parse_filter_string(&filter_of(terms))
                .unwrap()
                .node_count()
        };
        // Largest term count still within the budget.
        let mut terms = 1;
        while nodes(terms + 1) <= MAX_NODES {
            terms += 1;
        }
        let extract = |filter: String| async move {
            let uri = format!("/?%24filter={}", urlencoding::encode(&filter));
            let request = Request::builder().uri(uri).body(()).unwrap();
            let (mut parts, _body) = request.into_parts();
            extract_odata_query(&mut parts, &()).await
        };
        assert!(
            filter_of(terms).len() <= MAX_FILTER_LEN,
            "length limit would hit first"
        );
        assert!(
            extract(filter_of(terms)).await.is_ok(),
            "{} nodes",
            nodes(terms)
        );
        assert!(
            extract(filter_of(terms + 1)).await.is_err(),
            "{} nodes",
            nodes(terms + 1)
        );
    }

    #[tokio::test]
    async fn test_extract_odata_query_invalid_filter() {
        let uri = "/?%24filter=invalid%20syntax%20here";

        let request = Request::builder().uri(uri).body(()).unwrap();

        let (mut parts, _body) = request.into_parts();

        let result = extract_odata_query(&mut parts, &()).await;
        assert!(result.is_err());
        let _problem_response = result.unwrap_err();
    }

    #[tokio::test]
    async fn test_extract_odata_query_invalid_orderby() {
        let uri = "/?%24orderby=field%20invalid_direction";

        let request = Request::builder().uri(uri).body(()).unwrap();

        let (mut parts, _body) = request.into_parts();

        let result = extract_odata_query(&mut parts, &()).await;
        assert!(result.is_err());
        let _problem_response = result.unwrap_err();
    }

    #[tokio::test]
    async fn test_extract_odata_query_invalid_cursor() {
        let uri = "/?cursor=invalid_cursor";

        let request = Request::builder().uri(uri).body(()).unwrap();

        let (mut parts, _body) = request.into_parts();

        let result = extract_odata_query(&mut parts, &()).await;
        assert!(result.is_err());
        let _problem_response = result.unwrap_err();
    }

    #[tokio::test]
    async fn test_odata_extractor() {
        let uri = "/?%24filter=email%20eq%20%27test%40example.com%27&limit=10";

        let request = Request::builder().uri(uri).body(()).unwrap();

        let (mut parts, _body) = request.into_parts();

        let odata = OData::from_request_parts(&mut parts, &()).await.unwrap();

        assert!(odata.filter.is_some());
        assert_eq!(odata.limit, Some(10));
    }

    // ─── `$top` ⇄ `limit` alias ──────────────────────────────────────
    //
    // `$top` is the canonical OData page-size spelling (OASIS OData 4.01
    // Part 2: URL Conventions, §5.1.6). It is a serde alias of `limit`,
    // so both spellings fold onto the same `ODataQuery.limit` slot.

    #[tokio::test]
    async fn test_extract_odata_query_top_binds_limit() {
        let uri = "/?%24top=25";

        let request = Request::builder().uri(uri).body(()).unwrap();

        let (mut parts, _body) = request.into_parts();

        let query = extract_odata_query(&mut parts, &()).await.unwrap();

        assert_eq!(
            query.limit,
            Some(25),
            "`$top` must bind the same slot as `limit`"
        );
    }

    #[tokio::test]
    async fn test_extract_odata_query_top_zero_error() {
        // Same floor as `limit=0`: zero is not a usable page size.
        let uri = "/?%24top=0";

        let request = Request::builder().uri(uri).body(()).unwrap();

        let (mut parts, _body) = request.into_parts();

        let canonical = extract_odata_query(&mut parts, &())
            .await
            .expect_err("`$top=0` must be rejected");
        assert_eq!(canonical.status_code(), 400);

        // The violation names `$top` — a caller who sent `$top` must not be
        // told about a parameter they did not use.
        let problem = toolkit_canonical_errors::Problem::from(canonical);
        let violations = problem
            .context
            .get("field_violations")
            .and_then(|v| v.as_array())
            .expect("invalid_argument must carry field_violations[]");
        assert_eq!(
            violations[0].get("field").and_then(|f| f.as_str()),
            Some("$top"),
            "violation was {:?}",
            violations[0]
        );
    }

    #[tokio::test]
    async fn test_extract_odata_query_top_and_limit_conflict() {
        // Two spellings of one slot in one request is ambiguous: reject it
        // rather than silently picking a winner.
        let uri = "/?%24top=25&limit=10";

        let request = Request::builder().uri(uri).body(()).unwrap();

        let (mut parts, _body) = request.into_parts();

        let canonical = extract_odata_query(&mut parts, &())
            .await
            .expect_err("`$top` together with `limit` must be rejected");
        assert_eq!(canonical.status_code(), 400);

        // Surfaces through the axum-level deserialization path, so the
        // violation is keyed to `query` (gear OpenAPI documents cite this
        // reason for the two-spellings-in-one-request case).
        let problem = toolkit_canonical_errors::Problem::from(canonical);
        let violations = problem
            .context
            .get("field_violations")
            .and_then(|v| v.as_array())
            .expect("invalid_argument must carry field_violations[]");
        assert_eq!(
            violations[0].get("reason").and_then(|r| r.as_str()),
            Some("INVALID_QUERY_PARAMS"),
            "violation was {:?}",
            violations[0]
        );
    }

    #[tokio::test]
    async fn test_odata_extractor_top_alias() {
        let uri = "/?%24filter=email%20eq%20%27test%40example.com%27&%24top=10";

        let request = Request::builder().uri(uri).body(()).unwrap();

        let (mut parts, _body) = request.into_parts();

        let odata = OData::from_request_parts(&mut parts, &()).await.unwrap();

        assert!(odata.filter.is_some());
        assert_eq!(odata.limit, Some(10));
    }

    // ─── `OData` next to a gear's own parameters ─────────────────────

    #[derive(Debug, serde::Deserialize, toolkit_contract::QueryParams)]
    struct OwnParams {
        limit: Option<u32>,
        cursor: Option<String>,
        #[serde(default)]
        include_subtree: bool,
        #[serde(default)]
        tag: Vec<String>,
    }

    async fn extract_with<T>(uri: &str) -> Result<ODataWith<T>, ODataWithRejection>
    where
        T: serde::de::DeserializeOwned + QueryParams,
    {
        let request = Request::builder().uri(uri).body(()).unwrap();
        let (mut parts, ()) = request.into_parts();
        ODataWith::from_request_parts(&mut parts, &()).await
    }

    async fn with_own_params(uri: &str) -> Result<ODataWith<OwnParams>, ODataWithRejection> {
        extract_with(uri).await
    }

    #[tokio::test]
    async fn own_params_are_decoded_beside_the_odata_options() {
        let plain = with_own_params("/").await.unwrap();
        assert_eq!(plain.params.limit, None);
        assert!(!plain.params.include_subtree && plain.params.tag.is_empty());

        for size in ["limit", "%24top"] {
            let uri = format!(
                "/?%24filter=name%20eq%20%27a%27&{size}=5&include_subtree=true&tag=a%26b&tag=c"
            );
            let ODataWith { query, params } = with_own_params(&uri).await.unwrap();
            assert!(query.has_filter());
            assert_eq!((query.limit, params.limit), (Some(5), Some(5)));
            assert!(params.include_subtree);
            assert_eq!(params.tag, ["a&b", "c"]);
        }

        let token = CursorV1 {
            k: vec!["a".to_owned()],
            o: SortDir::Asc,
            s: "+name".to_owned(),
            f: None,
            d: "fwd".to_owned(),
        }
        .encode()
        .unwrap();
        for key in ["cursor", "%24skiptoken"] {
            let ODataWith { query, params } =
                with_own_params(&format!("/?{key}={token}")).await.unwrap();
            assert!(query.cursor.is_some());
            assert_eq!(params.cursor.as_deref(), Some(token.as_str()));
        }
    }

    /// Status, headers and body of a refusal.
    async fn answer(
        refused: impl axum::response::IntoResponse,
    ) -> (u16, axum::http::HeaderMap, String) {
        let (head, body) = refused.into_response().into_parts();
        let body = axum::body::to_bytes(body, 4096).await.unwrap();
        (
            head.status.as_u16(),
            head.headers,
            String::from_utf8(body.to_vec()).unwrap(),
        )
    }

    #[tokio::test]
    async fn an_odata_option_is_refused_as_by_the_plain_extractor() {
        for uri in [
            "/?include_subtree=true&%24skip=1",
            "/?include_subtree=true&%24top=0",
            "/?%24top=1&limit=1",
            // The options are checked first.
            "/?include_subtree=maybe&limit=0",
        ] {
            let refused = with_own_params(uri).await.expect_err(uri);
            assert!(matches!(refused, ODataWithRejection::OData(_)), "{uri}");

            let request = Request::builder().uri(uri).body(()).unwrap();
            let (mut parts, ()) = request.into_parts();
            let plain = OData::from_request_parts(&mut parts, &()).await;
            assert_eq!(
                answer(refused).await,
                answer(plain.expect_err(uri)).await,
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn an_own_param_is_refused_as_by_the_query_extractor() {
        #[derive(Debug, serde::Deserialize)]
        #[allow(dead_code)]
        struct Subtree {
            #[serde(default)]
            include_subtree: bool,
        }
        #[derive(Debug, serde::Deserialize, toolkit_contract::QueryParams)]
        #[allow(dead_code)]
        struct List {
            limit: Option<u64>,
            #[serde(default)]
            include_subtree: bool,
        }
        for uri in [
            "/?include_subtree=maybe",
            "/?include_subtree=",
            "/?include_subtree=true&include_subtree=false",
            "/?limit=5&include_subtree=1",
            // HTML forms send it for a checked box.
            "/?include_subtree=on",
            "/?%24top=5&include_subtree=maybe",
            "/?include_subtree=maybe&%24top=5",
        ] {
            let refused = extract_with::<List>(uri).await.expect_err(uri);
            let plain = Query::<Subtree>::try_from_uri(&uri.parse().unwrap());
            let (status, headers, body) = answer(refused).await;
            assert_eq!(status, 400, "{uri}");
            assert!(body.contains("include_subtree"), "{uri}: {body}");
            assert_eq!(
                (status, headers, body),
                answer(plain.expect_err(uri)).await,
                "{uri}"
            );
        }
    }

    /// `Query` stops at the first key it cannot read, and it cannot read a list.
    #[tokio::test]
    async fn the_order_of_the_keys_does_not_change_the_refusal() {
        let mut answers = Vec::new();
        for uri in [
            "/?include_subtree=maybe",
            "/?tag=a&include_subtree=maybe",
            "/?include_subtree=maybe&tag=a",
            "/?tag=a&include_subtree=maybe&tag=b&%24top=5",
        ] {
            let refused = with_own_params(uri).await.expect_err(uri);
            assert!(matches!(refused, ODataWithRejection::OData(_)), "{uri}");
            answers.push(answer(refused).await);
        }
        assert_eq!(answers[0].0, 400);
        assert!(answers.iter().all(|a| *a == answers[0]), "{answers:?}");
    }

    /// The scalars beside a list are found by type: `QueryParams` does not see
    /// every serde rename.
    #[tokio::test]
    async fn scalars_beside_a_list_are_read_strictly() {
        #[derive(Debug, PartialEq, serde::Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Mode {
            Full,
        }
        impl toolkit_contract::query::QueryScalar for Mode {}
        #[derive(Debug, PartialEq, serde::Deserialize)]
        struct Depth(u32);
        impl toolkit_contract::query::QueryScalar for Depth {}

        #[derive(Debug, Default, PartialEq, serde::Deserialize, toolkit_contract::QueryParams)]
        #[serde(rename_all = "camelCase", default)]
        struct Mixed {
            #[serde(default)]
            tag_ids: Vec<u32>,
            #[serde(default)]
            flags: Vec<bool>,
            include_subtree: bool,
            max_depth: Option<Depth>,
            ratio: Option<f64>,
            mode: Option<Mode>,
            name: Option<String>,
        }

        let uri = "/?tagIds=1&includeSubtree=true&maxDepth=2&ratio=0.5&mode=full&name=\
                   &tagIds=2&flags=on&flags=false&other=1&other=2";
        assert_eq!(
            extract_with::<Mixed>(uri).await.unwrap().params,
            Mixed {
                tag_ids: vec![1, 2],
                // The list codec is as it was.
                flags: vec![true, false],
                include_subtree: true,
                max_depth: Some(Depth(2)),
                ratio: Some(0.5),
                mode: Some(Mode::Full),
                name: Some(String::new()),
            }
        );
        for scalar in ["includeSubtree=on", "maxDepth=", "ratio=", "mode="] {
            for uri in [
                format!("/?{scalar}"),
                format!("/?tagIds=1&{scalar}&tagIds=2"),
                format!("/?{scalar}&%24top=5&tagIds=1"),
            ] {
                let refused = extract_with::<Mixed>(&uri).await.expect_err(&uri);
                assert!(matches!(refused, ODataWithRejection::OData(_)), "{uri}");
                assert_eq!(answer(refused).await.0, 400, "{uri}");
            }
        }
    }

    /// Beside a list the text names the values that are accepted.
    #[tokio::test]
    async fn a_bad_boolean_beside_a_list_is_not_told_to_be_on() {
        for uri in [
            "/?tag=a&include_subtree=maybe",
            "/?include_subtree=on&tag=a",
        ] {
            let (status, _, body) = answer(with_own_params(uri).await.expect_err(uri)).await;
            assert_eq!(status, 400, "{uri}");
            assert!(body.contains("`true` or `false`"), "{uri}: {body}");
            assert!(!body.contains("\\\"on\\\""), "{uri}: {body}");
        }
    }

    #[test]
    fn only_the_paging_aliases_are_rewritten() {
        for (sent, folded) in [
            ("", ""),
            ("$top=5&$skiptoken=a,b", "limit=5&cursor=a,b"),
            ("%24top=5&x=1", "limit=5&x=1"),
            ("$t%6Fp=5&%24skip%74oken=c", "limit=5&cursor=c"),
            // Values, other keys and separators keep their bytes.
            ("a=$top&$topic=1&top=2", "a=$top&$topic=1&top=2"),
            ("&&x=(1,2):/'%2c+%20&y&=z&", "&&x=(1,2):/'%2c+%20&y&=z&"),
        ] {
            for declared in [&[][..], &["limit", "cursor"], &["limit", "$top"]] {
                assert_eq!(fold_paging_aliases(sent, declared), folded, "{sent}");
            }
        }
        assert_eq!(
            fold_paging_aliases("limit=5&%24top=6&cursor=a&x=1", &["$top", "$skiptoken"]),
            "$top=5&$top=6&$skiptoken=a&x=1"
        );
    }

    /// A struct may name its paging fields as `OData` does.
    #[tokio::test]
    async fn a_paging_option_reaches_the_field_whichever_name_it_has() {
        #[derive(Debug, serde::Deserialize, toolkit_contract::QueryParams)]
        struct Renamed {
            // `QueryParams` does not see a rename after a key with a value.
            #[serde(default = "ten", rename = "$top")]
            limit: u32,
            #[serde(rename = "$skiptoken")]
            cursor: Option<String>,
        }
        #[derive(Debug, serde::Deserialize, toolkit_contract::QueryParams)]
        struct Listed {
            #[serde(rename = "$top")]
            limit: u32,
            #[serde(default)]
            tag: Vec<String>,
        }
        fn ten() -> u32 {
            10
        }

        let token = CursorV1 {
            k: vec!["a".to_owned()],
            o: SortDir::Asc,
            s: "+name".to_owned(),
            f: None,
            d: "fwd".to_owned(),
        }
        .encode()
        .unwrap();
        for (size, next) in [("limit", "cursor"), ("%24top", "$skiptoken")] {
            let uri = format!("/?{size}=5&{next}={token}");
            let ODataWith { query, params } = extract_with::<Renamed>(&uri).await.unwrap();
            assert_eq!((query.limit, params.limit), (Some(5), 5), "{uri}");
            assert_eq!(params.cursor.as_deref(), Some(token.as_str()), "{uri}");

            let uri = format!("/?tag=a&{size}=5");
            let params = extract_with::<Listed>(&uri).await.unwrap().params;
            assert_eq!((params.limit, params.tag.len()), (5, 1), "{uri}");
        }

        // The declared name is longer than the one that was sent.
        let start = format!("/?cursor={token}&limit=5&ignored=");
        let long = format!("{start}{}", ",".repeat(u16::MAX as usize - 1 - start.len()));
        let params = extract_with::<Renamed>(&long).await.unwrap().params;
        assert_eq!(params.cursor.as_deref(), Some(token.as_str()));
    }

    /// The check of the scalars does not run a list's own validation on a list
    /// that nobody sent.
    #[tokio::test]
    async fn a_list_that_refuses_to_be_empty_is_read() {
        fn filled<'de, D>(deserializer: D) -> Result<Vec<u32>, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let list: Vec<u32> = serde::Deserialize::deserialize(deserializer)?;
            if list.is_empty() || list.contains(&0) {
                return Err(serde::de::Error::custom("an id is needed"));
            }
            Ok(list)
        }
        #[derive(Debug, serde::Deserialize, toolkit_contract::QueryParams)]
        #[serde(rename_all = "camelCase")]
        struct Picked {
            #[serde(default, deserialize_with = "filled")]
            tag_ids: Vec<u32>,
            #[serde(default, deserialize_with = "filled")]
            ids: Vec<u32>,
            #[serde(default)]
            include_subtree: bool,
        }

        let uri = "/?ids=1&tagIds=2&ids=3&includeSubtree=true";
        let params = extract_with::<Picked>(uri).await.unwrap().params;
        assert_eq!((params.ids, params.tag_ids), (vec![1, 3], vec![2]));
        assert!(params.include_subtree);
        assert!(
            extract_with::<Picked>("/")
                .await
                .unwrap()
                .params
                .ids
                .is_empty()
        );

        for (uri, reason) in [
            ("/?ids=1&ids=0", "an id is needed"),
            ("/?ids=1&includeSubtree=on&tagIds=2", "`true` or `false`"),
            ("/?includeSubtree=on&ids=1&tagIds=2", "`true` or `false`"),
        ] {
            let refused = extract_with::<Picked>(uri).await.expect_err(uri);
            let (status, _, body) = answer(refused).await;
            assert_eq!(status, 400, "{uri}");
            assert!(body.contains(reason), "{uri}: {body}");
        }
    }

    /// The longest URI that `http` accepts, all of characters that encoding
    /// would expand.
    #[tokio::test]
    async fn a_long_query_is_read_like_a_short_one() {
        #[derive(Debug, serde::Deserialize, toolkit_contract::QueryParams)]
        struct List {
            limit: Option<u64>,
            #[serde(default)]
            recursive: bool,
        }
        const MAX_URI: usize = u16::MAX as usize - 1;
        let long = |start: &str| format!("{start}{}", ",".repeat(MAX_URI - start.len()));

        let uri = long("/?$top=5&recursive=true&ignored=");
        let params = extract_with::<List>(&uri).await.unwrap().params;
        assert_eq!((params.limit, params.recursive), (Some(5), true));

        let uri = long("/?$top=5&recursive=maybe&ignored=");
        let refused = extract_with::<List>(&uri).await.unwrap_err();
        assert!(matches!(refused, ODataWithRejection::Params(_)));
        let plain = Query::<List>::try_from_uri(&uri.parse().unwrap());
        assert_eq!(answer(refused).await, answer(plain.unwrap_err()).await);

        let uri = long("/?$top=5&tag=a&ignored=");
        assert_eq!(with_own_params(&uri).await.unwrap().params.tag, ["a"]);
    }

    /// Spelled as the struct declares it, `cursor` no longer fits a URI.
    #[tokio::test]
    async fn a_long_query_is_refused_like_a_short_one() {
        #[derive(Debug, serde::Deserialize, toolkit_contract::QueryParams)]
        #[allow(dead_code)]
        struct Renamed {
            #[serde(rename = "$skiptoken")]
            cursor: Option<String>,
            #[serde(default)]
            recursive: bool,
        }
        #[derive(Debug, serde::Deserialize, toolkit_contract::QueryParams)]
        #[allow(dead_code)]
        struct Numbered {
            #[serde(rename = "$skiptoken")]
            cursor: Option<u8>,
        }

        let token = CursorV1 {
            k: vec!["a".to_owned()],
            o: SortDir::Asc,
            s: "+name".to_owned(),
            f: None,
            d: "fwd".to_owned(),
        }
        .encode()
        .unwrap();
        let start = format!("/?cursor={token}&recursive=maybe&ignored=");
        let padding = u16::MAX as usize - 1 - start.len();
        // `$skiptoken` adds 4 bytes and the leading slash gives back one: the
        // last length that still fits, the first that does not, the longest.
        for padding in [0, padding - 3, padding - 2, padding] {
            let uri = format!("{start}{}", ",".repeat(padding));
            let refused = extract_with::<Renamed>(&uri).await.unwrap_err();
            assert!(
                matches!(refused, ODataWithRejection::Params(_)),
                "{padding}"
            );
            let plain = Query::<Renamed>::try_from_uri(&uri.parse().unwrap());
            assert_eq!(
                answer(refused).await,
                answer(plain.unwrap_err()).await,
                "{padding}"
            );

            // `Query` does not see this one: it is about the alias.
            let refused = extract_with::<Numbered>(&uri).await.unwrap_err();
            assert!(matches!(refused, ODataWithRejection::OData(_)), "{padding}");
        }
    }

    #[tokio::test]
    async fn a_strict_struct_does_not_blame_a_paging_alias() {
        #[derive(Debug, serde::Deserialize, toolkit_contract::QueryParams)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct Strict {
            limit: Option<u64>,
            #[serde(default)]
            recursive: bool,
        }
        extract_with::<Strict>("/?%24top=5&recursive=true")
            .await
            .unwrap();
        for uri in ["/?%24top=5&recursive=maybe", "/?recursive=maybe&%24top=5"] {
            let refused = extract_with::<Strict>(uri).await.expect_err(uri);
            let (status, _, body) = answer(refused).await;
            assert_eq!(status, 400, "{uri}");
            assert!(body.contains("recursive: "), "{uri}: {body}");
            assert!(!body.contains("$top"), "{uri}: {body}");
        }
    }

    #[derive(Debug, serde::Deserialize, toolkit_contract::QueryParams)]
    #[serde(deny_unknown_fields)]
    struct StrictScalars {
        #[serde(default)]
        recursive: bool,
    }

    #[derive(Debug, serde::Deserialize, toolkit_contract::QueryParams)]
    #[serde(deny_unknown_fields)]
    struct StrictList {
        #[serde(default)]
        recursive: bool,
        #[serde(default)]
        tag: Vec<String>,
    }

    fn page_token() -> String {
        CursorV1 {
            k: vec!["a".to_owned()],
            o: SortDir::Asc,
            s: "+name".to_owned(),
            f: None,
            d: "fwd".to_owned(),
        }
        .encode()
        .unwrap()
    }

    /// `query` has the options, so a strict struct need not declare them.
    #[tokio::test]
    async fn a_strict_struct_accepts_odata_options_it_does_not_declare() {
        for options in [
            "%24filter=name%20eq%20%27a%27&%24orderby=name%20desc&%24select=id,name",
            "$filter=name%20eq%20%27a%27&$orderby=name%20desc&$select=id,name",
        ] {
            let uri = format!("/?{options}&recursive=true");
            let ODataWith { query, params } = extract_with::<StrictScalars>(&uri).await.unwrap();
            assert!(query.has_filter() && params.recursive, "{uri}");
            assert_eq!(query.order.0.len(), 1, "{uri}");
            assert_eq!(query.select.unwrap(), ["id", "name"], "{uri}");

            let uri = format!("/?tag=a&{options}&recursive=true&tag=b");
            let ODataWith { query, params } = extract_with::<StrictList>(&uri).await.unwrap();
            assert!(query.has_filter() && params.recursive, "{uri}");
            assert_eq!(params.tag, ["a", "b"], "{uri}");
        }
    }

    #[tokio::test]
    async fn a_strict_struct_accepts_paging_options_it_does_not_declare() {
        let token = page_token();
        for (size, next) in [
            ("limit", "cursor"),
            ("$top", "$skiptoken"),
            ("%24top", "%24skiptoken"),
        ] {
            let uri = format!("/?{size}=5&recursive=true&{next}={token}");
            let ODataWith { query, params } = extract_with::<StrictScalars>(&uri).await.unwrap();
            assert_eq!(query.limit, Some(5), "{uri}");
            assert!(query.cursor.is_some() && params.recursive, "{uri}");

            let uri = format!("/?{size}=5&tag=a&{next}={token}&tag=b");
            let ODataWith { query, params } = extract_with::<StrictList>(&uri).await.unwrap();
            assert_eq!(query.limit, Some(5), "{uri}");
            assert!(query.cursor.is_some() && !params.recursive, "{uri}");
            assert_eq!(params.tag, ["a", "b"], "{uri}");
        }
    }

    /// Only the names that `OData` owns are kept from a strict struct, and the
    /// options are still validated.
    #[tokio::test]
    async fn a_strict_struct_still_refuses_what_is_not_an_odata_option() {
        for (query, blamed) in [
            ("bogus=1", "bogus"),
            ("%24filter=name%20eq%20%27a%27&bogus=1", "bogus"),
            ("filter=a", "filter"),
            ("top=5", "top"),
            ("Limit=5", "Limit"),
            ("%24top=5&recursive=maybe", "`true` or `false`"),
            ("%24select=id&recursive=maybe", "`true` or `false`"),
            ("%24skip=1", "$skip"),
            ("%24filtre=a", "$filtre"),
            ("%24top=0", "$top"),
            ("%24top=5&limit=5", "limit"),
            ("%24select=id,id", "$select"),
        ] {
            let uri = format!("/?{query}");
            let scalars = extract_with::<StrictScalars>(&uri).await.expect_err(&uri);
            let list = extract_with::<StrictList>(&uri).await.expect_err(&uri);
            for refused in [scalars, list] {
                let (status, _, body) = answer(refused).await;
                assert_eq!(status, 400, "{uri}");
                assert!(body.contains(blamed), "{uri}: {body}");
            }
        }
    }

    /// A declared option reaches its field, also when the name is a serde alias.
    #[tokio::test]
    async fn a_strict_struct_receives_the_odata_options_it_declares() {
        #[derive(Debug, serde::Deserialize, toolkit_contract::QueryParams)]
        #[serde(deny_unknown_fields)]
        struct Declared {
            #[serde(rename = "$filter")]
            filter: Option<String>,
            #[serde(alias = "$orderby")]
            order: Option<String>,
            #[serde(alias = "limit")]
            size: Option<u8>,
            #[serde(alias = "$skiptoken")]
            next: Option<String>,
        }

        for size in ["limit", "%24top"] {
            let uri =
                format!("/?%24filter=name%20eq%20%27a%27&%24orderby=name&%24select=id&{size}=5");
            let params = extract_with::<Declared>(&uri).await.unwrap().params;
            assert_eq!(params.filter.as_deref(), Some("name eq 'a'"), "{uri}");
            assert_eq!(params.order.as_deref(), Some("name"), "{uri}");
            assert_eq!(params.size, Some(5), "{uri}");
        }
        let token = page_token();
        for next in ["cursor", "%24skiptoken"] {
            let uri = format!("/?{next}={token}");
            let params = extract_with::<Declared>(&uri).await.unwrap().params;
            assert_eq!(params.next.as_deref(), Some(token.as_str()), "{uri}");
        }
    }

    /// Serde names no fields for a struct that flattens another, so nothing can
    /// be told to be undeclared.
    #[tokio::test]
    async fn a_struct_without_known_names_receives_every_option() {
        #[derive(Debug, serde::Deserialize)]
        struct Open {
            #[serde(flatten)]
            all: std::collections::BTreeMap<String, String>,
        }
        impl QueryParams for Open {
            fn openapi_params() -> &'static [toolkit_contract::query::QueryParamSpec] {
                &[]
            }
        }

        let uri = "/?%24filter=name%20eq%20%27a%27&%24top=5&x=1";
        let all = extract_with::<Open>(uri).await.unwrap().params.all;
        let all: Vec<_> = all.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            all,
            [("$filter", "name eq 'a'"), ("limit", "5"), ("x", "1")]
        );
    }

    /// axum has no answer to a refusal it does not make itself.
    #[tokio::test]
    async fn what_only_the_shared_codec_refuses_is_a_problem() {
        #[derive(Debug, serde::Deserialize, toolkit_contract::QueryParams)]
        #[allow(dead_code)]
        struct Late {
            #[serde(default, rename = "limit")]
            size: Option<u8>,
        }
        let uri = "/?%24top=300";
        // `$top` reaches the struct as `limit`, which axum does not know.
        let refused = extract_with::<Late>(uri).await.expect_err(uri);
        assert!(matches!(refused, ODataWithRejection::OData(_)));
        let (status, headers, _) = answer(refused).await;
        assert_eq!(status, 400);
        assert_eq!(headers["content-type"], "application/problem+json");
    }

    // ─── unsupported system query options ────────────────────────────
    //
    // OASIS OData 4.01 Part 1: Protocol, §6.1 "Query Option
    // Extensibility": a service "MUST fail any request that contains
    // unsupported OData query options defined in the version of this
    // specification supported by the service", and SHOULD fail options it
    // does not understand. Accepting-and-dropping `$skip` left a caller
    // re-reading page one while believing the offset advanced.

    /// Lift `field_violations[]` off a canonical error as
    /// `(field, reason, description)` triples in wire order.
    fn violations_of(canonical: CanonicalError) -> Vec<(String, String, String)> {
        let problem = toolkit_canonical_errors::Problem::from(canonical);
        problem
            .context
            .get("field_violations")
            .and_then(|v| v.as_array())
            .expect("invalid_argument must carry field_violations[]")
            .iter()
            .map(|v| {
                let get = |key: &str| {
                    v.get(key)
                        .and_then(|s| s.as_str())
                        .unwrap_or_default()
                        .to_owned()
                };
                (get("field"), get("reason"), get("description"))
            })
            .collect()
    }

    /// Run the extractor over a bare query string.
    async fn extract(query: &str) -> Result<ODataQuery, CanonicalError> {
        let request = Request::builder()
            .uri(format!("/?{query}"))
            .body(())
            .unwrap();
        let (mut parts, _body) = request.into_parts();
        extract_odata_query(&mut parts, &()).await
    }

    #[tokio::test]
    async fn test_extract_odata_query_skip_rejected() {
        // Offset paging is not the model: the platform pages by cursor, and
        // honoring `$top` while dropping `$skip` would serve a page of the
        // requested size at a fixed offset forever.
        let canonical = extract("%24skip=20")
            .await
            .expect_err("`$skip` must be rejected, not dropped");
        assert_eq!(canonical.status_code(), 400);

        let violations = violations_of(canonical);
        assert_eq!(violations.len(), 1, "violations were {violations:?}");
        let (field, reason, description) = &violations[0];
        assert_eq!(field, "$skip");
        assert_eq!(reason, "UNSUPPORTED_QUERY_PARAM");
        assert!(
            description.contains("$skiptoken"),
            "detail must name the cursor replacement: {description}"
        );
    }

    #[tokio::test]
    async fn test_extract_odata_query_count_rejected() {
        // `PageInfo` carries no total, so `$count` has no truthful answer.
        let canonical = extract("%24count=true")
            .await
            .expect_err("`$count` must be rejected, not dropped");
        assert_eq!(canonical.status_code(), 400);

        let violations = violations_of(canonical);
        assert_eq!(violations.len(), 1, "violations were {violations:?}");
        let (field, reason, description) = &violations[0];
        assert_eq!(field, "$count");
        assert_eq!(reason, "UNSUPPORTED_QUERY_PARAM");
        assert!(
            description.contains("total"),
            "detail must say totals are not part of the page contract: {description}"
        );
    }

    #[tokio::test]
    async fn test_extract_odata_query_misspelled_option_rejected() {
        // The §6.1 SHOULD case: an option the service does not understand.
        // A dropped `$filtre` returns the whole unfiltered collection with
        // a 200.
        let canonical = extract("%24filtre=email%20eq%20%27a%40b.c%27")
            .await
            .expect_err("`$filtre` must be rejected, not dropped");
        assert_eq!(canonical.status_code(), 400);

        let violations = violations_of(canonical);
        assert_eq!(violations.len(), 1, "violations were {violations:?}");
        let (field, _, description) = &violations[0];
        assert_eq!(field, "$filtre");
        // `$filtre` is not an OData-defined option, so it must not be
        // described as one: it is unknown, not unimplemented.
        assert!(
            description.contains("unknown"),
            "a typo must read as unknown, not as unsupported: {description}"
        );
    }

    #[tokio::test]
    async fn test_extract_odata_query_reports_every_unsupported_option() {
        // One round trip should name every offending option, in wire order,
        // rather than making the caller fix them one request at a time.
        let canonical = extract("%24skip=20&%24count=true&%24expand=tenant")
            .await
            .expect_err("unsupported options must be rejected");

        let fields: Vec<String> = violations_of(canonical)
            .into_iter()
            .map(|(field, _, _)| field)
            .collect();
        assert_eq!(fields, ["$skip", "$count", "$expand"]);
    }

    #[tokio::test]
    async fn test_extract_odata_query_repeated_unsupported_option_reported_once() {
        // One violation per offending key, not per occurrence: a repeated
        // option is one mistake to fix.
        let canonical = extract("%24skip=20&%24skip=40")
            .await
            .expect_err("`$skip` must be rejected");

        let fields: Vec<String> = violations_of(canonical)
            .into_iter()
            .map(|(field, _, _)| field)
            .collect();
        assert_eq!(fields, ["$skip"]);
    }

    #[tokio::test]
    async fn test_extract_odata_query_miscased_option_rejected() {
        // `ODataParams` binds `$top` case-sensitively, so `$Top` would
        // otherwise be dropped. Reject it and name the spelling that binds.
        // (OData 4.01 Part 2 §5.1 asks a 4.01 service to accept
        // case-insensitive option names; this platform does not, and says
        // so instead of ignoring the request.)
        let canonical = extract("%24Top=10")
            .await
            .expect_err("`$Top` must be rejected, not dropped");
        assert_eq!(canonical.status_code(), 400);

        let violations = violations_of(canonical);
        assert_eq!(violations.len(), 1, "violations were {violations:?}");
        let (field, _, description) = &violations[0];
        assert_eq!(field, "$Top");
        assert!(
            description.contains("$top"),
            "detail must name the spelling that binds: {description}"
        );
    }

    #[tokio::test]
    async fn test_extract_odata_query_skiptoken_binds_cursor() {
        // `$skiptoken` is the canonical OData spelling of what this
        // platform calls `cursor` — alias, same slot, same as `$top`.
        let token = CursorV1 {
            k: vec!["2026-08-10T00:00:00Z".to_owned()],
            o: SortDir::Asc,
            s: "created_at".to_owned(),
            f: None,
            d: "fwd".to_owned(),
        }
        .encode()
        .expect("cursor must encode");

        let query = extract(&format!("%24skiptoken={token}"))
            .await
            .expect("`$skiptoken` must be accepted");
        assert!(
            query.cursor.is_some(),
            "`$skiptoken` must bind the same slot as `cursor`"
        );
    }

    #[tokio::test]
    async fn test_extract_odata_query_non_odata_params_pass_through() {
        // Part 1 §6.1 reserves the `$` prefix for OData system query
        // options, so unprefixed keys belong to the handler's own params
        // struct — chat-engine's `q` / `context`, file-storage's `offset`.
        // The extractor must not police that namespace.
        let query = extract("q=needle&context=2&limit=5")
            .await
            .expect("non-OData params belong to the handler, not this extractor");
        assert_eq!(query.limit, Some(5));
    }

    #[test]
    fn test_odata_deref() {
        use toolkit_odata::ast::*;

        let expr = Expr::Identifier("test".to_owned());
        let query = ODataQuery::default().with_filter(expr);
        let odata = OData(query);

        // Test Deref
        assert!(odata.has_filter());

        // Test AsRef
        let query_ref: &ODataQuery = odata.as_ref();
        assert!(query_ref.has_filter());

        // Test Into
        let query_back: ODataQuery = odata.into();
        assert!(query_back.has_filter());
    }
}
